//! SKU 维护闭环的双库契约：租户隔离、CAS、审计、Outbox、幂等和逻辑启停。

use super::{d, AppError, Database};
use cablepilot_core::domain::ids::{new_id, DocumentId, SkuId, TenantId, UserId};
use cablepilot_core::domain::master::{Company, SkuStatus, UpdateSkuCommand};
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::purchase::NewPurchaseOrderLine;
use cablepilot_core::domain::reel::QualityStatus;
use cablepilot_core::domain::sales::NewSalesOrderLine;
use cablepilot_core::repository::OutboxEvent;
use cablepilot_core::services::inventory::ReceiveReelCommand;
use cablepilot_core::services::{
    InventoryService, PartnerService, PurchaseService, SalesService, SetupService,
};
use std::sync::Arc;

pub async fn sku_lifecycle_contract(db: Arc<dyn Database>) {
    let setup = SetupService::new(db.clone());
    let inventory = InventoryService::new(db.clone());
    let purchase = PurchaseService::new(db.clone(), inventory.clone());
    let sales = SalesService::new(db.clone(), inventory.clone());
    let partners = PartnerService::new(db.clone());
    let company = setup.create_company("SKU 维护测试公司").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(company.tenant_id, "SKU-LIFECYCLE", "初始商品", true)
        .await
        .unwrap();
    assert_eq!(sku.version, 1);
    assert_eq!(sku.status, SkuStatus::Active);
    assert_eq!(sku.specification, None);
    assert_eq!(sku.base_unit_code, "m");

    // 另一个租户使用相同 ID 查询和更新都不得穿透。
    let other_tenant = TenantId::new_v4();
    let mut tx = db.begin().await.unwrap();
    tx.insert_company(&Company {
        tenant_id: other_tenant,
        organization_id: new_id(),
        name: "其他租户".into(),
    })
    .await
    .unwrap();
    tx.commit().await.unwrap();
    assert!(matches!(
        setup.get_sku(other_tenant, sku.id).await,
        Err(AppError::NotFound(_))
    ));
    assert!(matches!(
        setup
            .update_sku(
                UpdateSkuCommand {
                    tenant_id: other_tenant,
                    sku_id: sku.id,
                    name: "越权改名".into(),
                    specification: None,
                    reel_tracked: true,
                    expected_version: sku.version,
                },
                new_id(),
                "越权测试",
                "SKU-CROSS-TENANT",
            )
            .await,
        Err(AppError::NotFound(_))
    ));

    let supplier = partners
        .create_partner(
            company.tenant_id,
            "SKU-SUPPLIER",
            PartnerType::Supplier,
            "SKU 测试供应商",
            "SKU 测试供应商",
            None,
            None,
            None,
            0,
            d("0"),
        )
        .await
        .unwrap();
    let customer = partners
        .create_partner(
            company.tenant_id,
            "SKU-CUSTOMER",
            PartnerType::Customer,
            "SKU 测试客户",
            "SKU 测试客户",
            None,
            None,
            None,
            0,
            d("0"),
        )
        .await
        .unwrap();
    let (purchase_order, _) = purchase
        .create_order(
            company.tenant_id,
            company.organization_id,
            supplier.id,
            warehouse.id,
            vec![NewPurchaseOrderLine {
                sku_id: sku.id,
                reel_count: 1,
                expected_length: d("100"),
                unit_cost: d("10"),
            }],
            None,
        )
        .await
        .unwrap();
    let (sales_order, _) = sales
        .create_order(
            company.tenant_id,
            company.organization_id,
            customer.id,
            warehouse.id,
            vec![NewSalesOrderLine {
                sku_id: sku.id,
                ordered_qty: d("100"),
                unit_price: d("12"),
            }],
            None,
        )
        .await
        .unwrap();

    let actor = UserId::new_v4();
    let command = UpdateSkuCommand {
        tenant_id: company.tenant_id,
        sku_id: sku.id,
        name: "  编辑后的商品  ".into(),
        specification: Some("  阻燃 A 级  ".into()),
        reel_tracked: false,
        expected_version: 1,
    };
    let updated = setup
        .update_sku(command.clone(), actor, "  修正商品资料  ", "SKU-UPDATE-1")
        .await
        .unwrap();
    assert_eq!(updated.name, "编辑后的商品");
    assert_eq!(updated.specification.as_deref(), Some("阻燃 A 级"));
    assert!(!updated.reel_tracked);
    assert_eq!(updated.base_unit_code, "m", "基本单位是受保护结构字段");
    assert_eq!(updated.code, sku.code, "编码是受保护结构字段");
    assert_eq!(updated.version, 2);

    // 同键同请求重放首次响应，不新增审计或 Outbox。
    let replay = setup
        .update_sku(command.clone(), actor, "  修正商品资料  ", "SKU-UPDATE-1")
        .await
        .unwrap();
    assert_eq!(replay, updated);
    assert_eq!(
        setup
            .sku_audit_events(company.tenant_id, sku.id)
            .await
            .unwrap()
            .len(),
        1
    );
    let outboxes = sku_outboxes(&db, company.tenant_id, sku.id).await;
    assert_eq!(outboxes.len(), 1);
    assert_eq!(outboxes[0].event_type, "sku.updated");
    assert_eq!(outboxes[0].tenant_id, company.tenant_id);
    assert_eq!(outboxes[0].payload["reason"], "修正商品资料");
    assert_eq!(outboxes[0].payload["actor_user_id"], actor.to_string());
    assert_eq!(outboxes[0].payload["after"]["id"], sku.id.to_string());

    let mut changed = command.clone();
    changed.name = "同键不同请求".into();
    assert!(matches!(
        setup
            .update_sku(changed, actor, "修正商品资料", "SKU-UPDATE-1")
            .await,
        Err(AppError::Conflict(_))
    ));
    // 原请求仍可重放。
    assert_eq!(
        setup
            .update_sku(command, actor, "修正商品资料", "SKU-UPDATE-1")
            .await
            .unwrap(),
        updated
    );

    // 过期版本冲突不写审计/Outbox；事务回滚后该幂等键可重新用于修正请求。
    let mut stale = UpdateSkuCommand {
        tenant_id: company.tenant_id,
        sku_id: sku.id,
        name: "过期版本".into(),
        specification: None,
        reel_tracked: true,
        expected_version: 1,
    };
    assert!(matches!(
        setup
            .update_sku(stale.clone(), actor, "版本冲突测试", "SKU-STALE")
            .await,
        Err(AppError::Conflict(_))
    ));
    assert_eq!(
        setup.get_sku(company.tenant_id, sku.id).await.unwrap(),
        updated
    );
    assert_eq!(
        setup
            .sku_audit_events(company.tenant_id, sku.id)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(sku_outboxes(&db, company.tenant_id, sku.id).await.len(), 1);
    stale.expected_version = 2;
    stale.name = "恢复盘号管理".into();
    let current = setup
        .update_sku(stale, actor, "版本冲突后重试", "SKU-STALE")
        .await
        .unwrap();
    assert_eq!(current.version, 3);
    assert!(current.reel_tracked);
    assert_eq!(current.specification, None, "空规格应清空旧值");

    let audits = setup
        .sku_audit_events(company.tenant_id, sku.id)
        .await
        .unwrap();
    assert_eq!(audits.len(), 2);
    assert_eq!(audits[0].actor_user_id, Some(actor));
    assert_eq!(audits[0].detail["reason"], "修正商品资料");
    assert_eq!(audits[0].detail["before"]["name"], "初始商品");
    assert_eq!(audits[0].detail["after"]["name"], "编辑后的商品");
    assert_eq!(audits[0].detail["after"]["version"], 2);
    assert_eq!(
        audits[1].detail["before"],
        serde_json::to_value(&updated).unwrap()
    );
    assert_eq!(
        audits[1].detail["after"],
        serde_json::to_value(&current).unwrap()
    );

    // 锁定后的非空校验失败同样无副作用。
    let mut blank = UpdateSkuCommand {
        tenant_id: company.tenant_id,
        sku_id: sku.id,
        name: "   ".into(),
        specification: None,
        reel_tracked: true,
        expected_version: current.version,
    };
    assert!(matches!(
        setup
            .update_sku(blank.clone(), actor, "空名称测试", "SKU-BLANK")
            .await,
        Err(AppError::Validation(_))
    ));
    blank.name = "有效名称".into();
    assert!(matches!(
        setup.update_sku(blank, actor, "   ", "SKU-NO-REASON").await,
        Err(AppError::Validation(_))
    ));
    assert_eq!(
        setup.get_sku(company.tenant_id, sku.id).await.unwrap(),
        current
    );
    assert_eq!(
        setup
            .sku_audit_events(company.tenant_id, sku.id)
            .await
            .unwrap()
            .len(),
        2
    );
    assert_eq!(sku_outboxes(&db, company.tenant_id, sku.id).await.len(), 2);

    assert!(matches!(
        setup
            .set_sku_status(
                company.tenant_id,
                sku.id,
                SkuStatus::Inactive,
                current.version,
                actor,
                "   ",
                "SKU-INACTIVATE-NO-REASON",
            )
            .await,
        Err(AppError::Validation(_))
    ));
    assert_eq!(
        setup.get_sku(company.tenant_id, sku.id).await.unwrap(),
        current
    );
    let reel = receive_reel(
        &db,
        company.tenant_id,
        company.organization_id,
        warehouse.id,
        sku.id,
        "SKU-HISTORY-REEL",
        "SKU-RECEIVE-HISTORY",
        actor,
    )
    .await
    .unwrap()
    .reel;
    let inactive = setup
        .set_sku_status(
            company.tenant_id,
            sku.id,
            SkuStatus::Inactive,
            current.version,
            actor,
            "停止新增业务",
            "SKU-INACTIVATE",
        )
        .await
        .unwrap();
    assert_eq!(inactive.status, SkuStatus::Inactive);
    assert_eq!(inactive.version, 4);
    assert_eq!(
        setup
            .set_sku_status(
                company.tenant_id,
                sku.id,
                SkuStatus::Inactive,
                current.version,
                actor,
                "停止新增业务",
                "SKU-INACTIVATE",
            )
            .await
            .unwrap(),
        inactive,
        "启停同键同请求也必须重放"
    );
    assert!(matches!(
        setup
            .set_sku_status(
                company.tenant_id,
                sku.id,
                SkuStatus::Active,
                current.version,
                actor,
                "同键不同状态",
                "SKU-INACTIVATE",
            )
            .await,
        Err(AppError::Conflict(_))
    ));
    assert!(matches!(
        setup
            .set_sku_status(
                company.tenant_id,
                sku.id,
                SkuStatus::Active,
                current.version,
                actor,
                "过期版本启用",
                "SKU-STALE-ACTIVATE",
            )
            .await,
        Err(AppError::Conflict(_))
    ));

    // 停用后维护详情、历史采购/销售单据、盘号和库存流水继续可读。
    assert_eq!(
        setup.get_sku(company.tenant_id, sku.id).await.unwrap(),
        inactive
    );
    assert!(setup
        .skus(company.tenant_id)
        .await
        .unwrap()
        .contains(&inactive));
    assert!(db
        .list_purchase_orders(company.tenant_id)
        .await
        .unwrap()
        .iter()
        .any(|(order, _)| order.id == purchase_order.id));
    assert!(db
        .list_sales_orders(company.tenant_id)
        .await
        .unwrap()
        .iter()
        .any(|(order, _)| order.id == sales_order.id));
    assert_eq!(
        db.get_reel(company.tenant_id, reel.id)
            .await
            .unwrap()
            .unwrap()
            .id,
        reel.id
    );
    assert_eq!(
        db.list_ledger_for_reel(company.tenant_id, reel.id)
            .await
            .unwrap()
            .len(),
        1
    );

    // 现有 purchase/sales/inventory 服务无需改动：统一事务 SKU 守卫拒绝新业务。
    assert!(matches!(
        purchase
            .create_order(
                company.tenant_id,
                company.organization_id,
                supplier.id,
                warehouse.id,
                vec![NewPurchaseOrderLine {
                    sku_id: sku.id,
                    reel_count: 1,
                    expected_length: d("100"),
                    unit_cost: d("10"),
                }],
                None,
            )
            .await,
        Err(AppError::Validation(_))
    ));
    assert!(matches!(
        sales
            .create_order(
                company.tenant_id,
                company.organization_id,
                customer.id,
                warehouse.id,
                vec![NewSalesOrderLine {
                    sku_id: sku.id,
                    ordered_qty: d("100"),
                    unit_price: d("12"),
                }],
                None,
            )
            .await,
        Err(AppError::Validation(_))
    ));
    assert!(matches!(
        receive_reel(
            &db,
            company.tenant_id,
            company.organization_id,
            warehouse.id,
            sku.id,
            "SKU-INACTIVE-REEL",
            "SKU-RECEIVE-INACTIVE",
            actor,
        )
        .await,
        Err(AppError::Validation(_))
    ));
    let mut tx = db.begin().await.unwrap();
    assert!(matches!(
        tx.get_sku(company.tenant_id, sku.id).await,
        Err(AppError::Validation(_))
    ));
    drop(tx);
    assert_eq!(
        db.list_reels(company.tenant_id)
            .await
            .unwrap()
            .iter()
            .filter(|reel| reel.sku_id == sku.id)
            .count(),
        1
    );

    let audits = setup
        .sku_audit_events(company.tenant_id, sku.id)
        .await
        .unwrap();
    assert_eq!(audits.len(), 3);
    assert_eq!(audits[2].action, "sku.inactivated");
    assert_eq!(audits[2].actor_user_id, Some(actor));
    assert_eq!(audits[2].detail["reason"], "停止新增业务");
    assert_eq!(audits[2].detail["before"]["status"], "active");
    assert_eq!(audits[2].detail["after"]["status"], "inactive");
    let outboxes = sku_outboxes(&db, company.tenant_id, sku.id).await;
    assert_eq!(outboxes.len(), 3);
    assert_eq!(outboxes[2].event_type, "sku.status_changed");
    assert_eq!(outboxes[2].payload["reason"], "停止新增业务");
    assert_eq!(outboxes[2].payload["before"]["status"], "active");
    assert_eq!(outboxes[2].payload["after"]["status"], "inactive");

    // 已有业务引用不阻止重新启用；启用后可以创建新库存业务。
    let active = setup
        .set_sku_status(
            company.tenant_id,
            sku.id,
            SkuStatus::Active,
            inactive.version,
            actor,
            "恢复新增业务",
            "SKU-ACTIVATE",
        )
        .await
        .unwrap();
    assert_eq!(active.version, 5);
    receive_reel(
        &db,
        company.tenant_id,
        company.organization_id,
        warehouse.id,
        sku.id,
        "SKU-ACTIVE-REEL",
        "SKU-RECEIVE-ACTIVE",
        actor,
    )
    .await
    .unwrap();
    assert_eq!(
        db.list_reels(company.tenant_id)
            .await
            .unwrap()
            .iter()
            .filter(|reel| reel.sku_id == sku.id)
            .count(),
        2
    );
    assert_eq!(
        db.get_reel(company.tenant_id, reel.id)
            .await
            .unwrap()
            .unwrap()
            .id,
        reel.id
    );
    assert_eq!(
        setup
            .sku_audit_events(company.tenant_id, sku.id)
            .await
            .unwrap()
            .len(),
        4
    );
    assert_eq!(sku_outboxes(&db, company.tenant_id, sku.id).await.len(), 4);
}

#[allow(clippy::too_many_arguments)]
async fn receive_reel(
    db: &Arc<dyn Database>,
    tenant_id: TenantId,
    organization_id: cablepilot_core::domain::ids::OrganizationId,
    warehouse_id: cablepilot_core::domain::ids::WarehouseId,
    sku_id: SkuId,
    reel_code: &str,
    idempotency_key: &str,
    actor_user_id: UserId,
) -> Result<cablepilot_core::services::inventory::PostingResult, AppError> {
    InventoryService::new(db.clone())
        .receive_reel(ReceiveReelCommand {
            tenant_id,
            organization_id,
            warehouse_id,
            location_id: None,
            sku_id,
            reel_code: reel_code.into(),
            lot_code: None,
            length_m: d("100"),
            cost_value: d("1000"),
            quality_status: QualityStatus::Released,
            receipt_id: DocumentId::new_v4(),
            line_no: 1,
            idempotency_key: idempotency_key.into(),
            actor_user_id: Some(actor_user_id),
        })
        .await
}

async fn sku_outboxes(
    db: &Arc<dyn Database>,
    tenant_id: TenantId,
    sku_id: SkuId,
) -> Vec<OutboxEvent> {
    db.list_sku_outbox_events(tenant_id)
        .await
        .unwrap()
        .into_iter()
        .filter(|event| {
            (event.event_type == "sku.updated" || event.event_type == "sku.status_changed")
                && event.payload["after"]["id"] == sku_id.to_string()
        })
        .collect()
}
