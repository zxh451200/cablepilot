mod common;

use cablepilot_core::repository::Database;
use cablepilot_storage::SqliteDatabase;
use std::sync::Arc;

#[test]
fn migration_versions_are_unique() {
    let migrations = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
    for backend in ["sqlite", "postgres"] {
        let mut versions = std::collections::HashSet::new();
        for entry in std::fs::read_dir(migrations.join(backend)).unwrap() {
            let path = entry.unwrap().path();
            let version = path
                .file_stem()
                .unwrap()
                .to_string_lossy()
                .split_once('_')
                .unwrap()
                .0
                .parse::<i64>()
                .unwrap();
            assert!(versions.insert(version), "duplicate migration {path:?}");
        }
    }
}

#[tokio::test]
async fn location_storage_and_relocation_rollback_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("location.db");
    let db = SqliteDatabase::open(&path).await.unwrap();
    common::sqlite_location_storage_contract(Arc::new(db), &path).await;
}

#[tokio::test]
async fn warehouse_zone_storage_contract_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::warehouse_zone_storage_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn reel_event_location_scope_allows_valid_null_sides_on_disk() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::reel_event_location_scope_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn attachment_lifecycle_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::attachment_lifecycle_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn print_jobs_read_isolation_and_filters_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::print_jobs_read_isolation_and_filters_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn print_jobs_cas_snapshot_and_rollback_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::print_jobs_cas_snapshot_and_rollback_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn reel_lifecycle_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::reel_lifecycle(Arc::new(db)).await;
}

#[tokio::test]
async fn reel_lifecycle_on_disk_and_backup() {
    let dir = tempfile::tempdir().unwrap();
    let db = SqliteDatabase::open(&dir.path().join("data").join("cablepilot.db"))
        .await
        .unwrap();
    let db = Arc::new(db);
    common::reel_lifecycle(db.clone()).await;

    let backup = dir.path().join("backup.db");
    db.backup_to(&backup).await.unwrap();
    // 备份文件可以作为数据库重新打开。
    let restored = SqliteDatabase::open(&backup).await.unwrap();
    use cablepilot_core::repository::Database;
    assert!(restored.find_company().await.unwrap().is_some());

    let restore_target = dir.path().join("restored.db");
    let source_bytes = std::fs::read(&backup).unwrap();
    SqliteDatabase::restore_from(&backup, &restore_target)
        .await
        .unwrap();
    assert_eq!(std::fs::read(&backup).unwrap(), source_bytes);
    let restored = SqliteDatabase::open(&restore_target).await.unwrap();
    let company = restored.find_company().await.unwrap().unwrap();
    assert_eq!(
        restored.list_reels(company.tenant_id).await.unwrap().len(),
        db.list_reels(company.tenant_id).await.unwrap().len()
    );
    assert!(SqliteDatabase::restore_from(&backup, &restore_target)
        .await
        .is_err());
    assert_eq!(std::fs::read(&backup).unwrap(), source_bytes);
}

#[tokio::test]
async fn restore_rejects_invalid_snapshot_without_creating_target() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("invalid.db");
    let target = dir.path().join("restored.db");
    std::fs::write(&source, b"not a sqlite database").unwrap();
    assert!(SqliteDatabase::restore_from(&source, &target)
        .await
        .is_err());
    assert!(!target.exists());
    assert_eq!(std::fs::read(source).unwrap(), b"not a sqlite database");
}

#[tokio::test]
async fn inventory_adjustment_lifecycle_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::inventory_adjustment_lifecycle(Arc::new(db)).await;
}

#[tokio::test]
async fn import_lifecycle_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::import_lifecycle_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn sku_lifecycle_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::sku_lifecycle_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn sku_migration_backfills_legacy_rows() {
    use cablepilot_core::services::SetupService;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy-sku.db");
    let db = SqliteDatabase::open(&path).await.unwrap();
    let setup = SetupService::new(std::sync::Arc::new(db));
    let company = setup.create_company("旧版 SKU 公司").await.unwrap();
    let sku = setup
        .create_sku(company.tenant_id, "LEGACY-MIGRATION-SKU", "旧版商品", true)
        .await
        .unwrap();
    drop(setup);

    // 模拟已经升级到 0009、但尚未执行 SKU 迁移的旧库。
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlx::sqlite::SqliteConnectOptions::new().filename(&path))
        .await
        .unwrap();
    for column in ["specification", "status", "version"] {
        sqlx::query(&format!("ALTER TABLE product_skus DROP COLUMN {column}"))
            .execute(&pool)
            .await
            .unwrap();
    }
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 13")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    let db = SqliteDatabase::open(&path).await.unwrap();
    let setup = SetupService::new(std::sync::Arc::new(db));
    let migrated = setup.get_sku(company.tenant_id, sku.id).await.unwrap();
    assert_eq!(migrated.version, 1);
    assert_eq!(migrated.status.as_code(), "active");
    assert_eq!(migrated.specification, None);
    assert_eq!(migrated.code, sku.code);
    assert_eq!(migrated.base_unit_code, "m");
}

#[tokio::test]
async fn identity_role_governance_contract_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::identity_role_governance_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn authorization_snapshot_and_session_contract_on_disk() {
    use cablepilot_core::domain::identity::{
        AccessEffect, AuthorizationPolicy, DataScopeRule, FieldPermissionRule, NewRole, NewUser,
        ScopeType, UserAccount,
    };
    use cablepilot_core::services::identity::IdentityStore;
    use cablepilot_core::services::{IdentityService, SetupService};
    use std::collections::HashMap;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("authorization.db");
    let db = Arc::new(SqliteDatabase::open(&path).await.unwrap());
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("授权快照契约公司").await.unwrap();
    let identity = IdentityService::new(db.clone());
    identity
        .seed_default_roles(company.tenant_id)
        .await
        .unwrap();

    let raw_pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&path)
                .foreign_keys(true),
        )
        .await
        .unwrap();

    let mut users: HashMap<String, UserAccount> = HashMap::new();
    for role_code in [
        "admin",
        "manager",
        "sales",
        "purchaser",
        "warehouse",
        "finance",
    ] {
        let login_name = format!("authorization-{role_code}");
        let user = identity
            .create_user(
                company.tenant_id,
                NewUser {
                    login_name: login_name.clone(),
                    display_name: role_code.into(),
                    password: Some("authorization-password".into()),
                },
                &[role_code],
            )
            .await
            .unwrap();
        let mut tx = db.begin_identity().await.unwrap();
        let policy = tx
            .authorization_snapshot(company.tenant_id, user.id)
            .await
            .unwrap();
        tx.commit().await.unwrap();

        match role_code {
            "admin" | "manager" | "finance" => {
                assert!(policy.allows_organization(
                    user.id,
                    "sales_order",
                    company.organization_id
                ));
                assert!(policy.allows_field("partner.tax_identifier"));
                assert!(policy.data_scopes.iter().any(|rule| {
                    rule.resource == "*"
                        && rule.scope_type == cablepilot_core::domain::identity::ScopeType::Tenant
                        && rule.scope_key.is_none()
                }));
            }
            "purchaser" => {
                assert!(policy.allows_organization(
                    user.id,
                    "purchase_order",
                    company.organization_id
                ));
                for field in [
                    "purchase_price",
                    "partner.tax_identifier",
                    "partner.phone",
                    "partner.email",
                ] {
                    assert!(policy.allows_field(field), "purchaser 应允许 {field}");
                }
                assert!(!policy.allows_field("sales_margin"));
            }
            "sales" => {
                assert!(policy.allows_organization(
                    user.id,
                    "sales_order",
                    company.organization_id
                ));
                assert!(policy.allows_owned(
                    user.id,
                    "sales_order",
                    company.organization_id,
                    uuid::Uuid::now_v7(),
                ));
                assert!(policy.allows_organization(
                    user.id,
                    "sales_quote",
                    company.organization_id
                ));
                assert!(policy.allows_organization(user.id, "reel", company.organization_id));
                assert!(policy.allows_organization(user.id, "partner", company.organization_id));
                for resource in [
                    "sales_delivery",
                    "sales_return",
                    "shipment",
                    "delivery_signoff",
                    "delivery_exception",
                    "quality_inspection",
                    "attachment",
                ] {
                    assert!(policy.allows_organization(user.id, resource, company.organization_id));
                }
                assert!(!policy.allows_organization(
                    user.id,
                    "purchase_order",
                    company.organization_id,
                ));
                for field in [
                    "sales_margin",
                    "sales.unit_price",
                    "partner.tax_identifier",
                    "partner.phone",
                    "partner.email",
                    "partner.credit_limit",
                ] {
                    assert!(policy.allows_field(field), "sales 应允许 {field}");
                }
                assert!(!policy.allows_field("purchase_price"));
            }
            "warehouse" => {
                for resource in [
                    "sku",
                    "warehouse",
                    "reel",
                    "fulfillment_plan",
                    "fulfillment_delivery",
                    "fulfillment_task",
                    "sales_delivery",
                    "shipment",
                    "delivery_signoff",
                    "delivery_exception",
                    "quality_inspection",
                    "attachment",
                ] {
                    assert!(policy.allows_organization(user.id, resource, company.organization_id));
                }
                assert!(!policy.allows_organization(
                    user.id,
                    "finance_document",
                    company.organization_id
                ));
                assert!(!policy.allows_field("inventory.cost"));
            }
            _ => unreachable!(),
        }
        users.insert(role_code.into(), user);
    }

    // 再次 seed 只补缺失默认规则，不得覆盖管理员显式设置的拒绝规则。
    let admin = users.get("admin").unwrap();
    let admin_role = identity
        .roles(company.tenant_id)
        .await
        .unwrap()
        .into_iter()
        .find(|role| role.role_code == "admin")
        .unwrap();
    sqlx::query(
        "UPDATE authorization_scopes SET effect = 'deny' \
         WHERE tenant_id = ? AND subject_type = 'role' AND subject_id = ?",
    )
    .bind(company.tenant_id)
    .bind(admin_role.id)
    .execute(&raw_pool)
    .await
    .unwrap();
    sqlx::query(
        "UPDATE authorization_fields SET effect = 'deny' \
         WHERE tenant_id = ? AND subject_type = 'role' AND subject_id = ?",
    )
    .bind(company.tenant_id)
    .bind(admin_role.id)
    .execute(&raw_pool)
    .await
    .unwrap();
    identity
        .seed_default_roles(company.tenant_id)
        .await
        .unwrap();
    let mut tx = db.begin_identity().await.unwrap();
    let repaired = tx
        .authorization_snapshot(company.tenant_id, admin.id)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert!(!repaired.allows_organization(admin.id, "sales_order", company.organization_id));
    assert!(!repaired.allows_field("partner.tax_identifier"));

    // 自定义角色即使被重复 upsert，也不会自动获得数据范围或敏感字段。
    let custom_role = identity
        .create_role(
            company.tenant_id,
            admin.id,
            NewRole {
                role_code: "authorization_custom".into(),
                role_name: "自定义授权角色".into(),
                permissions: vec![
                    cablepilot_core::domain::identity::permission::SALES_MANAGE.into()
                ],
            },
            "authorization-custom-create",
        )
        .await
        .unwrap();
    let custom_user = identity
        .create_user(
            company.tenant_id,
            NewUser {
                login_name: "authorization-custom-user".into(),
                display_name: "自定义角色用户".into(),
                password: Some("authorization-password".into()),
            },
            &[custom_role.role_code.as_str()],
        )
        .await
        .unwrap();
    let mut tx = db.begin_identity().await.unwrap();
    assert_eq!(tx.upsert_role(&custom_role).await.unwrap(), custom_role.id);
    let custom_policy = tx
        .authorization_snapshot(company.tenant_id, custom_user.id)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(custom_policy, AuthorizationPolicy::default());

    let (old_token, _) = identity
        .login(
            company.tenant_id,
            "authorization-custom-user",
            "authorization-password",
        )
        .await
        .unwrap();
    let warehouse_id = uuid::Uuid::now_v7();
    let custom_authorization = AuthorizationPolicy {
        data_scopes: vec![DataScopeRule::allow(
            "reel",
            ScopeType::Warehouse,
            Some(warehouse_id.to_string()),
        )],
        field_permissions: vec![FieldPermissionRule {
            field: "inventory.cost".into(),
            effect: AccessEffect::Allow,
        }],
    };
    let saved = identity
        .replace_role_authorization(
            company.tenant_id,
            admin.id,
            custom_role.id,
            custom_authorization.clone(),
            custom_role.version,
            "配置仓库和成本范围",
            "authorization-role-replace",
        )
        .await
        .unwrap();
    assert_eq!(saved.version, custom_role.version + 1);
    assert_eq!(saved.policy, custom_authorization);
    assert!(identity.authenticate(&old_token).await.unwrap().is_none());
    let (new_token, new_context) = identity
        .login(
            company.tenant_id,
            "authorization-custom-user",
            "authorization-password",
        )
        .await
        .unwrap();
    assert_eq!(new_context.authorization, custom_authorization);
    let replay = identity
        .replace_role_authorization(
            company.tenant_id,
            admin.id,
            custom_role.id,
            custom_authorization.clone(),
            custom_role.version,
            "配置仓库和成本范围",
            "authorization-role-replace",
        )
        .await
        .unwrap();
    assert_eq!(replay, saved);
    assert!(identity
        .replace_role_authorization(
            company.tenant_id,
            admin.id,
            custom_role.id,
            AuthorizationPolicy::default(),
            custom_role.version,
            "不同请求",
            "authorization-role-replace",
        )
        .await
        .is_err());
    let user_settings = identity
        .user_authorization(company.tenant_id, custom_user.id)
        .await
        .unwrap();
    let user_policy = AuthorizationPolicy {
        data_scopes: Vec::new(),
        field_permissions: vec![FieldPermissionRule {
            field: "inventory.cost".into(),
            effect: AccessEffect::Deny,
        }],
    };
    let user_saved = identity
        .replace_user_authorization(
            company.tenant_id,
            admin.id,
            custom_user.id,
            user_policy.clone(),
            user_settings.version,
            "个人成本字段拒绝",
            "authorization-user-replace",
        )
        .await
        .unwrap();
    assert_eq!(user_saved.version, user_settings.version + 1);
    assert!(identity.authenticate(&new_token).await.unwrap().is_none());

    // 用户直授规则并入角色规则；会话签发和后续认证都加载同一授权快照。
    let sales = users.get("sales").unwrap();
    sqlx::query(
        "INSERT INTO authorization_scopes \
         (tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect) \
         VALUES (?, 'user', ?, 'purchase_order', 'tenant', '', 'allow')",
    )
    .bind(company.tenant_id)
    .bind(sales.id)
    .execute(&raw_pool)
    .await
    .unwrap();
    let (token, issued_context) = identity
        .login(
            company.tenant_id,
            "authorization-sales",
            "authorization-password",
        )
        .await
        .unwrap();
    assert!(issued_context.authorization.allows_organization(
        sales.id,
        "purchase_order",
        company.organization_id,
    ));
    assert!(issued_context.authorization.allows_organization(
        sales.id,
        "reel",
        company.organization_id
    ));

    sqlx::query(
        "INSERT INTO authorization_scopes \
         (tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect) \
         VALUES (?, 'user', ?, 'reel', 'tenant', '', 'deny')",
    )
    .bind(company.tenant_id)
    .bind(sales.id)
    .execute(&raw_pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO authorization_fields \
         (tenant_id, subject_type, subject_id, field_code, effect) \
         VALUES (?, 'user', ?, 'sales_margin', 'deny')",
    )
    .bind(company.tenant_id)
    .bind(sales.id)
    .execute(&raw_pool)
    .await
    .unwrap();

    let mut tx = db.begin_identity().await.unwrap();
    let sales_policy = tx
        .authorization_snapshot(company.tenant_id, sales.id)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert!(sales_policy.allows_organization(sales.id, "purchase_order", company.organization_id,));
    assert!(!sales_policy.allows_organization(sales.id, "reel", company.organization_id));
    assert!(!sales_policy.allows_field("sales_margin"));

    let authenticated = identity.authenticate(&token).await.unwrap().unwrap();
    assert_eq!(authenticated.authorization, sales_policy);
    assert!(!authenticated.allows_organization("reel", company.organization_id));
    assert!(!authenticated.allows_field("sales_margin"));
}

