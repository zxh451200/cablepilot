//! 真实 SQLite 身份生命周期测试：状态、角色、会话撤销、乐观锁与审计。

use cablepilot_core::domain::identity::{permission, NewRole, NewUser, RoleUpdate, UserStatus};
use cablepilot_core::services::{IdentityService, SetupService};
use cablepilot_core::AppError;
use cablepilot_storage::SqliteDatabase;
use std::sync::Arc;

struct Fixture {
    db: Arc<SqliteDatabase>,
    identity: IdentityService,
    tenant_id: uuid::Uuid,
    admin_id: uuid::Uuid,
}

async fn fixture() -> Fixture {
    let db = Arc::new(SqliteDatabase::open_in_memory().await.unwrap());
    let setup = SetupService::new(db.clone());
    let company = setup.create_company("身份生命周期测试公司").await.unwrap();
    let identity = IdentityService::new(db.clone());
    identity
        .seed_default_roles(company.tenant_id)
        .await
        .unwrap();
    let admin = identity
        .create_user(
            company.tenant_id,
            NewUser {
                login_name: "admin".into(),
                display_name: "管理员".into(),
                password: Some("admin-password".into()),
            },
            &["admin"],
        )
        .await
        .unwrap();
    Fixture {
        db,
        identity,
        tenant_id: company.tenant_id,
        admin_id: admin.id,
    }
}

async fn create_user(f: &Fixture, login: &str, role: &str) -> uuid::Uuid {
    f.identity
        .create_user_with_actor(
            f.tenant_id,
            NewUser {
                login_name: login.into(),
                display_name: login.into(),
                password: Some("correct-password".into()),
            },
            &[role],
            Some(f.admin_id),
        )
        .await
        .unwrap()
        .id
}

#[tokio::test]
async fn disable_enable_revokes_sessions_and_never_revives_old_tokens() {
    let f = fixture().await;
    let user_id = create_user(&f, "sales-user", "sales").await;
    let (first, first_context) = f
        .identity
        .login(f.tenant_id, "sales-user", "correct-password")
        .await
        .unwrap();
    let (second, _) = f
        .identity
        .issue_session(f.tenant_id, user_id, "sales-user".into())
        .await
        .unwrap();
    assert!(first_context.can(permission::SALES_MANAGE));
    assert!(f.identity.authenticate(&first).await.unwrap().is_some());

    let disabled = f
        .identity
        .update_user_status(f.tenant_id, f.admin_id, user_id, UserStatus::Disabled, 1)
        .await
        .unwrap();
    assert_eq!(disabled.status, UserStatus::Disabled);
    assert_eq!(disabled.version, 2);
    assert!(f.identity.authenticate(&first).await.unwrap().is_none());
    assert!(f.identity.authenticate(&second).await.unwrap().is_none());
    assert!(f
        .identity
        .list_user_sessions(f.tenant_id, user_id)
        .await
        .unwrap()
        .is_empty());
    assert!(f
        .identity
        .login(f.tenant_id, "sales-user", "correct-password")
        .await
        .is_err());

    let stale = f
        .identity
        .update_user_status(f.tenant_id, f.admin_id, user_id, UserStatus::Active, 1)
        .await
        .unwrap_err();
    assert!(stale.to_string().contains("当前版本 2"), "{stale}");

    let enabled = f
        .identity
        .update_user_status(f.tenant_id, f.admin_id, user_id, UserStatus::Active, 2)
        .await
        .unwrap();
    assert_eq!(enabled.version, 3);
    assert!(f.identity.authenticate(&first).await.unwrap().is_none());
    assert!(f.identity.authenticate(&second).await.unwrap().is_none());
    let (new_token, context) = f
        .identity
        .login(f.tenant_id, "sales-user", "correct-password")
        .await
        .unwrap();
    assert!(context.can(permission::SALES_MANAGE));
    assert!(f.identity.authenticate(&new_token).await.unwrap().is_some());

    let audit = f.identity.user_audit(f.tenant_id, user_id).await.unwrap();
    assert_eq!(
        audit
            .iter()
            .map(|event| event.action.as_str())
            .collect::<Vec<_>>(),
        ["user.created", "user.status_changed", "user.status_changed"]
    );
    assert_eq!(audit[1].detail["revoked_sessions"], 2);
    assert!(audit.iter().all(|event| event.tenant_id == f.tenant_id));
}

