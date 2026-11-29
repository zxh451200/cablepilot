-- 销售出库履约：计划 -> 拣货 -> 独立复核 -> 原子过账。
-- 与 SQLite 0021 保持同一业务契约；领域时间戳保留原始 RFC3339 文本。

CREATE TABLE fulfillment_plans (
    id                   UUID PRIMARY KEY,
    tenant_id            UUID NOT NULL REFERENCES tenants(id),
    organization_id      UUID NOT NULL REFERENCES organizations(id),
    sales_order_id       UUID NOT NULL REFERENCES sales_orders(id),
    customer_id          UUID NOT NULL REFERENCES business_partners(id),
    warehouse_id         UUID NOT NULL REFERENCES warehouses(id),
    document_no          TEXT NOT NULL,
    status               TEXT NOT NULL DEFAULT 'draft'
        CHECK (status IN ('draft','allocated','completed','cancelled')),
    allocation_rule      TEXT NOT NULL CHECK (length(btrim(allocation_rule)) > 0),
    algorithm_version    TEXT NOT NULL CHECK (length(btrim(algorithm_version)) > 0),
    created_by           UUID NOT NULL,
    created_at           TEXT NOT NULL,
    updated_at           TEXT NOT NULL,
    allocated_at         TEXT NULL,
    completed_at         TEXT NULL,
    cancelled_at         TEXT NULL,
    cancellation_reason  TEXT NULL,
    version              BIGINT NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, document_no),
    CHECK (
        (status = 'allocated' AND allocated_at IS NOT NULL)
        OR (status = 'completed' AND allocated_at IS NOT NULL AND completed_at IS NOT NULL)
        OR (status = 'cancelled' AND cancelled_at IS NOT NULL
            AND cancellation_reason IS NOT NULL AND length(btrim(cancellation_reason)) > 0)
        OR status = 'draft'
    )
);
CREATE UNIQUE INDEX uq_fulfillment_plan_active_order
    ON fulfillment_plans (tenant_id, sales_order_id)
    WHERE status IN ('draft', 'allocated');
CREATE INDEX idx_fulfillment_plans_order
    ON fulfillment_plans (tenant_id, sales_order_id, created_at, id);

CREATE TABLE fulfillment_plan_lines (
    id                       UUID PRIMARY KEY,
    tenant_id                UUID NOT NULL REFERENCES tenants(id),
    organization_id          UUID NOT NULL REFERENCES organizations(id),
    plan_id                  UUID NOT NULL REFERENCES fulfillment_plans(id),
    line_no                  INTEGER NOT NULL CHECK (line_no > 0),
    sales_order_line_id      UUID NOT NULL REFERENCES sales_order_lines(id),
    reservation_id           UUID NOT NULL REFERENCES stock_reservations(id),
    sku_id                   UUID NOT NULL REFERENCES product_skus(id),
    warehouse_id             UUID NOT NULL REFERENCES warehouses(id),
    reel_id                  UUID NULL REFERENCES cable_reels(id),
    lot_code                 VARCHAR(100) NULL,
    location_code            VARCHAR(100) NULL,
    sku_code_snapshot       TEXT NOT NULL,
    unit_code                TEXT NOT NULL,
    planned_qty              NUMERIC(24,6) NOT NULL CHECK (planned_qty > 0),
    tolerance                NUMERIC(24,6) NOT NULL DEFAULT 0 CHECK (tolerance >= 0),
    version                  BIGINT NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, plan_id, line_no),
    UNIQUE (tenant_id, reservation_id)
);
CREATE INDEX idx_fulfillment_plan_lines_order
    ON fulfillment_plan_lines (tenant_id, sales_order_line_id);

