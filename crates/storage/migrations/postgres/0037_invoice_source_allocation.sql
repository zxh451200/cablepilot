-- 来源占用按金额而非整单互斥；提交时的来源行锁负责防止并发超额。

DROP TRIGGER IF EXISTS invoice_request_sources_active_unique ON invoice_request_sources;
DROP FUNCTION IF EXISTS invoice_sources_active_unique();