#[tokio::test]
async fn role_replacement_revokes_sessions_and_new_login_uses_new_permissions() {
    let f = fixture().await;
    let user_id = create_user(&f, "role-user", "sales").await;
    let (old_token, _) = f
        .identity
        .login(f.tenant_id, "role-user", "correct-password")
        .await
        .unwrap();

    let changed = f
        .identity
        .replace_roles(f.tenant_id, f.admin_id, user_id, &["warehouse"], 1)
        .await
        .unwrap();
    assert_eq!(changed.role_codes, ["warehouse"]);
    assert_eq!(changed.version, 2);
    assert!(changed.can(permission::INVENTORY_RECEIVE));
    assert!(!changed.can(permission::SALES_MANAGE));
    assert!(f.identity.authenticate(&old_token).await.unwrap().is_none());

    let (new_token, context) = f
        .identity
        .login(f.tenant_id, "role-user", "correct-password")
        .await
        .unwrap();
    assert!(context.can(permission::INVENTORY_RECEIVE));
    assert!(!context.can(permission::SALES_MANAGE));
    assert!(f.identity.authenticate(&new_token).await.unwrap().is_some());

    let stale = f
        .identity
        .replace_roles(f.tenant_id, f.admin_id, user_id, &["finance"], 1)
        .await
        .unwrap_err();
    assert!(stale.to_string().contains("当前版本 2"), "{stale}");
    let audit = f.identity.user_audit(f.tenant_id, user_id).await.unwrap();
    assert_eq!(audit.last().unwrap().action, "user.roles_changed");
    assert_eq!(audit.last().unwrap().detail["revoked_sessions"], 1);
}

#[tokio::test]
async fn specified_and_current_session_revocation_are_scoped_and_audited() {
    let f = fixture().await;
    let user_id = create_user(&f, "session-user", "manager").await;
    let first = f
        .identity
        .issue_session_with_id(f.tenant_id, user_id, "session-user".into())
        .await
        .unwrap();
    let second = f
        .identity
        .issue_session_with_id(f.tenant_id, user_id, "session-user".into())
        .await
        .unwrap();
    let sessions = f
        .identity
        .list_user_sessions(f.tenant_id, user_id)
        .await
        .unwrap();
    assert_eq!(sessions.len(), 2);
    assert!(sessions.iter().all(|session| {
        let json = serde_json::to_value(session).unwrap();
        json.get("token").is_none() && json.get("token_hash").is_none()
    }));

    let other_user = create_user(&f, "other-session-user", "finance").await;
    assert!(f
        .identity
        .revoke_session(f.tenant_id, f.admin_id, other_user, first.session_id)
        .await
        .is_err());
    assert!(f
        .identity
        .authenticate(&first.token)
        .await
        .unwrap()
        .is_some());

    f.identity
        .revoke_session(f.tenant_id, f.admin_id, user_id, first.session_id)
        .await
        .unwrap();
    assert!(f
        .identity
        .authenticate(&first.token)
        .await
        .unwrap()
        .is_none());
    assert!(f
        .identity
        .authenticate(&second.token)
        .await
        .unwrap()
        .is_some());
    assert_eq!(
        f.identity
            .list_user_sessions(f.tenant_id, user_id)
            .await
            .unwrap()
            .len(),
        1
    );

    f.identity
        .revoke_current_session(f.tenant_id, &second.token)
        .await
        .unwrap();
    assert!(f
        .identity
        .authenticate(&second.token)
        .await
        .unwrap()
        .is_none());
    let audit = f.identity.user_audit(f.tenant_id, user_id).await.unwrap();
    assert_eq!(audit.last().unwrap().action, "session.revoked");
    assert_eq!(audit.last().unwrap().actor_user_id, Some(user_id));
    assert_eq!(
        audit
            .iter()
            .filter(|event| event.action == "session.revoked")
            .count(),
        2
    );
}

#[tokio::test]
async fn management_is_tenant_scoped_and_password_hash_is_not_serialized() {
    let f = fixture().await;
    let user_id = create_user(&f, "safe-user", "finance").await;
    let user = f.identity.get_user(f.tenant_id, user_id).await.unwrap();
    let json = serde_json::to_value(&user).unwrap();
    assert!(json.get("password_hash").is_none());
    assert_eq!(user.version, 1);

    let other_tenant = uuid::Uuid::now_v7();
    assert!(f.identity.get_user(other_tenant, user_id).await.is_err());
    assert!(f
        .identity
        .issue_session(other_tenant, user_id, "safe-user".into())
        .await
        .is_err());
    assert!(f
        .identity
        .update_user_status(other_tenant, f.admin_id, user_id, UserStatus::Disabled, 1)
        .await
        .is_err());
    assert_eq!(
        f.identity
            .get_user(f.tenant_id, user_id)
            .await
            .unwrap()
            .status,
        UserStatus::Active
    );

    // 保留数据库句柄，确保测试不是只操作内存中的服务缓存。
    assert!(Arc::strong_count(&f.db) >= 2);
}

