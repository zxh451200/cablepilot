CREATE TABLE knowledge_documents (
    id UUID PRIMARY KEY,
    tenant_id UUID NOT NULL REFERENCES tenants(id),
    organization_id UUID NOT NULL REFERENCES organizations(id),
    attachment_id UUID NOT NULL,
    source_sha256 TEXT NOT NULL,
    version TEXT NOT NULL,
    document_json JSONB NOT NULL,
    chunks_json JSONB NOT NULL,
    created_at TIMESTAMPTZ NOT NULL,
    UNIQUE (tenant_id, organization_id, attachment_id, source_sha256, version)
);

CREATE INDEX idx_knowledge_documents_scope
ON knowledge_documents (tenant_id, organization_id, created_at DESC);
