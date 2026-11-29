//! 附件用例：校验后暂存、原子发布、元数据/审计/Outbox 同事务、权限下载和哈希核对。

use crate::domain::attachment::{
    validate_attachment_file, Attachment, AttachmentObjectKey, AttachmentSourceType,
    AttachmentVisibility,
};
use crate::domain::identity::AuthContext;
use crate::domain::ids::{new_id, OrganizationId, TenantId, UserId};
use crate::repository::{AuditEvent, Database, IdempotencyClaim, OutboxEvent, Transaction};
use crate::AppError;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use time::OffsetDateTime;

/// 对象存储只接受服务端生成的不可构造任意路径的键。
#[async_trait]
pub trait AttachmentObjectStore: Send + Sync {
    /// create-new 写入；已存在必须冲突且不得删除原对象；部分写入由实现清理。
    async fn write_staged(&self, key: &AttachmentObjectKey, bytes: &[u8]) -> Result<(), AppError>;
    /// 原子发布且不得替换已有对象。成功后暂存键不再存在。
    async fn publish(
        &self,
        staged_key: &AttachmentObjectKey,
        object_key: &AttachmentObjectKey,
    ) -> Result<(), AppError>;
    async fn read(&self, object_key: &AttachmentObjectKey) -> Result<Vec<u8>, AppError>;
    /// 只清理本次上传的暂存对象；没有删除已发布对象的接口。
    async fn delete_staged(&self, key: &AttachmentObjectKey) -> Result<(), AppError>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UploadAttachmentCommand {
    pub tenant_id: TenantId,
    pub organization_id: OrganizationId,
    pub source_type: AttachmentSourceType,
    pub source_id: uuid::Uuid,
    pub original_name: String,
    pub declared_mime: String,
    pub visibility: AttachmentVisibility,
    pub idempotency_key: String,
    pub actor: AuthContext,
    pub content: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachmentDownload {
    pub attachment: Attachment,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentHashVerification {
    pub attachment_id: uuid::Uuid,
    pub expected_sha256: String,
    pub actual_sha256: String,
    pub matches: bool,
}

#[derive(Clone)]
pub struct AttachmentService {
    db: Arc<dyn Database>,
    objects: Arc<dyn AttachmentObjectStore>,
}

impl AttachmentService {
    pub fn new(
        db: Arc<dyn Database>,
        objects: Arc<dyn AttachmentObjectStore>,
    ) -> AttachmentService {
        Self { db, objects }
    }

    /// 上传。相同幂等键和内容返回原附件；同键不同内容冲突。对象键每次由服务端生成。
    pub async fn upload(&self, command: UploadAttachmentCommand) -> Result<Attachment, AppError> {
        validate_actor(&command.actor, command.tenant_id)?;
        command
            .actor
            .require(command.source_type.write_permission())?;
        let file = validate_attachment_file(
            &command.original_name,
            &command.declared_mime,
            &command.content,
        )
        .map_err(AppError::Domain)?;
        require_idempotency_key(&command.idempotency_key)?;
        let request_hash = hash_json(&(
            "attachment.upload",
            command.tenant_id,
            command.organization_id,
            command.source_type,
            command.source_id,
            &command.original_name,
            &command.declared_mime,
            command.visibility,
            command.actor.user_id,
            &file.sha256,
            file.size_bytes,
        ))?;
        let staged_key = AttachmentObjectKey::staging();
        let result = async {
            let mut tx = self.db.begin().await?;
            let replay = match tx
                .claim_idempotency(command.tenant_id, &command.idempotency_key, &request_hash)
                .await?
            {
                IdempotencyClaim::New => None,
                IdempotencyClaim::Replay(json) => Some(
                    serde_json::from_str(&json)
                        .map_err(|e| AppError::Storage(format!("附件幂等结果无法解析：{e}")))?,
                ),
            };
            if let Some(attachment) = replay {
                // 重放也不能在对象已丢失/损坏时返回成功；不得为此重新上传覆盖原对象。
                self.verify_published(&attachment).await?;
                tx.commit().await?;
                return Ok(Some(attachment));
            }
            if !tx
                .attachment_source_exists(
                    command.tenant_id,
                    command.organization_id,
                    command.source_type,
                    command.source_id,
                )
                .await?
            {
                return Err(AppError::NotFound(format!(
                    "{} {}",
                    command.source_type.as_code(),
                    command.source_id
                )));
            }

            let object_key = AttachmentObjectKey::object();
            let now = OffsetDateTime::now_utc();
            let attachment = Attachment::new(
                command.tenant_id,
                command.organization_id,
                command.source_type,
                command.source_id,
                file,
                object_key.clone(),
                command.visibility,
                command.actor.user_id,
                now,
            );
            tx.insert_attachment(&attachment).await?;
            append_event(
                &mut tx,
                &attachment,
                command.actor.user_id,
                "attachment.uploaded",
                serde_json::json!({
                    "attachment_id": attachment.id,
                    "source_type": attachment.source_type.as_code(),
                    "source_id": attachment.source_id,
                    "original_name": attachment.original_name,
                    "sha256": attachment.sha256,
                    "size_bytes": attachment.size_bytes,
                    "mime_type": attachment.mime_type,
                    "acl": attachment.acl,
                }),
                now,
            )
            .await?;
            save_replay(
                &mut tx,
                command.tenant_id,
                &command.idempotency_key,
                &attachment,
            )
            .await?;
            // 数据库写入全部成功后才接触对象存储；任一步失败都会回滚元数据、审计和幂等 claim。
            // write_staged 实现必须自行清理本次写入产生的部分对象；冲突时不得删除原对象。
            self.objects
                .write_staged(&staged_key, &command.content)
                .await?;
            // create-new 语义禁止覆盖。发布成功后校验对象确实可读且哈希正确，再提交数据库。
            self.objects.publish(&staged_key, &object_key).await?;
            self.verify_published(&attachment).await?;
            // 对象存储与数据库没有分布式事务：此处若提交失败会留下不可寻址的孤儿对象。
            // 不得为清理它删除 objects 键，重试会使用新的服务端对象键。
            tx.commit().await?;
            Ok(Some(attachment))
        }
        .await;

        match result {
            Ok(Some(attachment)) => Ok(attachment),
            Ok(None) => Err(AppError::Storage("附件上传未返回结果".into())),
            Err(error) => {
                // 无论幂等冲突、来源缺失还是数据库回滚，都只清理本次暂存键。
                let _ = self.objects.delete_staged(&staged_key).await;
                Err(error)
            }
        }
    }

    async fn verify_published(&self, attachment: &Attachment) -> Result<(), AppError> {
        if !attachment.object_key.is_object() {
            return Err(AppError::Storage("附件元数据引用了非发布对象".into()));
        }
        let bytes = self.objects.read(&attachment.object_key).await?;
        verify_content(attachment, &bytes)
    }

    /// 列表和元数据读取均带 tenant + organization + source 约束，并按 ACL 再过滤。
    pub async fn list(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        source_type: AttachmentSourceType,
        source_id: uuid::Uuid,
        actor: &AuthContext,
    ) -> Result<Vec<Attachment>, AppError> {
        validate_actor(actor, tenant_id)?;
        actor.require(source_type.read_permission())?;
        let attachments = self
            .db
            .list_attachments(tenant_id, organization_id, source_type, source_id)
            .await?;
        Ok(attachments
            .into_iter()
            .filter(|attachment| {
                actor.can(&attachment.acl.read_permission)
                    && can_read(attachment, organization_id, actor)
            })
            .collect())
    }

    pub async fn get(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        attachment_id: uuid::Uuid,
        actor: &AuthContext,
    ) -> Result<Attachment, AppError> {
        validate_actor(actor, tenant_id)?;
        let attachment = self
            .db
            .get_attachment(tenant_id, organization_id, attachment_id)
            .await?
            .ok_or_else(|| AppError::NotFound(format!("附件 {attachment_id}")))?;
        authorize_read(&attachment, organization_id, actor)?;
        Ok(attachment)
    }

    /// 权限检查后读取对象，并同时验证大小和 SHA-256；损坏对象绝不返回字节。
    pub async fn download(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        attachment_id: uuid::Uuid,
        actor: &AuthContext,
    ) -> Result<AttachmentDownload, AppError> {
        let attachment = self
            .get(tenant_id, organization_id, attachment_id, actor)
            .await?;
        if !attachment.object_key.is_object() {
            return Err(AppError::Storage("附件元数据引用了非发布对象".into()));
        }
        let bytes = self.objects.read(&attachment.object_key).await?;
        verify_content(&attachment, &bytes)?;
        let mut tx = self.db.begin().await?;
        append_event(
            &mut tx,
            &attachment,
            actor.user_id,
            "attachment.downloaded",
            serde_json::json!({
                "attachment_id": attachment.id,
                "source_type": attachment.source_type.as_code(),
                "source_id": attachment.source_id,
                "sha256": attachment.sha256,
            }),
            OffsetDateTime::now_utc(),
        )
        .await?;
        tx.commit().await?;
        Ok(AttachmentDownload { attachment, bytes })
    }

    /// Solo → Business 迁移对账入口：只返回哈希结果，不返回文件字节。
    /// expected_sha256 为源端快照值；不传时仅核对当前元数据哈希。
    pub async fn verify_hash(
        &self,
        tenant_id: TenantId,
        organization_id: OrganizationId,
        attachment_id: uuid::Uuid,
        expected_sha256: Option<&str>,
        actor: &AuthContext,
    ) -> Result<AttachmentHashVerification, AppError> {
        let attachment = self
            .get(tenant_id, organization_id, attachment_id, actor)
            .await?;
        if let Some(expected) = expected_sha256 {
            validate_sha256(expected)?;
        }
        if !attachment.object_key.is_object() {
            return Err(AppError::Storage("附件元数据引用了非发布对象".into()));
        }
        let bytes = self.objects.read(&attachment.object_key).await?;
        let actual_sha256 = hex::encode(Sha256::digest(&bytes));
        let expected = expected_sha256.unwrap_or(&attachment.sha256).to_string();
        let matches = bytes.len() as u64 == attachment.size_bytes
            && actual_sha256 == attachment.sha256
            && actual_sha256 == expected;
        let result = AttachmentHashVerification {
            attachment_id: attachment.id,
            expected_sha256: expected,
            actual_sha256: actual_sha256.clone(),
            matches,
        };
        let mut tx = self.db.begin().await?;
        append_event(
            &mut tx,
            &attachment,
            actor.user_id,
            "attachment.hash_verified",
            serde_json::json!({
                "attachment_id": attachment.id,
                "expected_sha256": result.expected_sha256,
                "actual_sha256": actual_sha256,
                "matches": matches,
            }),
            OffsetDateTime::now_utc(),
        )
        .await?;
        tx.commit().await?;
        Ok(result)
    }
}

fn validate_actor(actor: &AuthContext, tenant_id: TenantId) -> Result<(), AppError> {
    if actor.tenant_id != tenant_id {
        return Err(AppError::Forbidden("会话租户与请求租户不一致".into()));
    }
    Ok(())
}

fn authorize_read(
    attachment: &Attachment,
    organization_id: OrganizationId,
    actor: &AuthContext,
) -> Result<(), AppError> {
    actor.require(attachment.source_type.read_permission())?;
    actor.require(&attachment.acl.read_permission)?;
    if can_read(attachment, organization_id, actor) {
        Ok(())
    } else {
        Err(AppError::Forbidden(
            "附件不在当前操作者的 ACL 范围内".into(),
        ))
    }
}

fn can_read(attachment: &Attachment, organization_id: OrganizationId, actor: &AuthContext) -> bool {
    match attachment.acl.visibility {
        AttachmentVisibility::Private => attachment.created_by == actor.user_id,
        AttachmentVisibility::Organization => attachment.organization_id == organization_id,
        AttachmentVisibility::Tenant => true,
    }
}

fn verify_content(attachment: &Attachment, bytes: &[u8]) -> Result<(), AppError> {
    if bytes.len() as u64 != attachment.size_bytes
        || hex::encode(Sha256::digest(bytes)) != attachment.sha256
    {
        return Err(AppError::Validation(
            "附件对象大小或 SHA-256 与元数据不匹配".into(),
        ));
    }
    Ok(())
}

fn require_idempotency_key(key: &str) -> Result<(), AppError> {
    if key.trim().is_empty() || key.len() > 200 {
        return Err(AppError::Validation("附件幂等键必须为 1～200 字符".into()));
    }
    Ok(())
}

fn validate_sha256(hash: &str) -> Result<(), AppError> {
    if hash.len() != 64 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(AppError::Validation(
            "expected_sha256 必须为 SHA-256 十六进制值".into(),
        ));
    }
    if hash.bytes().any(|byte| byte.is_ascii_uppercase()) {
        return Err(AppError::Validation(
            "expected_sha256 必须使用小写十六进制".into(),
        ));
    }
    Ok(())
}

fn hash_json<T: Serialize>(value: &T) -> Result<String, AppError> {
    let bytes = serde_json::to_vec(value).map_err(|e| AppError::Validation(e.to_string()))?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

async fn save_replay(
    tx: &mut Box<dyn Transaction>,
    tenant_id: TenantId,
    key: &str,
    attachment: &Attachment,
) -> Result<(), AppError> {
    let response = serde_json::to_string(attachment)
        .map_err(|e| AppError::Storage(format!("附件幂等响应无法序列化：{e}")))?;
    tx.save_idempotency_response(tenant_id, key, &response)
        .await
}

#[allow(clippy::too_many_arguments)]
async fn append_event(
    tx: &mut Box<dyn Transaction>,
    attachment: &Attachment,
    actor: UserId,
    action: &str,
    detail: serde_json::Value,
    now: OffsetDateTime,
) -> Result<(), AppError> {
    tx.append_audit(&AuditEvent {
        id: new_id(),
        tenant_id: attachment.tenant_id,
        actor_user_id: Some(actor),
        action: action.into(),
        target_type: "attachment".into(),
        target_id: attachment.id,
        detail: detail.clone(),
        occurred_at: now,
    })
    .await?;
    tx.append_outbox(&OutboxEvent {
        id: new_id(),
        tenant_id: attachment.tenant_id,
        event_type: action.into(),
        payload: detail,
        created_at: now,
    })
    .await
}
