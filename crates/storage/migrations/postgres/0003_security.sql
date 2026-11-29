-- 用户、角色、权限和登录会话（规格 11.1、22.3、26）。
-- 与 migrations/sqlite/0003_security.sql 保持同一套逻辑结构。

CREATE TABLE user_accounts (
    id            UUID PRIMARY KEY,
    login_name    VARCHAR(120) NOT NULL UNIQUE,
    display_name  VARCHAR(120) NOT NULL,
    password_hash TEXT NULL,
    status        VARCHAR(20) NOT NULL DEFAULT 'active' CHECK (status IN ('active','locked','disabled')),
    created_at    TIMESTAMPTZ NOT NULL
);

CREATE TABLE tenant_users (
    tenant_id UUID NOT NULL REFERENCES tenants(id),
    user_id   UUID NOT NULL REFERENCES user_accounts(id),
    status    VARCHAR(20) NOT NULL DEFAULT 'active' CHECK (status IN ('active','invited','suspended')),
    joined_at TIMESTAMPTZ NULL,
    PRIMARY KEY (tenant_id, user_id)
);

CREATE TABLE roles (
    id        UUID PRIMARY KEY,
    tenant_id UUID NOT NULL REFERENCES tenants(id),
    role_code VARCHAR(40) NOT NULL,
    role_name VARCHAR(120) NOT NULL,
    version   BIGINT NOT NULL DEFAULT 1,
    UNIQUE (tenant_id, role_code)
);

CREATE TABLE role_permissions (
    role_id    UUID NOT NULL REFERENCES roles(id),
    permission VARCHAR(80) NOT NULL,
    PRIMARY KEY (role_id, permission)
);

CREATE TABLE user_roles (
    tenant_id UUID NOT NULL REFERENCES tenants(id),
    user_id   UUID NOT NULL REFERENCES user_accounts(id),
    role_id   UUID NOT NULL REFERENCES roles(id),
    PRIMARY KEY (tenant_id, user_id, role_id)
);

CREATE TABLE user_sessions (
    id         UUID PRIMARY KEY,
    tenant_id  UUID NOT NULL,
    user_id    UUID NOT NULL REFERENCES user_accounts(id),
    token_hash CHAR(64) NOT NULL UNIQUE,
    created_at TIMESTAMPTZ NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL
);
CREATE INDEX idx_sessions_user ON user_sessions (user_id, expires_at);
