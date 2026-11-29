-- 数据范围与敏感字段授权（规格 26）。未配置规则默认拒绝，拒绝规则优先。
CREATE TABLE authorization_scopes (
    tenant_id     UUID NOT NULL REFERENCES tenants(id),
    subject_type  VARCHAR(10) NOT NULL CHECK (subject_type IN ('role','user')),
    subject_id    UUID NOT NULL,
    resource_code VARCHAR(80) NOT NULL,
    scope_type    VARCHAR(20) NOT NULL CHECK (scope_type IN ('tenant','organization','warehouse','owner','team','explicit')),
    scope_key     VARCHAR(120) NOT NULL DEFAULT '',
    effect        VARCHAR(10) NOT NULL CHECK (effect IN ('allow','deny')),
    PRIMARY KEY (tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key)
);

CREATE TABLE authorization_fields (
    tenant_id    UUID NOT NULL REFERENCES tenants(id),
    subject_type VARCHAR(10) NOT NULL CHECK (subject_type IN ('role','user')),
    subject_id   UUID NOT NULL,
    field_code   VARCHAR(100) NOT NULL,
    effect       VARCHAR(10) NOT NULL CHECK (effect IN ('allow','deny')),
    PRIMARY KEY (tenant_id, subject_type, subject_id, field_code)
);

CREATE INDEX idx_authorization_scopes_subject
ON authorization_scopes (tenant_id, subject_type, subject_id);
CREATE INDEX idx_authorization_fields_subject
ON authorization_fields (tenant_id, subject_type, subject_id);

INSERT INTO authorization_scopes
(tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect)
SELECT tenant_id, 'role', id, '*', 'tenant', '', 'allow' FROM roles
WHERE deleted_at IS NULL AND role_code IN ('admin','manager','purchaser','finance')
ON CONFLICT DO NOTHING;

INSERT INTO authorization_scopes
(tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect)
SELECT tenant_id, 'role', id, 'sales_order', 'tenant', '', 'allow' FROM roles
WHERE deleted_at IS NULL AND role_code = 'sales'
ON CONFLICT DO NOTHING;
INSERT INTO authorization_scopes
(tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect)
SELECT tenant_id, 'role', id, 'sales_quote', 'tenant', '', 'allow' FROM roles
WHERE deleted_at IS NULL AND role_code = 'sales'
ON CONFLICT DO NOTHING;
INSERT INTO authorization_scopes
(tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect)
SELECT tenant_id, 'role', id, 'reel', 'tenant', '', 'allow' FROM roles
WHERE deleted_at IS NULL AND role_code = 'sales'
ON CONFLICT DO NOTHING;
INSERT INTO authorization_scopes
(tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect)
SELECT tenant_id, 'role', id, 'partner', 'tenant', '', 'allow' FROM roles
WHERE deleted_at IS NULL AND role_code = 'sales'
ON CONFLICT DO NOTHING;

INSERT INTO authorization_fields
(tenant_id, subject_type, subject_id, field_code, effect)
SELECT tenant_id, 'role', id, '*', 'allow' FROM roles
WHERE deleted_at IS NULL AND role_code IN ('admin','manager','finance')
ON CONFLICT DO NOTHING;

INSERT INTO authorization_fields
(tenant_id, subject_type, subject_id, field_code, effect)
SELECT tenant_id, 'role', id, field_code, 'allow' FROM roles
CROSS JOIN (
    VALUES ('sales_margin'), ('partner.tax_identifier'), ('partner.phone'),
           ('partner.email'), ('partner.credit_limit')
) AS fields(field_code)
WHERE deleted_at IS NULL AND role_code = 'sales'
ON CONFLICT DO NOTHING;

INSERT INTO authorization_fields
(tenant_id, subject_type, subject_id, field_code, effect)
SELECT tenant_id, 'role', id, field_code, 'allow' FROM roles
CROSS JOIN (
    VALUES ('purchase_price'), ('partner.tax_identifier'), ('partner.phone'), ('partner.email')
) AS fields(field_code)
WHERE deleted_at IS NULL AND role_code = 'purchaser'
ON CONFLICT DO NOTHING;

UPDATE tenant_users SET authz_version = authz_version + 1;