#[tokio::test]
async fn partner_lifecycle_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::partner_lifecycle(Arc::new(db)).await;
}

#[tokio::test]
async fn partner_edit_contract_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::partner_edit_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn purchase_lifecycle_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::purchase_lifecycle(Arc::new(db)).await;
}

#[tokio::test]
async fn purchase_receipt_atomic_rollback_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::purchase_receipt_atomic_rollback(Arc::new(db)).await;
}

#[tokio::test]
async fn purchase_receipt_over_receipt_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::purchase_receipt_over_receipt(Arc::new(db)).await;
}

#[tokio::test]
async fn purchase_receipt_multi_reel_same_line_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::purchase_receipt_multi_reel_same_line(Arc::new(db)).await;
}

#[tokio::test]
async fn purchase_receipt_concurrent_posting_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::purchase_receipt_concurrent_posting(Arc::new(db)).await;
}

#[tokio::test]
async fn purchase_return_non_reel_contract_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::purchase_return_non_reel_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn purchase_return_reel_cost_and_reservation_contract_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::purchase_return_reel_cost_and_reservation_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn purchase_return_stock_constraints_contract_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::purchase_return_stock_constraints_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn purchase_return_rollback_and_concurrency_contract_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let db = SqliteDatabase::open(&dir.path().join("return-concurrency.db"))
        .await
        .unwrap();
    common::purchase_return_rollback_and_concurrency_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn sales_lifecycle_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::sales_lifecycle(Arc::new(db)).await;
}

#[tokio::test]
async fn sales_delivery_validation_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::sales_delivery_validation(Arc::new(db)).await;
}

#[tokio::test]
async fn sales_delivery_approval_and_warehouse_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::sales_delivery_approval_and_warehouse(Arc::new(db)).await;
}

#[tokio::test]
async fn sales_quantity_delivery_consistency_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::sales_quantity_delivery_consistency(Arc::new(db)).await;
}

#[tokio::test]
async fn sales_delivery_concurrency_and_rounding_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::sales_delivery_concurrency_and_rounding(Arc::new(db)).await;
}

#[tokio::test]
async fn sales_return_lifecycle_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::sales_return_lifecycle_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn sales_return_non_reel_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::sales_return_non_reel_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn sales_return_rounding_conservation_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::sales_return_rounding_conservation_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn sales_return_concurrency_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let db = SqliteDatabase::open(&dir.path().join("return-concurrent.db"))
        .await
        .unwrap();
    common::sales_return_concurrency_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn sales_return_full_rollback_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::sales_return_full_rollback_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn credit_limit_check_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::credit_limit_check(Arc::new(db)).await;
}

#[tokio::test]
async fn quote_lifecycle_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::quote_lifecycle(Arc::new(db)).await;
}

#[tokio::test]
async fn finance_lifecycle_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::finance_lifecycle(Arc::new(db)).await;
}

#[tokio::test]
async fn finance_idempotency_and_concurrency_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::finance_idempotency_and_concurrency(Arc::new(db)).await;
}

