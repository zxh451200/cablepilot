-- 出库单快照版本：退货修改交付明细时同步推进头版本。
ALTER TABLE sales_deliveries ADD COLUMN version BIGINT NOT NULL DEFAULT 1 CHECK (version >= 1);
