//! Solo 自动备份、手动 ZIP 备份和恢复。
//!
//! SQLite 快照与附件对象树作为同一份账套备份：数据库快照、对象复制和 manifest
//! 校验全部成功后才算完成。所有复制、压缩和解压都在后台执行器中运行。

use crate::config::{self, AutoBackupConfig, BackupFrequency, DEFAULT_BACKUP_RETENTION};
use cablepilot_core::domain::attachment::AttachmentObjectKey;
use cablepilot_core::domain::deployment::DeploymentMode;
use cablepilot_storage::SqliteDatabase;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::future::Future;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};
use time::format_description::well_known::Rfc3339;
use time::macros::format_description;
use time::OffsetDateTime;
use tokio::runtime::Handle;
use uuid::Uuid;
use zip::write::FileOptions;
use zip::CompressionMethod;
use zip::ZipWriter;

pub(crate) const CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);
const BACKUP_PREFIX: &str = "cablepilot-auto-";
const BACKUP_SUFFIX: &str = ".db";
const BACKUP_MANIFEST: &str = "manifest.json";
const ZIP_DATABASE: &str = "database.db";
const ZIP_EXTENSION: &str = "cablepilotbak";
const MANIFEST_SCHEMA: u32 = 1;
const FALLBACK_RETENTION: usize = DEFAULT_BACKUP_RETENTION as usize;
const MAX_ZIP_ENTRIES: usize = 100_000;
const MAX_ZIP_UNCOMPRESSED_BYTES: u64 = 20 * 1024 * 1024 * 1024;

#[derive(Debug, Default)]
pub(crate) struct AutoBackupState {
    pub(crate) last_success: Option<SystemTime>,
    pub(crate) error: Option<String>,
}

impl AutoBackupState {
    pub(crate) fn apply(&mut self, check: BackupCheck) {
        if let Some(last_success) = check.last_success {
            self.last_success = Some(last_success);
        }
        self.error = check.error;
    }

    pub(crate) fn last_success_text(&self) -> String {
        let Some(timestamp) = self.last_success else {
            return "尚无自动备份记录".to_string();
        };
        let format = format_description!("[year]-[month]-[day] [hour]:[minute]:[second]");
        OffsetDateTime::from(timestamp)
            .format(&format)
            .map(|text| format!("{text}（UTC）"))
            .unwrap_or_else(|_| "已备份（时间格式不可用）".to_string())
    }
}

#[derive(Debug, Default)]
pub(crate) struct BackupCheck {
    pub(crate) last_success: Option<SystemTime>,
    pub(crate) error: Option<String>,
}

#[derive(Debug)]
struct BackupFile {
    name: String,
    modified: SystemTime,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BackupManifest {
    schema: u32,
    database_name: String,
    object_count: usize,
    created_at: String,
}

impl BackupManifest {
    fn new(database_name: impl Into<String>, object_count: usize, created_at: SystemTime) -> Self {
        let created_at = OffsetDateTime::from(created_at)
            .format(&Rfc3339)
            .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string());
        Self {
            schema: MANIFEST_SCHEMA,
            database_name: database_name.into(),
            object_count,
            created_at,
        }
    }

    fn validate(&self, expected_database: &str) -> Result<(), String> {
        if self.schema != MANIFEST_SCHEMA {
            return Err(format!(
                "不支持的备份 manifest schema：{}（预期 {MANIFEST_SCHEMA}）",
                self.schema
            ));
        }
        if self.database_name != expected_database {
            return Err(format!(
                "备份 manifest 的数据库名不匹配：{}（预期 {expected_database}）",
                self.database_name
            ));
        }
        OffsetDateTime::parse(&self.created_at, &Rfc3339)
            .map_err(|error| format!("备份 manifest 创建时间无效：{error}"))?;
        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct RestoreReport {
    pub(crate) attachment_count: usize,
    pub(crate) warning: Option<String>,
}

/// 每个调度周期先确认当前仍是启用了自动备份的 Solo 模式。
pub(crate) async fn check_scheduled_backup(runtime: Handle) -> BackupCheck {
    let Some(local) = config::load() else {
        return BackupCheck::default();
    };
    if local.mode != DeploymentMode::Solo {
        return BackupCheck::default();
    }
    let settings = config::auto_backup_config();
    check_and_backup(runtime, settings, config::database_path()).await
}

async fn check_and_backup(
    runtime: Handle,
    settings: AutoBackupConfig,
    database: PathBuf,
) -> BackupCheck {
    let files = match owned_backups(&settings.directory) {
        Ok(files) => files,
        Err(error) => {
            return BackupCheck {
                error: Some(format!("扫描自动备份失败：{error}")),
                ..BackupCheck::default()
            };
        }
    };
    let last_success = files.first().map(|file| file.modified);
    if !settings.enabled {
        return BackupCheck {
            last_success,
            ..BackupCheck::default()
        };
    }

    let now = SystemTime::now();
    if !is_due(last_success, now, settings.frequency) {
        return BackupCheck {
            last_success,
            ..BackupCheck::default()
        };
    }
    if !database.is_file() {
        return BackupCheck {
            last_success,
            error: Some(format!(
                "自动备份失败：数据库文件不存在：{}",
                database.display()
            )),
        };
    }
    if let Err(error) = fs::create_dir_all(&settings.directory) {
        return BackupCheck {
            last_success,
            error: Some(format!("自动备份失败：创建备份目录失败：{error}")),
        };
    }

    let target = match unused_backup_target(&settings.directory, now) {
        Ok(target) => target,
        Err(error) => {
            return BackupCheck {
                last_success,
                error: Some(format!("自动备份失败：{error}")),
            };
        }
    };
    let snapshot_database = database.clone();
    // SQLx 0.8 的 backup future 在当前工具链下不满足 Send。blocking 池只接收
    // 普通同步闭包，局部运行时负责驱动快照，从而不要求该 future 跨线程发送。
    let backup_result = runtime
        .spawn_blocking(move || create_auto_backup(snapshot_database, target, now))
        .await;
    let backup_result = match backup_result {
        Ok(result) => result,
        Err(error) => Err(format!("快照线程异常退出：{error}")),
    };
    if let Err(error) = backup_result {
        return BackupCheck {
            last_success,
            error: Some(format!("自动备份失败：{error}")),
        };
    }

    let completed_at = SystemTime::now();
    let retention = usize::try_from(settings.retention).unwrap_or(FALLBACK_RETENTION);
    let retention = if retention == 0 {
        FALLBACK_RETENTION
    } else {
        retention
    };
    if let Err(error) = prune_backups(&settings.directory, retention) {
        return BackupCheck {
            last_success: Some(completed_at),
            error: Some(format!("自动备份已创建，但清理旧备份失败：{error}")),
        };
    }
    BackupCheck {
        last_success: Some(completed_at),
        error: None,
    }
}

fn create_auto_backup(database: PathBuf, target: PathBuf, now: SystemTime) -> Result<(), String> {
    ensure_new_target_pair(&target)?;
    let source_attachments = config::attachments_path_for(&database);
    let target_attachments = config::attachments_path_for(&target);
    let mut created = CreatedPair::for_target(target.clone());

    snapshot_to_new(&database, &target)?;
    created.database = true;
    fs::create_dir(&target_attachments).map_err(|error| {
        format!(
            "创建附件备份目录失败：{}：{error}",
            target_attachments.display()
        )
    })?;
    created.attachments = true;
    let copied_count = copy_attachment_contents(&target, &source_attachments, &target_attachments)?;
    let object_count = run_local_runtime(validate_attachment_objects(
        &target,
        &target_attachments,
        Some(copied_count),
    ))?;
    let database_name = target
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| "自动备份数据库文件名无效".to_string())?;
    write_manifest(
        &target_attachments.join(BACKUP_MANIFEST),
        &BackupManifest::new(database_name, object_count, now),
    )?;
    created.disarm();
    Ok(())
}

/// 手动备份在后台生成用户另存的 `.cablepilotbak` ZIP。
pub(crate) async fn create_manual_backup(source: PathBuf, target: PathBuf) -> Result<(), String> {
    tokio::task::spawn_blocking(move || create_manual_backup_blocking(&source, &target))
        .await
        .map_err(|error| format!("备份线程异常退出：{error}"))?
}

fn create_manual_backup_blocking(source: &Path, target: &Path) -> Result<(), String> {
    if target
        .extension()
        .and_then(OsStr::to_str)
        .map(|value| value.eq_ignore_ascii_case(ZIP_EXTENSION))
        != Some(true)
    {
        return Err(format!("手动备份文件必须使用 .{ZIP_EXTENSION} 扩展名"));
    }
    if !source.is_file() {
        return Err(format!("账套数据库不存在：{}", source.display()));
    }
    ensure_path_absent(target, "备份文件")?;
    let parent = target
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !parent.is_dir() {
        return Err(format!("备份目标目录不存在：{}", parent.display()));
    }

    let temporary = TemporaryDirectory::new("cablepilot-zip-backup")?;
    let snapshot = temporary.path.join(ZIP_DATABASE);
    let attachments = temporary.path.join("attachments");
    snapshot_to_new(source, &snapshot)?;
    fs::create_dir(&attachments).map_err(|error| format!("创建临时附件目录失败：{error}"))?;
    let copied_count = copy_attachment_contents(
        &snapshot,
        &config::attachments_path_for(source),
        &attachments,
    )?;
    let object_count = run_local_runtime(validate_attachment_objects(
        &snapshot,
        &attachments,
        Some(copied_count),
    ))?;
    write_manifest(
        &temporary.path.join(BACKUP_MANIFEST),
        &BackupManifest::new(ZIP_DATABASE, object_count, SystemTime::now()),
    )?;

    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)
        .map_err(|error| format!("创建备份文件失败：{}：{error}", target.display()))?;
    let mut created_file = CreatedFile::new(target.to_path_buf());
    let mut zip = ZipWriter::new(output);
    add_file_to_zip(
        &mut zip,
        BACKUP_MANIFEST,
        &temporary.path.join(BACKUP_MANIFEST),
    )?;
    add_file_to_zip(&mut zip, ZIP_DATABASE, &snapshot)?;
    add_directory_to_zip(&mut zip, "attachments")?;
    add_tree_to_zip(&mut zip, "attachments", &attachments)?;
    output = zip
        .finish()
        .map_err(|error| format!("完成 ZIP 压缩失败：{error}"))?;
    output
        .sync_all()
        .map_err(|error| format!("刷新备份文件失败：{error}"))?;
    drop(output);
    created_file.disarm();
    Ok(())
}

