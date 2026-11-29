-- 物流签收：真实销售出库锚点、冻结快照、追加式轨迹/证据。
-- 数量使用 6 位定点整数；时间保留 RFC3339 TEXT。签收不写库存、应收或交付累计值。

CREATE TABLE shipments (
    id                   BLOB PRIMARY KEY,
    tenant_id            BLOB NOT NULL,
    organization_id      BLOB NOT NULL,
    sales_delivery_id    BLOB NOT NULL REFERENCES sales_deliveries(id),
    warehouse_id         BLOB NOT NULL REFERENCES warehouses(id),
    document_no          TEXT NOT NULL CHECK (length(trim(document_no)) > 0),
    carrier              TEXT NULL,
    tracking_no          TEXT NULL,
    status               TEXT NOT NULL DEFAULT 'draft'
        CHECK (status IN ('draft','in_transit','signed','exception','closed')),
    version              INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    created_by           BLOB NOT NULL,
    created_at           TEXT NOT NULL,
    updated_at           TEXT NOT NULL,
    UNIQUE (tenant_id, organization_id, sales_delivery_id),
    UNIQUE (tenant_id, document_no),
    FOREIGN KEY (tenant_id, organization_id) REFERENCES organizations(tenant_id, id)
);
CREATE INDEX idx_shipments_delivery ON shipments (tenant_id, sales_delivery_id);
CREATE INDEX idx_shipments_created ON shipments (tenant_id, organization_id, created_at DESC, id);

CREATE TABLE shipment_lines (
    id                       BLOB PRIMARY KEY,
    tenant_id                BLOB NOT NULL,
    organization_id          BLOB NOT NULL,
    shipment_id              BLOB NOT NULL REFERENCES shipments(id),
    sales_delivery_line_id   BLOB NOT NULL REFERENCES sales_delivery_lines(id),
    line_no                  INTEGER NOT NULL CHECK (line_no > 0),
    sku_id                   BLOB NOT NULL REFERENCES product_skus(id),
    reel_id                  BLOB NULL REFERENCES cable_reels(id),
    lot_code                 TEXT NULL,
    shipped_qty_e6           INTEGER NOT NULL CHECK (shipped_qty_e6 > 0),
    unit_code                TEXT NOT NULL CHECK (length(trim(unit_code)) > 0),
    version                  INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, shipment_id, line_no),
    UNIQUE (sales_delivery_line_id),
    FOREIGN KEY (tenant_id, organization_id) REFERENCES organizations(tenant_id, id)
);
CREATE INDEX idx_shipment_lines_order ON shipment_lines (tenant_id, shipment_id, line_no);

CREATE TABLE tracking_events (
    id               BLOB PRIMARY KEY,
    tenant_id        BLOB NOT NULL,
    organization_id  BLOB NOT NULL,
    shipment_id      BLOB NOT NULL REFERENCES shipments(id),
    sequence         INTEGER NOT NULL CHECK (sequence > 0),
    event_type       TEXT NOT NULL CHECK (length(trim(event_type)) > 0),
    status           TEXT NOT NULL
        CHECK (status IN ('draft','in_transit','signed','exception','closed')),
    description      TEXT NULL,
    location         TEXT NULL,
    occurred_at      TEXT NOT NULL,
    recorded_by      BLOB NOT NULL,
    recorded_at      TEXT NOT NULL,
    UNIQUE (tenant_id, shipment_id, sequence),
    FOREIGN KEY (tenant_id, organization_id) REFERENCES organizations(tenant_id, id)
);
CREATE INDEX idx_tracking_events_shipment
    ON tracking_events (tenant_id, shipment_id, sequence);

CREATE TABLE delivery_signoffs (
    id               BLOB PRIMARY KEY,
    tenant_id        BLOB NOT NULL,
    organization_id  BLOB NOT NULL,
    shipment_id      BLOB NOT NULL REFERENCES shipments(id),
    receiver_name    TEXT NOT NULL DEFAULT '',
    signed_at        TEXT NULL,
    note             TEXT NULL,
    status           TEXT NOT NULL DEFAULT 'draft' CHECK (status IN ('draft','confirmed')),
    version          INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, shipment_id),
    FOREIGN KEY (tenant_id, organization_id) REFERENCES organizations(tenant_id, id),
    CHECK (status <> 'confirmed' OR (length(trim(receiver_name)) > 0
        AND signed_at IS NOT NULL AND length(trim(signed_at)) > 0))
);

