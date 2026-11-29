-- 原生打印任务：投影列用于租户/组织隔离、来源筛选和稳定排序，聚合正文不可变快照随任务保存。

CREATE TABLE print_jobs (
    id              BLOB PRIMARY KEY,
    tenant_id       BLOB NOT NULL REFERENCES tenants(id),
    organization_id BLOB NOT NULL,
    source_type     TEXT NOT NULL CHECK (source_type IN (
        'sales_quote','sales_order','purchase_order','goods_receipt',
        'sales_delivery','quality_inspection','reel'
    )),
    source_id       BLOB NOT NULL,
    source_version  INTEGER NOT NULL CHECK (source_version > 0),
    status          TEXT NOT NULL CHECK (status IN (
        'prepared','rendering','spooled','failed','cancelled'
    )),
    version         INTEGER NOT NULL CHECK (version > 0),
    updated_at      TEXT NOT NULL,
    job_json        TEXT NOT NULL CHECK (json_valid(job_json)),
    FOREIGN KEY (tenant_id, organization_id)
        REFERENCES organizations (tenant_id, id)
);

CREATE INDEX idx_print_jobs_org_source_status
    ON print_jobs (tenant_id, organization_id, source_type, source_id, status);
CREATE INDEX idx_print_jobs_org_updated
    ON print_jobs (tenant_id, organization_id, updated_at DESC, id DESC);
