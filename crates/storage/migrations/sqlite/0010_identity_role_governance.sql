-- 自定义角色治理与持久化授权版本。
-- sqlx 迁移按版本号执行一次；旧库中的角色和会话保留，新增列默认值为 0，
-- 因而已有会话与已有成员版本一致，后续身份变更会使旧快照失效。

ALTER TABLE roles ADD COLUMN deleted_at TEXT NULL;

ALTER TABLE tenant_users ADD COLUMN authz_version INTEGER NOT NULL DEFAULT 0;
ALTER TABLE user_sessions ADD COLUMN authz_version INTEGER NOT NULL DEFAULT 0;

CREATE INDEX idx_user_roles_role ON user_roles (role_id, tenant_id);
