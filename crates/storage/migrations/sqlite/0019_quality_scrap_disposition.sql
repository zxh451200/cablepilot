-- 报废审批必须持久化实物处理方式；历史报废记录标记为其他，保留原审批原因。
ALTER TABLE quality_inspections ADD COLUMN scrap_disposition TEXT NULL
    CHECK (scrap_disposition IN ('cut_and_destroyed','returned_to_supplier','recycled','other'));

UPDATE quality_inspections
SET scrap_disposition = 'other'
WHERE status = 'scrapped' AND scrap_disposition IS NULL;

INSERT OR IGNORE INTO role_permissions (role_id, permission)
SELECT id, 'quality.inspection.approve' FROM roles WHERE role_code = 'manager';