/// 恢复在后台解压并校验，然后通过现有 `restore_from` 另存新账套。
pub(crate) async fn restore_backup(
    source: PathBuf,
    target: PathBuf,
) -> Result<RestoreReport, String> {
    tokio::task::spawn_blocking(move || restore_backup_blocking(&source, &target))
        .await
        .map_err(|error| format!("恢复线程异常退出：{error}"))?
}

fn restore_backup_blocking(source: &Path, target: &Path) -> Result<RestoreReport, String> {
    if !source.is_file() {
        return Err(format!("备份文件不存在：{}", source.display()));
    }
    ensure_new_target_pair(target)?;
    let is_zip = source
        .extension()
        .and_then(OsStr::to_str)
        .is_some_and(|value| value.eq_ignore_ascii_case(ZIP_EXTENSION));
    if is_zip {
        let temporary = TemporaryDirectory::new("cablepilot-zip-restore")?;
        extract_zip_safely(source, &temporary.path)?;
        let manifest = read_manifest(&temporary.path.join(BACKUP_MANIFEST))?;
        manifest.validate(ZIP_DATABASE)?;
        let snapshot = temporary.path.join(ZIP_DATABASE);
        let attachments = temporary.path.join("attachments");
        if !snapshot.is_file() {
            return Err("ZIP 缺少 database.db".to_string());
        }
        if !attachments.is_dir() {
            return Err("ZIP 缺少 attachments 对象目录".to_string());
        }
        let object_count = run_local_runtime(validate_attachment_objects(
            &snapshot,
            &attachments,
            Some(manifest.object_count),
        ))?;
        restore_prepared_backup(&snapshot, &attachments, target, object_count, None)?;
        Ok(RestoreReport {
            attachment_count: object_count,
            warning: None,
        })
    } else {
        let source_attachments = config::attachments_path_for(source);
        match fs::symlink_metadata(&source_attachments) {
            Ok(metadata) if metadata.file_type().is_dir() => {
                let manifest = read_manifest(&source_attachments.join(BACKUP_MANIFEST))?;
                let database_name = source
                    .file_name()
                    .and_then(OsStr::to_str)
                    .ok_or_else(|| "旧 DB 备份文件名无效".to_string())?;
                manifest.validate(database_name)?;
                let object_count = run_local_runtime(validate_attachment_objects(
                    source,
                    &source_attachments,
                    Some(manifest.object_count),
                ))?;
                restore_prepared_backup(source, &source_attachments, target, object_count, None)?;
                Ok(RestoreReport {
                    attachment_count: object_count,
                    warning: None,
                })
            }
            Ok(_) => Err(format!(
                "DB 附件伴随路径不是目录，拒绝恢复：{}",
                source_attachments.display()
            )),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // 明确兼容旧版纯 DB 备份，但不能把它伪装成附件完整的账套。
                restore_legacy_database_only(source, target)
            }
            Err(error) => Err(format!("读取 DB 附件伴随目录失败：{error}")),
        }
    }
}

