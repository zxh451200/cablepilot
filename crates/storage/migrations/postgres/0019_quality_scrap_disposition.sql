-- 报废审批必须持久化实物处理方式；历史报废记录标记为其他，保留原审批原因。
ALTER TABLE quality_inspections ADD COLUMN scrap_disposition VARCHAR(32) NULL
    CHECK (scrap_disposition IN ('cut_and_destroyed','returned_to_supplier','recycled','other'));

UPDATE quality_inspections
SET scrap_disposition = 'other'
WHERE status = 'scrapped' AND scrap_disposition IS NULL;

INSERT INTO role_permissions (role_id, permission)
SELECT id, 'quality.inspection.approve' FROM roles WHERE role_code = 'manager'
ON CONFLICT (role_id, permission) DO NOTHING;
