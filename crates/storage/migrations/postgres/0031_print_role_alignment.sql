-- 仓管可处理并打印收货/调拨来源；财务可打印往来对账单。自定义角色不自动获得权限。

INSERT INTO role_permissions (role_id, permission)
SELECT id, 'document.print' FROM roles
WHERE deleted_at IS NULL AND role_code IN ('warehouse', 'finance')
ON CONFLICT (role_id, permission) DO NOTHING;

INSERT INTO authorization_scopes
(tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect)
SELECT tenant_id, 'role', id, resource_code, 'tenant', '', 'allow' FROM roles
CROSS JOIN (
    SELECT 'goods_receipt' AS resource_code UNION ALL
    SELECT 'transfer_order'
) AS resources
WHERE deleted_at IS NULL AND role_code = 'warehouse'
ON CONFLICT (tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key) DO NOTHING;

UPDATE roles SET version = version + 1
WHERE deleted_at IS NULL AND role_code IN ('warehouse', 'finance');

UPDATE tenant_users SET authz_version = authz_version + 1
WHERE (tenant_id, user_id) IN (
    SELECT ur.tenant_id, ur.user_id FROM user_roles ur
    JOIN roles r ON r.id = ur.role_id AND r.tenant_id = ur.tenant_id
    WHERE r.deleted_at IS NULL AND r.role_code IN ('warehouse', 'finance')
);