fn restore_prepared_backup(
    source_database: &Path,
    source_attachments: &Path,
    target: &Path,
    object_count: usize,
    warning: Option<String>,
) -> Result<RestoreReport, String> {
    ensure_new_target_pair(target)?;
    let target_attachments = config::attachments_path_for(target);
    let mut created = CreatedPair::for_target(target.to_path_buf());
    fs::create_dir(&target_attachments).map_err(|error| {
        format!(
            "创建恢复附件目录失败：{}：{error}",
            target_attachments.display()
        )
    })?;
    created.attachments = true;
    let copied_count =
        copy_attachment_contents(source_database, source_attachments, &target_attachments)?;
    restore_to_new(source_database, target)?;
    created.database = true;
    let validated_count = run_local_runtime(validate_attachment_objects(
        target,
        &target_attachments,
        Some(object_count),
    ))?;
    if validated_count != copied_count {
        return Err(format!(
            "恢复附件数量不一致：复制 {copied_count} 个，校验 {validated_count} 个"
        ));
    }
    created.disarm();
    Ok(RestoreReport {
        attachment_count: validated_count,
        warning,
    })
}

fn restore_legacy_database_only(source: &Path, target: &Path) -> Result<RestoreReport, String> {
    ensure_new_target_pair(target)?;
    let target_attachments = config::attachments_path_for(target);
    let mut created = CreatedPair::for_target(target.to_path_buf());
    restore_to_new(source, target)?;
    created.database = true;
    fs::create_dir(&target_attachments).map_err(|error| {
        format!(
            "创建空附件目录失败：{}：{error}",
            target_attachments.display()
        )
    })?;
    created.attachments = true;
    create_empty_attachment_tree(&target_attachments)?;
    created.disarm();
    Ok(RestoreReport {
        attachment_count: 0,
        warning: Some(
            "这是旧版 DB 备份，不含附件对象；已创建空附件目录，历史附件可能无法读取。".to_string(),
        ),
    })
}

/// 仅用于恢复已成功创建、但后续保存配置或打开工作台失败时的回滚。
pub(crate) fn cleanup_restored_pair(target: &Path) -> io::Result<()> {
    let attachments = config::attachments_path_for(target);
    let database_result = remove_path_if_present(target);
    let attachments_result = remove_path_if_present(&attachments);
    database_result.and(attachments_result)
}

fn snapshot_to_new(source: &Path, target: &Path) -> Result<(), String> {
    ensure_path_absent(target, "快照文件")?;
    let temporary = temporary_sibling(target, "snapshot")?;
    let _cleanup = TemporaryFile::new(temporary.clone());
    let runtime = sqlite_runtime()?;
    runtime.block_on(async {
        let db = SqliteDatabase::open(source)
            .await
            .map_err(|error| error.to_string())?;
        let result = db
            .backup_to(&temporary)
            .await
            .map_err(|error| error.to_string());
        db.close().await;
        result
    })?;
    publish_without_overwrite(&temporary, target)
}

fn restore_to_new(source: &Path, target: &Path) -> Result<(), String> {
    ensure_path_absent(target, "恢复数据库")?;
    let temporary = temporary_sibling(target, "restoring")?;
    let _cleanup = TemporaryFile::new(temporary.clone());
    let runtime = sqlite_runtime()?;
    runtime
        .block_on(SqliteDatabase::restore_from(source, &temporary))
        .map_err(|error| error.to_string())?;
    publish_without_overwrite(&temporary, target)
}

fn publish_without_overwrite(temporary: &Path, target: &Path) -> Result<(), String> {
    fs::hard_link(temporary, target)
        .map_err(|error| format!("保存新文件失败：{}（{error}）", target.display()))?;
    Ok(())
}

fn sqlite_runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("启动 SQLite 备份运行时失败：{error}"))
}

fn run_local_runtime<T>(future: impl Future<Output = Result<T, String>>) -> Result<T, String> {
    let runtime = sqlite_runtime()?;
    runtime.block_on(future)
}

async fn validate_attachment_objects(
    database: &Path,
    attachments: &Path,
    expected_count: Option<usize>,
) -> Result<usize, String> {
    let options = SqliteConnectOptions::new()
        .filename(database)
        .read_only(true)
        .foreign_keys(true);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(options)
        .await
        .map_err(|error| format!("校验备份数据库失败：{error}"))?;
    let table_exists: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'attachments'",
    )
    .fetch_one(&pool)
    .await
    .map_err(|error| format!("读取附件元数据失败：{error}"))?;
    let records: Vec<(String, i64, String)> = if table_exists == 0 {
        Vec::new()
    } else {
        sqlx::query_as("SELECT object_key, size_bytes, sha256 FROM attachments")
            .fetch_all(&pool)
            .await
            .map_err(|error| format!("读取附件元数据失败：{error}"))?
    };
    pool.close().await;

    let objects = attachments.join("objects");
    let actual_count = count_object_files(&objects)?;
    if let Some(expected) = expected_count {
        if actual_count != expected {
            return Err(format!(
                "附件对象数量与 manifest 不一致：manifest {expected} 个，实际 {actual_count} 个"
            ));
        }
    }
    if records.len() != actual_count {
        return Err(format!(
            "附件元数据与对象数量不一致：元数据 {} 条，实际对象 {actual_count} 个",
            records.len()
        ));
    }
    for (key, size_bytes, expected_hash) in records {
        let parsed = AttachmentObjectKey::from_stored(&key)
            .map_err(|error| format!("备份中的附件对象键无效：{error}"))?;
        if !parsed.is_object() || size_bytes <= 0 {
            return Err(format!("备份中的附件元数据无效：{key}"));
        }
        let object = objects.join(parsed.as_str().strip_prefix("objects/").unwrap_or_default());
        let metadata = fs::symlink_metadata(&object)
            .map_err(|error| format!("备份缺少附件对象 {}：{error}", object.display()))?;
        if !metadata.file_type().is_file() {
            return Err(format!("备份附件对象不是普通文件：{}", object.display()));
        }
        let actual_size = metadata.len();
        if actual_size != size_bytes as u64 {
            return Err(format!(
                "备份附件对象大小不一致：{}（元数据 {size_bytes} 字节，实际 {actual_size} 字节）",
                object.display()
            ));
        }
        let mut input = File::open(&object)
            .map_err(|error| format!("读取备份附件对象失败 {}：{error}", object.display()))?;
        let mut hasher = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let read = input
                .read(&mut buffer)
                .map_err(|error| format!("读取备份附件对象失败 {}：{error}", object.display()))?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
        let actual_hash = hex::encode(hasher.finalize());
        if actual_hash != expected_hash {
            return Err(format!(
                "备份附件对象 SHA-256 不一致：{}（元数据 {expected_hash}，实际 {actual_hash}）",
                object.display()
            ));
        }
    }
    Ok(actual_count)
}