#[tokio::test]
async fn custom_role_crud_validates_permissions_cas_and_soft_deletes_after_unassignment() {
    let f = fixture().await;
    let input = NewRole {
        role_code: "sales_auditor".into(),
        role_name: "销售审核".into(),
        permissions: vec![permission::SALES_MANAGE.into()],
    };
    let created = f
        .identity
        .create_role(
            f.tenant_id,
            f.admin_id,
            input.clone(),
            "create-sales-auditor",
        )
        .await
        .unwrap();
    assert_eq!(created.version, 1);
    assert_eq!(created.deleted_at, None);
    let replay = f
        .identity
        .create_role(f.tenant_id, f.admin_id, input, "create-sales-auditor")
        .await
        .unwrap();
    assert_eq!(replay, created);
    let mismatched = NewRole {
        role_code: "sales_auditor".into(),
        role_name: "不同请求".into(),
        permissions: replay.permissions.clone(),
    };
    assert!(matches!(
        f.identity
            .create_role(f.tenant_id, f.admin_id, mismatched, "create-sales-auditor")
            .await,
        Err(AppError::Conflict(_))
    ));
    assert!(matches!(
        f.identity
            .create_role(
                f.tenant_id,
                f.admin_id,
                NewRole {
                    role_code: "invalid".into(),
                    role_name: "非法权限".into(),
                    permissions: vec!["unknown.permission".into()],
                },
                "invalid-permission",
            )
            .await,
        Err(AppError::Validation(_))
    ));

    let builtin = f
        .identity
        .roles(f.tenant_id)
        .await
        .unwrap()
        .into_iter()
        .find(|role| role.role_code == "admin")
        .unwrap();
    assert!(matches!(
        f.identity
            .update_role(
                f.tenant_id,
                f.admin_id,
                builtin.id,
                RoleUpdate {
                    role_name: "篡改内置角色".into(),
                    permissions: vec![],
                },
                builtin.version,
                "update-builtin",
            )
            .await,
        Err(AppError::Validation(_))
    ));
    assert!(matches!(
        f.identity
            .delete_role(
                f.tenant_id,
                f.admin_id,
                builtin.id,
                builtin.version,
                "delete-builtin"
            )
            .await,
        Err(AppError::Validation(_))
    ));

    let renamed = f
        .identity
        .update_role(
            f.tenant_id,
            f.admin_id,
            created.id,
            RoleUpdate {
                role_name: "销售审核（改）".into(),
                permissions: created.permissions.clone(),
            },
            1,
            "rename-sales-auditor",
        )
        .await
        .unwrap();
    assert_eq!(renamed.version, 2);
    assert!(matches!(
        f.identity
            .update_role(
                f.tenant_id,
                f.admin_id,
                created.id,
                RoleUpdate {
                    role_name: "过期修改".into(),
                    permissions: created.permissions.clone(),
                },
                1,
                "stale-role-update",
            )
            .await,
        Err(AppError::Conflict(_))
    ));

    let user_id = create_user(&f, "custom-role-user", "sales_auditor").await;
    let (old_token, _) = f
        .identity
        .login(f.tenant_id, "custom-role-user", "correct-password")
        .await
        .unwrap();
    let changed = f
        .identity
        .update_role(
            f.tenant_id,
            f.admin_id,
            created.id,
            RoleUpdate {
                role_name: renamed.role_name,
                permissions: vec![permission::INVENTORY_VIEW.into()],
            },
            2,
            "change-sales-auditor-permissions",
        )
        .await
        .unwrap();
    assert_eq!(changed.version, 3);
    assert!(f.identity.authenticate(&old_token).await.unwrap().is_none());
    let user = f.identity.get_user(f.tenant_id, user_id).await.unwrap();
    assert_eq!(user.authz_version, 1);
    assert!(user.can(permission::INVENTORY_VIEW));
    assert!(!user.can(permission::SALES_MANAGE));
    let (new_token, context) = f
        .identity
        .login(f.tenant_id, "custom-role-user", "correct-password")
        .await
        .unwrap();
    assert!(context.can(permission::INVENTORY_VIEW));

    assert!(matches!(
        f.identity
            .delete_role(f.tenant_id, f.admin_id, created.id, 3, "delete-assigned")
            .await,
        Err(AppError::Conflict(_))
    ));
    f.identity
        .replace_roles(f.tenant_id, f.admin_id, user_id, &["warehouse"], 1)
        .await
        .unwrap();
    assert!(f.identity.authenticate(&new_token).await.unwrap().is_none());
    let deleted = f
        .identity
        .delete_role(f.tenant_id, f.admin_id, created.id, 3, "delete-unassigned")
        .await
        .unwrap();
    assert_eq!(deleted.version, 4);
    assert!(deleted.deleted_at.is_some());
    assert!(f.identity.get_role(f.tenant_id, created.id).await.is_err());
    assert!(f
        .identity
        .roles(f.tenant_id)
        .await
        .unwrap()
        .iter()
        .all(|role| role.id != created.id));
    assert!(matches!(
        f.identity
            .create_role(
                f.tenant_id,
                f.admin_id,
                NewRole {
                    role_code: "sales_auditor".into(),
                    role_name: "重用编码".into(),
                    permissions: vec![],
                },
                "reuse-deleted-code",
            )
            .await,
        Err(AppError::Conflict(_))
    ));
    let audit = f
        .identity
        .role_audit(f.tenant_id, created.id)
        .await
        .unwrap();
    assert_eq!(
        audit
            .iter()
            .map(|event| event.action.as_str())
            .collect::<Vec<_>>(),
        [
            "role.created",
            "role.updated",
            "role.updated",
            "role.deleted"
        ]
    );
    assert_eq!(audit[2].detail["revoked_sessions"], 1);
    assert_eq!(audit[3].detail["soft_deleted"], true);
}