CREATE TABLE signoff_lines (
    id                   BLOB PRIMARY KEY,
    tenant_id            BLOB NOT NULL,
    organization_id      BLOB NOT NULL,
    signoff_id           BLOB NOT NULL REFERENCES delivery_signoffs(id),
    shipment_line_id     BLOB NOT NULL REFERENCES shipment_lines(id),
    signed_qty_e6        INTEGER NOT NULL CHECK (signed_qty_e6 >= 0),
    refused_qty_e6       INTEGER NOT NULL CHECK (refused_qty_e6 >= 0),
    unresolved_qty_e6    INTEGER NOT NULL CHECK (unresolved_qty_e6 >= 0),
    version              INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    UNIQUE (tenant_id, signoff_id, shipment_line_id),
    FOREIGN KEY (tenant_id, organization_id) REFERENCES organizations(tenant_id, id)
);
CREATE INDEX idx_signoff_lines_signoff ON signoff_lines (tenant_id, signoff_id);

CREATE TABLE delivery_exceptions (
    id                   BLOB PRIMARY KEY,
    tenant_id            BLOB NOT NULL,
    organization_id      BLOB NOT NULL,
    shipment_id          BLOB NOT NULL REFERENCES shipments(id),
    signoff_line_id      BLOB NULL REFERENCES signoff_lines(id),
    exception_type       TEXT NOT NULL CHECK (exception_type IN ('shortage','damage','refusal','other')),
    description          TEXT NOT NULL CHECK (length(trim(description)) > 0),
    status               TEXT NOT NULL DEFAULT 'open' CHECK (status IN ('open','resolved')),
    resolution_note      TEXT NULL,
    version              INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    created_by           BLOB NOT NULL,
    created_at           TEXT NOT NULL,
    resolved_by          BLOB NULL,
    resolved_at          TEXT NULL,
    FOREIGN KEY (tenant_id, organization_id) REFERENCES organizations(tenant_id, id),
    CHECK (status <> 'resolved' OR (resolution_note IS NOT NULL
        AND length(trim(resolution_note)) > 0 AND resolved_by IS NOT NULL
        AND resolved_at IS NOT NULL AND length(trim(resolved_at)) > 0))
);
CREATE INDEX idx_delivery_exceptions_shipment ON delivery_exceptions (tenant_id, shipment_id, id);

CREATE TABLE evidence_links (
    id               BLOB PRIMARY KEY,
    tenant_id        BLOB NOT NULL,
    organization_id  BLOB NOT NULL,
    shipment_id      BLOB NOT NULL REFERENCES shipments(id),
    signoff_id       BLOB NULL REFERENCES delivery_signoffs(id),
    exception_id     BLOB NULL REFERENCES delivery_exceptions(id),
    attachment_id    BLOB NOT NULL REFERENCES attachments(id),
    created_by       BLOB NOT NULL,
    created_at       TEXT NOT NULL,
    UNIQUE (tenant_id, signoff_id, attachment_id),
    UNIQUE (tenant_id, exception_id, attachment_id),
    CHECK ((signoff_id IS NOT NULL AND exception_id IS NULL)
        OR (signoff_id IS NULL AND exception_id IS NOT NULL)),
    FOREIGN KEY (tenant_id, organization_id) REFERENCES organizations(tenant_id, id)
);
CREATE INDEX idx_evidence_links_shipment ON evidence_links (tenant_id, shipment_id, created_at, id);

-- 锚点与快照必须来自同一真实交付；数据库也拒绝绕过 repository 的伪造行。
CREATE TRIGGER shipments_validate_anchor
BEFORE INSERT ON shipments
FOR EACH ROW
WHEN NOT EXISTS (
    SELECT 1 FROM sales_deliveries d
    WHERE d.id = NEW.sales_delivery_id AND d.tenant_id = NEW.tenant_id
      AND d.organization_id = NEW.organization_id AND d.warehouse_id = NEW.warehouse_id
)
BEGIN SELECT RAISE(ABORT, 'shipment anchor does not match sales delivery'); END;

CREATE TRIGGER shipments_content_immutable
BEFORE UPDATE OF id, tenant_id, organization_id, sales_delivery_id, warehouse_id,
    document_no, created_by, created_at
ON shipments
BEGIN SELECT RAISE(ABORT, 'shipment anchor and audit fields are immutable'); END;

CREATE TRIGGER shipments_transition_valid
BEFORE UPDATE OF status ON shipments
FOR EACH ROW
WHEN NOT (
    (OLD.status = 'draft' AND NEW.status = 'in_transit') OR
    (OLD.status = 'in_transit' AND NEW.status IN ('signed','exception')) OR
    (OLD.status IN ('signed','exception') AND NEW.status = 'closed')
)
BEGIN SELECT RAISE(ABORT, 'invalid shipment status transition'); END;

