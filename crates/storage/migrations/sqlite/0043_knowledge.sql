CREATE TABLE knowledge_documents (
    id TEXT PRIMARY KEY,
    tenant_id TEXT NOT NULL REFERENCES tenants(id),
    organization_id TEXT NOT NULL REFERENCES organizations(id),
    attachment_id TEXT NOT NULL,
    source_sha256 TEXT NOT NULL,
    version TEXT NOT NULL,
    document_json TEXT NOT NULL,
    chunks_json TEXT NOT NULL,
    created_at TEXT NOT NULL,
    UNIQUE (tenant_id, organization_id, attachment_id, source_sha256, version)
);

CREATE INDEX idx_knowledge_documents_scope
ON knowledge_documents (tenant_id, organization_id, created_at DESC);
