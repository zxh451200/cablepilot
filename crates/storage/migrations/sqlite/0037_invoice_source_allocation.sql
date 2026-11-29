-- 来源占用按金额而非整单互斥；提交时的来源校验和事务锁负责防止超额。

DROP TRIGGER IF EXISTS invoice_request_sources_active_unique;