#[tokio::test]
async fn fulfillment_lifecycle_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::fulfillment_lifecycle_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn fulfillment_review_guard_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::fulfillment_review_guard_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn fulfillment_actor_and_version_guard_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::fulfillment_actor_and_version_guard_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn fulfillment_concurrent_start_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::fulfillment_concurrent_start_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn finance_cross_document_allocation_and_reversal_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::finance_cross_document_allocation_and_reversal_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn finance_cross_document_concurrency_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::finance_cross_document_concurrency_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn finance_partner_allocation_boundary_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::finance_partner_allocation_boundary_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn finance_aging_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::finance_aging_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn finance_void_timing_aging_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::finance_void_timing_aging_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn finance_reversal_concurrency_and_lock_order_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::finance_reversal_concurrency_and_lock_order_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn finance_aging_reconstructs_historical_outstanding() {
    use cablepilot_core::domain::finance::FinanceAgingQuery;
    use cablepilot_core::domain::ids::new_id;
    use cablepilot_core::domain::purchase::{FinanceDirection, FinanceDocument, FinanceStatus};
    use cablepilot_core::domain::quantity::Money;
    use cablepilot_core::services::{FinanceService, SetupService};
    use rust_decimal::Decimal;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("historical-aging.db");
    let db = Arc::new(SqliteDatabase::open(&path).await.unwrap());
    let company = SetupService::new(db.clone())
        .create_company("历史账龄测试公司")
        .await
        .unwrap();
    let document = FinanceDocument {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        document_no: "AR-HISTORICAL".into(),
        direction: FinanceDirection::Receivable,
        partner_id: None,
        source_document_type: "sales_order".into(),
        source_document_id: new_id(),
        amount: Money::new(Decimal::from(100), "amount").unwrap(),
        settled_amount: Money::ZERO,
        status: FinanceStatus::Open,
        due_date: Some("2025-01-01".into()),
        version: 1,
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_finance_document(&document).await.unwrap();
    tx.commit().await.unwrap();
    let finance = FinanceService::new(db.clone());
    let (payment, _) = finance
        .record_payment(
            company.tenant_id,
            company.organization_id,
            document.id,
            Decimal::from(90),
            "bank",
            None,
        )
        .await
        .unwrap();

    let at = |year, month, day| {
        time::Date::from_calendar_date(year, month, day)
            .unwrap()
            .midnight()
            .assume_offset(time::UtcOffset::UTC)
    };
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    sqlx::query("UPDATE finance_documents SET created_at = ? WHERE id = ?")
        .bind(at(2025, time::Month::January, 1))
        .bind(document.id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE finance_payments SET paid_at = ? WHERE id = ?")
        .bind(at(2025, time::Month::March, 1))
        .bind(payment.id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE finance_payment_allocations SET created_at = ? WHERE payment_id = ?")
        .bind(at(2025, time::Month::March, 1))
        .bind(payment.id)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    let query = |as_of| FinanceAgingQuery {
        as_of,
        direction: None,
        partner_id: None,
        due_from: None,
        due_to: None,
        bucket: None,
    };
    let before_payment = finance
        .aging(
            company.tenant_id,
            company.organization_id,
            query(at(2025, time::Month::February, 1).date()),
        )
        .await
        .unwrap();
    assert_eq!(before_payment.items.len(), 1);
    assert_eq!(
        before_payment.items[0].outstanding.value(),
        Decimal::from(100)
    );
    assert_eq!(before_payment.items[0].document.status, FinanceStatus::Open);

    let after_payment = finance
        .aging(
            company.tenant_id,
            company.organization_id,
            query(at(2025, time::Month::March, 2).date()),
        )
        .await
        .unwrap();
    assert_eq!(after_payment.items.len(), 1);
    assert_eq!(
        after_payment.items[0].outstanding.value(),
        Decimal::from(10)
    );
    assert_eq!(
        after_payment.items[0].document.status,
        FinanceStatus::PartiallySettled
    );
}

#[tokio::test]
async fn finance_0018_migration_backfills_legacy_payment_allocations() {
    use cablepilot_core::domain::ids::new_id;
    use cablepilot_core::domain::purchase::{FinanceDirection, FinanceDocument, FinanceStatus};
    use cablepilot_core::domain::quantity::Money;
    use cablepilot_core::services::{FinanceService, SetupService};
    use rust_decimal::Decimal;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy-finance.db");
    let db = SqliteDatabase::open(&path).await.unwrap();
    let setup = SetupService::new(Arc::new(db.clone()));
    let company = setup.create_company("旧版财务迁移公司").await.unwrap();
    let document = FinanceDocument {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        document_no: "LEGACY-FIN-001".into(),
        direction: FinanceDirection::Receivable,
        partner_id: None,
        source_document_type: "sales_order".into(),
        source_document_id: new_id(),
        amount: Money::new(Decimal::from(100), "amount").unwrap(),
        settled_amount: Money::ZERO,
        status: FinanceStatus::Open,
        due_date: None,
        version: 1,
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_finance_document(&document).await.unwrap();
    tx.commit().await.unwrap();
    let finance = FinanceService::new(Arc::new(db.clone()));
    let (payment, _) = finance
        .record_payment(
            company.tenant_id,
            company.organization_id,
            document.id,
            Decimal::from(40),
            "bank",
            Some("首笔历史收款".into()),
        )
        .await
        .unwrap();
    let (second_payment, _) = finance
        .record_payment(
            company.tenant_id,
            company.organization_id,
            document.id,
            Decimal::from(30),
            "cash",
            Some("次笔历史收款".into()),
        )
        .await
        .unwrap();
    drop(finance);
    drop(setup);
    drop(db);

    // 模拟已升级到 0017、尚未执行 0018 的旧库。
    let pool = sqlx::sqlite::SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            sqlx::sqlite::SqliteConnectOptions::new()
                .filename(&path)
                .foreign_keys(false),
        )
        .await
        .unwrap();
    sqlx::query("DROP TABLE finance_payment_allocations")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("ALTER TABLE finance_payments RENAME TO finance_payments_0018_new")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "CREATE TABLE finance_payments (
            id BLOB PRIMARY KEY,
            tenant_id BLOB NOT NULL REFERENCES tenants(id),
            organization_id BLOB NOT NULL REFERENCES organizations(id),
            finance_document_id BLOB NOT NULL REFERENCES finance_documents(id),
            direction TEXT NOT NULL CHECK (direction IN ('receivable','payable')),
            partner_id BLOB NULL REFERENCES business_partners(id),
            amount_e6 INTEGER NOT NULL CHECK (amount_e6 > 0),
            method TEXT NOT NULL,
            note TEXT NULL,
            paid_at TEXT NOT NULL,
            correlation_id BLOB NOT NULL
        )",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO finance_payments (
            id, tenant_id, organization_id, finance_document_id, direction,
            partner_id, amount_e6, method, note, paid_at, correlation_id
        ) SELECT id, tenant_id, organization_id, finance_document_id, direction,
                 partner_id, amount_e6, method, note, paid_at, correlation_id
          FROM finance_payments_0018_new",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("DROP TABLE finance_payments_0018_new")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DROP INDEX idx_finance_aging_due")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 18")
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    let db = SqliteDatabase::open(&path).await.unwrap();
    let finance = FinanceService::new(Arc::new(db));
    let payments = finance
        .list_payments(company.tenant_id, company.organization_id)
        .await
        .unwrap();
    assert_eq!(payments.len(), 2);
    let (migrated, allocations) = payments
        .iter()
        .find(|(migrated, _)| migrated.id == payment.id)
        .unwrap();
    assert_eq!(migrated.id, payment.id);
    assert_eq!(migrated.finance_document_id, Some(document.id));
    assert_eq!(
        migrated.status,
        cablepilot_core::domain::finance::FinancePaymentStatus::Posted
    );
    assert_eq!(allocations.len(), 1);
    assert_eq!(allocations[0].id, payment.id, "历史分配沿用流水 ID");
    assert_eq!(allocations[0].payment_id, payment.id);
    assert_eq!(allocations[0].finance_document_id, document.id);
    assert_eq!(allocations[0].amount.value(), Decimal::from(40));

    let (_, second_allocations) = payments
        .iter()
        .find(|(migrated, _)| migrated.id == second_payment.id)
        .unwrap();
    assert_eq!(second_allocations.len(), 1);
    assert_eq!(second_allocations[0].id, second_payment.id);
    assert_eq!(second_allocations[0].amount.value(), Decimal::from(30));

    let aging = finance
        .aging(
            company.tenant_id,
            company.organization_id,
            cablepilot_core::domain::finance::FinanceAgingQuery {
                as_of: time::OffsetDateTime::now_utc().date(),
                direction: None,
                partner_id: None,
                due_from: None,
                due_to: None,
                bucket: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(aging.items.len(), 1);
    assert_eq!(aging.items[0].outstanding.value(), Decimal::from(30));
    assert_eq!(
        aging.items[0].document.status,
        cablepilot_core::domain::purchase::FinanceStatus::PartiallySettled
    );
}

#[tokio::test]
async fn finance_0020_migration_backfills_roles_and_revokes_old_sessions() {
    use cablepilot_core::domain::identity::{NewUser, Role};
    use cablepilot_core::services::{IdentityService, SetupService};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("legacy-finance-permissions.db");
    let db = Arc::new(SqliteDatabase::open(&path).await.unwrap());
    let company = SetupService::new(db.clone())
        .create_company("旧版财务权限迁移公司")
        .await
        .unwrap();
    let identity = IdentityService::new(db.clone());
    identity
        .seed_default_roles(company.tenant_id)
        .await
        .unwrap();
    let finance_role = db
        .list_roles(company.tenant_id)
        .await
        .unwrap()
        .into_iter()
        .find(|role| role.role_code == "finance")
        .unwrap();
    let user = identity
        .create_user(
            company.tenant_id,
            NewUser {
                login_name: "legacy-finance-user".into(),
                display_name: "旧版财务".into(),
                password: None,
            },
            &["finance"],
        )
        .await
        .unwrap();
    let (token, _) = identity
        .issue_session(company.tenant_id, user.id, user.display_name)
        .await
        .unwrap();
    assert!(identity.authenticate(&token).await.unwrap().is_some());
    let custom_role_id = cablepilot_core::domain::ids::new_id();
    let mut tx = db.begin().await.unwrap();
    tx.upsert_role(&Role {
        id: custom_role_id,
        tenant_id: company.tenant_id,
        role_code: "legacy_custom_finance".into(),
        role_name: "旧自定义财务".into(),
        permissions: vec![cablepilot_core::domain::identity::permission::FINANCE_MANAGE.into()],
        version: 1,
        deleted_at: None,
    })
    .await
    .unwrap();
    tx.commit().await.unwrap();
    drop(identity);
    drop(db);

    let raw = sqlx::SqlitePool::connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    sqlx::query(
        "DELETE FROM role_permissions WHERE role_id = ? AND permission IN \
         ('finance.view', 'finance.payment.post', 'finance.reversal.post')",
    )
    .bind(finance_role.id)
    .execute(&raw)
    .await
    .unwrap();
    sqlx::query("UPDATE roles SET version = 4 WHERE id = ?")
        .bind(finance_role.id)
        .execute(&raw)
        .await
        .unwrap();
    sqlx::query("UPDATE tenant_users SET authz_version = 0 WHERE tenant_id = ? AND user_id = ?")
        .bind(company.tenant_id)
        .bind(user.id)
        .execute(&raw)
        .await
        .unwrap();
    sqlx::query("UPDATE user_sessions SET authz_version = 0 WHERE tenant_id = ? AND user_id = ?")
        .bind(company.tenant_id)
        .bind(user.id)
        .execute(&raw)
        .await
        .unwrap();
    sqlx::query("DELETE FROM _sqlx_migrations WHERE version = 20")
        .execute(&raw)
        .await
        .unwrap();
    raw.close().await;

    let db = Arc::new(SqliteDatabase::open(&path).await.unwrap());
    let identity = IdentityService::new(db.clone());
    assert!(identity.authenticate(&token).await.unwrap().is_none());
    let migrated = identity
        .get_role(company.tenant_id, finance_role.id)
        .await
        .unwrap();
    assert_eq!(migrated.version, 5);
    for permission in [
        cablepilot_core::domain::identity::permission::FINANCE_VIEW,
        cablepilot_core::domain::identity::permission::FINANCE_PAYMENT_POST,
        cablepilot_core::domain::identity::permission::FINANCE_REVERSAL_POST,
    ] {
        assert!(migrated.permissions.contains(&permission.into()));
    }
    assert_eq!(
        identity
            .get_user(company.tenant_id, user.id)
            .await
            .unwrap()
            .authz_version,
        1
    );
    let sales = db
        .list_roles(company.tenant_id)
        .await
        .unwrap()
        .into_iter()
        .find(|role| role.role_code == "sales")
        .unwrap();
    assert!(!sales
        .permissions
        .contains(&cablepilot_core::domain::identity::permission::FINANCE_VIEW.into()));

    let custom = identity
        .get_role(company.tenant_id, custom_role_id)
        .await
        .unwrap();
    assert_eq!(custom.version, 1);
    assert_eq!(
        custom.permissions,
        vec![cablepilot_core::domain::identity::permission::FINANCE_MANAGE.to_string()]
    );
}

#[tokio::test]
async fn stock_reservation_storage_contract_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::stock_reservation_storage_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn quality_lifecycle_and_storage_contract_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::quality_lifecycle_and_storage_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn quality_concurrency_contract_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let db = SqliteDatabase::open(&dir.path().join("quality-concurrent.db"))
        .await
        .unwrap();
    common::quality_concurrency_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn quality_submit_and_scrap_rollback_all_writes_on_outbox_failure() {
    use cablepilot_core::domain::ids::new_id;
    use cablepilot_core::domain::inventory::BalanceKey;
    use cablepilot_core::domain::quality::{
        QualityDecision, QualityInspectionStatus, ScrapDisposition,
    };
    use cablepilot_core::domain::reel::{QualityStatus, ReelStatus};
    use cablepilot_core::services::inventory::ReceiveReelCommand;
    use cablepilot_core::services::quality::{
        ApproveQualityInspectionCommand, SubmitQualityInspectionCommand,
    };
    use cablepilot_core::services::{InventoryService, QualityService, SetupService};
    use rust_decimal::Decimal;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("quality-atomic.db");
    let db = Arc::new(SqliteDatabase::open(&path).await.unwrap());
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("质检原子回滚测试").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(
            company.tenant_id,
            "QUALITY-ATOMIC",
            "质检原子测试电缆",
            true,
        )
        .await
        .unwrap();
    let inventory = InventoryService::new(db.clone());
    let quality = QualityService::new(db.clone());
    let submitter = new_id();
    let approver = new_id();
    let reel = inventory
        .receive_reel(ReceiveReelCommand {
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            warehouse_id: warehouse.id,
            location_id: None,
            sku_id: sku.id,
            reel_code: "QUALITY-ATOMIC-REEL".into(),
            lot_code: None,
            length_m: Decimal::from(100),
            cost_value: Decimal::from(1000),
            quality_status: QualityStatus::Released,
            receipt_id: new_id(),
            line_no: 1,
            idempotency_key: "quality-atomic-receive".into(),
            actor_user_id: Some(submitter),
        })
        .await
        .unwrap()
        .reel;
    let released_key = BalanceKey {
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        warehouse_id: warehouse.id,
        location_id: None,
        sku_id: sku.id,
        reel_id: Some(reel.id),
        lot_code: None,
        quality_status: "released".into(),
    };
    let pending_key = BalanceKey {
        quality_status: "pending".into(),
        ..released_key.clone()
    };
    let rejected_key = BalanceKey {
        quality_status: "rejected".into(),
        ..released_key.clone()
    };
    let released_balance = db.get_balance(&released_key).await.unwrap().unwrap();
    let raw = sqlx::SqlitePool::connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    let count = |table: &'static str| {
        let raw = raw.clone();
        async move {
            sqlx::query_scalar::<_, i64>(&format!("SELECT COUNT(*) FROM {table}"))
                .fetch_one(&raw)
                .await
                .unwrap()
        }
    };
    let ledger_before = count("stock_ledger").await;
    let events_before = count("reel_events").await;
    let audits_before = count("audit_events").await;
    let outbox_before = count("outbox_events").await;
    let submit = SubmitQualityInspectionCommand {
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        reel_id: reel.id,
        reason: "来料复核".into(),
        expected_reel_version: reel.version,
        idempotency_key: "quality-atomic-submit".into(),
        submitted_by: submitter,
    };

    sqlx::query(
        "CREATE TRIGGER force_quality_submit_outbox_failure BEFORE INSERT ON outbox_events \
         WHEN NEW.event_type = 'quality.inspection_submitted' \
         BEGIN SELECT RAISE(ABORT, 'forced quality submit outbox failure'); END",
    )
    .execute(&raw)
    .await
    .unwrap();
    assert!(quality.submit_inspection(submit.clone()).await.is_err());
    assert_eq!(
        db.get_reel(company.tenant_id, reel.id)
            .await
            .unwrap()
            .unwrap(),
        reel
    );
    assert_eq!(
        db.get_balance(&released_key).await.unwrap().unwrap(),
        released_balance
    );
    assert!(db.get_balance(&pending_key).await.unwrap().is_none());
    assert!(quality
        .list_inspections(company.tenant_id, company.organization_id, reel.id)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(count("stock_ledger").await, ledger_before);
    assert_eq!(count("reel_events").await, events_before);
    assert_eq!(count("audit_events").await, audits_before);
    assert_eq!(count("outbox_events").await, outbox_before);
    let claims: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM idempotency_keys WHERE tenant_id = ? AND key = ?")
            .bind(company.tenant_id)
            .bind("quality-atomic-submit")
            .fetch_one(&raw)
            .await
            .unwrap();
    assert_eq!(claims, 0, "提交失败必须回滚幂等 claim");
    sqlx::query("DROP TRIGGER force_quality_submit_outbox_failure")
        .execute(&raw)
        .await
        .unwrap();

    let pending = quality.submit_inspection(submit).await.unwrap();
    assert_eq!(
        pending.inspection.status,
        QualityInspectionStatus::PendingApproval
    );
    assert_eq!(pending.reel.status, ReelStatus::Frozen);
    let pending_balance = db.get_balance(&pending_key).await.unwrap().unwrap();
    let ledger_pending = count("stock_ledger").await;
    let events_pending = count("reel_events").await;
    let audits_pending = count("audit_events").await;
    let outbox_pending = count("outbox_events").await;
    let scrap = ApproveQualityInspectionCommand {
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        inspection_id: pending.inspection.id,
        decision: QualityDecision::Scrap,
        reason: "确认报废并冲销".into(),
        scrap_disposition: Some(ScrapDisposition::Recycled),
        expected_inspection_version: pending.inspection.version,
        expected_reel_version: pending.reel.version,
        idempotency_key: "quality-atomic-scrap".into(),
        approved_by: approver,
    };

    sqlx::query(
        "CREATE TRIGGER force_quality_scrap_outbox_failure BEFORE INSERT ON outbox_events \
         WHEN NEW.event_type = 'quality.inspection_scrapped' \
         BEGIN SELECT RAISE(ABORT, 'forced quality scrap outbox failure'); END",
    )
    .execute(&raw)
    .await
    .unwrap();
    assert!(quality.approve_inspection(scrap.clone()).await.is_err());
    assert_eq!(
        db.get_reel(company.tenant_id, reel.id)
            .await
            .unwrap()
            .unwrap(),
        pending.reel
    );
    assert_eq!(
        quality
            .get_inspection(
                company.tenant_id,
                company.organization_id,
                pending.inspection.id
            )
            .await
            .unwrap(),
        pending.inspection
    );
    assert_eq!(
        db.get_balance(&pending_key).await.unwrap().unwrap(),
        pending_balance
    );
    assert!(db.get_balance(&rejected_key).await.unwrap().is_none());
    assert_eq!(count("stock_ledger").await, ledger_pending);
    assert_eq!(count("reel_events").await, events_pending);
    assert_eq!(count("audit_events").await, audits_pending);
    assert_eq!(count("outbox_events").await, outbox_pending);
    let claims: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM idempotency_keys WHERE tenant_id = ? AND key = ?")
            .bind(company.tenant_id)
            .bind("quality-atomic-scrap")
            .fetch_one(&raw)
            .await
            .unwrap();
    assert_eq!(claims, 0, "报废失败必须回滚幂等 claim");
    sqlx::query("DROP TRIGGER force_quality_scrap_outbox_failure")
        .execute(&raw)
        .await
        .unwrap();

    let scrapped = quality.approve_inspection(scrap).await.unwrap();
    assert_eq!(
        scrapped.inspection.status,
        QualityInspectionStatus::Scrapped
    );
    assert_eq!(scrapped.reel.status, ReelStatus::Scrapped);
    assert!(scrapped.reel.remaining_length.is_zero());
    assert!(scrapped.reel.remaining_cost_value.is_zero());
    assert!(
        inventory
            .reconcile_reel(company.tenant_id, company.organization_id, reel.id)
            .await
            .unwrap()
            .consistent
    );
    assert_eq!(count("stock_ledger").await, ledger_before + 3);
    assert_eq!(count("reel_events").await, events_before + 2);
    assert_eq!(count("audit_events").await, audits_before + 2);
    assert_eq!(count("outbox_events").await, outbox_before + 2);
    raw.close().await;
}

#[tokio::test]
async fn transfer_lifecycle_and_receipt_contract_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::transfer_lifecycle_and_receipt_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn transfer_quantity_idempotency_and_difference_contract_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::transfer_quantity_idempotency_and_difference_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn transfer_freeze_reservation_and_isolation_contract_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::transfer_freeze_reservation_and_isolation_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn transfer_concurrent_receipt_contract_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let db = SqliteDatabase::open(&dir.path().join("transfer-concurrent.db"))
        .await
        .unwrap();
    common::transfer_concurrent_receipt_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn transfer_shipment_rolls_back_all_writes_on_outbox_failure() {
    use cablepilot_core::domain::ids::new_id;
    use cablepilot_core::domain::inventory::{BalanceKey, NewTransferOrderLine};
    use cablepilot_core::domain::master::Warehouse;
    use cablepilot_core::domain::reel::QualityStatus;
    use cablepilot_core::services::inventory::{
        CreateTransferOrderCommand, ReceiveReelCommand, TransferOrderCommand,
    };
    use cablepilot_core::services::{InventoryService, SetupService};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("transfer-atomic.db");
    let db = Arc::new(SqliteDatabase::open(&path).await.unwrap());
    let setup = SetupService::new(db.clone());
    let inventory = InventoryService::new(db.clone());
    let company = setup.create_company("调拨原子回滚测试").await.unwrap();
    let source = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let destination = Warehouse {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        code: "WH-TRANSFER-ATOMIC".into(),
        name: "目的仓".into(),
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_warehouse(&destination).await.unwrap();
    tx.commit().await.unwrap();
    let sku = setup
        .create_sku(
            company.tenant_id,
            "TRANSFER-ATOMIC",
            "调拨原子测试电缆",
            true,
        )
        .await
        .unwrap();
    let reel = inventory
        .receive_reel(ReceiveReelCommand {
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            warehouse_id: source.id,
            location_id: None,
            sku_id: sku.id,
            reel_code: "TRANSFER-ATOMIC-REEL".into(),
            lot_code: None,
            length_m: rust_decimal::Decimal::from(100),
            cost_value: rust_decimal::Decimal::from(1000),
            quality_status: QualityStatus::Released,
            receipt_id: new_id(),
            line_no: 1,
            idempotency_key: "atomic-transfer-receive".into(),
            actor_user_id: None,
        })
        .await
        .unwrap()
        .reel;
    let created = inventory
        .create_transfer_order(CreateTransferOrderCommand {
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            from_warehouse_id: source.id,
            to_warehouse_id: destination.id,
            note: None,
            lines: vec![NewTransferOrderLine {
                line_no: 1,
                sku_id: sku.id,
                reel_id: Some(reel.id),
                lot_code: reel.lot_code.clone(),
                quality_status: reel.quality_status,
                quantity: reel.remaining_length.value(),
                unit_cost_value: rust_decimal::Decimal::ZERO,
            }],
            idempotency_key: "atomic-transfer-create".into(),
            actor_user_id: None,
        })
        .await
        .unwrap();
    let command = |version, key: &'static str| TransferOrderCommand {
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        transfer_order_id: created.order.id,
        expected_version: version,
        idempotency_key: key.into(),
        actor_user_id: None,
    };
    inventory
        .submit_transfer_order(command(created.order.version, "atomic-transfer-submit"))
        .await
        .unwrap();
    let submitted = inventory
        .get_transfer_order(company.tenant_id, company.organization_id, created.order.id)
        .await
        .unwrap();
    let approved = inventory
        .approve_transfer_order(command(submitted.order.version, "atomic-transfer-approve"))
        .await
        .unwrap();
    let source_key = BalanceKey {
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        warehouse_id: source.id,
        location_id: reel.location_id,
        sku_id: sku.id,
        reel_id: Some(reel.id),
        lot_code: reel.lot_code.clone(),
        quality_status: reel.quality_status.as_code().into(),
    };
    let source_before = db.get_balance(&source_key).await.unwrap().unwrap();
    let raw = sqlx::SqlitePool::connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER force_transfer_outbox_failure BEFORE INSERT ON outbox_events \
         WHEN NEW.event_type = 'inventory.transfer_order_shipped' \
         BEGIN SELECT RAISE(ABORT, 'forced transfer outbox failure'); END",
    )
    .execute(&raw)
    .await
    .unwrap();
    let ship = command(approved.order.version, "atomic-transfer-ship");
    assert!(inventory.ship_transfer_order(ship.clone()).await.is_err());
    assert_eq!(
        db.get_reel(company.tenant_id, reel.id)
            .await
            .unwrap()
            .unwrap(),
        reel
    );
    assert_eq!(
        db.get_balance(&source_key).await.unwrap().unwrap(),
        source_before
    );
    let transit_key = BalanceKey::in_transit(
        company.tenant_id,
        company.organization_id,
        sku.id,
        Some(reel.id),
        reel.lot_code.clone(),
        reel.quality_status.as_code().into(),
    );
    assert!(db.get_balance(&transit_key).await.unwrap().is_none());
    let current = inventory
        .get_transfer_order(company.tenant_id, company.organization_id, created.order.id)
        .await
        .unwrap();
    assert_eq!(current.order, approved.order);
    assert_eq!(current.lines, approved.lines);
    assert_eq!(
        db.list_ledger_for_document(company.tenant_id, created.order.id)
            .await
            .unwrap()
            .len(),
        0
    );
    let claimed: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM idempotency_keys WHERE tenant_id = ? AND key = ?")
            .bind(company.tenant_id)
            .bind("atomic-transfer-ship")
            .fetch_one(&raw)
            .await
            .unwrap();
    assert_eq!(claimed, 0);
    sqlx::query("DROP TRIGGER force_transfer_outbox_failure")
        .execute(&raw)
        .await
        .unwrap();
    let shipped = inventory.ship_transfer_order(ship).await.unwrap();
    assert_eq!(
        shipped.remaining_in_transit,
        rust_decimal::Decimal::from(100)
    );
    raw.close().await;
}

#[tokio::test]
async fn migration_0015_preserves_stock_and_enables_independent_transit() {
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    use uuid::Uuid;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("transfer-upgrade.db");
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true)
                .foreign_keys(false),
        )
        .await
        .unwrap();
    static MIGRATIONS: sqlx::migrate::Migrator = sqlx::migrate!("migrations/sqlite");
    let before_transfer = sqlx::migrate::Migrator {
        migrations: std::borrow::Cow::Borrowed(
            &MIGRATIONS.migrations[..MIGRATIONS
                .migrations
                .iter()
                .position(|m| m.version == 10)
                .unwrap()],
        ),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    before_transfer.run(&pool).await.unwrap();
    let tenant_id = Uuid::now_v7();
    let organization_id = Uuid::now_v7();
    let warehouse_id = Uuid::now_v7();
    let sku_id = Uuid::now_v7();
    let reel_id = Uuid::now_v7();
    let now = "2026-11-25T01:02:03Z";
    sqlx::query("INSERT INTO tenants (id, name, created_at) VALUES (?, ?, ?)")
        .bind(tenant_id)
        .bind("调拨升级测试")
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO organizations (id, tenant_id, name) VALUES (?, ?, ?)")
        .bind(organization_id)
        .bind(tenant_id)
        .bind("总部")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO warehouses (id, tenant_id, organization_id, code, name) VALUES (?, ?, ?, ?, ?)")
        .bind(warehouse_id).bind(tenant_id).bind(organization_id).bind("WH-OLD").bind("旧仓")
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO product_skus (id, tenant_id, code, name, base_unit_code, reel_tracked) VALUES (?, ?, ?, ?, ?, ?)")
        .bind(sku_id).bind(tenant_id).bind("TRANSFER-OLD").bind("旧盘电缆").bind("m").bind(true)
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO cable_reels (id, tenant_id, sku_id, warehouse_id, reel_code, original_length_e6, remaining_length_e6, reserved_length_e6, remaining_cost_value_e6, quality_status, reel_status, version, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")
        .bind(reel_id).bind(tenant_id).bind(sku_id).bind(warehouse_id).bind("TRANSFER-OLD-REEL")
        .bind(100_000_000_i64).bind(100_000_000_i64).bind(0_i64).bind(1_000_000_000_i64)
        .bind("released").bind("available").bind(2_i64).bind(now).bind(now)
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO stock_ledger (id, tenant_id, organization_id, warehouse_id, sku_id, reel_id, lot_code, quality_status, source_document_type, source_document_id, line_no, event_type, quantity_delta_e6, base_unit_code, cost_delta_e6, blocked_delta_e6, correlation_id, effective_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")
        .bind(Uuid::now_v7()).bind(tenant_id).bind(organization_id).bind(warehouse_id).bind(sku_id).bind(reel_id)
        .bind(None::<String>).bind("released").bind("purchase_receipt").bind(Uuid::now_v7()).bind(1_i32)
        .bind("receive_reel").bind(100_000_000_i64).bind("m").bind(1_000_000_000_i64).bind(0_i64)
        .bind(Uuid::now_v7()).bind(now).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO inventory_balances (id, tenant_id, dimension_key, organization_id, warehouse_id, sku_id, reel_id, lot_code, quality_status, on_hand_e6, reserved_e6, blocked_e6, version, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")
        .bind(Uuid::now_v7()).bind(tenant_id).bind("legacy-key").bind(organization_id).bind(warehouse_id).bind(sku_id).bind(reel_id)
        .bind(None::<String>).bind("released").bind(100_000_000_i64).bind(0_i64).bind(0_i64).bind(2_i64).bind(now)
        .execute(&pool).await.unwrap();

    sqlx::raw_sql(include_str!(
        "../migrations/sqlite/0015_warehouse_transfer_orders.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let preserved: (String, i64) =
        sqlx::query_as("SELECT reel_status, version FROM cable_reels WHERE id = ?")
            .bind(reel_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(preserved, ("available".into(), 2));
    let parent_table: String = sqlx::query_scalar(
        "SELECT \"table\" FROM pragma_foreign_key_list('cable_reels') WHERE \"from\" = 'parent_reel_id'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(parent_table, "cable_reels");
    let normal: (Option<Uuid>, bool, i64) =
        sqlx::query_as("SELECT warehouse_id, in_transit, quantity_delta_e6 FROM stock_ledger")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(normal, (Some(warehouse_id), false, 100_000_000));
    let balance: (String, bool, i64) =
        sqlx::query_as("SELECT dimension_key, in_transit, on_hand_e6 FROM inventory_balances")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(balance, ("legacy-key".into(), false, 100_000_000));
    assert!(sqlx::query("UPDATE stock_ledger SET quantity_delta_e6 = 0")
        .execute(&pool)
        .await
        .is_err());
    sqlx::query("INSERT INTO stock_ledger (id, tenant_id, organization_id, warehouse_id, in_transit, sku_id, reel_id, lot_code, quality_status, source_document_type, source_document_id, line_no, event_type, quantity_delta_e6, base_unit_code, cost_delta_e6, blocked_delta_e6, correlation_id, effective_at) VALUES (?, ?, ?, NULL, 1, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")
        .bind(Uuid::now_v7()).bind(tenant_id).bind(organization_id).bind(sku_id).bind(reel_id)
        .bind(None::<String>).bind("released").bind("transfer_order").bind(Uuid::now_v7()).bind(1_i32)
        .bind("transfer_in").bind(100_000_000_i64).bind("m").bind(1_000_000_000_i64).bind(0_i64)
        .bind(Uuid::now_v7()).bind(now).execute(&pool).await.unwrap();
    let violations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pragma_foreign_key_check")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(violations, 0);
    pool.close().await;
}

#[tokio::test]
async fn reel_transfer_freeze_contract_in_memory() {
    let db = SqliteDatabase::open_in_memory().await.unwrap();
    common::reel_transfer_freeze_storage_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn reel_transfer_freeze_concurrency_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let db = SqliteDatabase::open(&dir.path().join("concurrent.db"))
        .await
        .unwrap();
    common::reel_transfer_freeze_concurrency_contract(Arc::new(db)).await;
}

#[tokio::test]
async fn migration_0008_preserves_orders_lines_and_legacy_events() {
    use cablepilot_core::repository::Database;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    use uuid::Uuid;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("upgrade.db");
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true)
                .foreign_keys(true),
        )
        .await
        .unwrap();
    // 用同一迁移器只执行 0001～0007，保留正确的版本与校验和记录。
    static MIGRATIONS: sqlx::migrate::Migrator = sqlx::migrate!("migrations/sqlite");
    let before_reservations = sqlx::migrate::Migrator {
        migrations: std::borrow::Cow::Borrowed(&MIGRATIONS.migrations[..7]),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    before_reservations.run(&pool).await.unwrap();

    let tenant_id = Uuid::now_v7();
    let organization_id = Uuid::now_v7();
    let warehouse_id = Uuid::now_v7();
    let sku_id = Uuid::now_v7();
    let customer_id = Uuid::now_v7();
    let order_id = Uuid::now_v7();
    let line_id = Uuid::now_v7();
    let reel_id = Uuid::now_v7();
    let event_id = Uuid::now_v7();
    let now = "2026-11-25T01:02:03Z";
    sqlx::query("INSERT INTO tenants (id, name, created_at) VALUES (?, ?, ?)")
        .bind(tenant_id)
        .bind("升级测试")
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO organizations (id, tenant_id, name) VALUES (?, ?, ?)")
        .bind(organization_id)
        .bind(tenant_id)
        .bind("总部")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO warehouses (id, tenant_id, organization_id, code, name) VALUES (?, ?, ?, ?, ?)")
        .bind(warehouse_id).bind(tenant_id).bind(organization_id).bind("WH").bind("仓库")
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO product_skus (id, tenant_id, code, name, base_unit_code, reel_tracked) VALUES (?, ?, ?, ?, ?, ?)")
        .bind(sku_id).bind(tenant_id).bind("OLD-SKU").bind("旧订单电缆").bind("m").bind(true)
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO business_partners (id, tenant_id, partner_code, partner_type, legal_name, display_name, payment_term_days, credit_limit_e6, status, version, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")
        .bind(customer_id).bind(tenant_id).bind("CUST-OLD").bind("customer")
        .bind("旧客户").bind("旧客户").bind(0_i64).bind(0_i64).bind("active")
        .bind(1_i64).bind(now).bind(now)
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO sales_orders (id, tenant_id, organization_id, document_no, customer_id, warehouse_id, document_date, status, note, version, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")
        .bind(order_id).bind(tenant_id).bind(organization_id).bind("SO-OLD")
        .bind(customer_id).bind(warehouse_id).bind("2026-11-25").bind("confirmed")
        .bind("保留备注").bind(4_i64).bind(now).bind(now)
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO sales_order_lines (id, tenant_id, sales_order_id, line_no, sku_id, sku_code_snapshot, name_snapshot, base_unit_code, ordered_qty_e6, unit_price_e6, delivered_qty_e6) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")
        .bind(line_id).bind(tenant_id).bind(order_id).bind(1_i32).bind(sku_id)
        .bind("OLD-SKU").bind("旧订单电缆").bind("m")
        .bind(12_500_000_i64).bind(1_000_000_i64).bind(2_500_000_i64)
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO cable_reels (id, tenant_id, sku_id, warehouse_id, reel_code, original_length_e6, remaining_length_e6, reserved_length_e6, remaining_cost_value_e6, quality_status, reel_status, version, created_at, updated_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")
        .bind(reel_id).bind(tenant_id).bind(sku_id).bind(warehouse_id).bind("OLD-REEL")
        .bind(100_000_000_i64).bind(100_000_000_i64).bind(0_i64).bind(1_000_000_000_i64)
        .bind("released").bind("available").bind(2_i64).bind(now).bind(now)
        .execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO reel_events (id, tenant_id, reel_id, event_type, source_document_type, source_document_id, length_delta_e6, loss_length_e6, actor_user_id, occurred_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)")
        .bind(event_id).bind(tenant_id).bind(reel_id).bind("receive_reel")
        .bind("purchase_receipt").bind(Uuid::now_v7())
        .bind(100_000_000_i64).bind(0_i64).bind(None::<Uuid>).bind(now)
        .execute(&pool).await.unwrap();
    sqlx::query("UPDATE sales_orders SET approval_status = 'pending' WHERE id = ?")
        .bind(order_id)
        .execute(&pool)
        .await
        .unwrap();
    pool.close().await;

    let db = SqliteDatabase::open(&path).await.unwrap();
    let orders = db.list_sales_orders(tenant_id).await.unwrap();
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].0.id, order_id);
    assert_eq!(orders[0].0.version, 4);
    assert_eq!(orders[0].0.note.as_deref(), Some("保留备注"));
    assert_eq!(orders[0].0.approval_status.as_code(), "pending");
    assert_eq!(orders[0].1.len(), 1);
    assert_eq!(orders[0].1[0].id, line_id);
    assert_eq!(
        orders[0].1[0].delivered_qty.value(),
        rust_decimal::Decimal::new(2_500_000, 6)
    );
    let events = db.list_reel_events(tenant_id, reel_id).await.unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].id, event_id);
    assert_eq!(events[0].reservation_id, None);
    assert_eq!(events[0].reservation_delta_m, rust_decimal::Decimal::ZERO);
    assert_eq!(events[0].blocked_delta_m, rust_decimal::Decimal::ZERO);
    assert_eq!(events[0].from_warehouse_id, None);
    assert_eq!(events[0].to_warehouse_id, None);
    assert_eq!(events[0].reason, None);

    let raw = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&path)
                .foreign_keys(true),
        )
        .await
        .unwrap();
    let violations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pragma_foreign_key_check")
        .fetch_one(&raw)
        .await
        .unwrap();
    assert_eq!(violations, 0);
    for status in ["partially_allocated", "allocated", "confirmed"] {
        sqlx::query("UPDATE sales_orders SET status = ? WHERE id = ?")
            .bind(status)
            .bind(order_id)
            .execute(&raw)
            .await
            .unwrap();
    }
    assert!(
        sqlx::query("UPDATE sales_orders SET status = 'invalid' WHERE id = ?")
            .bind(order_id)
            .execute(&raw)
            .await
            .is_err()
    );
    raw.close().await;
}

#[tokio::test]
async fn reel_operations_rollback_all_writes_on_outbox_failure() {
    use cablepilot_core::domain::ids::new_id;
    use cablepilot_core::domain::inventory::BalanceKey;
    use cablepilot_core::domain::master::Warehouse;
    use cablepilot_core::domain::reel::{QualityStatus, ReelStatus};
    use cablepilot_core::repository::Database;
    use cablepilot_core::services::inventory::{
        FreezeReelCommand, ReceiveReelCommand, TransferReelCommand, UnfreezeReelCommand,
    };
    use cablepilot_core::services::{InventoryService, SetupService};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("atomic.db");
    let db = Arc::new(SqliteDatabase::open(&path).await.unwrap());
    let setup = SetupService::new(db.clone());
    let inventory = InventoryService::new(db.clone());
    let company = setup.create_company("库存原子回滚测试公司").await.unwrap();
    let source = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let destination = Warehouse {
        id: new_id(),
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        code: "WH-ATOMIC".into(),
        name: "目的仓".into(),
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_warehouse(&destination).await.unwrap();
    tx.commit().await.unwrap();
    let sku = setup
        .create_sku(company.tenant_id, "ATOMIC-SKU", "原子测试电缆", true)
        .await
        .unwrap();
    let reel = inventory
        .receive_reel(ReceiveReelCommand {
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            warehouse_id: source.id,
            location_id: None,
            sku_id: sku.id,
            reel_code: "ATOMIC-REEL".into(),
            lot_code: None,
            length_m: rust_decimal::Decimal::from(100),
            cost_value: rust_decimal::Decimal::from(1000),
            quality_status: QualityStatus::Released,
            receipt_id: new_id(),
            line_no: 1,
            idempotency_key: "atomic-receive".into(),
            actor_user_id: None,
        })
        .await
        .unwrap()
        .reel;
    let source_key = BalanceKey {
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        warehouse_id: source.id,
        location_id: reel.location_id,
        sku_id: sku.id,
        reel_id: Some(reel.id),
        lot_code: reel.lot_code.clone(),
        quality_status: reel.quality_status.as_code().into(),
    };
    let destination_key = BalanceKey {
        warehouse_id: destination.id,
        ..source_key.clone()
    };
    let source_balance_before = db.get_balance(&source_key).await.unwrap().unwrap();

    let raw = sqlx::SqlitePool::connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER force_inventory_outbox_failure BEFORE INSERT ON outbox_events \
         WHEN NEW.event_type IN ('inventory.reel_frozen', 'inventory.reel_transferred', 'inventory.reel_unfrozen') \
         BEGIN SELECT RAISE(ABORT, 'forced outbox failure'); END",
    )
    .execute(&raw)
    .await
    .unwrap();

    let count = |table: &'static str| {
        let raw = raw.clone();
        async move {
            sqlx::query_scalar::<_, i64>(&format!("SELECT COUNT(*) FROM {table}"))
                .fetch_one(&raw)
                .await
                .unwrap()
        }
    };
    let ledger_before = count("stock_ledger").await;
    let events_before = count("reel_events").await;
    let audit_before = count("audit_events").await;
    let outbox_before = count("outbox_events").await;

    let freeze = FreezeReelCommand {
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        reel_id: reel.id,
        reason: "冻结原子性测试".into(),
        operation_id: new_id(),
        expected_version: reel.version,
        idempotency_key: "atomic-freeze".into(),
        actor_user_id: None,
    };
    assert!(inventory.freeze_reel(freeze.clone()).await.is_err());
    assert_eq!(
        db.get_reel(company.tenant_id, reel.id)
            .await
            .unwrap()
            .unwrap(),
        reel
    );
    assert_eq!(count("stock_ledger").await, ledger_before);
    assert_eq!(count("reel_events").await, events_before);
    assert_eq!(count("audit_events").await, audit_before);
    assert_eq!(count("outbox_events").await, outbox_before);
    assert_eq!(
        db.get_balance(&source_key).await.unwrap().unwrap(),
        source_balance_before
    );
    assert!(db.get_balance(&destination_key).await.unwrap().is_none());
    let claimed: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM idempotency_keys WHERE tenant_id = ? AND key = ?")
            .bind(company.tenant_id)
            .bind("atomic-freeze")
            .fetch_one(&raw)
            .await
            .unwrap();
    assert_eq!(claimed, 0, "失败事务必须回滚幂等 claim");

    let transfer = TransferReelCommand {
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        reel_id: reel.id,
        from_warehouse_id: source.id,
        to_warehouse_id: destination.id,
        reason: "移库原子性测试".into(),
        transfer_id: new_id(),
        expected_version: reel.version,
        idempotency_key: "atomic-transfer".into(),
        actor_user_id: None,
    };
    assert!(inventory.transfer_reel(transfer.clone()).await.is_err());
    assert_eq!(
        db.get_reel(company.tenant_id, reel.id)
            .await
            .unwrap()
            .unwrap(),
        reel
    );
    assert_eq!(count("stock_ledger").await, ledger_before);
    assert_eq!(count("reel_events").await, events_before);
    assert_eq!(count("audit_events").await, audit_before);
    assert_eq!(count("outbox_events").await, outbox_before);
    assert_eq!(
        db.get_balance(&source_key).await.unwrap().unwrap(),
        source_balance_before
    );
    assert!(db.get_balance(&destination_key).await.unwrap().is_none());
    let claimed: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM idempotency_keys WHERE tenant_id = ? AND key = ?")
            .bind(company.tenant_id)
            .bind("atomic-transfer")
            .fetch_one(&raw)
            .await
            .unwrap();
    assert_eq!(claimed, 0, "失败事务必须回滚幂等 claim");

    sqlx::query("DROP TRIGGER force_inventory_outbox_failure")
        .execute(&raw)
        .await
        .unwrap();
    // 同一幂等键在回滚后可重新执行，不会残留“处理中”记录。
    let frozen = inventory.freeze_reel(freeze).await.unwrap();
    let mut transfer = transfer;
    transfer.expected_version = frozen.reel.version;
    let moved = inventory.transfer_reel(transfer).await.unwrap();
    assert_eq!(moved.reel.warehouse_id, destination.id);
    assert_eq!(count("stock_ledger").await, ledger_before + 3);
    assert_eq!(count("reel_events").await, events_before + 2);
    assert_eq!(count("audit_events").await, audit_before + 2);
    assert_eq!(count("outbox_events").await, outbox_before + 2);

    // 解冻同样在 Outbox 失败时回滚盘号、余额、流水、事件、审计和幂等 claim。
    let destination_balance_before = db.get_balance(&destination_key).await.unwrap().unwrap();
    sqlx::query(
        "CREATE TRIGGER force_inventory_outbox_failure BEFORE INSERT ON outbox_events \
         WHEN NEW.event_type = 'inventory.reel_unfrozen' \
         BEGIN SELECT RAISE(ABORT, 'forced outbox failure'); END",
    )
    .execute(&raw)
    .await
    .unwrap();
    let unfreeze = UnfreezeReelCommand {
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        reel_id: reel.id,
        reason: "解冻原子性测试".into(),
        operation_id: new_id(),
        expected_version: moved.reel.version,
        idempotency_key: "atomic-unfreeze".into(),
        actor_user_id: None,
    };
    assert!(inventory.unfreeze_reel(unfreeze.clone()).await.is_err());
    assert_eq!(
        db.get_reel(company.tenant_id, reel.id)
            .await
            .unwrap()
            .unwrap(),
        moved.reel
    );
    assert_eq!(count("stock_ledger").await, ledger_before + 3);
    assert_eq!(count("reel_events").await, events_before + 2);
    assert_eq!(count("audit_events").await, audit_before + 2);
    assert_eq!(count("outbox_events").await, outbox_before + 2);
    assert_eq!(
        db.get_balance(&destination_key).await.unwrap().unwrap(),
        destination_balance_before
    );
    let claimed: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM idempotency_keys WHERE tenant_id = ? AND key = ?")
            .bind(company.tenant_id)
            .bind("atomic-unfreeze")
            .fetch_one(&raw)
            .await
            .unwrap();
    assert_eq!(claimed, 0, "失败事务必须回滚幂等 claim");
    sqlx::query("DROP TRIGGER force_inventory_outbox_failure")
        .execute(&raw)
        .await
        .unwrap();
    let unfrozen = inventory.unfreeze_reel(unfreeze).await.unwrap();
    assert_eq!(unfrozen.reel.status, ReelStatus::Available);
    assert_eq!(count("stock_ledger").await, ledger_before + 4);
    assert_eq!(count("reel_events").await, events_before + 3);
    assert_eq!(count("audit_events").await, audit_before + 3);
    assert_eq!(count("outbox_events").await, outbox_before + 3);
    raw.close().await;
}

#[tokio::test]
async fn role_permission_change_rolls_back_with_session_revocation_and_audit() {
    use cablepilot_core::domain::identity::{permission, NewRole, NewUser, RoleUpdate};
    use cablepilot_core::services::{IdentityService, SetupService};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("role-atomic.db");
    let db = Arc::new(SqliteDatabase::open(&path).await.unwrap());
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("角色原子回滚测试").await.unwrap();
    let identity = IdentityService::new(db.clone());
    identity
        .seed_default_roles(company.tenant_id)
        .await
        .unwrap();
    let admin = identity
        .create_user(
            company.tenant_id,
            NewUser {
                login_name: "atomic-admin".into(),
                display_name: "管理员".into(),
                password: Some("atomic-password".into()),
            },
            &["admin"],
        )
        .await
        .unwrap();
    let role = identity
        .create_role(
            company.tenant_id,
            admin.id,
            NewRole {
                role_code: "atomic_role".into(),
                role_name: "原子角色".into(),
                permissions: vec![permission::SALES_MANAGE.into()],
            },
            "atomic-role-create",
        )
        .await
        .unwrap();
    let user = identity
        .create_user(
            company.tenant_id,
            NewUser {
                login_name: "atomic-user".into(),
                display_name: "原子用户".into(),
                password: Some("atomic-password".into()),
            },
            &["atomic_role"],
        )
        .await
        .unwrap();
    let (token, _) = identity
        .login(company.tenant_id, "atomic-user", "atomic-password")
        .await
        .unwrap();

    let raw = sqlx::SqlitePool::connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER force_role_audit_failure BEFORE INSERT ON audit_events \
         WHEN NEW.action = 'role.updated' BEGIN SELECT RAISE(ABORT, 'forced role audit failure'); END",
    )
    .execute(&raw)
    .await
    .unwrap();
    let update = RoleUpdate {
        role_name: "不应提交的修改".into(),
        permissions: vec![permission::INVENTORY_VIEW.into()],
    };
    assert!(identity
        .update_role(
            company.tenant_id,
            admin.id,
            role.id,
            update.clone(),
            1,
            "atomic-role-update",
        )
        .await
        .is_err());
    assert_eq!(
        identity.get_role(company.tenant_id, role.id).await.unwrap(),
        role
    );
    assert_eq!(
        identity
            .get_user(company.tenant_id, user.id)
            .await
            .unwrap()
            .authz_version,
        0
    );
    assert!(identity.authenticate(&token).await.unwrap().is_some());
    assert_eq!(
        identity
            .list_user_sessions(company.tenant_id, user.id)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        identity
            .role_audit(company.tenant_id, role.id)
            .await
            .unwrap()
            .len(),
        1
    );
    let claimed: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM idempotency_keys WHERE tenant_id = ? AND key = ?")
            .bind(company.tenant_id)
            .bind("atomic-role-update")
            .fetch_one(&raw)
            .await
            .unwrap();
    assert_eq!(claimed, 0);

    sqlx::query("DROP TRIGGER force_role_audit_failure")
        .execute(&raw)
        .await
        .unwrap();
    identity
        .update_role(
            company.tenant_id,
            admin.id,
            role.id,
            update,
            1,
            "atomic-role-update",
        )
        .await
        .unwrap();
    assert!(identity.authenticate(&token).await.unwrap().is_none());
    assert_eq!(
        identity
            .get_user(company.tenant_id, user.id)
            .await
            .unwrap()
            .authz_version,
        1
    );
    assert_eq!(
        identity
            .role_audit(company.tenant_id, role.id)
            .await
            .unwrap()
            .len(),
        2
    );
    raw.close().await;
}

#[tokio::test]
async fn migration_0010_preserves_existing_roles_members_and_sessions() {
    use cablepilot_core::services::identity::IdentityStore;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
    use uuid::Uuid;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("identity-upgrade.db");
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true)
                .foreign_keys(true),
        )
        .await
        .unwrap();
    static MIGRATIONS: sqlx::migrate::Migrator = sqlx::migrate!("migrations/sqlite");
    let before_governance = sqlx::migrate::Migrator {
        migrations: std::borrow::Cow::Borrowed(&MIGRATIONS.migrations[..9]),
        ..sqlx::migrate::Migrator::DEFAULT
    };
    before_governance.run(&pool).await.unwrap();

    let tenant_id = Uuid::now_v7();
    let user_id = Uuid::now_v7();
    let role_id = Uuid::now_v7();
    let now = "2026-11-25T01:02:03Z";
    sqlx::query("INSERT INTO tenants (id, name, created_at) VALUES (?, ?, ?)")
        .bind(tenant_id)
        .bind("身份升级测试")
        .bind(now)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO user_accounts (id, login_name, display_name, password_hash, status, created_at) VALUES (?, ?, ?, NULL, 'active', ?)")
        .bind(user_id).bind("legacy-user").bind("旧用户").bind(now).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO tenant_users (tenant_id, user_id, status, joined_at) VALUES (?, ?, 'active', ?)")
        .bind(tenant_id).bind(user_id).bind(now).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO roles (id, tenant_id, role_code, role_name, version) VALUES (?, ?, 'legacy_role', '旧角色', 7)")
        .bind(role_id).bind(tenant_id).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO role_permissions (role_id, permission) VALUES (?, 'inventory.view')")
        .bind(role_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO user_roles (tenant_id, user_id, role_id) VALUES (?, ?, ?)")
        .bind(tenant_id)
        .bind(user_id)
        .bind(role_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO user_sessions (id, tenant_id, user_id, token_hash, created_at, expires_at) VALUES (?, ?, ?, ?, ?, ?)")
        .bind(Uuid::now_v7()).bind(tenant_id).bind(user_id).bind("legacy-token-hash")
        .bind(now).bind("2099-01-01T00:00:00Z").execute(&pool).await.unwrap();
    pool.close().await;

    let db = SqliteDatabase::open(&path).await.unwrap();
    let roles = db.list_roles(tenant_id).await.unwrap();
    assert_eq!(roles.len(), 1);
    assert_eq!(roles[0].id, role_id);
    assert_eq!(roles[0].version, 7);
    assert_eq!(roles[0].permissions, ["inventory.view"]);
    assert_eq!(roles[0].deleted_at, None);
    let user = db
        .find_managed_user(tenant_id, user_id)
        .await
        .unwrap()
        .unwrap();
    // 0022 引入授权快照后提升成员版本，旧会话保留但必须重新登录。
    assert_eq!(user.authz_version, 1);
    assert_eq!(user.version, 0);

    let raw = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&path)
                .foreign_keys(true),
        )
        .await
        .unwrap();
    let session_version: i64 = sqlx::query_scalar("SELECT authz_version FROM user_sessions")
        .fetch_one(&raw)
        .await
        .unwrap();
    assert_eq!(session_version, 0);
    let violations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pragma_foreign_key_check")
        .fetch_one(&raw)
        .await
        .unwrap();
    assert_eq!(violations, 0);
    raw.close().await;
}

