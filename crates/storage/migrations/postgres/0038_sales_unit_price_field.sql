-- 销售角色需要查看报价与订单单价；敏感字段仍可被用户级拒绝规则覆盖。
INSERT INTO authorization_fields
(tenant_id, subject_type, subject_id, field_code, effect)
SELECT tenant_id, 'role', id, 'sales.unit_price', 'allow' FROM roles
WHERE deleted_at IS NULL AND role_code = 'sales'
ON CONFLICT DO NOTHING;