#[tokio::test]
async fn last_active_admin_is_protected_across_role_status_and_permission_changes() {
    let f = fixture().await;
    let actor_id = create_user(&f, "non-admin-actor", "sales").await;
    let (admin_token, _) = f
        .identity
        .login(f.tenant_id, "admin", "admin-password")
        .await
        .unwrap();
    assert!(matches!(
        f.identity
            .update_user_status(f.tenant_id, actor_id, f.admin_id, UserStatus::Disabled, 1,)
            .await,
        Err(AppError::Validation(_))
    ));
    assert!(f
        .identity
        .authenticate(&admin_token)
        .await
        .unwrap()
        .is_some());

    let custom_admin = f
        .identity
        .create_role(
            f.tenant_id,
            f.admin_id,
            NewRole {
                role_code: "custom_admin".into(),
                role_name: "自定义管理员".into(),
                permissions: vec![permission::ADMIN_MANAGE.into()],
            },
            "create-custom-admin",
        )
        .await
        .unwrap();
    let second_admin = create_user(&f, "second-admin", "custom_admin").await;
    f.identity
        .update_user_status(
            f.tenant_id,
            second_admin,
            f.admin_id,
            UserStatus::Disabled,
            1,
        )
        .await
        .unwrap();
    assert!(f
        .identity
        .authenticate(&admin_token)
        .await
        .unwrap()
        .is_none());

    assert!(matches!(
        f.identity
            .update_role(
                f.tenant_id,
                second_admin,
                custom_admin.id,
                RoleUpdate {
                    role_name: custom_admin.role_name,
                    permissions: vec![permission::REPORT_VIEW.into()],
                },
                1,
                "remove-last-admin-permission",
            )
            .await,
        Err(AppError::Validation(_))
    ));
    assert!(matches!(
        f.identity
            .replace_roles(f.tenant_id, actor_id, second_admin, &["warehouse"], 1)
            .await,
        Err(AppError::Validation(_))
    ));
    let still_admin = f
        .identity
        .get_user(f.tenant_id, second_admin)
        .await
        .unwrap();
    assert!(still_admin.can(permission::ADMIN_MANAGE));
    assert_eq!(still_admin.authz_version, 0);
}

#[tokio::test]
async fn role_reads_and_writes_are_tenant_scoped() {
    let f = fixture().await;
    let role = f
        .identity
        .create_role(
            f.tenant_id,
            f.admin_id,
            NewRole {
                role_code: "tenant_role".into(),
                role_name: "租户角色".into(),
                permissions: vec![permission::REPORT_VIEW.into()],
            },
            "tenant-role",
        )
        .await
        .unwrap();
    let other_tenant = uuid::Uuid::now_v7();
    assert!(f.identity.get_role(other_tenant, role.id).await.is_err());
    assert!(f
        .identity
        .role_audit(other_tenant, role.id)
        .await
        .unwrap()
        .is_empty());
    assert!(f
        .identity
        .update_role(
            other_tenant,
            f.admin_id,
            role.id,
            RoleUpdate {
                role_name: "跨租户修改".into(),
                permissions: vec![],
            },
            role.version,
            "cross-tenant-role",
        )
        .await
        .is_err());
    assert_eq!(
        f.identity.get_role(f.tenant_id, role.id).await.unwrap(),
        role
    );
}