#[tokio::test]
async fn ledger_is_append_only() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cablepilot.db");
    let db = Arc::new(SqliteDatabase::open(&path).await.unwrap());
    common::reel_lifecycle(db.clone()).await;

    // 直接连数据库尝试删流水，触发器必须拒绝。
    let raw = sqlx::SqlitePool::connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    let result = sqlx::query("DELETE FROM stock_ledger").execute(&raw).await;
    assert!(result.is_err(), "库存流水不允许删除");
    let result = sqlx::query("UPDATE stock_ledger SET quantity_delta_e6 = 0")
        .execute(&raw)
        .await;
    assert!(result.is_err(), "库存流水不允许修改");
    let result = sqlx::query("DELETE FROM reel_events").execute(&raw).await;
    assert!(result.is_err(), "盘号事件不允许删除");
    let result = sqlx::query("UPDATE reel_events SET reason = '篡改'")
        .execute(&raw)
        .await;
    assert!(result.is_err(), "盘号事件不允许修改");
}

#[tokio::test]
async fn attachment_audit_failure_rolls_back_metadata_and_cleans_only_its_staging() {
    use cablepilot_core::domain::attachment::{AttachmentSourceType, AttachmentVisibility};
    use cablepilot_core::domain::identity::{permission, AuthContext, AuthorizationPolicy};
    use cablepilot_core::services::attachment::{AttachmentService, UploadAttachmentCommand};
    use cablepilot_core::services::SetupService;
    use cablepilot_storage::FileSystemAttachmentStore;
    use uuid::Uuid;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("attachment-atomic.db");
    let objects = dir.path().join("objects");
    // 无关暂存对象必须保留，失败清理不能扫目录。
    std::fs::create_dir_all(objects.join("staging")).unwrap();
    std::fs::write(objects.join("staging/unrelated.tmp"), b"keep").unwrap();
    let db = Arc::new(SqliteDatabase::open(&path).await.unwrap());
    let store = Arc::new(FileSystemAttachmentStore::new(&objects).await.unwrap());
    let service = AttachmentService::new(db.clone(), store);
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("附件原子公司").await.unwrap();
    let sku = setup
        .create_sku(company.tenant_id, "ATTACH-ATOMIC", "附件原子商品", false)
        .await
        .unwrap();
    let command = UploadAttachmentCommand {
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        source_type: AttachmentSourceType::ProductSku,
        source_id: sku.id,
        original_name: "atomic.pdf".into(),
        declared_mime: "application/pdf".into(),
        visibility: AttachmentVisibility::Organization,
        idempotency_key: "attachment-atomic".into(),
        actor: AuthContext {
            tenant_id: company.tenant_id,
            user_id: Uuid::now_v7(),
            display_name: "原子测试".into(),
            permissions: vec![permission::SKU_MANAGE.into()],
            authorization: AuthorizationPolicy::unrestricted(),
            team_ids: Vec::new(),
        },
        content: b"%PDF-1.7\natomic".to_vec(),
    };
    let raw = sqlx::SqlitePool::connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    sqlx::query(
        "CREATE TRIGGER force_attachment_audit_failure BEFORE INSERT ON audit_events \
         WHEN NEW.action = 'attachment.uploaded' \
         BEGIN SELECT RAISE(ABORT, 'forced attachment audit failure'); END",
    )
    .execute(&raw)
    .await
    .unwrap();
    assert!(service.upload(command.clone()).await.is_err());
    assert!(db
        .list_attachments(
            company.tenant_id,
            company.organization_id,
            AttachmentSourceType::ProductSku,
            sku.id,
        )
        .await
        .unwrap()
        .is_empty());
    assert!(db
        .list_outbox_events(company.tenant_id, "attachment.uploaded")
        .await
        .unwrap()
        .is_empty());
    let claims: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM idempotency_keys WHERE tenant_id = ? AND key = ?")
            .bind(company.tenant_id)
            .bind("attachment-atomic")
            .fetch_one(&raw)
            .await
            .unwrap();
    assert_eq!(claims, 0);
    assert_eq!(
        std::fs::read(objects.join("staging/unrelated.tmp")).unwrap(),
        b"keep"
    );
    assert_eq!(
        std::fs::read_dir(objects.join("staging")).unwrap().count(),
        1
    );
    assert_eq!(
        std::fs::read_dir(objects.join("objects")).unwrap().count(),
        0
    );
    sqlx::query("DROP TRIGGER force_attachment_audit_failure")
        .execute(&raw)
        .await
        .unwrap();
    let uploaded = service.upload(command).await.unwrap();
    assert!(uploaded.object_key.is_object());
    raw.close().await;
}