CREATE TRIGGER shipments_closed_immutable
BEFORE UPDATE ON shipments
WHEN OLD.status = 'closed'
BEGIN SELECT RAISE(ABORT, 'closed shipment is immutable'); END;

CREATE TRIGGER shipment_lines_validate_source
BEFORE INSERT ON shipment_lines
FOR EACH ROW
WHEN NOT EXISTS (
    SELECT 1 FROM shipments s JOIN sales_delivery_lines d ON d.id = NEW.sales_delivery_line_id
    WHERE s.id = NEW.shipment_id AND s.tenant_id = NEW.tenant_id
      AND s.organization_id = NEW.organization_id AND s.sales_delivery_id = d.delivery_id
      AND d.tenant_id = NEW.tenant_id AND d.line_no = NEW.line_no AND d.sku_id = NEW.sku_id
      AND d.reel_id IS NEW.reel_id AND d.lot_code IS NEW.lot_code
      AND d.delivered_qty_e6 = NEW.shipped_qty_e6
)
BEGIN SELECT RAISE(ABORT, 'shipment line does not freeze its sales delivery line'); END;

CREATE TRIGGER shipment_lines_no_update
BEFORE UPDATE ON shipment_lines
BEGIN SELECT RAISE(ABORT, 'shipment lines are immutable snapshots'); END;
CREATE TRIGGER shipment_lines_no_delete
BEFORE DELETE ON shipment_lines
BEGIN SELECT RAISE(ABORT, 'shipment lines cannot be deleted'); END;

CREATE TRIGGER tracking_events_validate_shipment
BEFORE INSERT ON tracking_events
FOR EACH ROW
WHEN NOT EXISTS (
    SELECT 1 FROM shipments s WHERE s.id = NEW.shipment_id
      AND s.tenant_id = NEW.tenant_id AND s.organization_id = NEW.organization_id
)
BEGIN SELECT RAISE(ABORT, 'tracking event shipment scope mismatch'); END;
CREATE TRIGGER tracking_events_no_update
BEFORE UPDATE ON tracking_events
BEGIN SELECT RAISE(ABORT, 'tracking events are append-only'); END;
CREATE TRIGGER tracking_events_no_delete
BEFORE DELETE ON tracking_events
BEGIN SELECT RAISE(ABORT, 'tracking events are append-only'); END;

CREATE TRIGGER delivery_signoffs_validate_shipment
BEFORE INSERT ON delivery_signoffs
FOR EACH ROW
WHEN NOT EXISTS (
    SELECT 1 FROM shipments s WHERE s.id = NEW.shipment_id
      AND s.tenant_id = NEW.tenant_id AND s.organization_id = NEW.organization_id
)
BEGIN SELECT RAISE(ABORT, 'signoff shipment scope mismatch'); END;

CREATE TRIGGER delivery_signoffs_confirmation_complete
BEFORE UPDATE OF status ON delivery_signoffs
FOR EACH ROW
WHEN NEW.status = 'confirmed' AND (
    (SELECT COUNT(*) FROM signoff_lines WHERE signoff_id = NEW.id)
    <> (SELECT COUNT(*) FROM shipment_lines WHERE shipment_id = NEW.shipment_id)
    OR EXISTS (
        SELECT 1 FROM shipment_lines l WHERE l.shipment_id = NEW.shipment_id
          AND NOT EXISTS (SELECT 1 FROM signoff_lines s
              WHERE s.signoff_id = NEW.id AND s.shipment_line_id = l.id)
    )
)
BEGIN SELECT RAISE(ABORT, 'confirmed signoff must cover every shipment line'); END;

CREATE TRIGGER delivery_signoffs_confirmed_immutable
BEFORE UPDATE ON delivery_signoffs
WHEN OLD.status = 'confirmed'
BEGIN SELECT RAISE(ABORT, 'confirmed signoff is immutable'); END;

CREATE TRIGGER delivery_signoffs_identity_immutable
BEFORE UPDATE OF id, tenant_id, organization_id, shipment_id
ON delivery_signoffs
BEGIN SELECT RAISE(ABORT, 'signoff identity is immutable'); END;

