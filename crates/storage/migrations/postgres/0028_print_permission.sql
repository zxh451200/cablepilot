-- 为既有内置业务角色补充独立打印权限；自定义角色保持原有边界。
INSERT INTO role_permissions (role_id, permission)
SELECT id, 'document.print' FROM roles
WHERE deleted_at IS NULL AND role_code IN ('admin', 'manager', 'sales', 'purchaser')
ON CONFLICT (role_id, permission) DO NOTHING;

UPDATE roles SET version = version + 1
WHERE deleted_at IS NULL AND role_code IN ('admin', 'manager', 'sales', 'purchaser');

UPDATE tenant_users SET authz_version = authz_version + 1
WHERE (tenant_id, user_id) IN (
    SELECT ur.tenant_id, ur.user_id FROM user_roles ur
    JOIN roles r ON r.id = ur.role_id AND r.tenant_id = ur.tenant_id
    WHERE r.deleted_at IS NULL AND r.role_code IN ('admin', 'manager', 'sales', 'purchaser')
);