fn copy_attachment_contents(
    database: &Path,
    source: &Path,
    target: &Path,
) -> Result<usize, String> {
    let keys = run_local_runtime(async {
        let options = SqliteConnectOptions::new()
            .filename(database)
            .read_only(true)
            .foreign_keys(true);
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(options)
            .await
            .map_err(|error| format!("读取备份附件元数据失败：{error}"))?;
        let table_exists: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'attachments'",
        )
        .fetch_one(&pool)
        .await
        .map_err(|error| format!("读取备份附件元数据失败：{error}"))?;
        let keys: Vec<String> = if table_exists == 0 {
            Vec::new()
        } else {
            sqlx::query_scalar("SELECT object_key FROM attachments")
                .fetch_all(&pool)
                .await
                .map_err(|error| format!("读取备份附件元数据失败：{error}"))?
        };
        pool.close().await;
        Ok(keys)
    })?;

    create_empty_attachment_tree(target)?;
    if keys.is_empty() {
        return Ok(0);
    }
    match fs::symlink_metadata(source) {
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Ok(_) => return Err(format!("附件对象根路径不是目录：{}", source.display())),
        Err(error) => {
            return Err(format!(
                "读取附件对象目录失败：{}：{error}",
                source.display()
            ));
        }
    }
    for key in keys {
        let parsed = AttachmentObjectKey::from_stored(&key)
            .map_err(|error| format!("备份中的附件对象键无效：{error}"))?;
        if !parsed.is_object() {
            return Err(format!("备份中的附件元数据引用了非发布对象：{key}"));
        }
        copy_tree_entry(&source.join(parsed.as_str()), &target.join(parsed.as_str()))?;
    }
    count_object_files(&target.join("objects"))
}

fn copy_tree_entry(source: &Path, target: &Path) -> Result<(), String> {
    let metadata = fs::symlink_metadata(source)
        .map_err(|error| format!("读取附件对象失败：{}：{error}", source.display()))?;
    if metadata.file_type().is_dir() {
        fs::create_dir(target)
            .map_err(|error| format!("创建附件目录失败：{}：{error}", target.display()))?;
        for entry in fs::read_dir(source).map_err(|error| format!("读取附件目录失败：{error}"))?
        {
            let entry = entry.map_err(|error| format!("读取附件条目失败：{error}"))?;
            copy_tree_entry(&entry.path(), &target.join(entry.file_name()))?;
        }
        return Ok(());
    }
    if !metadata.file_type().is_file() {
        return Err(format!(
            "附件树包含链接或特殊文件，拒绝备份：{}",
            source.display()
        ));
    }
    let mut input = File::open(source).map_err(|error| format!("读取附件对象失败：{error}"))?;
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)
        .map_err(|error| format!("写入附件对象失败：{}：{error}", target.display()))?;
    io::copy(&mut input, &mut output).map_err(|error| format!("复制附件对象失败：{error}"))?;
    output
        .sync_all()
        .map_err(|error| format!("刷新附件对象失败：{error}"))?;
    Ok(())
}

fn create_empty_attachment_tree(root: &Path) -> Result<(), String> {
    fs::create_dir_all(root.join("objects"))
        .map_err(|error| format!("创建附件 objects 目录失败：{error}"))?;
    fs::create_dir_all(root.join("staging"))
        .map_err(|error| format!("创建附件 staging 目录失败：{error}"))?;
    Ok(())
}

fn count_object_files(objects: &Path) -> Result<usize, String> {
    let metadata = fs::symlink_metadata(objects)
        .map_err(|error| format!("读取附件 objects 目录失败：{}：{error}", objects.display()))?;
    if !metadata.file_type().is_dir() {
        return Err(format!("附件 objects 路径不是目录：{}", objects.display()));
    }
    fn walk(root: &Path, count: &mut usize) -> Result<(), String> {
        for entry in fs::read_dir(root).map_err(|error| format!("读取附件对象目录失败：{error}"))?
        {
            let entry = entry.map_err(|error| format!("读取附件对象条目失败：{error}"))?;
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)
                .map_err(|error| format!("读取附件对象失败：{}：{error}", path.display()))?;
            if metadata.file_type().is_dir() {
                walk(&path, count)?;
            } else if metadata.file_type().is_file() {
                *count = count
                    .checked_add(1)
                    .ok_or_else(|| "附件对象数量溢出".to_string())?;
            } else {
                return Err(format!("附件对象树包含链接或特殊文件：{}", path.display()));
            }
        }
        Ok(())
    }
    let mut count = 0;
    walk(objects, &mut count)?;
    Ok(count)
}

fn write_manifest(path: &Path, manifest: &BackupManifest) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| format!("创建备份 manifest 失败：{error}"))?;
    serde_json::to_writer_pretty(&mut file, manifest)
        .map_err(|error| format!("序列化备份 manifest 失败：{error}"))?;
    file.write_all(b"\n")
        .map_err(|error| format!("写入备份 manifest 失败：{error}"))?;
    file.sync_all()
        .map_err(|error| format!("刷新备份 manifest 失败：{error}"))?;
    Ok(())
}

fn read_manifest(path: &Path) -> Result<BackupManifest, String> {
    let text = fs::read_to_string(path)
        .map_err(|error| format!("读取备份 manifest 失败：{}：{error}", path.display()))?;
    serde_json::from_str(&text).map_err(|error| format!("解析备份 manifest 失败：{error}"))
}

fn add_file_to_zip(zip: &mut ZipWriter<File>, name: &str, path: &Path) -> Result<(), String> {
    validate_zip_entry_name(name)?;
    let mut input = File::open(path).map_err(|error| format!("读取备份条目失败：{error}"))?;
    zip.start_file(name, zip_file_options())
        .map_err(|error| format!("创建 ZIP 条目失败：{error}"))?;
    io::copy(&mut input, zip).map_err(|error| format!("压缩备份条目失败：{error}"))?;
    Ok(())
}

fn add_directory_to_zip(zip: &mut ZipWriter<File>, name: &str) -> Result<(), String> {
    validate_zip_entry_name(name)?;
    zip.add_directory(format!("{name}/"), zip_file_options())
        .map_err(|error| format!("创建 ZIP 目录失败：{error}"))
}

