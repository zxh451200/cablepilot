CREATE UNIQUE INDEX IF NOT EXISTS idx_background_jobs_idempotency
ON background_jobs (
    tenant_id,
    organization_id,
    created_by,
    kind,
    (input_json->>'idempotency_key')
)
WHERE input_json->>'idempotency_key' IS NOT NULL;
