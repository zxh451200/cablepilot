-- 仓管员可打印授权仓库的盘点工作表；自定义角色仍需显式授权。
INSERT INTO authorization_scopes
(tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key, effect)
SELECT tenant_id, 'role', id, 'stock_count', 'tenant', '', 'allow' FROM roles
WHERE deleted_at IS NULL AND role_code = 'warehouse'
ON CONFLICT (tenant_id, subject_type, subject_id, resource_code, scope_type, scope_key)
DO NOTHING;

UPDATE roles SET version = version + 1 WHERE role_code = 'warehouse';
UPDATE tenant_users SET authz_version = authz_version + 1
WHERE (tenant_id, user_id) IN (
    SELECT ur.tenant_id, ur.user_id FROM user_roles ur
    JOIN roles r ON r.id = ur.role_id AND r.tenant_id = ur.tenant_id
    WHERE r.deleted_at IS NULL AND r.role_code = 'warehouse'
);