fn add_tree_to_zip(zip: &mut ZipWriter<File>, prefix: &str, root: &Path) -> Result<(), String> {
    let mut entries = fs::read_dir(root)
        .map_err(|error| format!("读取 ZIP 附件目录失败：{error}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("读取 ZIP 附件条目失败：{error}"))?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)
            .map_err(|error| format!("读取 ZIP 附件条目失败：{error}"))?;
        let name = format!(
            "{prefix}/{}",
            entry
                .file_name()
                .to_str()
                .ok_or_else(|| "附件文件名不是 UTF-8".to_string())?
        );
        validate_zip_entry_name(&name)?;
        if metadata.file_type().is_dir() {
            add_directory_to_zip(zip, &name)?;
            add_tree_to_zip(zip, &name, &path)?;
        } else if metadata.file_type().is_file() {
            add_file_to_zip(zip, &name, &path)?;
        } else {
            return Err(format!("附件树包含链接或特殊文件：{}", path.display()));
        }
    }
    Ok(())
}

fn zip_file_options() -> FileOptions {
    FileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .unix_permissions(0o644)
}

fn extract_zip_safely(source: &Path, target: &Path) -> Result<(), String> {
    let file = File::open(source).map_err(|error| format!("打开备份 ZIP 失败：{error}"))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|error| format!("备份不是有效的 ZIP：{error}"))?;
    validate_zip_limits(archive.len(), 0)?;
    let mut seen = HashSet::new();
    let mut uncompressed_bytes = 0_u64;
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|error| format!("读取 ZIP 条目失败：{error}"))?;
        let name = entry.name().to_owned();
        let is_dir = entry.is_dir();
        uncompressed_bytes = uncompressed_bytes
            .checked_add(entry.size())
            .ok_or_else(|| "备份 ZIP 解压大小超出可计算范围".to_string())?;
        validate_zip_limits(index + 1, uncompressed_bytes)?;
        let path = validate_zip_entry_name(&name)?;
        validate_zip_entry_shape(&path, is_dir)?;
        let file_type = entry.unix_mode().map(|mode| mode & 0o170000).unwrap_or(0);
        if is_dir {
            if file_type != 0 && file_type != 0o040000 {
                return Err(format!("ZIP 目录条目类型不安全：{name}"));
            }
        } else if file_type != 0 && file_type != 0o100000 {
            return Err(format!("ZIP 条目是链接或特殊文件，拒绝解压：{name}"));
        }
        let key = path.to_string_lossy().to_lowercase();
        if !seen.insert(key) {
            return Err(format!("ZIP 包含重复或大小写冲突条目：{name}"));
        }
    }

    for index in 0..archive.len() {
        let mut entry = archive
            .by_index(index)
            .map_err(|error| format!("读取 ZIP 条目失败：{error}"))?;
        let path = validate_zip_entry_name(entry.name())?;
        let destination = target.join(&path);
        if entry.is_dir() {
            fs::create_dir_all(&destination)
                .map_err(|error| format!("创建 ZIP 解压目录失败：{error}"))?;
        } else {
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent)
                    .map_err(|error| format!("创建 ZIP 解压目录失败：{error}"))?;
            }
            let mut output = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&destination)
                .map_err(|error| {
                    format!("创建 ZIP 解压文件失败：{}：{error}", destination.display())
                })?;
            io::copy(&mut entry, &mut output)
                .map_err(|error| format!("解压 ZIP 条目失败：{error}"))?;
            output
                .sync_all()
                .map_err(|error| format!("刷新 ZIP 解压文件失败：{error}"))?;
        }
    }
    Ok(())
}

fn validate_zip_limits(entry_count: usize, uncompressed_bytes: u64) -> Result<(), String> {
    if entry_count > MAX_ZIP_ENTRIES {
        return Err(format!(
            "备份 ZIP 条目超过 {MAX_ZIP_ENTRIES} 个上限：{entry_count}"
        ));
    }
    if uncompressed_bytes > MAX_ZIP_UNCOMPRESSED_BYTES {
        return Err(format!(
            "备份 ZIP 解压大小超过 {MAX_ZIP_UNCOMPRESSED_BYTES} 字节上限"
        ));
    }
    Ok(())
}

fn validate_zip_entry_name(name: &str) -> Result<PathBuf, String> {
    if name.is_empty() || name.contains('\\') || name.chars().any(|value| value.is_control()) {
        return Err(format!("ZIP 包含危险路径：{name:?}"));
    }
    let without_trailing_slash = name.strip_suffix('/').unwrap_or(name);
    if without_trailing_slash.is_empty() || without_trailing_slash.starts_with('/') {
        return Err(format!("ZIP 包含绝对路径或空路径：{name:?}"));
    }
    let mut parts = Vec::new();
    for part in without_trailing_slash.split('/') {
        if part.is_empty() || part == "." || part == ".." || part.contains(':') {
            return Err(format!("ZIP 包含危险路径：{name:?}"));
        }
        if is_windows_reserved_name(part) {
            return Err(format!("ZIP 包含 Windows 保留文件名：{name:?}"));
        }
        parts.push(part);
    }
    let path = PathBuf::from(parts.join("/"));
    if path.is_absolute()
        || !path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        return Err(format!("ZIP 包含危险路径：{name:?}"));
    }
    Ok(path)
}

fn validate_zip_entry_shape(path: &Path, is_dir: bool) -> Result<(), String> {
    let parts: Vec<_> = path.components().collect();
    let first = parts
        .first()
        .and_then(|component| component.as_os_str().to_str());
    match (first, parts.len(), is_dir) {
        (Some("manifest.json"), 1, false) | (Some("database.db"), 1, false) => Ok(()),
        (Some("attachments"), 1, true) => Ok(()),
        (Some("attachments"), length, _) if length >= 2 => Ok(()),
        _ => Err(format!("ZIP 包含不允许的备份条目：{}", path.display())),
    }
}

fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || stem
            .strip_prefix("COM")
            .or_else(|| stem.strip_prefix("LPT"))
            .is_some_and(|suffix| {
                matches!(suffix, "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9")
            })
        || name.ends_with('.')
        || name.ends_with(' ')
}

fn ensure_new_target_pair(target: &Path) -> Result<(), String> {
    ensure_path_absent(target, "恢复数据库")?;
    ensure_path_absent(&config::attachments_path_for(target), "附件目录")
}

fn ensure_path_absent(path: &Path, label: &str) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(format!("{label}已存在，拒绝覆盖：{}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("检查{label}失败：{}：{error}", path.display())),
    }
}

fn unused_backup_target(directory: &Path, now: SystemTime) -> Result<PathBuf, String> {
    for _ in 0..100 {
        let nonce = Uuid::now_v7().simple().to_string();
        let target = directory.join(backup_file_name(now, &nonce));
        if ensure_new_target_pair(&target).is_ok() {
            return Ok(target);
        }
    }
    Err("无法生成不重复的备份文件名".to_string())
}

fn backup_file_name(timestamp: SystemTime, nonce: &str) -> String {
    let seconds = timestamp
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default();
    format!("{BACKUP_PREFIX}{seconds}-{nonce}{BACKUP_SUFFIX}")
}

fn is_owned_backup_name(name: &str) -> bool {
    name.strip_prefix(BACKUP_PREFIX)
        .and_then(|rest| rest.strip_suffix(BACKUP_SUFFIX))
        .is_some_and(|rest| !rest.is_empty())
}

fn is_due(last_success: Option<SystemTime>, now: SystemTime, frequency: BackupFrequency) -> bool {
    let Some(last_success) = last_success else {
        return true;
    };
    let interval = match frequency {
        BackupFrequency::Daily => CHECK_INTERVAL,
    };
    now.duration_since(last_success)
        .map(|elapsed| elapsed >= interval)
        // 系统时间回拨时等待时钟恢复，避免频繁生成重复快照。
        .unwrap_or(false)
}

fn owned_backups(directory: &Path) -> io::Result<Vec<BackupFile>> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_owned_backup_name(&name) || !entry.file_type()?.is_file() {
            continue;
        }
        files.push(BackupFile {
            name,
            modified: entry.metadata()?.modified()?,
        });
    }
    files.sort_by(|left, right| {
        right
            .modified
            .cmp(&left.modified)
            .then_with(|| right.name.cmp(&left.name))
    });
    Ok(files)
}

