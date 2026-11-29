//! 本地附件对象存储（Solo）。Business 可后续替换为 S3/兼容对象存储适配器。

use async_trait::async_trait;
use cablepilot_core::domain::attachment::AttachmentObjectKey;
use cablepilot_core::services::attachment::AttachmentObjectStore;
use cablepilot_core::AppError;
use std::path::PathBuf;
use tokio::fs::{self, OpenOptions};
use tokio::io::AsyncWriteExt;

#[derive(Clone)]
pub struct FileSystemAttachmentStore {
    root: PathBuf,
}

impl FileSystemAttachmentStore {
    /// root 是应用数据目录，不是安装目录；对象键由服务端生成。
    pub async fn new(root: impl Into<PathBuf>) -> Result<Self, AppError> {
        let root = root.into();
        fs::create_dir_all(root.join("staging"))
            .await
            .map_err(storage_error)?;
        fs::create_dir_all(root.join("objects"))
            .await
            .map_err(storage_error)?;
        Ok(Self { root })
    }

    fn path_for(&self, key: &AttachmentObjectKey) -> Result<PathBuf, AppError> {
        // 重新解析并仅保留规范 UUID，绝不把原始键直接 join 到文件系统。
        let parsed = AttachmentObjectKey::from_stored(key.as_str())
            .map_err(|e| AppError::Storage(format!("非服务端附件对象键：{e}")))?;
        let (kind, id) = parsed
            .as_str()
            .split_once('/')
            .ok_or_else(|| AppError::Storage("附件对象键缺少层级".into()))?;
        Ok(self.root.join(kind).join(id))
    }
}

#[async_trait]
impl AttachmentObjectStore for FileSystemAttachmentStore {
    async fn write_staged(&self, key: &AttachmentObjectKey, bytes: &[u8]) -> Result<(), AppError> {
        if !key.is_staging() {
            return Err(AppError::Validation("暂存写入只能使用 staging 键".into()));
        }
        let path = self.path_for(key)?;
        let mut created = false;
        let result = async {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&path)
                .await
                .map_err(|e| {
                    if e.kind() == std::io::ErrorKind::AlreadyExists {
                        AppError::Conflict("附件暂存对象已存在，禁止覆盖".into())
                    } else {
                        storage_error(e)
                    }
                })?;
            created = true;
            file.write_all(bytes).await.map_err(storage_error)?;
            file.sync_all().await.map_err(storage_error)?;
            Ok(())
        }
        .await;
        if created && result.is_err() {
            let _ = fs::remove_file(path).await;
        }
        result
    }

    async fn publish(
        &self,
        staged_key: &AttachmentObjectKey,
        object_key: &AttachmentObjectKey,
    ) -> Result<(), AppError> {
        if !staged_key.is_staging() || !object_key.is_object() {
            return Err(AppError::Validation(
                "发布键必须是 staging → objects".into(),
            ));
        }
        let staged = self.path_for(staged_key)?;
        let object = self.path_for(object_key)?;
        // hard_link 是 create-new 语义：Unix/Windows 均不会替换已有目标。
        fs::hard_link(&staged, &object).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::AlreadyExists {
                AppError::Conflict("附件对象已存在，禁止覆盖".into())
            } else {
                storage_error(e)
            }
        })?;
        if let Err(error) = fs::remove_file(&staged).await {
            return Err(storage_error(error));
        }
        Ok(())
    }

    async fn read(&self, object_key: &AttachmentObjectKey) -> Result<Vec<u8>, AppError> {
        if !object_key.is_object() {
            return Err(AppError::Validation("只能读取已发布对象".into()));
        }
        let path = self.path_for(object_key)?;
        fs::read(path).await.map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                AppError::NotFound("附件对象不存在".into())
            } else {
                storage_error(error)
            }
        })
    }

    async fn delete_staged(&self, key: &AttachmentObjectKey) -> Result<(), AppError> {
        if !key.is_staging() {
            return Err(AppError::Validation("只能清理 staging 键".into()));
        }
        let path = self.path_for(key)?;
        match fs::remove_file(path).await {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(storage_error(error)),
        }
    }
}

fn storage_error(error: std::io::Error) -> AppError {
    AppError::Storage(format!("附件对象存储错误：{error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn staging_is_create_new_and_publish_never_overwrites() {
        let dir = tempfile::tempdir().unwrap();
        let store = FileSystemAttachmentStore::new(dir.path().join("attachments"))
            .await
            .unwrap();
        let staged =
            AttachmentObjectKey::from_stored(&format!("staging/{}", uuid::Uuid::new_v4().simple()))
                .unwrap();
        let object =
            AttachmentObjectKey::from_stored(&format!("objects/{}", uuid::Uuid::new_v4().simple()))
                .unwrap();
        store.write_staged(&staged, b"one").await.unwrap();
        assert!(store.write_staged(&staged, b"replacement").await.is_err());
        assert_eq!(store.read(&object).await.unwrap_err().code(), "NOT_FOUND");
        store.publish(&staged, &object).await.unwrap();
        assert_eq!(store.read(&object).await.unwrap(), b"one");
        assert!(store.delete_staged(&object).await.is_err());
        assert_eq!(store.read(&object).await.unwrap(), b"one");
        let second =
            AttachmentObjectKey::from_stored(&format!("staging/{}", uuid::Uuid::new_v4().simple()))
                .unwrap();
        store.write_staged(&second, b"two").await.unwrap();
        assert!(matches!(
            store.publish(&second, &object).await,
            Err(AppError::Conflict(_))
        ));
        assert_eq!(store.read(&object).await.unwrap(), b"one");
        assert!(store.path_for(&second).unwrap().exists());
        store.delete_staged(&second).await.unwrap();
        assert!(AttachmentObjectKey::from_stored("objects/../../secret").is_err());
    }
}
