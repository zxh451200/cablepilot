use async_trait::async_trait;
use cablepilot_core::domain::ids::{OrganizationId, TenantId};
use cablepilot_core::services::knowledge::{KnowledgeChunk, KnowledgeDocument, KnowledgeStore};
use cablepilot_core::AppError;
use sqlx::SqlitePool;

#[derive(Clone)]
pub struct SqliteKnowledgeStore {
    pool: SqlitePool,
}

impl SqliteKnowledgeStore {
    pub fn new(pool: SqlitePool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl KnowledgeStore for SqliteKnowledgeStore {
    async fn upsert_document(
        &self,
        document: KnowledgeDocument,
        chunks: Vec<KnowledgeChunk>,
    ) -> Result<(), AppError> {
        if chunks.iter().any(|chunk| chunk.document_id != document.id) {
            return Err(AppError::Validation("知识切片不属于文档".into()));
        }
        let document_json = serde_json::to_string(&document)
            .map_err(|error| AppError::Storage(format!("知识文档序列化失败：{error}")))?;
        let chunks_json = serde_json::to_string(&chunks)
            .map_err(|error| AppError::Storage(format!("知识切片序列化失败：{error}")))?;
        let mut tx = self.pool.begin().await.map_err(crate::db_err)?;
        // tenant_id / organization_id 是外键列，指向 tenants(id) / organizations(id)，
        // 后两者主键以原生 BLOB UUID 存储。必须绑定原生 Uuid 而非 to_string()，
        // 否则 TEXT 值与 BLOB 主键类型不匹配，触发 FOREIGN KEY constraint failed。
        sqlx::query("DELETE FROM knowledge_documents WHERE tenant_id = ? AND organization_id = ? AND attachment_id = ? AND source_sha256 = ? AND version = ?")
            .bind(document.tenant_id)
            .bind(document.organization_id)
            .bind(document.attachment_id.to_string())
            .bind(&document.source_sha256)
            .bind(&document.version)
            .execute(&mut *tx)
            .await
            .map_err(crate::db_err)?;
        sqlx::query("INSERT INTO knowledge_documents (id, tenant_id, organization_id, attachment_id, source_sha256, version, document_json, chunks_json, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)")
            .bind(document.id.to_string())
            .bind(document.tenant_id)
            .bind(document.organization_id)
            .bind(document.attachment_id.to_string())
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
        let rows = sqlx::query_as::<_, (String, String)>(
            "SELECT document_json, chunks_json FROM knowledge_documents WHERE tenant_id = ? AND organization_id = ? ORDER BY created_at DESC, id DESC LIMIT ?",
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
                    serde_json::from_str(&document).map_err(crate::invalid_data)?,
                    serde_json::from_str(&chunks).map_err(crate::invalid_data)?,
                ))
            })
            .collect()
    }
}