#[tokio::test]
async fn attachment_metadata_is_retained_and_cannot_be_physically_deleted() {
    use cablepilot_core::domain::attachment::{AttachmentSourceType, AttachmentVisibility};
    use cablepilot_core::domain::identity::{permission, AuthContext, AuthorizationPolicy};
    use cablepilot_core::services::attachment::{AttachmentService, UploadAttachmentCommand};
    use cablepilot_core::services::SetupService;
    use cablepilot_storage::FileSystemAttachmentStore;
    use uuid::Uuid;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("attachment-retention.db");
    let db = Arc::new(SqliteDatabase::open(&path).await.unwrap());
    let service = AttachmentService::new(
        db.clone(),
        Arc::new(
            FileSystemAttachmentStore::new(dir.path().join("objects"))
                .await
                .unwrap(),
        ),
    );
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("附件保留公司").await.unwrap();
    let sku = setup
        .create_sku(company.tenant_id, "ATTACH-RETAIN", "附件保留商品", false)
        .await
        .unwrap();
    let uploaded = service
        .upload(UploadAttachmentCommand {
            tenant_id: company.tenant_id,
            organization_id: company.organization_id,
            source_type: AttachmentSourceType::ProductSku,
            source_id: sku.id,
            original_name: "retain.pdf".into(),
            declared_mime: "application/pdf".into(),
            visibility: AttachmentVisibility::Tenant,
            idempotency_key: "attachment-retain".into(),
            actor: AuthContext {
                tenant_id: company.tenant_id,
                user_id: Uuid::now_v7(),
                display_name: "保留测试".into(),
                permissions: vec![permission::SKU_MANAGE.into()],
                authorization: AuthorizationPolicy::unrestricted(),
                team_ids: Vec::new(),
            },
            content: b"%PDF-1.7\nretain".to_vec(),
        })
        .await
        .unwrap();
    let raw = sqlx::SqlitePool::connect(&format!("sqlite://{}", path.display()))
        .await
        .unwrap();
    assert!(sqlx::query("DELETE FROM attachments WHERE id = ?")
        .bind(uploaded.id)
        .execute(&raw)
        .await
        .is_err());
    assert!(
        sqlx::query("UPDATE attachments SET original_name = 'overwrite.pdf' WHERE id = ?")
            .bind(uploaded.id)
            .execute(&raw)
            .await
            .is_err()
    );
    assert_eq!(
        db.get_attachment(company.tenant_id, company.organization_id, uploaded.id)
            .await
            .unwrap(),
        Some(uploaded)
    );
    raw.close().await;
}