fn select_backups_to_remove(mut files: Vec<BackupFile>, retention: usize) -> Vec<String> {
    files.retain(|file| is_owned_backup_name(&file.name));
    files.sort_by(|left, right| {
        right
            .modified
            .cmp(&left.modified)
            .then_with(|| right.name.cmp(&left.name))
    });
    let mut names: Vec<String> = files
        .into_iter()
        .skip(retention)
        .map(|file| file.name)
        .collect();
    names.reverse();
    names
}

fn prune_backups(directory: &Path, retention: usize) -> io::Result<()> {
    let files = owned_backups(directory)?;
    for name in select_backups_to_remove(files, retention) {
        remove_backup_pair(&directory.join(name))?;
    }
    Ok(())
}

fn remove_backup_pair(database: &Path) -> io::Result<()> {
    let attachments = config::attachments_path_for(database);
    match fs::symlink_metadata(&attachments) {
        Ok(metadata) if metadata.file_type().is_dir() => {
            // 先移除 DB，避免附件目录清理失败后留下“有元数据、无对象”的账套备份。
            fs::remove_file(database)?;
            fs::remove_dir_all(attachments)
        }
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("自动备份附件伴随路径不是目录：{}", attachments.display()),
        )),
        Err(error) if error.kind() == io::ErrorKind::NotFound => fs::remove_file(database),
        Err(error) => Err(error),
    }
}

struct CreatedPair {
    target: PathBuf,
    database: bool,
    attachments: bool,
    armed: bool,
}

