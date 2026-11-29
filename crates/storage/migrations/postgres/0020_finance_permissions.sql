-- 财务查看、收付款过账与整笔冲销拆分为独立权限。
-- 仅升级仍有效的内置财务角色；自定义角色保持原有授权边界。
INSERT INTO role_permissions (role_id, permission)
SELECT id, 'finance.view' FROM roles
WHERE deleted_at IS NULL AND role_code IN ('admin', 'manager', 'finance')
ON CONFLICT (role_id, permission) DO NOTHING;

INSERT INTO role_permissions (role_id, permission)
SELECT id, 'finance.payment.post' FROM roles
WHERE deleted_at IS NULL AND role_code IN ('admin', 'manager', 'finance')
ON CONFLICT (role_id, permission) DO NOTHING;

INSERT INTO role_permissions (role_id, permission)
SELECT id, 'finance.reversal.post' FROM roles
WHERE deleted_at IS NULL AND role_code IN ('admin', 'manager', 'finance')
ON CONFLICT (role_id, permission) DO NOTHING;

UPDATE roles SET version = version + 1
WHERE deleted_at IS NULL AND role_code IN ('admin', 'manager', 'finance');

-- 使旧会话失效，重新登录后读取升级后的权限快照。
UPDATE tenant_users SET authz_version = authz_version + 1
WHERE (tenant_id, user_id) IN (
    SELECT ur.tenant_id, ur.user_id FROM user_roles ur
    JOIN roles r ON r.id = ur.role_id
    WHERE r.deleted_at IS NULL AND r.role_code IN ('admin', 'manager', 'finance')
);
