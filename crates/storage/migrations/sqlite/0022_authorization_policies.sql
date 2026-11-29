-- 数据范围与敏感字段授权（规格 26）。未配置规则默认拒绝，拒绝规则优先。
CREATE TABLE authorization_scopes (
    tenant_id     BLOB NOT NULL REFERENCES tenants(id),
    subject_type  TEXT NOT NULL CHECK (subject_type IN ('role','user')),
    subject_id    BLOB NOT NULL,
    resource_code TEXT NOT NULL,
    scope_type    TEXT NOT NULL CHECK (scope_type IN ('tenant','organization','warehouse','owner','team','explicit')),
    scope_key     TEXT NOT NULL DEFAULT '',
    effect        TEXT NOT NULL CHECK (effect IN ('allow','deny')),
    PRIMARY KEY (tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key)
);

CREATE TABLE authorization_fields (
    tenant_id    BLOB NOT NULL REFERENCES tenants(id),
    subject_type TEXT NOT NULL CHECK (subject_type IN ('role','user')),
    subject_id   BLOB NOT NULL,
    field_code   TEXT NOT NULL,
    effect       TEXT NOT NULL CHECK (effect IN ('allow','deny')),
    PRIMARY KEY (tenant_id, subject_type, subject_id, field_code)
);

CREATE INDEX idx_authorization_scopes_subject
ON authorization_scopes (tenant_id, subject_type, subject_id);
CREATE INDEX idx_authorization_fields_subject
ON authorization_fields (tenant_id, subject_type, subject_id);

-- 内置角色保留原有可用的数据边界；自定义角色不自动获得任何范围。
INSERT OR IGNORE INTO authorization_scopes
(tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect)
SELECT tenant_id, 'role', id, '*', 'tenant', '', 'allow' FROM roles
WHERE deleted_at IS NULL AND role_code IN ('admin','manager','purchaser','finance');

INSERT OR IGNORE INTO authorization_scopes
(tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect)
SELECT tenant_id, 'role', id, 'sales_order', 'tenant', '', 'allow' FROM roles
WHERE deleted_at IS NULL AND role_code = 'sales';
INSERT OR IGNORE INTO authorization_scopes
(tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect)
SELECT tenant_id, 'role', id, 'sales_quote', 'tenant', '', 'allow' FROM roles
WHERE deleted_at IS NULL AND role_code = 'sales';
INSERT OR IGNORE INTO authorization_scopes
(tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect)
SELECT tenant_id, 'role', id, 'reel', 'tenant', '', 'allow' FROM roles
WHERE deleted_at IS NULL AND role_code = 'sales';
INSERT OR IGNORE INTO authorization_scopes
(tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect)
SELECT tenant_id, 'role', id, 'partner', 'tenant', '', 'allow' FROM roles
WHERE deleted_at IS NULL AND role_code = 'sales';

-- 管理员、经理和财务默认可读敏感字段；其余角色只显式授予工作所需字段。
INSERT OR IGNORE INTO authorization_fields
(tenant_id, subject_type, subject_id, field_code, effect)
SELECT tenant_id, 'role', id, '*', 'allow' FROM roles
WHERE deleted_at IS NULL AND role_code IN ('admin','manager','finance');

INSERT OR IGNORE INTO authorization_fields
(tenant_id, subject_type, subject_id, field_code, effect)
SELECT tenant_id, 'role', id, field_code, 'allow' FROM roles
CROSS JOIN (
    SELECT 'sales_margin' AS field_code UNION ALL
    SELECT 'partner.tax_identifier' UNION ALL
    SELECT 'partner.phone' UNION ALL
    SELECT 'partner.email' UNION ALL
    SELECT 'partner.credit_limit'
) AS fields
WHERE deleted_at IS NULL AND role_code = 'sales';

INSERT OR IGNORE INTO authorization_fields
(tenant_id, subject_type, subject_id, field_code, effect)
SELECT tenant_id, 'role', id, field_code, 'allow' FROM roles
CROSS JOIN (
    SELECT 'purchase_price' AS field_code UNION ALL
    SELECT 'partner.tax_identifier' UNION ALL
    SELECT 'partner.phone' UNION ALL
    SELECT 'partner.email'
) AS fields
WHERE deleted_at IS NULL AND role_code = 'purchaser';

-- 已有会话重新登录后加载新授权快照。
UPDATE tenant_users SET authz_version = authz_version + 1;
