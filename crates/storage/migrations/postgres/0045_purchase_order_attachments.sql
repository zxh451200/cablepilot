-- 采购订单详情附件：扩展封闭来源枚举和对应 ACL 权限。
ALTER TABLE attachments DROP CONSTRAINT attachments_source_type_check;
ALTER TABLE attachments ADD CONSTRAINT attachments_source_type_check CHECK (source_type IN (
    'product_sku','business_partner','sales_quote','sales_order','purchase_order',
    'goods_receipt','sales_delivery','quality_inspection'
));
ALTER TABLE attachments DROP CONSTRAINT attachments_acl_read_permission_check;
ALTER TABLE attachments ADD CONSTRAINT attachments_acl_read_permission_check CHECK (
    acl_read_permission IN (
        'master.sku.manage','master.partner.manage','sales.order.manage','purchase.order.manage',
        'inventory.receive','inventory.issue','inventory.view'
    )
);