impl CreatedPair {
    fn for_target(target: PathBuf) -> Self {
        Self {
            target,
            database: false,
            attachments: false,
            armed: true,
        }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CreatedPair {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // 路径由守卫在确认本次创建后记录；外部已存在的目标永远不会进入清理集合。
        if self.database {
            let _ = remove_path_if_present(&self.target);
        }
        if self.attachments {
            let _ = remove_path_if_present(&config::attachments_path_for(&self.target));
        }
    }
}

struct CreatedFile {
    path: PathBuf,
    armed: bool,
}

impl CreatedFile {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for CreatedFile {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

struct TemporaryDirectory {
    path: PathBuf,
}

impl TemporaryDirectory {
    fn new(label: &str) -> Result<Self, String> {
        let path = std::env::temp_dir().join(format!("{label}-{}", Uuid::now_v7().simple()));
        fs::create_dir(&path).map_err(|error| format!("创建临时目录失败：{error}"))?;
        Ok(Self { path })
    }
}

impl Drop for TemporaryDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct TemporaryFile {
    path: PathBuf,
}

impl TemporaryFile {
    fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl Drop for TemporaryFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

fn temporary_sibling(target: &Path, label: &str) -> Result<PathBuf, String> {
    let parent = target
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = target
        .file_name()
        .and_then(OsStr::to_str)
        .ok_or_else(|| format!("目标文件名无效：{}", target.display()))?;
    Ok(parent.join(format!(".{name}.{}.{label}", Uuid::now_v7().simple())))
}

fn remove_path_if_present(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cablepilot_core::repository::Database;
    use cablepilot_core::services::SetupService;

    fn at(seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(seconds)
    }

    fn test_root(label: &str) -> PathBuf {
        let nonce = Uuid::now_v7().simple().to_string();
        let root = std::env::temp_dir().join(format!("cablepilot-{label}-test-{nonce}"));
        fs::create_dir_all(&root).unwrap();
        root
    }

    fn write_file(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn backup_file_names_are_owned_and_unique_for_the_same_second() {
        let first = backup_file_name(at(1_700_000_000), "first");
        let second = backup_file_name(at(1_700_000_000), "second");
        assert!(is_owned_backup_name(&first));
        assert!(is_owned_backup_name(&second));
        assert_ne!(first, second);
        assert!(first.starts_with(BACKUP_PREFIX));
        assert!(first.ends_with(BACKUP_SUFFIX));
        assert!(!first.contains('/'));
        assert!(!first.contains('\\'));
    }

    #[test]
    fn unrelated_backup_names_are_never_owned_or_pruned() {
        for name in [
            "cablepilot-backup.db",
            "other-auto-1.db",
            "cablepilot-auto-.db",
            "cablepilot-auto-1.db-wal",
        ] {
            assert!(!is_owned_backup_name(name));
        }
        let files = vec![
            BackupFile {
                name: "cablepilot-backup.db".into(),
                modified: at(1),
            },
            BackupFile {
                name: "cablepilot-auto-1.db".into(),
                modified: at(2),
            },
        ];
        assert_eq!(
            select_backups_to_remove(files, 0),
            vec!["cablepilot-auto-1.db"]
        );
    }

    #[test]
    fn manifest_round_trips_and_rejects_invalid_metadata() {
        let manifest = BackupManifest::new("database.db", 2, at(1_700_000_000));
        let loaded: BackupManifest =
            serde_json::from_str(&serde_json::to_string(&manifest).unwrap()).unwrap();
        assert_eq!(loaded, manifest);
        loaded.validate("database.db").unwrap();
        assert!(loaded.validate("other.db").is_err());

        let mut wrong_schema = manifest.clone();
        wrong_schema.schema = 2;
        assert!(wrong_schema.validate("database.db").is_err());
        let mut wrong_time = manifest;
        wrong_time.created_at = "not-a-time".into();
        assert!(wrong_time.validate("database.db").is_err());
    }

    #[test]
    fn zip_extraction_limits_are_enforced_before_writing() {
        validate_zip_limits(MAX_ZIP_ENTRIES, MAX_ZIP_UNCOMPRESSED_BYTES).unwrap();
        assert!(validate_zip_limits(MAX_ZIP_ENTRIES + 1, 0).is_err());
        assert!(validate_zip_limits(0, MAX_ZIP_UNCOMPRESSED_BYTES + 1).is_err());
        assert!(validate_zip_limits(0, u64::MAX).is_err());
    }

    #[test]
    fn dangerous_zip_paths_and_links_are_rejected() {
        for name in [
            "../escape.txt",
            "/absolute.txt",
            "C:/absolute.txt",
            "..\\escape.txt",
            "attachments/../../escape.txt",
            "attachments/objects/../escape.txt",
            "attachments/CON",
        ] {
            assert!(validate_zip_entry_name(name).is_err(), "{name}");
        }
        assert_eq!(
            validate_zip_entry_name("attachments/objects/abc").unwrap(),
            PathBuf::from("attachments/objects/abc")
        );

        let root = test_root("unsafe-zip");
        let archive = root.join("unsafe.cablepilotbak");
        let file = File::create(&archive).unwrap();
        let mut zip = ZipWriter::new(file);
        zip.add_symlink(
            "attachments/link",
            "../escape.txt",
            FileOptions::default().unix_permissions(0o777),
        )
        .unwrap();
        zip.finish().unwrap();
        let mut fixture = zip::ZipArchive::new(File::open(&archive).unwrap()).unwrap();
        let link = fixture.by_index(0).unwrap();
        assert_eq!(link.unix_mode().map(|mode| mode & 0o170000), Some(0o120000));
        drop(link);
        drop(fixture);
        let destination = root.join("extracted");
        fs::create_dir(&destination).unwrap();
        let error = extract_zip_safely(&archive, &destination).unwrap_err();
        assert!(error.contains("链接或特殊文件"), "{error}");
        assert!(!destination.join("attachments/link").exists());
        assert!(!destination.join("escape.txt").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn daily_backup_is_due_at_the_24_hour_boundary() {
        let last = at(1_700_000_000);
        assert!(is_due(None, last, BackupFrequency::Daily));
        assert!(!is_due(
            Some(last),
            last + Duration::from_secs(24 * 60 * 60 - 1),
            BackupFrequency::Daily
        ));
        assert!(is_due(
            Some(last),
            last + CHECK_INTERVAL,
            BackupFrequency::Daily
        ));
        assert!(is_due(
            Some(last),
            last + CHECK_INTERVAL + Duration::from_secs(1),
            BackupFrequency::Daily
        ));
        assert!(!is_due(
            Some(last),
            last - Duration::from_secs(1),
            BackupFrequency::Daily
        ));
    }

    #[tokio::test]
    async fn scheduled_backup_creates_database_and_attachment_pair() {
        let root = test_root("auto-backup");
        let database = root.join("books.sqlite");
        let backup_dir = root.join("backups");
        let attachments = config::attachments_path_for(&database);
        let object_key = format!("objects/{}", Uuid::new_v4().simple());
        write_file(&attachments.join(&object_key), b"attachment-object");
        let db = std::sync::Arc::new(SqliteDatabase::open(&database).await.unwrap());
        let company = SetupService::new(db.clone())
            .create_company("自动备份快照测试")
            .await
            .unwrap();
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&format!("sqlite://{}", database.display()))
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO attachments (id, tenant_id, organization_id, source_type, source_id, \
             original_name, object_key, sha256, size_bytes, mime_type, acl_visibility, \
             acl_read_permission, created_by, created_at) VALUES (?, ?, ?, 'product_sku', ?, \
             'auto.txt', ?, ?, ?, 'text/plain', 'private', 'master.sku.manage', ?, ?)",
        )
        .bind(Uuid::new_v4())
        .bind(company.tenant_id)
        .bind(company.organization_id)
        .bind(Uuid::new_v4())
        .bind(&object_key)
        .bind(hex::encode(Sha256::digest(b"attachment-object")))
        .bind(b"attachment-object".len() as i64)
        .bind(Uuid::new_v4())
        .bind("2026-01-01T00:00:00Z")
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;

        let settings = AutoBackupConfig {
            directory: backup_dir.clone(),
            retention: 14,
            ..AutoBackupConfig::default()
        };
        let check = check_and_backup(
            tokio::runtime::Handle::current(),
            settings.clone(),
            database.clone(),
        )
        .await;
        assert!(check.error.is_none(), "{check:?}");
        assert!(check.last_success.is_some());
        let files = owned_backups(&backup_dir).unwrap();
        assert_eq!(files.len(), 1);

        let snapshot_path = backup_dir.join(&files[0].name);
        let snapshot_attachments = config::attachments_path_for(&snapshot_path);
        let manifest = read_manifest(&snapshot_attachments.join(BACKUP_MANIFEST)).unwrap();
        manifest.validate(&files[0].name).unwrap();
        assert_eq!(manifest.object_count, 1);
        assert_eq!(
            fs::read(snapshot_attachments.join(object_key)).unwrap(),
            b"attachment-object"
        );

        let snapshot = SqliteDatabase::open(&snapshot_path).await.unwrap();
        assert_eq!(
            snapshot.find_company().await.unwrap(),
            Some(company.clone())
        );
        assert_eq!(
            snapshot.list_warehouses(company.tenant_id).await.unwrap(),
            db.list_warehouses(company.tenant_id).await.unwrap()
        );

        let immediate =
            check_and_backup(tokio::runtime::Handle::current(), settings, database).await;
        assert!(immediate.error.is_none(), "{immediate:?}");
        assert_eq!(owned_backups(&backup_dir).unwrap().len(), 1);

        snapshot.close().await;
        std::sync::Arc::try_unwrap(db)
            .ok()
            .expect("数据库连接不应还有引用")
            .close()
            .await;
        fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    async fn missing_attachment_object_fails_and_cleans_only_new_backup() {
        let root = test_root("missing-object");
        let database = root.join("books.sqlite");
        let backup_dir = root.join("backups");
        let db = std::sync::Arc::new(SqliteDatabase::open(&database).await.unwrap());
        SetupService::new(db.clone())
            .create_company("缺失附件测试")
            .await
            .unwrap();
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&format!("sqlite://{}", database.display()))
            .await
            .unwrap();
        let key = format!("objects/{}", Uuid::new_v4().simple());
        sqlx::query(
            "INSERT INTO attachments (id, tenant_id, organization_id, source_type, source_id, \
             original_name, object_key, sha256, size_bytes, mime_type, acl_visibility, \
             acl_read_permission, created_by, created_at) VALUES (?, ?, ?, 'product_sku', ?, \
             'missing.txt', ?, ?, 5, 'text/plain', 'private', 'master.sku.manage', ?, ?)",
        )
        .bind(Uuid::new_v4())
        .bind(company_id(&pool).await)
        .bind(organization_id(&pool).await)
        .bind(Uuid::new_v4())
        .bind(&key)
        .bind("0".repeat(64))
        .bind(Uuid::new_v4())
        .bind("2026-01-01T00:00:00Z")
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;

        let existing = backup_dir.join(format!("{BACKUP_PREFIX}existing{BACKUP_SUFFIX}"));
        write_file(&existing, b"keep");
        let existing_file = OpenOptions::new().write(true).open(&existing).unwrap();
        existing_file
            .set_times(fs::FileTimes::new().set_modified(at(1)))
            .unwrap();
        drop(existing_file);
        let check = check_and_backup(
            tokio::runtime::Handle::current(),
            AutoBackupConfig {
                directory: backup_dir.clone(),
                retention: 14,
                ..AutoBackupConfig::default()
            },
            database.clone(),
        )
        .await;
        assert!(check.error.is_some());
        let files = owned_backups(&backup_dir).unwrap();
        assert_eq!(files.len(), 1);
        assert_eq!(
            files[0].name,
            existing.file_name().unwrap().to_string_lossy()
        );
        assert_eq!(fs::read(&existing).unwrap(), b"keep");
        assert!(!config::attachments_path_for(&existing).exists());

        std::sync::Arc::try_unwrap(db)
            .ok()
            .expect("数据库连接不应还有引用")
            .close()
            .await;
        fs::remove_dir_all(root).unwrap();
    }

    async fn company_id(pool: &sqlx::SqlitePool) -> Uuid {
        sqlx::query_scalar("SELECT id FROM tenants LIMIT 1")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    async fn organization_id(pool: &sqlx::SqlitePool) -> Uuid {
        sqlx::query_scalar("SELECT id FROM organizations LIMIT 1")
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn manual_zip_and_legacy_db_restore_round_trip() {
        let root = test_root("roundtrip");
        let database = root.join("source.sqlite");
        let attachments = config::attachments_path_for(&database);
        let object_key = format!("objects/{}", Uuid::new_v4().simple());
        let object_bytes = b"roundtrip attachment";
        write_file(&attachments.join(&object_key), object_bytes);
        let db = std::sync::Arc::new(SqliteDatabase::open(&database).await.unwrap());
        let company = SetupService::new(db.clone())
            .create_company("备份恢复往返测试")
            .await
            .unwrap();
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect(&format!("sqlite://{}", database.display()))
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO attachments (id, tenant_id, organization_id, source_type, source_id, \
             original_name, object_key, sha256, size_bytes, mime_type, acl_visibility, \
             acl_read_permission, created_by, created_at) VALUES (?, ?, ?, 'product_sku', ?, \
             'roundtrip.txt', ?, ?, ?, 'text/plain', 'private', 'master.sku.manage', ?, ?)",
        )
        .bind(Uuid::new_v4())
        .bind(company.tenant_id)
        .bind(company.organization_id)
        .bind(Uuid::new_v4())
        .bind(&object_key)
        .bind(hex::encode(Sha256::digest(object_bytes)))
        .bind(object_bytes.len() as i64)
        .bind(Uuid::new_v4())
        .bind("2026-01-01T00:00:00Z")
        .execute(&pool)
        .await
        .unwrap();
        pool.close().await;

        let archive = root.join("manual.cablepilotbak");
        create_manual_backup(database.clone(), archive.clone())
            .await
            .unwrap();
        let zip = zip::ZipArchive::new(File::open(&archive).unwrap()).unwrap();
        let names: Vec<_> = zip.file_names().collect();
        assert!(names.contains(&"manifest.json"));
        assert!(names.contains(&"database.db"));
        assert!(names.contains(&"attachments/"));
        assert!(names.contains(&format!("attachments/{object_key}").as_str()));
        drop(zip);

        let orphan_key = format!("objects/{}", Uuid::new_v4().simple());
        write_file(&attachments.join(&orphan_key), b"unindexed attachment");
        let orphan_archive = root.join("with-orphan.cablepilotbak");
        create_manual_backup(database.clone(), orphan_archive.clone())
            .await
            .unwrap();
        let zip = zip::ZipArchive::new(File::open(&orphan_archive).unwrap()).unwrap();
        let names: Vec<_> = zip.file_names().collect();
        assert!(!names.contains(&format!("attachments/{orphan_key}").as_str()));
        assert!(names.contains(&format!("attachments/{object_key}").as_str()));
        drop(zip);

        write_file(&attachments.join(&object_key), b"corrupted attachment");
        let corrupt_archive = root.join("corrupt.cablepilotbak");
        let error = create_manual_backup(database.clone(), corrupt_archive.clone())
            .await
            .unwrap_err();
        assert!(error.contains("SHA-256"), "{error}");
        assert!(!corrupt_archive.exists());

        let restored = root.join("restored.sqlite");
        let report = restore_backup(archive, restored.clone()).await.unwrap();
        assert_eq!(report.attachment_count, 1);
        assert!(report.warning.is_none());
        assert_eq!(
            fs::read(config::attachments_path_for(&restored).join(object_key)).unwrap(),
            object_bytes
        );
        let restored_db = SqliteDatabase::open(&restored).await.unwrap();
        assert_eq!(restored_db.find_company().await.unwrap(), Some(company));
        restored_db.close().await;

        // 旧版纯 DB 备份允许恢复，但必须明确提示附件缺失。
        let legacy = root.join("legacy.db");
        let legacy_snapshot = legacy.clone();
        let snapshot_source = database.clone();
        tokio::task::spawn_blocking(move || snapshot_to_new(&snapshot_source, &legacy_snapshot))
            .await
            .unwrap()
            .unwrap();
        let legacy_target = root.join("legacy-restored.sqlite");
        let legacy_report = restore_backup(legacy, legacy_target.clone()).await.unwrap();
        assert_eq!(legacy_report.attachment_count, 0);
        assert!(legacy_report.warning.unwrap().contains("不含附件对象"));
        assert!(config::attachments_path_for(&legacy_target)
            .join("objects")
            .is_dir());

        std::sync::Arc::try_unwrap(db)
            .ok()
            .expect("数据库连接不应还有引用")
            .close()
            .await;
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn retention_removes_database_and_attachment_pair_and_preserves_legacy_files() {
        let root = test_root("retention");
        let old = format!("{BACKUP_PREFIX}01{BACKUP_SUFFIX}");
        let new = format!("{BACKUP_PREFIX}02{BACKUP_SUFFIX}");
        let unrelated = "cablepilot-backup.db";
        write_file(&root.join(&old), b"old-db");
        write_file(
            &root.join(config::attachments_path_for(&root.join(&old)).join("objects/a")),
            b"old-object",
        );
        write_file(&root.join(&new), b"new-db");
        write_file(
            &root.join(config::attachments_path_for(&root.join(&new)).join("objects/b")),
            b"new-object",
        );
        write_file(&root.join(unrelated), b"unrelated");

        prune_backups(&root, 1).unwrap();
        assert!(!root.join(&old).exists());
        assert!(!config::attachments_path_for(&root.join(&old)).exists());
        assert_eq!(fs::read(root.join(&new)).unwrap(), b"new-db");
        assert_eq!(
            fs::read(config::attachments_path_for(&root.join(&new)).join("objects/b")).unwrap(),
            b"new-object"
        );
        assert_eq!(fs::read(root.join(unrelated)).unwrap(), b"unrelated");

        // 保留期内的旧纯 DB 备份仍可扫描，不会因为缺少伴随目录而被破坏。
        let legacy = format!("{BACKUP_PREFIX}03{BACKUP_SUFFIX}");
        write_file(&root.join(&legacy), b"legacy");
        assert!(owned_backups(&root)
            .unwrap()
            .iter()
            .any(|file| file.name == legacy));
        assert_eq!(fs::read(root.join(&legacy)).unwrap(), b"legacy");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn retention_keeps_the_newest_fourteen_and_breaks_ties_by_name() {
        let files = (1..=16)
            .map(|index| BackupFile {
                name: format!("{BACKUP_PREFIX}{index:02}{BACKUP_SUFFIX}"),
                modified: at(index),
            })
            .rev()
            .collect();
        assert_eq!(
            select_backups_to_remove(files, 14),
            vec![
                format!("{BACKUP_PREFIX}01{BACKUP_SUFFIX}"),
                format!("{BACKUP_PREFIX}02{BACKUP_SUFFIX}")
            ]
        );

        let tied = vec![
            BackupFile {
                name: format!("{BACKUP_PREFIX}a{BACKUP_SUFFIX}"),
                modified: at(100),
            },
            BackupFile {
                name: format!("{BACKUP_PREFIX}b{BACKUP_SUFFIX}"),
                modified: at(100),
            },
        ];
        assert_eq!(
            select_backups_to_remove(tied, 1),
            vec![format!("{BACKUP_PREFIX}a{BACKUP_SUFFIX}")]
        );
        assert!(select_backups_to_remove(Vec::new(), 14).is_empty());
    }
}