CREATE TABLE picking_tasks (
    id                       UUID PRIMARY KEY,
    tenant_id                UUID NOT NULL REFERENCES tenants(id),
    organization_id          UUID NOT NULL REFERENCES organizations(id),
    plan_id                  UUID NOT NULL REFERENCES fulfillment_plans(id),
    plan_line_id             UUID NOT NULL REFERENCES fulfillment_plan_lines(id),
    status                   TEXT NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending','picking','picked','review_pending','approved','posted')),
    assigned_to              UUID NOT NULL,
    picked_by                UUID NULL,
    actual_qty               NUMERIC(24,6) NULL CHECK (actual_qty > 0),
    carrier                  TEXT NULL,
    tracking_no              TEXT NULL,
    review_snapshot_id       UUID NULL,
    reviewed_by              UUID NULL,
    reviewed_at              TEXT NULL,
    review_rejection_reason  TEXT NULL,
    created_at               TEXT NOT NULL,
    started_at               TEXT NULL,
    picked_at                TEXT NULL,
    posted_at                TEXT NULL,
    version                  BIGINT NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, plan_line_id),
    CHECK (reviewed_by IS NULL OR picked_by IS NULL OR reviewed_by <> picked_by),
    CHECK (status <> 'posted' OR posted_at IS NOT NULL)
);
CREATE INDEX idx_picking_tasks_plan ON picking_tasks (tenant_id, plan_id, id);

CREATE TABLE fulfillment_review_snapshots (
    id                       UUID PRIMARY KEY,
    tenant_id                UUID NOT NULL REFERENCES tenants(id),
    organization_id          UUID NOT NULL REFERENCES organizations(id),
    plan_id                  UUID NOT NULL REFERENCES fulfillment_plans(id),
    plan_line_id             UUID NOT NULL REFERENCES fulfillment_plan_lines(id),
    task_id                  UUID NOT NULL REFERENCES picking_tasks(id),
    revision                 BIGINT NOT NULL CHECK (revision >= 1),
    status                   TEXT NOT NULL
        CHECK (status IN ('pending','approved','rejected','invalidated')),
    plan_version             BIGINT NOT NULL CHECK (plan_version >= 1),
    plan_line_version        BIGINT NOT NULL CHECK (plan_line_version >= 1),
    task_version             BIGINT NOT NULL CHECK (task_version >= 1),
    actual_qty               NUMERIC(24,6) NOT NULL CHECK (actual_qty > 0),
    sales_order_id           UUID NOT NULL REFERENCES sales_orders(id),
    sales_order_line_id      UUID NOT NULL REFERENCES sales_order_lines(id),
    customer_id              UUID NOT NULL REFERENCES business_partners(id),
    document_no              TEXT NOT NULL,
    warehouse_id             UUID NOT NULL REFERENCES warehouses(id),
    sku_id                   UUID NOT NULL REFERENCES product_skus(id),
    reel_id                  UUID NULL REFERENCES cable_reels(id),
    lot_code                 VARCHAR(100) NULL,
    location_code            VARCHAR(100) NULL,
    planned_qty              NUMERIC(24,6) NOT NULL CHECK (planned_qty > 0),
    tolerance                NUMERIC(24,6) NOT NULL CHECK (tolerance >= 0),
    picked_by                UUID NULL,
    carrier                  TEXT NULL,
    tracking_no              TEXT NULL,
    captured_at              TEXT NOT NULL,
    reviewed_by              UUID NULL,
    reviewed_at              TEXT NULL,
    invalidated_at           TEXT NULL,
    invalidation_reason      TEXT NULL,
    UNIQUE (tenant_id, task_id, revision),
    CHECK (reviewed_by IS NULL OR picked_by IS NULL OR reviewed_by <> picked_by),
    CHECK (
        (status = 'pending' AND reviewed_at IS NULL)
        OR status = 'invalidated'
        OR (status IN ('approved','rejected') AND reviewed_by IS NOT NULL AND reviewed_at IS NOT NULL)
    )
);
CREATE INDEX idx_fulfillment_review_history
    ON fulfillment_review_snapshots (tenant_id, plan_id, task_id, revision);
ALTER TABLE picking_tasks
    ADD CONSTRAINT picking_tasks_review_snapshot_fk
    FOREIGN KEY (review_snapshot_id) REFERENCES fulfillment_review_snapshots(id);

