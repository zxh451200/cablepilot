CREATE TABLE opening_stock_batches (
    id UUID PRIMARY KEY,
    tenant_id UUID NOT NULL REFERENCES tenants(id),
    organization_id UUID NOT NULL REFERENCES organizations(id),
    file_name TEXT NOT NULL,
    file_sha256 TEXT NOT NULL,
    idempotency_key TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('draft', 'approved', 'posted', 'cancelled')),
    reason TEXT NOT NULL,
    created_by UUID NOT NULL,
    approved_by UUID,
    version BIGINT NOT NULL,
    total_rows BIGINT NOT NULL DEFAULT 0,
    valid_rows BIGINT NOT NULL DEFAULT 0,
    invalid_rows BIGINT NOT NULL DEFAULT 0,
    total_reels BIGINT NOT NULL DEFAULT 0,
    total_length NUMERIC(24, 6) NOT NULL DEFAULT 0,
    total_quantity NUMERIC(24, 6) NOT NULL DEFAULT 0,
    total_cost NUMERIC(24, 6) NOT NULL DEFAULT 0,
    created_at TIMESTAMPTZ NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL,
    posted_at TIMESTAMPTZ
);

CREATE UNIQUE INDEX idx_opening_stock_idempotency
ON opening_stock_batches (tenant_id, organization_id, idempotency_key);
CREATE UNIQUE INDEX idx_opening_stock_posted_file
ON opening_stock_batches (tenant_id, organization_id, file_sha256)
WHERE status = 'posted';
CREATE INDEX idx_opening_stock_org_status
ON opening_stock_batches (tenant_id, organization_id, status, created_at DESC);

CREATE TABLE opening_stock_lines (
    batch_id UUID NOT NULL REFERENCES opening_stock_batches(id) ON DELETE CASCADE,
    row_no BIGINT NOT NULL,
    sku_id UUID REFERENCES product_skus(id),
    warehouse_id UUID REFERENCES warehouses(id),
    location_id UUID REFERENCES warehouse_locations(id),
    reel_id UUID REFERENCES cable_reels(id),
    reel_code TEXT,
    lot_code TEXT,
    quantity NUMERIC(24, 6) NOT NULL,
    cost_value NUMERIC(24, 6) NOT NULL,
    quality_status TEXT NOT NULL CHECK (quality_status IN ('pending', 'released', 'quarantined', 'rejected')),
    status TEXT NOT NULL CHECK (status IN ('valid', 'invalid')),
    errors_json JSONB NOT NULL DEFAULT '[]'::jsonb,
    PRIMARY KEY (batch_id, row_no)
);

CREATE INDEX idx_opening_stock_lines_sku
ON opening_stock_lines (batch_id, sku_id);
