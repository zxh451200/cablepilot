-- 业务伙伴（客户 / 供应商 / 两者）与联系人（规格 3.4、22.4）。
-- 与 migrations/sqlite/0002_partners.sql 保持同一套逻辑结构；数值用 NUMERIC 精确存储。

CREATE TABLE business_partners (
    id                UUID PRIMARY KEY,
    tenant_id         UUID NOT NULL REFERENCES tenants(id),
    partner_code      VARCHAR(60) NOT NULL,
    partner_type      VARCHAR(20) NOT NULL CHECK (partner_type IN ('customer','supplier','both')),
    legal_name        VARCHAR(240) NOT NULL,
    display_name      VARCHAR(240) NOT NULL,
    tax_identifier    VARCHAR(100) NULL,
    phone             VARCHAR(80) NULL,
    email             VARCHAR(254) NULL,
    payment_term_days INTEGER NOT NULL DEFAULT 0 CHECK (payment_term_days >= 0),
    credit_limit      NUMERIC(20,6) NOT NULL DEFAULT 0 CHECK (credit_limit >= 0),
    status            VARCHAR(20) NOT NULL DEFAULT 'active' CHECK (status IN ('active','blocked')),
    version           BIGINT NOT NULL DEFAULT 1,
    created_at        TIMESTAMPTZ NOT NULL,
    updated_at        TIMESTAMPTZ NOT NULL,
    UNIQUE (tenant_id, partner_code)
);
CREATE INDEX idx_partners_type ON business_partners (tenant_id, partner_type, status);

CREATE TABLE partner_contacts (
    id         UUID PRIMARY KEY,
    tenant_id  UUID NOT NULL REFERENCES tenants(id),
    partner_id UUID NOT NULL REFERENCES business_partners(id),
    name       VARCHAR(120) NOT NULL,
    phone      VARCHAR(80) NULL,
    email      VARCHAR(254) NULL,
    role_title VARCHAR(120) NULL,
    is_primary BOOLEAN NOT NULL DEFAULT FALSE
);
CREATE INDEX idx_contacts_partner ON partner_contacts (tenant_id, partner_id);
