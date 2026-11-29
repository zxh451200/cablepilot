-- 首发打印来源扩展；SQLite 不支持直接修改 CHECK 约束，需保留任务正文并重建表。

CREATE TABLE print_jobs_new (
    id              BLOB PRIMARY KEY,
    tenant_id       BLOB NOT NULL REFERENCES tenants(id),
    organization_id BLOB NOT NULL,
    source_type     TEXT NOT NULL CHECK (source_type IN (
        'sales_quote','sales_order','purchase_order','goods_receipt',
        'sales_delivery','quality_inspection','reel','transfer_order',
        'stock_count','partner_statement'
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

INSERT INTO print_jobs_new (
    id, tenant_id, organization_id, source_type, source_id, source_version,
    status, version, updated_at, job_json
)
SELECT
    id, tenant_id, organization_id, source_type, source_id, source_version,
    status, version, updated_at, job_json
FROM print_jobs;

DROP TABLE print_jobs;
ALTER TABLE print_jobs_new RENAME TO print_jobs;

CREATE INDEX idx_print_jobs_org_source_status
    ON print_jobs (tenant_id, organization_id, source_type, source_id, status);
CREATE INDEX idx_print_jobs_org_updated
    ON print_jobs (tenant_id, organization_id, updated_at DESC, id DESC);