CREATE TABLE pick_scan_events (
    id                       UUID PRIMARY KEY,
    tenant_id                UUID NOT NULL REFERENCES tenants(id),
    task_id                  UUID NOT NULL REFERENCES picking_tasks(id),
    scan_key                 VARCHAR(200) NOT NULL CHECK (length(btrim(scan_key)) > 0),
    content_json             JSONB NOT NULL,
    scanned_by               UUID NOT NULL,
    scanned_at               TEXT NOT NULL,
    result                   TEXT NOT NULL CHECK (result IN ('matched','mismatch')),
    mismatch                 TEXT NULL
        CHECK (mismatch IN ('wrong_sku','wrong_warehouse','wrong_reel','wrong_location','quantity_mismatch')),
    UNIQUE (tenant_id, scan_key),
    CHECK ((result = 'matched' AND mismatch IS NULL) OR (result = 'mismatch' AND mismatch IS NOT NULL))
);
CREATE INDEX idx_pick_scan_events_task ON pick_scan_events (tenant_id, task_id, scanned_at, id);

CREATE TABLE fulfillment_delivery_lines (
    id                       UUID PRIMARY KEY,
    tenant_id                UUID NOT NULL REFERENCES tenants(id),
    organization_id          UUID NOT NULL REFERENCES organizations(id),
    plan_id                  UUID NOT NULL REFERENCES fulfillment_plans(id),
    plan_line_id             UUID NOT NULL REFERENCES fulfillment_plan_lines(id),
    task_id                  UUID NOT NULL REFERENCES picking_tasks(id),
    sales_order_id           UUID NOT NULL REFERENCES sales_orders(id),
    sales_order_line_id      UUID NOT NULL REFERENCES sales_order_lines(id),
    sales_delivery_id        UUID NOT NULL REFERENCES sales_deliveries(id),
    sales_delivery_line_id   UUID NOT NULL REFERENCES sales_delivery_lines(id),
    line_no                  INTEGER NOT NULL CHECK (line_no > 0),
    sku_id                   UUID NOT NULL REFERENCES product_skus(id),
    warehouse_id             UUID NOT NULL REFERENCES warehouses(id),
    reel_id                  UUID NULL REFERENCES cable_reels(id),
    lot_code                 VARCHAR(100) NULL,
    unit_code                TEXT NOT NULL,
    delivered_qty            NUMERIC(24,6) NOT NULL CHECK (delivered_qty > 0),
    posted_at                TEXT NOT NULL,
    version                  BIGINT NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, plan_line_id),
    UNIQUE (tenant_id, task_id),
    UNIQUE (sales_delivery_line_id)
);
CREATE INDEX idx_fulfillment_delivery_order
    ON fulfillment_delivery_lines (tenant_id, sales_order_id, line_no);

CREATE FUNCTION fulfillment_scan_events_append_only() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'pick scan events are append-only';
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER pick_scan_events_append_only
    BEFORE UPDATE OR DELETE ON pick_scan_events
    FOR EACH ROW EXECUTE FUNCTION fulfillment_scan_events_append_only();

CREATE FUNCTION fulfillment_delivery_lines_append_only() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'fulfillment delivery lines are append-only';
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER fulfillment_delivery_lines_append_only
    BEFORE UPDATE OR DELETE ON fulfillment_delivery_lines
    FOR EACH ROW EXECUTE FUNCTION fulfillment_delivery_lines_append_only();

CREATE FUNCTION fulfillment_review_content_immutable() RETURNS trigger AS $$
BEGIN
    IF to_jsonb(OLD) - ARRAY[
        'status','reviewed_by','reviewed_at','invalidated_at','invalidation_reason'
    ] IS DISTINCT FROM to_jsonb(NEW) - ARRAY[
        'status','reviewed_by','reviewed_at','invalidated_at','invalidation_reason'
    ] THEN
        RAISE EXCEPTION 'review snapshot content is immutable';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER fulfillment_review_content_immutable
    BEFORE UPDATE ON fulfillment_review_snapshots
    FOR EACH ROW EXECUTE FUNCTION fulfillment_review_content_immutable();

CREATE FUNCTION fulfillment_review_snapshots_no_delete() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'review snapshots are append-only history';
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER fulfillment_review_snapshots_no_delete
    BEFORE DELETE ON fulfillment_review_snapshots
    FOR EACH ROW EXECUTE FUNCTION fulfillment_review_snapshots_no_delete();