CREATE TRIGGER signoff_lines_validate_quantity
BEFORE INSERT ON signoff_lines
FOR EACH ROW
WHEN NOT EXISTS (
    SELECT 1 FROM delivery_signoffs s JOIN shipment_lines l ON l.id = NEW.shipment_line_id
    WHERE s.id = NEW.signoff_id AND s.tenant_id = NEW.tenant_id
      AND s.organization_id = NEW.organization_id AND l.shipment_id = s.shipment_id
      AND NEW.signed_qty_e6 + NEW.refused_qty_e6 + NEW.unresolved_qty_e6 = l.shipped_qty_e6
)
BEGIN SELECT RAISE(ABORT, 'signoff quantities must exactly equal shipped quantity'); END;

CREATE TRIGGER signoff_lines_validate_update
BEFORE UPDATE ON signoff_lines
FOR EACH ROW
WHEN EXISTS (SELECT 1 FROM delivery_signoffs s WHERE s.id = OLD.signoff_id AND s.status = 'confirmed')
  OR NEW.id IS NOT OLD.id OR NEW.tenant_id IS NOT OLD.tenant_id
  OR NEW.organization_id IS NOT OLD.organization_id OR NEW.signoff_id IS NOT OLD.signoff_id
  OR NEW.shipment_line_id IS NOT OLD.shipment_line_id
  OR NOT EXISTS (
      SELECT 1 FROM shipment_lines l WHERE l.id = NEW.shipment_line_id
        AND NEW.signed_qty_e6 + NEW.refused_qty_e6 + NEW.unresolved_qty_e6 = l.shipped_qty_e6
  )
BEGIN SELECT RAISE(ABORT, 'signoff line update is invalid or confirmed'); END;

CREATE TRIGGER delivery_exceptions_validate_scope
BEFORE INSERT ON delivery_exceptions
FOR EACH ROW
WHEN NOT EXISTS (SELECT 1 FROM shipments s WHERE s.id = NEW.shipment_id
      AND s.tenant_id = NEW.tenant_id AND s.organization_id = NEW.organization_id)
  OR (NEW.signoff_line_id IS NOT NULL AND NOT EXISTS (
      SELECT 1 FROM delivery_signoffs s JOIN signoff_lines l ON l.id = NEW.signoff_line_id
      WHERE s.id = l.signoff_id AND s.shipment_id = NEW.shipment_id
        AND s.tenant_id = NEW.tenant_id AND s.organization_id = NEW.organization_id
  ))
BEGIN SELECT RAISE(ABORT, 'exception shipment or signoff line scope mismatch'); END;

CREATE TRIGGER delivery_exceptions_content_immutable
BEFORE UPDATE OF id, tenant_id, organization_id, shipment_id, signoff_line_id,
    exception_type, description, created_by, created_at
ON delivery_exceptions
BEGIN SELECT RAISE(ABORT, 'exception content is immutable'); END;

CREATE TRIGGER delivery_exceptions_transition_valid
BEFORE UPDATE OF status ON delivery_exceptions
FOR EACH ROW
WHEN NOT (OLD.status = 'open' AND NEW.status = 'resolved')
BEGIN SELECT RAISE(ABORT, 'exception can only transition from open to resolved'); END;

CREATE TRIGGER evidence_links_validate_scope
BEFORE INSERT ON evidence_links
FOR EACH ROW
WHEN NOT EXISTS (SELECT 1 FROM attachments a WHERE a.id = NEW.attachment_id
      AND a.tenant_id = NEW.tenant_id AND a.organization_id = NEW.organization_id)
  OR NOT EXISTS (SELECT 1 FROM shipments s WHERE s.id = NEW.shipment_id
      AND s.tenant_id = NEW.tenant_id AND s.organization_id = NEW.organization_id)
  OR (NEW.signoff_id IS NOT NULL AND NOT EXISTS (
      SELECT 1 FROM delivery_signoffs s WHERE s.id = NEW.signoff_id
        AND s.shipment_id = NEW.shipment_id AND s.tenant_id = NEW.tenant_id
        AND s.organization_id = NEW.organization_id
  ))
  OR (NEW.exception_id IS NOT NULL AND NOT EXISTS (
      SELECT 1 FROM delivery_exceptions e WHERE e.id = NEW.exception_id
        AND e.shipment_id = NEW.shipment_id AND e.tenant_id = NEW.tenant_id
        AND e.organization_id = NEW.organization_id
  ))
BEGIN SELECT RAISE(ABORT, 'evidence link scope mismatch'); END;

CREATE TRIGGER evidence_links_no_update
BEFORE UPDATE ON evidence_links
BEGIN SELECT RAISE(ABORT, 'evidence links are append-only'); END;
CREATE TRIGGER evidence_links_no_delete
BEFORE DELETE ON evidence_links
BEGIN SELECT RAISE(ABORT, 'evidence links are append-only'); END;
