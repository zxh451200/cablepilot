-- 业务伙伴（客户 / 供应商 / 两者）与联系人（规格 3.4、22.4）。
-- 与 migrations/postgres/0002_partners.sql 保持同一套逻辑结构；
-- SQLite 金额存 *_e6 整数（乘以 1,000,000），避免浮点误差。

CREATE TABLE business_partners (
    id                BLOB PRIMARY KEY,
    tenant_id         BLOB NOT NULL REFERENCES tenants(id),
    partner_code      TEXT NOT NULL,
    partner_type      TEXT NOT NULL CHECK (partner_type IN ('customer','supplier','both')),
    legal_name        TEXT NOT NULL,
    display_name      TEXT NOT NULL,
    tax_identifier    TEXT NULL,
    phone             TEXT NULL,
    email             TEXT NULL,
    payment_term_days INTEGER NOT NULL DEFAULT 0 CHECK (payment_term_days >= 0),
    credit_limit_e6   INTEGER NOT NULL DEFAULT 0 CHECK (credit_limit_e6 >= 0),
    status            TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active','blocked')),
    version           INTEGER NOT NULL DEFAULT 1,
    created_at        TEXT NOT NULL,
    updated_at        TEXT NOT NULL,
    UNIQUE (tenant_id, partner_code)
);
CREATE INDEX idx_partners_type ON business_partners (tenant_id, partner_type, status);

CREATE TABLE partner_contacts (
    id         BLOB PRIMARY KEY,
    tenant_id  BLOB NOT NULL REFERENCES tenants(id),
    partner_id BLOB NOT NULL REFERENCES business_partners(id),
    name       TEXT NOT NULL,
    phone      TEXT NULL,
    email      TEXT NULL,
    role_title TEXT NULL,
    is_primary INTEGER NOT NULL DEFAULT 0 CHECK (is_primary IN (0,1))
);
CREATE INDEX idx_contacts_partner ON partner_contacts (tenant_id, partner_id);
