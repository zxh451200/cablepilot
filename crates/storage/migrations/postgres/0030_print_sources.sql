-- 首发打印来源扩展，同时保留既有打印任务与不可变快照。

ALTER TABLE print_jobs DROP CONSTRAINT print_jobs_source_type_check;
ALTER TABLE print_jobs ADD CONSTRAINT print_jobs_source_type_check CHECK (source_type IN (
    'sales_quote','sales_order','purchase_order','goods_receipt',
    'sales_delivery','quality_inspection','reel','transfer_order',
    'stock_count','partner_statement'
));
