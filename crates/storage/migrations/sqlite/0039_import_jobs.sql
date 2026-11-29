CREATE TABLE IF NOT EXISTS import_jobs (
    id TEXT PRIMARY KEY,
    tenant_id TEXT NOT NULL,
    organization_id TEXT NOT NULL,
    batch_id TEXT NOT NULL,
    target_type TEXT NOT NULL CHECK (target_type IN ('sku')),
    file_name TEXT NOT NULL,
    declared_mime TEXT NOT NULL,
    file_size INTEGER NOT NULL,
    file_sha256 TEXT NOT NULL,
    status TEXT NOT NULL,
    mapping_json TEXT NOT NULL,
    source_headers_json TEXT NOT NULL,
    total_rows INTEGER NOT NULL DEFAULT 0,
    valid_rows INTEGER NOT NULL DEFAULT 0,
    invalid_rows INTEGER NOT NULL DEFAULT 0,
    duplicate_rows INTEGER NOT NULL DEFAULT 0,
    warning_rows INTEGER NOT NULL DEFAULT 0,
    committed_rows INTEGER NOT NULL DEFAULT 0,
    rejected_rows INTEGER NOT NULL DEFAULT 0,
    error_code TEXT,
    error_message TEXT,
    retryable INTEGER NOT NULL DEFAULT 0,
    version INTEGER NOT NULL,
    created_by TEXT NOT NULL,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    file_content BLOB NOT NULL,
    UNIQUE (tenant_id, batch_id)
);

CREATE INDEX IF NOT EXISTS idx_import_jobs_org_status
ON import_jobs (tenant_id, organization_id, status, created_at DESC);

CREATE TABLE IF NOT EXISTS import_rows (
    import_job_id TEXT NOT NULL,
    row_no INTEGER NOT NULL,
    business_key TEXT NOT NULL,
    status TEXT NOT NULL,
    values_json TEXT NOT NULL,
    errors_json TEXT NOT NULL,
    warnings_json TEXT NOT NULL,
    entity_id TEXT,
    PRIMARY KEY (import_job_id, row_no),
    FOREIGN KEY (import_job_id) REFERENCES import_jobs(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_import_rows_job_status
ON import_rows (import_job_id, status, row_no);
