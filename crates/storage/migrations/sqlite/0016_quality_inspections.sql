-- 盘号质量检查与审批处置（规格 3.8、3.11）。
-- 提交与审批分离；同一盘最多一条待审批检查，终态记录保留完整审批证据。

CREATE TABLE quality_inspections (
    id                   BLOB PRIMARY KEY,
    tenant_id            BLOB NOT NULL REFERENCES tenants(id),
    organization_id      BLOB NOT NULL REFERENCES organizations(id),
    reel_id              BLOB NOT NULL REFERENCES cable_reels(id),
    status               TEXT NOT NULL CHECK (status IN ('pending_approval','released','scrapped','rejected')),
    reason               TEXT NOT NULL CHECK (length(trim(reason)) > 0),
    submitted_by         BLOB NOT NULL,
    submitted_at         TEXT NOT NULL,
    decision_reason      TEXT NULL,
    approved_by          BLOB NULL,
    decided_at           TEXT NULL,
    version              INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
    CHECK (
        (status = 'pending_approval' AND approved_by IS NULL AND decision_reason IS NULL AND decided_at IS NULL)
        OR
        (status <> 'pending_approval' AND approved_by IS NOT NULL AND decision_reason IS NOT NULL
         AND length(trim(decision_reason)) > 0 AND decided_at IS NOT NULL AND approved_by <> submitted_by)
    )
);

CREATE UNIQUE INDEX uq_quality_inspections_pending_reel
    ON quality_inspections (tenant_id, reel_id)
    WHERE status = 'pending_approval';
CREATE INDEX idx_quality_inspections_history
    ON quality_inspections (tenant_id, reel_id, submitted_at, id);