#[tokio::test]
async fn purchase_order_attachment_migration_preserves_metadata_and_immutability() {
    use uuid::Uuid;

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("attachment-source-migration.db");
    let pool = sqlx::SqlitePool::connect_with(
        sqlx::sqlite::SqliteConnectOptions::new()
            .filename(&path)
            .create_if_missing(true),
    )
    .await
    .unwrap();
    sqlx::raw_sql(
        "CREATE TABLE tenants (id BLOB PRIMARY KEY);
         CREATE TABLE organizations (
             id BLOB PRIMARY KEY,
             tenant_id BLOB NOT NULL UNIQUE,
             UNIQUE (tenant_id, id),
             FOREIGN KEY (tenant_id) REFERENCES tenants(id)
         );
         CREATE TABLE attachments (
             id BLOB PRIMARY KEY,
             tenant_id BLOB NOT NULL REFERENCES tenants(id),
             organization_id BLOB NOT NULL,
             source_type TEXT NOT NULL CHECK (source_type IN (
                 'product_sku','business_partner','sales_quote','sales_order',
                 'goods_receipt','sales_delivery','quality_inspection'
             )),
             source_id BLOB NOT NULL,
             original_name TEXT NOT NULL,
             object_key TEXT NOT NULL UNIQUE,
             sha256 TEXT NOT NULL,
             size_bytes INTEGER NOT NULL,
             mime_type TEXT NOT NULL,
             acl_visibility TEXT NOT NULL,
             acl_read_permission TEXT NOT NULL,
             created_by BLOB NOT NULL,
             created_at TEXT NOT NULL,
             FOREIGN KEY (tenant_id, organization_id)
                 REFERENCES organizations(tenant_id, id)
         );
         CREATE TABLE evidence_links (
             id BLOB PRIMARY KEY,
             attachment_id BLOB NOT NULL REFERENCES attachments(id)
         );",
    )
    .execute(&pool)
    .await
    .unwrap();
    let tenant_id = Uuid::now_v7();
    let organization_id = Uuid::now_v7();
    let attachment_id = Uuid::now_v7();
    let source_id = Uuid::now_v7();
    let actor_id = Uuid::now_v7();
    let object_key = format!("objects/{}", "a".repeat(32));
    let sha256 = "b".repeat(64);
    sqlx::query("INSERT INTO tenants(id) VALUES (?)")
        .bind(tenant_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO organizations(id, tenant_id) VALUES (?, ?)")
        .bind(organization_id)
        .bind(tenant_id)
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO attachments (
             id, tenant_id, organization_id, source_type, source_id, original_name,
             object_key, sha256, size_bytes, mime_type, acl_visibility,
             acl_read_permission, created_by, created_at
         ) VALUES (?, ?, ?, 'sales_order', ?, 'before.pdf', ?, ?, 12,
             'application/pdf', 'organization', 'sales.order.manage', ?, '2026-11-25T00:00:00Z')",
    )
    .bind(attachment_id)
    .bind(tenant_id)
    .bind(organization_id)
    .bind(source_id)
    .bind(&object_key)
    .bind(&sha256)
    .bind(actor_id)
    .execute(&pool)
    .await
    .unwrap();

    sqlx::raw_sql(include_str!(
        "../migrations/sqlite/0045_purchase_order_attachments.sql"
    ))
    .execute(&pool)
    .await
    .unwrap();
    let attachment_fk_target: String = sqlx::query_scalar(
        "SELECT \"table\" FROM pragma_foreign_key_list('evidence_links') LIMIT 1",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(attachment_fk_target, "attachments");
    let retained: (String, String, i64, String) = sqlx::query_as(
        "SELECT original_name, object_key, size_bytes, created_at FROM attachments WHERE id = ?",
    )
    .bind(attachment_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        retained,
        (
            "before.pdf".into(),
            object_key,
            12,
            "2026-11-25T00:00:00Z".into()
        )
    );
    assert!(
        sqlx::query("UPDATE attachments SET original_name = 'changed.pdf' WHERE id = ?")
            .bind(attachment_id)
            .execute(&pool)
            .await
            .is_err()
    );
    assert!(sqlx::query("DELETE FROM attachments WHERE id = ?")
        .bind(attachment_id)
        .execute(&pool)
        .await
        .is_err());

    let purchase_attachment_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO attachments (
             id, tenant_id, organization_id, source_type, source_id, original_name,
             object_key, sha256, size_bytes, mime_type, acl_visibility,
             acl_read_permission, created_by, created_at
         ) VALUES (?, ?, ?, 'purchase_order', ?, 'po.pdf', ?, ?, 12,
             'application/pdf', 'organization', 'purchase.order.manage', ?, '2026-11-25T00:00:00Z')",
    )
    .bind(purchase_attachment_id)
    .bind(tenant_id)
    .bind(organization_id)
    .bind(source_id)
    .bind(format!("objects/{}", "c".repeat(32)))
    .bind("d".repeat(64))
    .bind(actor_id)
    .execute(&pool)
    .await
    .unwrap();
    let violations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM pragma_foreign_key_check")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(violations, 0);
    pool.close().await;
}

