-- 内置角色保留原权限点所需的数据边界；自定义角色仍默认拒绝。
INSERT INTO authorization_scopes
(tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect)
SELECT tenant_id, 'role', id, resource_code, 'tenant', '', 'allow' FROM roles
CROSS JOIN (
    SELECT 'sku' AS resource_code UNION ALL
    SELECT 'warehouse' UNION ALL
    SELECT 'reel' UNION ALL
    SELECT 'partner' UNION ALL
    SELECT 'sales_order' UNION ALL
    SELECT 'sales_quote' UNION ALL
    SELECT 'sales_delivery' UNION ALL
    SELECT 'sales_return' UNION ALL
    SELECT 'quality_inspection' UNION ALL
    SELECT 'attachment'
) AS resources
WHERE deleted_at IS NULL AND role_code = 'sales'
ON CONFLICT DO NOTHING;

INSERT INTO authorization_scopes
(tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect)
SELECT tenant_id, 'role', id, resource_code, 'tenant', '', 'allow' FROM roles
CROSS JOIN (
    SELECT 'sku' AS resource_code UNION ALL
    SELECT 'warehouse' UNION ALL
    SELECT 'reel' UNION ALL
    SELECT 'fulfillment_plan' UNION ALL
    SELECT 'fulfillment_delivery' UNION ALL
    SELECT 'fulfillment_task' UNION ALL
    SELECT 'quality_inspection' UNION ALL
    SELECT 'attachment'
) AS resources
WHERE deleted_at IS NULL AND role_code = 'warehouse'
ON CONFLICT DO NOTHING;

UPDATE tenant_users SET authz_version = authz_version + 1
WHERE user_id IN (
    SELECT ur.user_id FROM user_roles ur
    JOIN roles r ON r.id = ur.role_id AND r.tenant_id = ur.tenant_id
    WHERE r.deleted_at IS NULL AND r.role_code IN ('sales', 'warehouse')
);
