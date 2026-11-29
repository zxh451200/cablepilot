//! 报价场景：建单 → 提交/审批 → 发送/接受 → 转销售订单 → 拒绝。

use super::{d, AppError, Database};
use cablepilot_core::domain::partner::PartnerType;
use cablepilot_core::domain::quote::{NewQuoteLine, QuoteStatus, SalesQuote};
use cablepilot_core::domain::sales::{ApprovalStatus, SalesOrderStatus};
use cablepilot_core::services::{
    InventoryService, PartnerService, QuoteService, SalesService, SetupService,
};
use std::sync::Arc;

pub async fn quote_lifecycle(db: Arc<dyn Database>) {
    let setup = SetupService::new(db.clone());
    let inventory = InventoryService::new(db.clone());
    let sales = SalesService::new(db.clone(), inventory);
    let quotes = QuoteService::new(db.clone(), sales.clone());
    let partners = PartnerService::new(db.clone());
    let company = setup.create_company("报价测试公司").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(company.tenant_id, "SKU-QT", "报价商品", false)
        .await
        .unwrap();
    let customer = partners
        .create_partner(
            company.tenant_id,
            "CUST-QT",
            PartnerType::Customer,
            "报价客户",
            "报价客户",
            None,
            None,
            None,
            0,
            d("0"),
        )
        .await
        .unwrap();

    // 1. 建单后头部、有效期、备注和价格快照都能完整读回。
    let (quote, lines) = quotes
        .create_quote(
            company.tenant_id,
            company.organization_id,
            customer.id,
            warehouse.id,
            vec![NewQuoteLine {
                sku_id: sku.id,
                quoted_qty: d("12.5"),
                unit_price: d("18.75"),
            }],
            Some("2999-12-31".into()),
            Some("含税报价".into()),
        )
        .await
        .unwrap();
    assert!(quote.document_no.starts_with("QT-"));
    assert_eq!(quote.status, QuoteStatus::Draft);
    assert_eq!(quote.version, 1);
    let stored = quotes.list_quotes(company.tenant_id).await.unwrap();
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].0, quote);
    assert_eq!(stored[0].1, lines);
    assert_eq!(stored[0].1[0].sku_code_snapshot, sku.code);
    assert_eq!(stored[0].1[0].unit_price.value(), d("18.75"));

    // 2. 显式提交一律进入待审批，审批后才能发送；每次状态更新都带乐观锁。
    let bypass = quotes
        .transition(company.tenant_id, quote.id, "send", quote.version)
        .await;
    assert!(matches!(bypass, Err(AppError::Domain(_))), "{bypass:?}");
    let pending = quotes
        .transition(company.tenant_id, quote.id, "submit", quote.version)
        .await
        .unwrap();
    assert_eq!(pending.status, QuoteStatus::PendingApproval);
    assert_eq!(pending.version, 2);
    let stored = quotes.list_quotes(company.tenant_id).await.unwrap();
    assert_eq!(stored[0].0, pending);
    assert_eq!(stored[0].1, lines);

    let stale = quotes
        .transition(company.tenant_id, quote.id, "approve", quote.version)
        .await;
    assert!(matches!(stale, Err(AppError::Conflict(_))), "{stale:?}");
    let approved = quotes
        .transition(company.tenant_id, quote.id, "approve", pending.version)
        .await
        .unwrap();
    assert_eq!(approved.status, QuoteStatus::Approved);
    assert_eq!(approved.version, 3);
    let stored = quotes.list_quotes(company.tenant_id).await.unwrap();
    assert_eq!(stored[0].0, approved);
    assert_eq!(stored[0].1, lines);

    let stale = quotes
        .transition(company.tenant_id, quote.id, "send", pending.version)
        .await;
    assert!(matches!(stale, Err(AppError::Conflict(_))), "{stale:?}");
    let sent = quotes
        .transition(company.tenant_id, quote.id, "send", approved.version)
        .await
        .unwrap();
    assert_eq!(sent.status, QuoteStatus::Sent);
    assert_eq!(sent.version, 4);
    let stale = quotes
        .transition(company.tenant_id, quote.id, "accept", approved.version)
        .await;
    assert!(matches!(stale, Err(AppError::Conflict(_))), "{stale:?}");
    let stored = quotes.list_quotes(company.tenant_id).await.unwrap();
    assert_eq!(stored[0].0, sent);
    assert_eq!(stored[0].1, lines);

    // 3. 已接受报价转订单，数量和价格快照沿用，审批状态保持无需审批。
    let premature = quotes
        .convert_to_order(company.tenant_id, quote.id, "quote-convert-premature")
        .await;
    assert!(
        matches!(premature, Err(AppError::Conflict(_))),
        "{premature:?}"
    );
    assert!(sales
        .list_orders(company.tenant_id)
        .await
        .unwrap()
        .is_empty());
    let accepted = quotes
        .transition(company.tenant_id, quote.id, "accept", sent.version)
        .await
        .unwrap();
    assert_eq!(accepted.status, QuoteStatus::Accepted);
    assert_eq!(accepted.version, 5);
    let (order, order_lines) = quotes
        .convert_to_order(company.tenant_id, quote.id, "quote-convert-1")
        .await
        .unwrap();
    assert_eq!(order.status, SalesOrderStatus::Draft);
    assert_eq!(order.approval_status, ApprovalStatus::NotRequired);
    assert_eq!(order.customer_id, quote.customer_id);
    assert_eq!(order.warehouse_id, quote.warehouse_id);
    assert_eq!(order_lines[0].sku_id, lines[0].sku_id);
    assert_eq!(order_lines[0].sku_code_snapshot, lines[0].sku_code_snapshot);
    assert_eq!(order_lines[0].name_snapshot, lines[0].name_snapshot);
    assert_eq!(order_lines[0].base_unit_code, lines[0].base_unit_code);
    assert_eq!(
        SalesQuote::order_source_id(order.note.as_deref()),
        Some(quote.id)
    );
    assert_eq!(order_lines[0].ordered_qty.value(), d("12.5"));
    assert_eq!(order_lines[0].unit_price.value(), d("18.75"));
    let stored_orders = sales.list_orders(company.tenant_id).await.unwrap();
    assert_eq!(stored_orders.len(), 1);
    assert_eq!(stored_orders[0].0, order);
    assert_eq!(stored_orders[0].1, order_lines);

    let stored = quotes.list_quotes(company.tenant_id).await.unwrap();
    let (converted, stored_lines) = stored.iter().find(|(q, _)| q.id == quote.id).unwrap();
    assert_eq!(converted.status, QuoteStatus::Converted);
    assert_eq!(converted.converted_order_id, Some(order.id));
    assert_eq!(converted.version, 6);
    assert_eq!(*stored_lines, lines);

    // 同键重放返回同一订单；换键重复转换拒绝，数据库仍只有一张订单。
    let replay = quotes
        .convert_to_order(company.tenant_id, quote.id, "quote-convert-1")
        .await
        .unwrap();
    assert_eq!(replay.0, order);
    assert_eq!(replay.1, order_lines);
    let duplicate = quotes
        .convert_to_order(company.tenant_id, quote.id, "quote-convert-2")
        .await;
    assert!(
        matches!(duplicate, Err(AppError::Conflict(_))),
        "{duplicate:?}"
    );
    assert_eq!(sales.list_orders(company.tenant_id).await.unwrap().len(), 1);
    assert!(quotes
        .transition(company.tenant_id, quote.id, "reject", converted.version)
        .await
        .is_err());

    // 4. 拒绝状态同样持久化，且订单仍为草稿。
    let (rejected_quote, _) = quotes
        .create_quote(
            company.tenant_id,
            company.organization_id,
            customer.id,
            warehouse.id,
            vec![NewQuoteLine {
                sku_id: sku.id,
                quoted_qty: d("1"),
                unit_price: d("2"),
            }],
            None,
            None,
        )
        .await
        .unwrap();
    let pending = quotes
        .transition(
            company.tenant_id,
            rejected_quote.id,
            "submit",
            rejected_quote.version,
        )
        .await
        .unwrap();
    let approved = quotes
        .transition(
            company.tenant_id,
            rejected_quote.id,
            "approve",
            pending.version,
        )
        .await
        .unwrap();
    let sent = quotes
        .transition(
            company.tenant_id,
            rejected_quote.id,
            "send",
            approved.version,
        )
        .await
        .unwrap();
    let rejected = quotes
        .transition(company.tenant_id, rejected_quote.id, "reject", sent.version)
        .await
        .unwrap();
    assert_eq!(rejected.status, QuoteStatus::Rejected);
    assert_eq!(rejected.version, 5);
    let stored = quotes.list_quotes(company.tenant_id).await.unwrap();
    let (stored_rejected, _) = stored
        .iter()
        .find(|(q, _)| q.id == rejected_quote.id)
        .unwrap();
    assert_eq!(*stored_rejected, rejected);

    // 5. 过期报价即使已接受也不能转单，且不得产生订单或推进版本。
    let (expired_quote, _) = quotes
        .create_quote(
            company.tenant_id,
            company.organization_id,
            customer.id,
            warehouse.id,
            vec![NewQuoteLine {
                sku_id: sku.id,
                quoted_qty: d("1"),
                unit_price: d("2"),
            }],
            Some("2000-01-01".into()),
            None,
        )
        .await
        .unwrap();
    let pending = quotes
        .transition(
            company.tenant_id,
            expired_quote.id,
            "submit",
            expired_quote.version,
        )
        .await
        .unwrap();
    let approved = quotes
        .transition(
            company.tenant_id,
            expired_quote.id,
            "approve",
            pending.version,
        )
        .await
        .unwrap();
    let sent = quotes
        .transition(
            company.tenant_id,
            expired_quote.id,
            "send",
            approved.version,
        )
        .await
        .unwrap();
    let expired = quotes
        .transition(company.tenant_id, expired_quote.id, "accept", sent.version)
        .await
        .unwrap();
    let order_count = sales.list_orders(company.tenant_id).await.unwrap().len();
    assert!(matches!(
        quotes
            .convert_to_order(company.tenant_id, expired_quote.id, "quote-expired-convert")
            .await,
        Err(AppError::Validation(_))
    ));
    assert_eq!(
        sales.list_orders(company.tenant_id).await.unwrap().len(),
        order_count
    );
    let stored = quotes.list_quotes(company.tenant_id).await.unwrap();
    let (stored_expired, _) = stored
        .iter()
        .find(|(q, _)| q.id == expired_quote.id)
        .unwrap();
    assert_eq!(*stored_expired, expired);

    // 6. 两个不同幂等键并发转换同一已接受报价：最多成功一张订单。
    let (racing_quote, _) = quotes
        .create_quote(
            company.tenant_id,
            company.organization_id,
            customer.id,
            warehouse.id,
            vec![NewQuoteLine {
                sku_id: sku.id,
                quoted_qty: d("3"),
                unit_price: d("4"),
            }],
            None,
            None,
        )
        .await
        .unwrap();
    let pending = quotes
        .transition(
            company.tenant_id,
            racing_quote.id,
            "submit",
            racing_quote.version,
        )
        .await
        .unwrap();
    let approved = quotes
        .transition(
            company.tenant_id,
            racing_quote.id,
            "approve",
            pending.version,
        )
        .await
        .unwrap();
    let sent = quotes
        .transition(company.tenant_id, racing_quote.id, "send", approved.version)
        .await
        .unwrap();
    quotes
        .transition(company.tenant_id, racing_quote.id, "accept", sent.version)
        .await
        .unwrap();
    let first_quotes = quotes.clone();
    let second_quotes = quotes.clone();
    let (first, second) = tokio::join!(
        first_quotes.convert_to_order(company.tenant_id, racing_quote.id, "quote-race-a"),
        second_quotes.convert_to_order(company.tenant_id, racing_quote.id, "quote-race-b"),
    );
    assert_eq!(usize::from(first.is_ok()) + usize::from(second.is_ok()), 1);
    assert_eq!(
        sales.list_orders(company.tenant_id).await.unwrap().len(),
        order_count + 1
    );
}
