//! SQLite / PostgreSQL 共享的身份角色治理契约。

use cablepilot_core::domain::identity::{permission, NewRole, NewUser, RoleUpdate, UserStatus};
use cablepilot_core::domain::master::Company;
use cablepilot_core::services::identity::IdentityStore;
use cablepilot_core::services::{IdentityService, SetupService};
use cablepilot_core::AppError;
use std::sync::Arc;

pub async fn identity_role_governance_contract(db: Arc<dyn IdentityStore>) {
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("角色治理契约公司").await.unwrap();
    let identity = IdentityService::new(db.clone());
    identity
        .seed_default_roles(company.tenant_id)
        .await
        .unwrap();
    let admin = identity
        .create_user(
            company.tenant_id,
            NewUser {
                login_name: "contract-admin".into(),
                display_name: "管理员".into(),
                password: Some("contract-password".into()),
            },
            &["admin"],
        )
        .await
        .unwrap();

    let builtin = identity
        .roles(company.tenant_id)
        .await
        .unwrap()
        .into_iter()
        .find(|role| role.role_code == "admin")
        .unwrap();
    assert_eq!(builtin.version, 1);
    assert!(matches!(
        identity
            .update_role(
                company.tenant_id,
                admin.id,
                builtin.id,
                RoleUpdate {
                    role_name: "禁止修改".into(),
                    permissions: vec![],
                },
                builtin.version,
                "builtin-update",
            )
            .await,
        Err(AppError::Validation(_))
    ));
    assert!(matches!(
        identity
            .delete_role(
                company.tenant_id,
                admin.id,
                builtin.id,
                builtin.version,
                "builtin-delete",
            )
            .await,
        Err(AppError::Validation(_))
    ));
    assert!(matches!(
        identity
            .create_role(
                company.tenant_id,
                admin.id,
                NewRole {
                    role_code: "bad_permissions".into(),
                    role_name: "非法权限".into(),
                    permissions: vec!["not.registered.permission".into()],
                },
                "bad-permissions",
            )
            .await,
        Err(AppError::Validation(_))
    ));

    let role = identity
        .create_role(
            company.tenant_id,
            admin.id,
            NewRole {
                role_code: "contract_role".into(),
                role_name: "契约角色".into(),
                permissions: vec![permission::SALES_MANAGE.into()],
            },
            "role-create",
        )
        .await
        .unwrap();
    assert_eq!(role.version, 1);
    assert_eq!(
        identity.get_role(company.tenant_id, role.id).await.unwrap(),
        role
    );

    let user = identity
        .create_user(
            company.tenant_id,
            NewUser {
                login_name: "contract-user".into(),
                display_name: "契约用户".into(),
                password: Some("contract-password".into()),
            },
            &["contract_role"],
        )
        .await
        .unwrap();
    let (token, _) = identity
        .login(company.tenant_id, "contract-user", "contract-password")
        .await
        .unwrap();
    let sessions = identity
        .list_user_sessions(company.tenant_id, user.id)
        .await
        .unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].authz_version, 0);

    // 不删除会话，只提升持久化授权版本：每请求版本比较必须立即使旧令牌失效。
    let mut tx = db.begin_identity().await.unwrap();
    tx.bump_user_authz_version(company.tenant_id, user.id)
        .await
        .unwrap();
    tx.commit().await.unwrap();
    assert!(identity.authenticate(&token).await.unwrap().is_none());
    assert_eq!(
        identity
            .list_user_sessions(company.tenant_id, user.id)
            .await
            .unwrap()
            .len(),
        1
    );

    let changed = identity
        .update_role(
            company.tenant_id,
            admin.id,
            role.id,
            RoleUpdate {
                role_name: "契约角色（已改）".into(),
                permissions: vec![permission::INVENTORY_VIEW.into()],
            },
            1,
            "role-update",
        )
        .await
        .unwrap();
    assert_eq!(changed.version, 2);
    let managed = identity.get_user(company.tenant_id, user.id).await.unwrap();
    assert_eq!(managed.authz_version, 2);
    assert!(managed.can(permission::INVENTORY_VIEW));
    assert!(!managed.can(permission::SALES_MANAGE));
    assert!(identity
        .list_user_sessions(company.tenant_id, user.id)
        .await
        .unwrap()
        .is_empty());
    let audit = identity
        .role_audit(company.tenant_id, role.id)
        .await
        .unwrap();
    assert_eq!(audit.len(), 2);
    assert_eq!(audit[1].action, "role.updated");
    assert_eq!(audit[1].detail["revoked_sessions"], 1);

    assert!(matches!(
        identity
            .delete_role(company.tenant_id, admin.id, role.id, 2, "assigned-delete")
            .await,
        Err(AppError::Conflict(_))
    ));
    identity
        .replace_roles(company.tenant_id, admin.id, user.id, &["warehouse"], 1)
        .await
        .unwrap();
    let deleted = identity
        .delete_role(company.tenant_id, admin.id, role.id, 2, "unassigned-delete")
        .await
        .unwrap();
    assert_eq!(deleted.version, 3);
    assert!(deleted.deleted_at.is_some());
    assert!(identity.get_role(company.tenant_id, role.id).await.is_err());
    assert_eq!(
        identity
            .role_audit(company.tenant_id, role.id)
            .await
            .unwrap()
            .len(),
        3
    );

    // 同一 expected_version 的并发更新必须一成功一冲突。
    let concurrent_role = identity
        .create_role(
            company.tenant_id,
            admin.id,
            NewRole {
                role_code: "concurrent_role".into(),
                role_name: "并发角色".into(),
                permissions: vec![permission::REPORT_VIEW.into()],
            },
            "concurrent-create",
        )
        .await
        .unwrap();
    let first = RoleUpdate {
        role_name: "并发修改一".into(),
        permissions: vec![permission::REPORT_VIEW.into()],
    };
    let second = RoleUpdate {
        role_name: "并发修改二".into(),
        permissions: vec![permission::REPORT_VIEW.into()],
    };
    let (first, second) = tokio::join!(
        identity.update_role(
            company.tenant_id,
            admin.id,
            concurrent_role.id,
            first,
            1,
            "concurrent-update-one",
        ),
        identity.update_role(
            company.tenant_id,
            admin.id,
            concurrent_role.id,
            second,
            1,
            "concurrent-update-two",
        ),
    );
    assert_eq!(first.is_ok() as u8 + second.is_ok() as u8, 1);
    assert!(first.is_err() || second.is_err());
    assert_eq!(
        identity
            .get_role(company.tenant_id, concurrent_role.id)
            .await
            .unwrap()
            .version,
        2
    );

    // 独立租户中验证最后管理员保护，避免内置 admin 用户干扰。
    let last_company = Company {
        tenant_id: uuid::Uuid::now_v7(),
        organization_id: uuid::Uuid::now_v7(),
        name: "最后管理员契约公司".into(),
    };
    let mut tx = db.begin().await.unwrap();
    tx.insert_company(&last_company).await.unwrap();
    tx.commit().await.unwrap();
    identity
        .seed_default_roles(last_company.tenant_id)
        .await
        .unwrap();
    let actor = identity
        .create_user(
            last_company.tenant_id,
            NewUser {
                login_name: "last-admin-actor".into(),
                display_name: "普通用户".into(),
                password: Some("contract-password".into()),
            },
            &["sales"],
        )
        .await
        .unwrap();
    let admin_role = identity
        .create_role(
            last_company.tenant_id,
            actor.id,
            NewRole {
                role_code: "only_admin".into(),
                role_name: "唯一管理员".into(),
                permissions: vec![permission::ADMIN_MANAGE.into()],
            },
            "only-admin-create",
        )
        .await
        .unwrap();
    let only_admin = identity
        .create_user(
            last_company.tenant_id,
            NewUser {
                login_name: "only-admin".into(),
                display_name: "唯一管理员".into(),
                password: Some("contract-password".into()),
            },
            &["only_admin"],
        )
        .await
        .unwrap();
    assert!(matches!(
        identity
            .update_role(
                last_company.tenant_id,
                actor.id,
                admin_role.id,
                RoleUpdate {
                    role_name: admin_role.role_name.clone(),
                    permissions: vec![permission::REPORT_VIEW.into()],
                },
                1,
                "only-admin-remove-permission",
            )
            .await,
        Err(AppError::Validation(_))
    ));
    assert!(matches!(
        identity
            .update_user_status(
                last_company.tenant_id,
                actor.id,
                only_admin.id,
                UserStatus::Disabled,
                1,
            )
            .await,
        Err(AppError::Validation(_))
    ));
    assert!(matches!(
        identity
            .replace_roles(
                last_company.tenant_id,
                actor.id,
                only_admin.id,
                &["sales"],
                1
            )
            .await,
        Err(AppError::Validation(_))
    ));
    assert!(identity
        .get_user(last_company.tenant_id, only_admin.id)
        .await
        .unwrap()
        .can(permission::ADMIN_MANAGE));

    // 使用 Database 的只读入口确认租户隔离仍然生效。
    assert!(db
        .find_managed_user(uuid::Uuid::now_v7(), user.id)
        .await
        .unwrap()
        .is_none());
}
