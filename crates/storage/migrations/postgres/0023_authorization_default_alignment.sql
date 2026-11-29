-- 销售实体尚未持久化负责人维度，内置销售范围与当前可用数据保持租户级。
INSERT INTO authorization_scopes
(tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect)
SELECT tenant_id, 'role', id, resource_code, 'tenant', '', 'allow' FROM roles
CROSS JOIN (
    SELECT 'sales_order' AS resource_code UNION ALL
    SELECT 'sales_quote'
) AS resources
WHERE deleted_at IS NULL AND role_code = 'sales'
ON CONFLICT DO NOTHING;

DELETE FROM authorization_scopes
WHERE subject_type = 'role' AND scope_type = 'owner' AND effect = 'allow'
  AND resource_code IN ('sales_order', 'sales_quote')
  AND subject_id IN (SELECT id FROM roles WHERE role_code = 'sales');

UPDATE roles SET version = version + 1 WHERE role_code = 'sales';
UPDATE tenant_users SET authz_version = authz_version + 1
WHERE user_id IN (
    SELECT ur.user_id FROM user_roles ur
    JOIN roles r ON r.id = ur.role_id AND r.tenant_id = ur.tenant_id
    WHERE r.role_code = 'sales' AND r.deleted_at IS NULL
);
