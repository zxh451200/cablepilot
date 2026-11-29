-- 自定义角色治理与持久化授权版本。
-- IF NOT EXISTS 使脚本可重复执行；旧角色、成员和会话保持兼容。

ALTER TABLE roles ADD COLUMN IF NOT EXISTS deleted_at TIMESTAMPTZ NULL;

ALTER TABLE tenant_users ADD COLUMN IF NOT EXISTS authz_version BIGINT NOT NULL DEFAULT 0;
ALTER TABLE user_sessions ADD COLUMN IF NOT EXISTS authz_version BIGINT NOT NULL DEFAULT 0;

CREATE INDEX IF NOT EXISTS idx_user_roles_role ON user_roles (role_id, tenant_id);
