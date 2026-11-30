-- 负责人/团队数据范围：团队与成员按租户隔离，历史销售单据保持 NULL。
CREATE TABLE teams (
    id          UUID PRIMARY KEY,
    tenant_id   UUID NOT NULL REFERENCES tenants(id),
    team_code   VARCHAR(40) NOT NULL,
    team_name   VARCHAR(120) NOT NULL,
    status      VARCHAR(20) NOT NULL DEFAULT 'active' CHECK (status IN ('active','inactive')),
    version     BIGINT NOT NULL DEFAULT 1,
    created_at  TIMESTAMPTZ NOT NULL,
    updated_at  TIMESTAMPTZ NOT NULL,
    UNIQUE (tenant_id, id),
    UNIQUE (tenant_id, team_code)
);

CREATE TABLE team_members (
    tenant_id UUID NOT NULL,
    team_id   UUID NOT NULL,
    user_id   UUID NOT NULL,
    joined_at TIMESTAMPTZ NOT NULL,
    PRIMARY KEY (team_id, user_id),
    FOREIGN KEY (tenant_id, team_id) REFERENCES teams(tenant_id, id) ON DELETE CASCADE,
    FOREIGN KEY (tenant_id, user_id) REFERENCES tenant_users(tenant_id, user_id) ON DELETE CASCADE
);
CREATE INDEX idx_team_members_user ON team_members (tenant_id, user_id);

ALTER TABLE sales_quotes ADD COLUMN owner_user_id UUID NULL REFERENCES user_accounts(id) ON DELETE SET NULL;
ALTER TABLE sales_quotes ADD COLUMN team_id UUID NULL;
ALTER TABLE sales_orders ADD COLUMN owner_user_id UUID NULL REFERENCES user_accounts(id) ON DELETE SET NULL;
ALTER TABLE sales_orders ADD COLUMN team_id UUID NULL;
CREATE INDEX idx_sales_quotes_scope ON sales_quotes (tenant_id, owner_user_id, team_id);
CREATE INDEX idx_sales_orders_scope ON sales_orders (tenant_id, owner_user_id, team_id);
