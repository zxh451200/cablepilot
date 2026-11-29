CREATE UNIQUE INDEX IF NOT EXISTS idx_background_jobs_idempotency
ON background_jobs (
    tenant_id,
    organization_id,
    created_by,
    kind,
    json_extract(input_json, '$.idempotency_key')
)
WHERE json_extract(input_json, '$.idempotency_key') IS NOT NULL;
