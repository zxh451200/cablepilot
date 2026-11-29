use crate::domain::attachment::AttachmentVisibility;
use crate::domain::identity::{permission, AuthContext};
use crate::domain::ids::{new_id, OrganizationId, TenantId, UserId};
use crate::services::attachment::AttachmentService;
use crate::AppError;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::sync::Arc;
use time::OffsetDateTime;
use uuid::Uuid;

pub const MAX_RAG_DOCUMENT_BYTES: usize = 10 * 1024 * 1024;
const MAX_CHUNK_CHARS: usize = 1_200;
const CHUNK_OVERLAP_CHARS: usize = 150;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IndexKnowledgeDocumentCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub actor: AuthContext,
    pub attachment_id: Uuid,
    pub title: String,
    pub version: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnowledgeDocument {
    pub id: Uuid,
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub attachment_id: Uuid,
    pub title: String,
    pub version: String,
    pub source_name: String,
    pub source_sha256: String,
    pub permission: String,
    pub owner_user_id: Option<UserId>,
    pub created_by: UserId,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnowledgeChunk {
    pub document_id: Uuid,
    pub ordinal: usize,
    pub start_char: usize,
    pub end_char: usize,
    pub section: String,
    pub content: String,
    pub content_sha256: String,
    pub embedding: Vec<f32>,
    pub embedding_model: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KnowledgeSearchResult {
    pub attachment_id: Uuid,
    pub document_id: Uuid,
    pub title: String,
    pub version: String,
    pub source_name: String,
    pub source_sha256: String,
    pub section: String,
    pub page_or_paragraph: String,
    pub content: String,
    pub score: f32,
    pub lexical_score: f32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedKnowledgeDocument {
    pub text: String,
    pub page_count: usize,
}

#[derive(Debug, Clone)]
pub struct KnowledgeIndexEntry {
    pub document: KnowledgeDocument,
    pub chunks: Vec<KnowledgeChunk>,
}

#[derive(Clone)]
pub struct KnowledgeBase {
    documents: Arc<dyn KnowledgeStore>,
    attachments: AttachmentService,
    provider: Arc<dyn crate::ai_provider::AiProvider>,
    embedding_model: String,
}

impl KnowledgeBase {
    pub fn new(
        documents: Arc<dyn KnowledgeStore>,
        attachments: AttachmentService,
        provider: Arc<dyn crate::ai_provider::AiProvider>,
        embedding_model: String,
    ) -> Self {
        Self {
            documents,
            attachments,
            provider,
            embedding_model,
        }
    }

    pub async fn index_attachment(
        &self,
        command: IndexKnowledgeDocumentCommand,
    ) -> Result<KnowledgeDocument, AppError> {
        validate_metadata(&command.title, &command.version)?;
        validate_actor(&command.actor, command.tenant_id)?;
        command.actor.require(permission::AI_INVOKE)?;
        let download = self
            .attachments
            .download(
                command.tenant_id,
                command.organization_id,
                command.attachment_id,
                &command.actor,
            )
            .await?;
        if download.bytes.len() > MAX_RAG_DOCUMENT_BYTES {
            return Err(AppError::Validation("知识文档超过 10 MiB 上限".into()));
        }
        let parsed = extract_text(&download.attachment.mime_type, &download.bytes)?;
        if parsed.text.trim().is_empty() {
            return Err(AppError::Validation("知识文档没有可索引文本".into()));
        }
        let mut chunks = chunk_document(
            download.attachment.id,
            &parsed.text,
            &download.attachment.original_name,
        );
        let document = KnowledgeDocument {
            id: new_id(),
            tenant_id: command.tenant_id,
            organization_id: command.organization_id,
            attachment_id: command.attachment_id,
            title: command.title,
            version: command.version,
            source_name: download.attachment.original_name,
            source_sha256: download.attachment.sha256,
            permission: download
                .attachment
                .source_type
                .read_permission()
                .to_string(),
            owner_user_id: (download.attachment.acl.visibility == AttachmentVisibility::Private)
                .then_some(download.attachment.created_by),
            created_by: command.actor.user_id,
            created_at: OffsetDateTime::now_utc(),
        };
        for chunk in &mut chunks {
            chunk.document_id = document.id;
        }
        let mut vectors = Vec::with_capacity(chunks.len());
        for batch in chunks.chunks(128) {
            let embedded = self
                .provider
                .embeddings(
                    &self.embedding_model,
                    &batch
                        .iter()
                        .map(|chunk| chunk.content.clone())
                        .collect::<Vec<_>>(),
                )
                .await?;
            if embedded.vectors.len() != batch.len() {
                return Err(AppError::Storage("Embedding 返回数量不正确".into()));
            }
            vectors.extend(embedded.vectors);
        }
        if vectors.len() != chunks.len() || vectors.iter().any(|vector| vector.is_empty()) {
            return Err(AppError::Storage("Embedding 数量或维度不正确".into()));
        }
        let dimension = vectors[0].len();
        if vectors.iter().any(|vector| {
            vector.len() != dimension || vector.iter().any(|value| !value.is_finite())
        }) {
            return Err(AppError::Storage(
                "Embedding 维度不一致或包含非法数值".into(),
            ));
        }
        for (chunk, embedding) in chunks.iter_mut().zip(vectors) {
            chunk.embedding = normalize(embedding);
            chunk.embedding_model = self.embedding_model.clone();
        }
        self.documents
            .upsert_document(document.clone(), chunks)
            .await?;
        Ok(document)
    }

    pub async fn search(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        actor: &crate::domain::identity::AuthContext,
        query: &str,
        limit: usize,
    ) -> Result<Vec<KnowledgeSearchResult>, AppError> {
        validate_actor(actor, tenant_id)?;
        actor.require(permission::AI_INVOKE)?;
        let query = query.trim();
        if query.is_empty() || query.len() > 4_000 || !(1..=20).contains(&limit) {
            return Err(AppError::Validation(
                "RAG 查询为空或 limit 超出 1～20".into(),
            ));
        }
        let query_vector = self
            .provider
            .embeddings(&self.embedding_model, &[query.to_string()])
            .await?
            .vectors
            .into_iter()
            .next()
            .ok_or_else(|| AppError::Storage("Embedding 查询没有返回向量".into()))?;
        if query_vector.is_empty() || query_vector.iter().any(|value| !value.is_finite()) {
            return Err(AppError::Storage("Embedding 查询向量不合法".into()));
        }
        let query_vector = normalize(query_vector);
        let candidates = self
            .documents
            .search_candidates(tenant_id, organization_id, limit.clamp(50, 200))
            .await?;
        let query_tokens = token_set(query);
        let mut ranked = Vec::new();
        for (document, chunks) in candidates {
            if !actor.can(&document.permission) {
                continue;
            }
            let allowed_attachment = match self
                .attachments
                .get(tenant_id, organization_id, document.attachment_id, actor)
                .await
            {
                Ok(attachment) => {
                    attachment.source_type.read_permission() == document.permission
                        && attachment.organization_id == organization_id
                        && attachment.sha256 == document.source_sha256
                }
                Err(AppError::Forbidden(_) | AppError::NotFound(_)) => false,
                Err(error) => return Err(error),
            };
            if !allowed_attachment {
                continue;
            }
            for chunk in chunks {
                if chunk.embedding.len() != query_vector.len() {
                    continue;
                }
                let chunk_tokens = token_set(&chunk.content);
                let lexical = lexical_score(&query_tokens, &chunk_tokens);
                let semantic = cosine(&query_vector, &chunk.embedding).max(0.0);
                let score = if lexical > 0.0 {
                    0.65 * semantic + 0.35 * lexical
                } else {
                    0.0
                };
                if score > 0.0 {
                    ranked.push(KnowledgeSearchResult {
                        attachment_id: document.attachment_id,
                        document_id: document.id,
                        title: document.title.clone(),
                        version: document.version.clone(),
                        source_name: document.source_name.clone(),
                        source_sha256: document.source_sha256.clone(),
                        section: chunk.section.clone(),
                        page_or_paragraph: format!("chars {}-{}", chunk.start_char, chunk.end_char),
                        content: chunk.content.clone(),
                        score,
                        lexical_score: lexical,
                    });
                }
            }
        }
        ranked.sort_by(|left, right| {
            right
                .score
                .partial_cmp(&left.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| left.document_id.cmp(&right.document_id))
        });
        ranked.truncate(limit);
        Ok(ranked)
    }
}

#[async_trait]
pub trait KnowledgeStore: Send + Sync {
    /// 相同来源哈希和版本必须替换为同一逻辑文档，不能累积重复切片。
    async fn upsert_document(
        &self,
        document: KnowledgeDocument,
        chunks: Vec<KnowledgeChunk>,
    ) -> Result<(), AppError>;
    async fn search_candidates(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        limit: usize,
    ) -> Result<Vec<(KnowledgeDocument, Vec<KnowledgeChunk>)>, AppError>;
}

#[derive(Debug, Default)]
pub struct InMemoryKnowledgeStore {
    state: tokio::sync::RwLock<InMemoryKnowledgeState>,
}

#[derive(Debug, Default)]
struct InMemoryKnowledgeState {
    documents: Vec<KnowledgeDocument>,
    chunks: Vec<KnowledgeChunk>,
}

#[async_trait]
impl KnowledgeStore for InMemoryKnowledgeStore {
    async fn upsert_document(
        &self,
        document: KnowledgeDocument,
        chunks: Vec<KnowledgeChunk>,
    ) -> Result<(), AppError> {
        if chunks.iter().any(|chunk| chunk.document_id != document.id) {
            return Err(AppError::Validation("知识切片不属于文档".into()));
        }
        let mut state = self.state.write().await;
        state
            .documents
            .retain(|existing| !(existing.id == document.id));
        state
            .chunks
            .retain(|chunk| chunk.document_id != document.id);
        state.documents.push(document);
        state.chunks.extend(chunks);
        Ok(())
    }

    async fn search_candidates(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        limit: usize,
    ) -> Result<Vec<(KnowledgeDocument, Vec<KnowledgeChunk>)>, AppError> {
        let state = self.state.read().await;
        Ok(state
            .documents
            .iter()
            .filter(|document| {
                document.tenant_id == tenant_id && document.organization_id == organization_id
            })
            .take(limit)
            .map(|document| {
                (
                    document.clone(),
                    state
                        .chunks
                        .iter()
                        .filter(|chunk| chunk.document_id == document.id)
                        .cloned()
                        .collect(),
                )
            })
            .collect())
    }
}

fn validate_metadata(title: &str, version: &str) -> Result<(), AppError> {
    if title.trim().is_empty()
        || title.len() > 200
        || version.trim().is_empty()
        || version.len() > 64
    {
        return Err(AppError::Validation("知识文档标题或版本不正确".into()));
    }
    Ok(())
}

fn validate_actor(
    actor: &crate::domain::identity::AuthContext,
    tenant_id: TenantId,
) -> Result<(), AppError> {
    if actor.tenant_id != tenant_id {
        return Err(AppError::Forbidden("会话租户与请求租户不一致".into()));
    }
    Ok(())
}

pub(crate) fn chunk_document(
    attachment_id: Uuid,
    text: &str,
    source_name: &str,
) -> Vec<KnowledgeChunk> {
    let mut chunks = Vec::new();
    let mut start = 0;
    let mut section = source_name.to_string();
    for relative in paragraph_boundaries(text) {
        let candidate_section = text[start..relative]
            .lines()
            .filter_map(|line| {
                let line = line.trim();
                (line.len() <= 100
                    && (line.starts_with('#')
                        || (line.starts_with('第')
                            && (line.contains('章')
                                || line.contains('节')
                                || line.contains('篇')))
                        || line.bytes().enumerate().any(|(index, byte)| {
                            index > 0
                                && byte == b' '
                                && line[..index].chars().all(|c| {
                                    c.is_ascii_digit() || matches!(c, '.' | '、' | '）' | ')')
                                })
                        })))
                .then_some(line.trim_start_matches('#').trim().to_string())
            })
            .next_back();
        if let Some(candidate_section) = candidate_section {
            section = candidate_section;
        }
        let content = text[start..relative].trim();
        if !content.is_empty() {
            push_chunks(attachment_id, &mut chunks, text, start, relative, &section);
        }
        start = relative;
    }
    if start < text.len() {
        push_chunks(
            attachment_id,
            &mut chunks,
            text,
            start,
            text.len(),
            &section,
        );
    }
    chunks
}

fn paragraph_boundaries(text: &str) -> Vec<usize> {
    let mut boundaries = Vec::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        offset += line.len();
        if line.trim().is_empty() {
            boundaries.push(offset);
        }
    }
    if boundaries.last().copied().unwrap_or(0) < text.len() {
        boundaries.push(text.len());
    }
    boundaries
}

fn push_chunks(
    attachment_id: Uuid,
    chunks: &mut Vec<KnowledgeChunk>,
    text: &str,
    start: usize,
    end: usize,
    section: &str,
) {
    let mut cursor = start;
    while cursor < end {
        let remaining = &text[cursor..end];
        let mut chunk_end = remaining
            .char_indices()
            .nth(MAX_CHUNK_CHARS)
            .map(|(offset, _)| cursor + offset)
            .unwrap_or(end);
        if chunk_end < end {
            if let Some(relative) = text[cursor..chunk_end]
                .char_indices()
                .rev()
                .find(|(_, character)| matches!(character, '。' | '；' | '\n' | '.' | ' '))
                .map(|(offset, character)| offset + character.len_utf8())
            {
                if relative >= MAX_CHUNK_CHARS / 2 {
                    chunk_end = cursor + relative;
                }
            }
        }
        let content = text[cursor..chunk_end].trim();
        if !content.is_empty() {
            let content_start =
                cursor + text[cursor..chunk_end].len() - text[cursor..chunk_end].trim_start().len();
            let content_end = content_start + content.len();
            chunks.push(KnowledgeChunk {
                document_id: Uuid::nil(),
                ordinal: chunks.len(),
                start_char: content_start,
                end_char: content_end,
                section: section.to_string(),
                content: content.to_string(),
                content_sha256: hex::encode(Sha256::digest(content.as_bytes())),
                embedding: Vec::new(),
                embedding_model: String::new(),
            });
        }
        if chunk_end >= end {
            break;
        }
        let overlap_target = chunk_end.saturating_sub(CHUNK_OVERLAP_CHARS);
        let overlap_start = text[cursor..chunk_end]
            .char_indices()
            .rev()
            .find_map(|(offset, _)| {
                let absolute = cursor + offset;
                (absolute <= overlap_target && absolute > cursor).then_some(absolute)
            })
            .unwrap_or(cursor);
        cursor = overlap_start.min(end);
    }
    for (ordinal, chunk) in chunks.iter_mut().enumerate() {
        chunk.document_id = attachment_id;
        chunk.ordinal = ordinal;
    }
}

pub(crate) fn extract_text(mime: &str, bytes: &[u8]) -> Result<ParsedKnowledgeDocument, AppError> {
    match mime {
        "text/plain" | "text/csv" => {
            let text = std::str::from_utf8(bytes)
                .map_err(|_| AppError::Validation("知识文本不是有效 UTF-8".into()))?;
            Ok(ParsedKnowledgeDocument {
                text: text.to_string(),
                page_count: 1,
            })
        }
        "application/pdf" => parse_pdf_text(bytes),
        _ => Err(AppError::Validation(
            "首版 RAG 仅支持 PDF、TXT 和 CSV".into(),
        )),
    }
}

fn parse_pdf_text(bytes: &[u8]) -> Result<ParsedKnowledgeDocument, AppError> {
    let document = lopdf::Document::load_mem(bytes)
        .map_err(|error| AppError::Validation(format!("PDF 解析失败：{error}")))?;
    if document.is_encrypted() {
        return Err(AppError::Validation("暂不支持加密 PDF".into()));
    }
    let mut pages = Vec::new();
    for page_id in document.get_pages().into_keys() {
        let text = document
            .extract_text(&[page_id])
            .map_err(|error| AppError::Validation(format!("PDF 文本提取失败：{error}")))?;
        pages.push(text);
    }
    let page_count = pages.len();
    Ok(ParsedKnowledgeDocument {
        text: pages.join("\n\n"),
        page_count,
    })
}

fn normalize(mut vector: Vec<f32>) -> Vec<f32> {
    let norm = vector.iter().map(|value| value * value).sum::<f32>().sqrt();
    if norm > 0.0 {
        for value in &mut vector {
            *value /= norm;
        }
    }
    vector
}

fn cosine(left: &[f32], right: &[f32]) -> f32 {
    left.iter().zip(right).map(|(a, b)| a * b).sum()
}

fn token_set(input: &str) -> BTreeSet<String> {
    crate::ai_provider::tokenize(input).into_iter().collect()
}

fn lexical_score(query: &BTreeSet<String>, content: &BTreeSet<String>) -> f32 {
    if query.is_empty() {
        return 0.0;
    }
    let matches = query.intersection(content).count() as f32;
    matches / query.len() as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chunks_retain_source_offsets_and_overlap() {
        let text = "# 产品规格\n\n".to_string()
            + &"额定电压 10kV，长度 100 米。".repeat(180)
            + "\n\n第二章\n\n检测必须合格。";
        let chunks = chunk_document(Uuid::nil(), &text, "spec.pdf");
        assert!(chunks.len() >= 3);
        assert_eq!(chunks[0].section, "产品规格");
        assert_eq!(chunks.last().unwrap().section, "第二章");
        for chunk in &chunks {
            assert_eq!(&text[chunk.start_char..chunk.end_char], chunk.content);
        }
        let body = "额定电压 10kV，长度 100 米。".repeat(180);
        let mut body_chunks = Vec::new();
        push_chunks(
            Uuid::nil(),
            &mut body_chunks,
            &body,
            0,
            body.len(),
            "产品规格",
        );
        assert!(body_chunks.len() > 1);
        assert!(body_chunks
            .windows(2)
            .all(|pair| pair[0].end_char > pair[1].start_char));
    }

    #[test]
    fn lexical_ranking_requires_query_evidence() {
        let query = token_set("电缆 10kV");
        assert_eq!(lexical_score(&query, &token_set("10kV 电缆 规格")), 1.0);
        assert_eq!(lexical_score(&query, &token_set("完全无关")), 0.0);
        assert_eq!(lexical_score(&BTreeSet::new(), &query), 0.0);
    }
}
