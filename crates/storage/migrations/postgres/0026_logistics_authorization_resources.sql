-- 物流签收数据边界；自定义角色仍默认拒绝，既有显式规则不覆盖。
INSERT INTO authorization_scopes
(tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect)
SELECT tenant_id, 'role', id, resource_code, 'tenant', '', 'allow' FROM roles
CROSS JOIN (
    SELECT 'shipment' AS resource_code UNION ALL
    SELECT 'delivery_signoff' UNION ALL
    SELECT 'delivery_exception'
) AS resources
WHERE deleted_at IS NULL AND role_code = 'sales'
ON CONFLICT DO NOTHING;

INSERT INTO authorization_scopes
(tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect)
SELECT tenant_id, 'role', id, resource_code, 'tenant', '', 'allow' FROM roles
CROSS JOIN (
    SELECT 'sales_delivery' AS resource_code UNION ALL
    SELECT 'shipment' UNION ALL
    SELECT 'delivery_signoff' UNION ALL
    SELECT 'delivery_exception'
) AS resources
WHERE deleted_at IS NULL AND role_code = 'warehouse'
ON CONFLICT DO NOTHING;

UPDATE tenant_users SET authz_version = authz_version + 1
WHERE user_id IN (
    SELECT ur.user_id FROM user_roles ur
    JOIN roles r ON r.id = ur.role_id AND r.tenant_id = ur.tenant_id
    WHERE r.deleted_at IS NULL AND r.role_code IN ('sales', 'warehouse')
);
