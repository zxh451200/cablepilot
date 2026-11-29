-- 采购订单详情附件：扩展封闭来源枚举和对应 ACL 权限。
-- SQLite 不允许直接改 CHECK；迁移连接已关闭外键，重建时保留全部附件元数据。

ALTER TABLE attachments RENAME TO attachments_pre_purchase_order;
CREATE TABLE attachments (
    id              BLOB PRIMARY KEY,
    tenant_id       BLOB NOT NULL REFERENCES tenants(id),
    organization_id BLOB NOT NULL,
    source_type     TEXT NOT NULL CHECK (source_type IN (
        'product_sku','business_partner','sales_quote','sales_order','purchase_order',
        'goods_receipt','sales_delivery','quality_inspection'
    )),
    source_id       BLOB NOT NULL,
    original_name   TEXT NOT NULL CHECK (length(original_name) BETWEEN 1 AND 255),
    object_key      TEXT NOT NULL UNIQUE CHECK (
        length(object_key) = 40 AND substr(object_key, 1, 8) = 'objects/'
        AND substr(object_key, 9) NOT GLOB '*[^0-9a-f]*'
    ),
    sha256          TEXT NOT NULL CHECK (
        length(sha256) = 64 AND sha256 NOT GLOB '*[^0-9a-f]*'
    ),
    size_bytes      INTEGER NOT NULL CHECK (size_bytes > 0 AND size_bytes <= 26214400),
    mime_type       TEXT NOT NULL CHECK (mime_type IN (
        'application/pdf','image/png','image/jpeg','image/webp',
        'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet',
        'text/csv','text/plain'
    )),
    acl_visibility  TEXT NOT NULL CHECK (acl_visibility IN ('private','organization','tenant')),
    acl_read_permission TEXT NOT NULL CHECK (acl_read_permission IN (
        'master.sku.manage','master.partner.manage','sales.order.manage','purchase.order.manage',
        'inventory.receive','inventory.issue','inventory.view'
    )),
    created_by      BLOB NOT NULL,
    created_at      TEXT NOT NULL,
    FOREIGN KEY (tenant_id, organization_id)
        REFERENCES organizations (tenant_id, id)
);
INSERT INTO attachments (
    id, tenant_id, organization_id, source_type, source_id, original_name, object_key,
    sha256, size_bytes, mime_type, acl_visibility, acl_read_permission, created_by, created_at
)
SELECT id, tenant_id, organization_id, source_type, source_id, original_name, object_key,
       sha256, size_bytes, mime_type, acl_visibility, acl_read_permission, created_by, created_at
FROM attachments_pre_purchase_order;
DROP TABLE attachments_pre_purchase_order;

CREATE INDEX idx_attachments_source
    ON attachments (tenant_id, organization_id, source_type, source_id, created_at, id);
CREATE INDEX idx_attachments_integrity
    ON attachments (tenant_id, id);

CREATE TRIGGER attachments_no_update BEFORE UPDATE ON attachments
BEGIN SELECT RAISE(ABORT, 'attachments are immutable'); END;
CREATE TRIGGER attachments_no_delete BEFORE DELETE ON attachments
BEGIN SELECT RAISE(ABORT, 'attachments cannot be physically deleted'); END;
