-- 一张采购收货单只能形成一笔应付；与收货过账事务配合防止重复入账。
CREATE UNIQUE INDEX uq_finance_receipt_payable
    ON finance_documents (tenant_id, source_document_id)
    WHERE direction = 'payable' AND source_document_type = 'goods_receipt';
