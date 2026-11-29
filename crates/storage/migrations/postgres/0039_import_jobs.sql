CREATE TABLE IF NOT EXISTS import_jobs (
    id UUID PRIMARY KEY,
    tenant_id UUID NOT NULL,
    organization_id UUID NOT NULL,
    batch_id UUID NOT NULL,
    target_type TEXT NOT NULL CHECK (target_type IN ('sku')),
    file_name TEXT NOT NULL,
    declared_mime TEXT NOT NULL,
    file_size BIGINT NOT NULL,
    file_sha256 TEXT NOT NULL,
    status TEXT NOT NULL,
    mapping_json JSONB NOT NULL,
    source_headers_json JSONB NOT NULL,
    total_rows INTEGER NOT NULL DEFAULT 0,
    valid_rows INTEGER NOT NULL DEFAULT 0,
    invalid_rows INTEGER NOT NULL DEFAULT 0,
    duplicate_rows INTEGER NOT NULL DEFAULT 0,
    warning_rows INTEGER NOT NULL DEFAULT 0,
    committed_rows INTEGER NOT NULL DEFAULT 0,
    rejected_rows INTEGER NOT NULL DEFAULT 0,
    error_code TEXT,
    error_message TEXT,
    retryable BOOLEAN NOT NULL DEFAULT FALSE,
    version BIGINT NOT NULL,
    created_by UUID NOT NULL,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL,
    file_content BYTEA NOT NULL,
    UNIQUE (tenant_id, batch_id)
);

CREATE INDEX IF NOT EXISTS idx_import_jobs_org_status
ON import_jobs (tenant_id, organization_id, status, created_at DESC);

CREATE TABLE IF NOT EXISTS import_rows (
    import_job_id UUID NOT NULL,
    row_no INTEGER NOT NULL,
    business_key TEXT NOT NULL,
    status TEXT NOT NULL,
    values_json JSONB NOT NULL,
    errors_json JSONB NOT NULL,
    warnings_json JSONB NOT NULL,
    entity_id UUID,
    PRIMARY KEY (import_job_id, row_no),
    FOREIGN KEY (import_job_id) REFERENCES import_jobs(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_import_rows_job_status
ON import_rows (import_job_id, status, row_no);
