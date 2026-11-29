ALTER TABLE outbox_events ADD COLUMN IF NOT EXISTS aggregate_type TEXT;
ALTER TABLE outbox_events ADD COLUMN IF NOT EXISTS aggregate_id UUID;
ALTER TABLE outbox_events ADD COLUMN IF NOT EXISTS event_version BIGINT NOT NULL DEFAULT 1;
ALTER TABLE outbox_events ADD COLUMN IF NOT EXISTS occurred_at TIMESTAMPTZ;
ALTER TABLE outbox_events ADD COLUMN IF NOT EXISTS attempt_count BIGINT NOT NULL DEFAULT 0;
ALTER TABLE outbox_events ADD COLUMN IF NOT EXISTS next_attempt_at TIMESTAMPTZ;
ALTER TABLE outbox_events ADD COLUMN IF NOT EXISTS last_error TEXT;
ALTER TABLE outbox_events ADD COLUMN IF NOT EXISTS dead_lettered_at TIMESTAMPTZ;
ALTER TABLE outbox_events ADD COLUMN IF NOT EXISTS lease_token UUID;
ALTER TABLE outbox_events ADD COLUMN IF NOT EXISTS lease_until TIMESTAMPTZ;

UPDATE outbox_events SET occurred_at = created_at WHERE occurred_at IS NULL;

CREATE INDEX IF NOT EXISTS idx_outbox_pending
ON outbox_events (tenant_id, event_type, next_attempt_at, created_at)
WHERE published_at IS NULL;

CREATE INDEX IF NOT EXISTS idx_outbox_lease
ON outbox_events (lease_until)
WHERE published_at IS NULL AND lease_token IS NOT NULL;

CREATE TABLE IF NOT EXISTS background_jobs (
    id UUID PRIMARY KEY,
    tenant_id UUID NOT NULL,
    organization_id UUID NOT NULL,
    kind TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('queued', 'running', 'cancel_requested', 'waiting_input', 'succeeded', 'failed', 'cancelled')),
    input_json JSONB NOT NULL,
    progress_json JSONB NOT NULL,
    result_json JSONB NOT NULL,
    error_code TEXT,
    error_message TEXT,
    created_by UUID NOT NULL,
    version BIGINT NOT NULL,
    attempts BIGINT NOT NULL DEFAULT 0,
    max_attempts BIGINT NOT NULL DEFAULT 5 CHECK (max_attempts BETWEEN 1 AND 20),
    next_run_at TIMESTAMPTZ,
    timeout_seconds BIGINT NOT NULL DEFAULT 300 CHECK (timeout_seconds BETWEEN 1 AND 86400),
    timeout_at TIMESTAMPTZ,
    cancel_requested BOOLEAN NOT NULL DEFAULT FALSE,
    lease_token UUID,
    lease_until TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL,
    started_at TIMESTAMPTZ,
    finished_at TIMESTAMPTZ
);

CREATE INDEX IF NOT EXISTS idx_background_jobs_org_status
ON background_jobs (tenant_id, organization_id, status, created_at DESC);

CREATE INDEX IF NOT EXISTS idx_background_jobs_claim
ON background_jobs (tenant_id, kind, status, next_run_at, created_at);

CREATE INDEX IF NOT EXISTS idx_background_jobs_lease
ON background_jobs (lease_until)
WHERE status IN ('running', 'cancel_requested') AND lease_token IS NOT NULL;
