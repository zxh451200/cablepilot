-- 附件元数据与保留策略。来源是封闭枚举，不使用无法执行的多态外键；
-- AttachmentService 在每个上传事务内按真实来源表校验 tenant + organization + source_id。

CREATE UNIQUE INDEX idx_organizations_tenant_id ON organizations (tenant_id, id);

CREATE TABLE attachments (
    id                  UUID PRIMARY KEY,
    tenant_id           UUID NOT NULL REFERENCES tenants(id),
    organization_id     UUID NOT NULL,
    source_type         VARCHAR(32) NOT NULL CHECK (source_type IN (
        'product_sku','business_partner','sales_quote','sales_order',
        'goods_receipt','sales_delivery','quality_inspection'
    )),
    source_id           UUID NOT NULL,
    original_name       VARCHAR(255) NOT NULL,
    object_key          TEXT NOT NULL UNIQUE CHECK (
        object_key ~ '^objects/[0-9a-f]{32}$'
    ),
    sha256              CHAR(64) NOT NULL CHECK (sha256 ~ '^[0-9a-f]{64}$'),
    size_bytes          BIGINT NOT NULL CHECK (size_bytes > 0 AND size_bytes <= 26214400),
    mime_type           VARCHAR(100) NOT NULL CHECK (mime_type IN (
        'application/pdf','image/png','image/jpeg','image/webp',
        'application/vnd.openxmlformats-officedocument.spreadsheetml.sheet',
        'text/csv','text/plain'
    )),
    acl_visibility      VARCHAR(16) NOT NULL CHECK (acl_visibility IN ('private','organization','tenant')),
    acl_read_permission VARCHAR(64) NOT NULL CHECK (acl_read_permission IN (
        'master.sku.manage','master.partner.manage','sales.order.manage',
        'inventory.receive','inventory.issue','inventory.view'
    )),
    created_by          UUID NOT NULL,
    created_at          TIMESTAMPTZ NOT NULL,
    FOREIGN KEY (tenant_id, organization_id)
        REFERENCES organizations (tenant_id, id)
);

CREATE INDEX idx_attachments_source
    ON attachments (tenant_id, organization_id, source_type, source_id, created_at, id);
CREATE INDEX idx_attachments_integrity
    ON attachments (tenant_id, id);

CREATE FUNCTION attachments_immutable() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'attachments are immutable and cannot be physically deleted';
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER attachments_no_update_delete
    BEFORE UPDATE OR DELETE ON attachments
    FOR EACH ROW EXECUTE FUNCTION attachments_immutable();