#[tokio::test]
async fn inventory_writes_reject_warehouses_outside_tenant_or_organization() {
    use cablepilot_core::domain::ids::new_id;
    use cablepilot_core::domain::reel::QualityStatus;
    use cablepilot_core::services::inventory::{
        CutReelCommand, IssueWholeReelCommand, ReceiveReelCommand,
    };
    use cablepilot_core::services::{InventoryService, SetupService};
    use cablepilot_core::AppError;
    use rust_decimal::Decimal;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("inventory-scope.sqlite3");
    let db = Arc::new(SqliteDatabase::open(&path).await.unwrap());
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("库存组织隔离测试公司").await.unwrap();
    let warehouse = setup.warehouses(company.tenant_id).await.unwrap().remove(0);
    let sku = setup
        .create_sku(company.tenant_id, "SCOPE-REEL-SKU", "盘号电缆", true)
        .await
        .unwrap();
    let raw = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(
            SqliteConnectOptions::new()
                .filename(&path)
                .foreign_keys(true),
        )
        .await
        .unwrap();

    let foreign_tenant = new_id();
    let foreign_organization = new_id();
    let cross_tenant_warehouse = new_id();
    sqlx::query("INSERT INTO tenants (id, name, created_at) VALUES (?, ?, ?)")
        .bind(foreign_tenant)
        .bind("其他租户")
        .bind(time::OffsetDateTime::now_utc())
        .execute(&raw)
        .await
        .unwrap();
    sqlx::query("INSERT INTO organizations (id, tenant_id, name) VALUES (?, ?, ?)")
        .bind(foreign_organization)
        .bind(foreign_tenant)
        .bind("其他租户组织")
        .execute(&raw)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO warehouses (id, tenant_id, organization_id, code, name) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(cross_tenant_warehouse)
    .bind(foreign_tenant)
    .bind(foreign_organization)
    .bind("WH-CROSS-TENANT")
    .bind("跨租户仓库")
    .execute(&raw)
    .await
    .unwrap();

    let other_organization = new_id();
    let cross_organization_warehouse = new_id();
    sqlx::query("INSERT INTO organizations (id, tenant_id, name) VALUES (?, ?, ?)")
        .bind(other_organization)
        .bind(company.tenant_id)
        .bind("同租户其他组织")
        .execute(&raw)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO warehouses (id, tenant_id, organization_id, code, name) VALUES (?, ?, ?, ?, ?)",
    )
    .bind(cross_organization_warehouse)
    .bind(company.tenant_id)
    .bind(other_organization)
    .bind("WH-CROSS-ORG")
    .bind("同租户跨组织仓库")
    .execute(&raw)
    .await
    .unwrap();

    let inventory = InventoryService::new(db.clone());
    let receive = ReceiveReelCommand {
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        warehouse_id: warehouse.id,
        location_id: None,
        sku_id: sku.id,
        reel_code: "SCOPE-VALID".into(),
        lot_code: None,
        length_m: Decimal::from(100),
        cost_value: Decimal::from(12345),
        quality_status: QualityStatus::Released,
        receipt_id: new_id(),
        line_no: 1,
        idempotency_key: "scope-receive-valid".into(),
        actor_user_id: None,
    };
    for (index, warehouse_id) in [cross_tenant_warehouse, cross_organization_warehouse]
        .into_iter()
        .enumerate()
    {
        let mut rejected = receive.clone();
        rejected.warehouse_id = warehouse_id;
        rejected.reel_code = format!("SCOPE-REJECTED-{index}");
        rejected.idempotency_key = format!("scope-receive-rejected-{index}");
        let error = inventory.receive_reel(rejected).await.unwrap_err();
        assert!(
            matches!(error, AppError::Validation(ref message) if message.contains("不存在或不属于当前租户/组织")),
            "{error:?}"
        );
    }
    assert!(db.list_reels(company.tenant_id).await.unwrap().is_empty());
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM stock_ledger WHERE tenant_id = ?")
            .bind(company.tenant_id)
            .fetch_one(&raw)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM inventory_balances WHERE tenant_id = ?")
            .bind(company.tenant_id)
            .fetch_one(&raw)
            .await
            .unwrap(),
        0
    );

    inventory.receive_reel(receive).await.unwrap();
    let foreign_reel = inventory
        .receive_reel(ReceiveReelCommand {
            tenant_id: company.tenant_id,
            organization_id: other_organization,
            warehouse_id: cross_organization_warehouse,
            location_id: None,
            sku_id: sku.id,
            reel_code: "SCOPE-OTHER-ORG".into(),
            lot_code: None,
            length_m: Decimal::from(100),
            cost_value: Decimal::from(23456),
            quality_status: QualityStatus::Released,
            receipt_id: new_id(),
            line_no: 1,
            idempotency_key: "scope-receive-other-org".into(),
            actor_user_id: None,
        })
        .await
        .unwrap()
        .reel;
    let cut = CutReelCommand {
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        reel_id: foreign_reel.id,
        planned_length_m: Decimal::from(10),
        actual_length_m: Decimal::from(10),
        loss_length_m: Decimal::ZERO,
        tolerance_m: Decimal::ZERO,
        issue_id: new_id(),
        idempotency_key: "scope-cross-org-cut".into(),
        actor_user_id: None,
    };
    let error = inventory.cut_reel(cut).await.unwrap_err();
    assert!(
        matches!(error, AppError::Validation(ref message) if message.contains("不存在或不属于当前租户/组织")),
        "{error:?}"
    );
    let issue = IssueWholeReelCommand {
        tenant_id: company.tenant_id,
        organization_id: company.organization_id,
        reel_id: foreign_reel.id,
        issue_id: new_id(),
        idempotency_key: "scope-cross-org-issue".into(),
        actor_user_id: None,
    };
    let error = inventory.issue_whole_reel(issue).await.unwrap_err();
    assert!(
        matches!(error, AppError::Validation(ref message) if message.contains("不存在或不属于当前租户/组织")),
        "{error:?}"
    );
    let unchanged = db
        .get_reel(company.tenant_id, foreign_reel.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(unchanged.version, 1);
    assert_eq!(unchanged.remaining_length.value(), Decimal::from(100));
    assert_eq!(
        db.list_reel_events(company.tenant_id, foreign_reel.id)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        db.list_ledger_for_reel(company.tenant_id, foreign_reel.id)
            .await
            .unwrap()
            .len(),
        1
    );
    raw.close().await;
}

#[tokio::test]
async fn reel_asset_storage_contract_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let db = SqliteDatabase::open(&dir.path().join("reel-asset-contract.db"))
        .await
        .unwrap();
    common::reel_asset_storage_contract(Arc::new(db)).await;
}
