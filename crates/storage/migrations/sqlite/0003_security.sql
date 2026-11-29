-- 用户、角色、权限和登录会话（规格 11.1、22.3、26）。
-- 用户身份跨租户（user_accounts），租户授权走 tenant_users + user_roles。

CREATE TABLE user_accounts (
    id            BLOB PRIMARY KEY,
    login_name    TEXT NOT NULL UNIQUE,
    display_name  TEXT NOT NULL,
    -- Argon2id 哈希；本地免密账号（Solo 的 local-admin）为 NULL。
    password_hash TEXT NULL,
    status        TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active','locked','disabled')),
    created_at    TEXT NOT NULL
);

CREATE TABLE tenant_users (
    tenant_id BLOB NOT NULL REFERENCES tenants(id),
    user_id   BLOB NOT NULL REFERENCES user_accounts(id),
    status    TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active','invited','suspended')),
    joined_at TEXT NULL,
    PRIMARY KEY (tenant_id, user_id)
);

CREATE TABLE roles (
    id        BLOB PRIMARY KEY,
    tenant_id BLOB NOT NULL REFERENCES tenants(id),
    role_code TEXT NOT NULL,
    role_name TEXT NOT NULL,
    version   INTEGER NOT NULL DEFAULT 1,
    UNIQUE (tenant_id, role_code)
);

CREATE TABLE role_permissions (
    role_id    BLOB NOT NULL REFERENCES roles(id),
    permission TEXT NOT NULL,
    PRIMARY KEY (role_id, permission)
);

CREATE TABLE user_roles (
    tenant_id BLOB NOT NULL REFERENCES tenants(id),
    user_id   BLOB NOT NULL REFERENCES user_accounts(id),
    role_id   BLOB NOT NULL REFERENCES roles(id),
    PRIMARY KEY (tenant_id, user_id, role_id)
);

CREATE TABLE user_sessions (
    id         BLOB PRIMARY KEY,
    tenant_id  BLOB NOT NULL,
    user_id    BLOB NOT NULL REFERENCES user_accounts(id),
    -- 存令牌的 SHA-256，不存明文。
    token_hash TEXT NOT NULL UNIQUE,
    created_at TEXT NOT NULL,
    expires_at TEXT NOT NULL
);
CREATE INDEX idx_sessions_user ON user_sessions (user_id, expires_at);
