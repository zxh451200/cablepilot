use async_trait::async_trait;
use cablepilot_core::domain::ids::{OrganizationId, TenantId};
use cablepilot_core::services::knowledge::{KnowledgeChunk, KnowledgeDocument, KnowledgeStore};
use cablepilot_core::AppError;
use sqlx::PgPool;

#[derive(Clone)]
pub struct PostgresKnowledgeStore {
    pool: PgPool,
}

impl PostgresKnowledgeStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl KnowledgeStore for PostgresKnowledgeStore {
    async fn upsert_document(
        &self,
        document: KnowledgeDocument,
        chunks: Vec<KnowledgeChunk>,
    ) -> Result<(), AppError> {
        if chunks.iter().any(|chunk| chunk.document_id != document.id) {
            return Err(AppError::Validation("知识切片不属于文档".into()));
        }
        let document_json = serde_json::to_value(&document)
            .map_err(|error| AppError::Storage(format!("知识文档序列化失败：{error}")))?;
        let chunks_json = serde_json::to_value(&chunks)
            .map_err(|error| AppError::Storage(format!("知识切片序列化失败：{error}")))?;
        let mut tx = self.pool.begin().await.map_err(crate::db_err)?;
        sqlx::query("DELETE FROM knowledge_documents WHERE tenant_id = $1 AND organization_id = $2 AND attachment_id = $3 AND source_sha256 = $4 AND version = $5")
            .bind(document.tenant_id)
            .bind(document.organization_id)
            .bind(document.attachment_id)
            .bind(&document.source_sha256)
            .bind(&document.version)
            .execute(&mut *tx)
            .await
            .map_err(crate::db_err)?;
        sqlx::query("INSERT INTO knowledge_documents (id, tenant_id, organization_id, attachment_id, source_sha256, version, document_json, chunks_json, created_at) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)")
            .bind(document.id)
            .bind(document.tenant_id)
            .bind(document.organization_id)
            .bind(document.attachment_id)
            .bind(&document.source_sha256)
            .bind(&document.version)
            .bind(document_json)
            .bind(chunks_json)
            .bind(document.created_at)
            .execute(&mut *tx)
            .await
            .map_err(crate::db_err)?;
        tx.commit().await.map_err(crate::db_err)
    }

    async fn search_candidates(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        limit: usize,
    ) -> Result<Vec<(KnowledgeDocument, Vec<KnowledgeChunk>)>, AppError> {
        let rows = sqlx::query_as::<_, (serde_json::Value, serde_json::Value)>(
            "SELECT document_json, chunks_json FROM knowledge_documents WHERE tenant_id = $1 AND organization_id = $2 ORDER BY created_at DESC, id DESC LIMIT $3",
        )
        .bind(tenant_id)
        .bind(organization_id)
        .bind(limit as i64)
        .fetch_all(&self.pool)
        .await
        .map_err(crate::db_err)?;
        rows.into_iter()
            .map(|(document, chunks)| {
                Ok((
                    serde_json::from_value(document).map_err(crate::invalid_data)?,
                    serde_json::from_value(chunks).map_err(crate::invalid_data)?,
                ))
            })
            .collect()
    }
}
