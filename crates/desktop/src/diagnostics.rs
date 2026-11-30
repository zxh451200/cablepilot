//! 本机诊断导出：只收集白名单元数据，在后台生成用户选定路径的 ZIP。
//!
//! 不读取配置正文、业务行、附件内容或环境变量；SQLite 始终以只读方式打开，
//! 不执行迁移。错误只映射为固定状态，绝不把驱动错误或用户路径写入归档。

use crate::config;
use cablepilot_core::domain::deployment::DeploymentMode;
use cablepilot_core::domain::edition::Edition;
use serde::Serialize;
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;
use uuid::Uuid;
use zip::write::FileOptions;
use zip::{CompressionMethod, ZipWriter};

const SCHEMA_VERSION: u32 = 1;
const ZIP_EXTENSION: &str = "zip";
const DIAGNOSTIC_ENTRY: &str = "diagnostic.json";
const README_ENTRY: &str = "README.txt";
const BACKUP_PREFIX: &str = "cablepilot-auto-";
const BACKUP_SUFFIX: &str = ".db";
const SQLITE_TIMEOUT: Duration = Duration::from_secs(5);
static SQLITE_MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../storage/migrations/sqlite");

#[derive(Debug, Serialize)]
pub(crate) struct DiagnosticReport {
    schema_version: u32,
    generated_at: String,
    app: AppInfo,
    deployment_mode: DeploymentMode,
    database: DatabaseInfo,
    latest_backup: BackupInfo,
    attachment_directory: AttachmentDirectoryInfo,
    license: LicenseInfo,
}

#[derive(Debug, Serialize)]
struct AppInfo {
    name: &'static str,
    version: &'static str,
    os: &'static str,
    arch: &'static str,
}

#[derive(Debug, Serialize)]
struct DatabaseInfo {
    applicable: bool,
    exists: bool,
    size_bytes: Option<u64>,
    sqlite: Option<SqliteInfo>,
}

#[derive(Debug, Serialize)]
struct SqliteInfo {
    status: &'static str,
    user_version: Option<i64>,
    latest_applied_version: Option<i64>,
    expected_schema_version: i64,
    applied_migrations: Option<i64>,
    required_tables_present: Option<bool>,
    quick_check_ok: Option<bool>,
}

#[derive(Debug, Serialize)]
struct BackupInfo {
    kind: &'static str,
    available: bool,
    created_at: Option<String>,
    database_size_bytes: Option<u64>,
    attachment_directory_exists: bool,
}

#[derive(Debug, Serialize)]
struct AttachmentDirectoryInfo {
    applicable: bool,
    exists: bool,
    object_count: Option<u64>,
    status: &'static str,
}

#[derive(Debug, Serialize)]
struct LicenseInfo {
    edition: &'static str,
    validity: &'static str,
    supports_deployment: bool,
}

/// 由设置页在原生另存为对话框之后调用；后台收集和写入，不接触 GPUI 线程。
pub(crate) async fn export(
    target: PathBuf,
    deployment_mode: DeploymentMode,
    license_status: crate::license::LicenseStatus,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || export_blocking(target, deployment_mode, license_status))
        .await
        .map_err(|_| "诊断导出线程异常退出".to_string())?
}

fn export_blocking(
    target: PathBuf,
    deployment_mode: DeploymentMode,
    license_status: crate::license::LicenseStatus,
) -> Result<(), String> {
    validate_target(&target)?;
    ensure_absent(&target, "诊断文件")?;
    let parent = target
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !parent.is_dir() {
        return Err("诊断文件保存目录不存在".to_string());
    }

    let report = collect_report(deployment_mode, license_status);
    let json = serde_json::to_vec_pretty(&report).map_err(|_| "诊断信息序列化失败".to_string())?;
    let temporary = temporary_sibling(&target);
    let _cleanup = TemporaryFile::new(temporary.clone());
    write_archive(&temporary, &json)?;

    // 同目录硬链接只发布完整文件，且绝不覆盖目标；失败时守卫清理临时文件。
    fs::hard_link(&temporary, &target).map_err(|error| io_error_kind(error, "保存诊断文件"))?;
    Ok(())
}

fn collect_report(
    deployment_mode: DeploymentMode,
    license_status: crate::license::LicenseStatus,
) -> DiagnosticReport {
    let solo = deployment_mode == DeploymentMode::Solo;
    let database_path = config::database_path();
    let database = database_info(solo.then_some(&database_path));
    let latest_backup = latest_backup_info(solo);
    let attachment_directory = attachment_directory_info(solo, &database_path);
    DiagnosticReport {
        schema_version: SCHEMA_VERSION,
        generated_at: OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .unwrap_or_else(|_| "1970-01-01T00:00:00Z".to_string()),
        app: AppInfo {
            name: "CablePilot",
            version: env!("CARGO_PKG_VERSION"),
            os: std::env::consts::OS,
            arch: std::env::consts::ARCH,
        },
        deployment_mode,
        database,
        latest_backup,
        attachment_directory,
        license: license_info(license_status, deployment_mode),
    }
}

fn database_info(database: Option<&Path>) -> DatabaseInfo {
    let Some(database) = database else {
        return DatabaseInfo {
            applicable: false,
            exists: false,
            size_bytes: None,
            sqlite: None,
        };
    };
    let metadata = fs::symlink_metadata(database).ok();
    let exists = metadata
        .as_ref()
        .is_some_and(|entry| entry.file_type().is_file());
    let size_bytes = metadata
        .as_ref()
        .filter(|_| exists)
        .map(|entry| entry.len());
    let sqlite = if exists {
        Some(read_sqlite_metadata(database))
    } else {
        Some(SqliteInfo {
            status: "database_missing",
            user_version: None,
            latest_applied_version: None,
            expected_schema_version: expected_schema_version(),
            applied_migrations: None,
            required_tables_present: None,
            quick_check_ok: None,
        })
    };
    DatabaseInfo {
        applicable: true,
        exists,
        size_bytes,
        sqlite,
    }
}

fn expected_schema_version() -> i64 {
    SQLITE_MIGRATOR
        .migrations
        .iter()
        .map(|migration| migration.version)
        .max()
        .unwrap_or(0)
}

fn read_sqlite_metadata(database: &Path) -> SqliteInfo {
    let unavailable = || SqliteInfo {
        status: "unavailable",
        user_version: None,
        latest_applied_version: None,
        expected_schema_version: expected_schema_version(),
        applied_migrations: None,
        required_tables_present: None,
        quick_check_ok: None,
    };
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return unavailable();
    };
    runtime
        .block_on(read_sqlite_metadata_async(database))
        .unwrap_or_else(|_| unavailable())
}

async fn read_sqlite_metadata_async(database: &Path) -> Result<SqliteInfo, ()> {
    let options = SqliteConnectOptions::new()
        .filename(database)
        .read_only(true)
        .busy_timeout(SQLITE_TIMEOUT);
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .acquire_timeout(SQLITE_TIMEOUT)
        .connect_with(options)
        .await
        .map_err(|_| ())?;
    let result = read_sqlite_pool_metadata(&pool).await;
    pool.close().await;
    result
}

async fn read_sqlite_pool_metadata(pool: &sqlx::SqlitePool) -> Result<SqliteInfo, ()> {
    let user_version: i64 = sqlx::query_scalar("PRAGMA user_version")
        .fetch_one(pool)
        .await
        .map_err(|_| ())?;
    let (latest_applied_version, applied_migrations): (Option<i64>, i64) =
        sqlx::query_as("SELECT MAX(version), COUNT(*) FROM _sqlx_migrations WHERE success = 1")
            .fetch_one(pool)
            .await
            .map_err(|_| ())?;
    let required_tables_present: bool = sqlx::query_scalar(
        "SELECT COUNT(*) = 3 FROM sqlite_master WHERE type = 'table' \
         AND name IN ('tenants', 'tenant_users', 'attachments')",
    )
    .fetch_one(pool)
    .await
    .map_err(|_| ())?;
    let quick_check_ok: bool = sqlx::query_scalar::<_, String>("PRAGMA quick_check")
        .fetch_one(pool)
        .await
        .is_ok_and(|text| text.eq_ignore_ascii_case("ok"));
    let expected_schema_version = expected_schema_version();
    let schema_current = latest_applied_version == Some(expected_schema_version)
        && applied_migrations == SQLITE_MIGRATOR.migrations.len() as i64
        && required_tables_present
        && quick_check_ok;
    let status = if latest_applied_version.is_none() {
        "uninitialized"
    } else if schema_current {
        "current"
    } else if latest_applied_version.is_some_and(|version| version < expected_schema_version) {
        "outdated"
    } else {
        "mismatch"
    };
    Ok(SqliteInfo {
        status,
        user_version: Some(user_version),
        latest_applied_version,
        expected_schema_version,
        applied_migrations: Some(applied_migrations),
        required_tables_present: Some(required_tables_present),
        quick_check_ok: Some(quick_check_ok),
    })
}

fn latest_backup_info(applicable: bool) -> BackupInfo {
    let unavailable = || BackupInfo {
        kind: "automatic",
        available: false,
        created_at: None,
        database_size_bytes: None,
        attachment_directory_exists: false,
    };
    if !applicable {
        return unavailable();
    }
    let directory = config::auto_backup_config().directory;
    let Ok(entries) = fs::read_dir(directory) else {
        return unavailable();
    };
    let mut latest: Option<(SystemTime, PathBuf, u64)> = None;
    for entry in entries.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !is_owned_backup_name(&name) {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.file_type().is_file() {
            continue;
        }
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        if latest
            .as_ref()
            .is_none_or(|(previous, _, _)| modified > *previous)
        {
            latest = Some((modified, entry.path(), metadata.len()));
        }
    }
    let Some((modified, path, size)) = latest else {
        return unavailable();
    };
    BackupInfo {
        kind: "automatic",
        available: true,
        created_at: OffsetDateTime::from(modified).format(&Rfc3339).ok(),
        database_size_bytes: Some(size),
        attachment_directory_exists: config::attachments_path_for(&path).is_dir(),
    }
}

fn is_owned_backup_name(name: &str) -> bool {
    name.strip_prefix(BACKUP_PREFIX)
        .and_then(|rest| rest.strip_suffix(BACKUP_SUFFIX))
        .is_some_and(|rest| !rest.is_empty())
}

fn attachment_directory_info(applicable: bool, database: &Path) -> AttachmentDirectoryInfo {
    let unavailable = |exists, status| AttachmentDirectoryInfo {
        applicable,
        exists,
        object_count: None,
        status,
    };
    if !applicable {
        return unavailable(false, "server_managed");
    }
    let root = config::attachments_path_for(database).join("objects");
    let Ok(metadata) = fs::symlink_metadata(&root) else {
        return unavailable(false, "missing");
    };
    if !metadata.file_type().is_dir() {
        return unavailable(false, "not_a_directory");
    }
    match count_regular_files(&root) {
        Ok(count) => AttachmentDirectoryInfo {
            applicable,
            exists: true,
            object_count: Some(count),
            status: "ok",
        },
        Err(()) => unavailable(true, "unavailable"),
    }
}

fn count_regular_files(root: &Path) -> Result<u64, ()> {
    let mut count = 0_u64;
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        let entries = fs::read_dir(&path).map_err(|_| ())?;
        for entry in entries {
            let entry = entry.map_err(|_| ())?;
            let metadata = fs::symlink_metadata(entry.path()).map_err(|_| ())?;
            if metadata.file_type().is_dir() {
                pending.push(entry.path());
            } else if metadata.file_type().is_file() {
                count = count.checked_add(1).ok_or(())?;
            } else {
                // 不跟随符号链接，也不把链接当作附件对象。
                return Err(());
            }
        }
    }
    Ok(count)
}

fn license_info(status: crate::license::LicenseStatus, deployment: DeploymentMode) -> LicenseInfo {
    let required = match deployment {
        DeploymentMode::Solo => Edition::Solo,
        DeploymentMode::Business => Edition::Business,
    };
    match status.license {
        Some(license) => LicenseInfo {
            edition: license.edition.label(),
            validity: "valid",
            supports_deployment: license.edition.supports(required),
        },
        None => LicenseInfo {
            edition: "none",
            // 过期和格式错误只公开固定分类，不输出解析器错误或许可证正文。
            validity: match status.error.as_deref() {
                Some("许可已过期") => "expired",
                Some(_) => "invalid",
                None => "missing",
            },
            supports_deployment: false,
        },
    }
}

fn validate_target(target: &Path) -> Result<(), String> {
    if target.file_name().is_none() {
        return Err("诊断文件保存路径无效".to_string());
    }
    if !target
        .extension()
        .and_then(|value| value.to_str())
        .is_some_and(|value| value.eq_ignore_ascii_case(ZIP_EXTENSION))
    {
        return Err("诊断文件必须使用 .zip 扩展名".to_string());
    }
    Ok(())
}

fn ensure_absent(path: &Path, label: &str) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(_) => Err(format!("{label}已存在，请选择新文件名")),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err(format!("检查{label}保存位置失败")),
    }
}

fn temporary_sibling(target: &Path) -> PathBuf {
    let name = target
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("diagnostics");
    let parent = target
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    parent.join(format!(".{name}.{}.tmp", Uuid::new_v4().simple()))
}

fn io_error_kind(error: io::Error, action: &str) -> String {
    match error.kind() {
        io::ErrorKind::AlreadyExists => "诊断文件已存在，请选择新文件名".to_string(),
        io::ErrorKind::PermissionDenied => format!("{action}失败：没有写入权限"),
        io::ErrorKind::NotFound => format!("{action}失败：保存目录不存在"),
        _ => format!("{action}失败"),
    }
}

fn validate_archive_entry(name: &str) -> Result<(), String> {
    if !matches!(name, DIAGNOSTIC_ENTRY | README_ENTRY) {
        return Err("诊断归档包含不允许的条目".to_string());
    }
    let path = Path::new(name);
    if path.is_absolute()
        || name.contains('\\')
        || name.chars().any(char::is_control)
        || !path
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        return Err("诊断归档条目路径不安全".to_string());
    }
    Ok(())
}

fn write_archive(target: &Path, json: &[u8]) -> Result<(), String> {
    let mut output = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(target)
        .map_err(|error| io_error_kind(error, "创建诊断文件"))?;
    let result = write_archive_to(&mut output, json);
    if let Err(error) = result {
        drop(output);
        let _ = fs::remove_file(target);
        return Err(error);
    }
    output
        .sync_all()
        .map_err(|_| "刷新诊断文件失败".to_string())
}

fn write_archive_to(output: &mut File, json: &[u8]) -> Result<(), String> {
    let mut zip = ZipWriter::new(output);
    let options = FileOptions::default()
        .compression_method(CompressionMethod::Deflated)
        .unix_permissions(0o644);
    for (name, contents) in [(DIAGNOSTIC_ENTRY, json), (README_ENTRY, README.as_bytes())] {
        validate_archive_entry(name)?;
        zip.start_file(name, options)
            .map_err(|_| "创建诊断 ZIP 条目失败".to_string())?;
        zip.write_all(contents)
            .map_err(|_| "写入诊断 ZIP 条目失败".to_string())?;
    }
    let output = zip.finish().map_err(|_| "完成诊断 ZIP 失败".to_string())?;
    output
        .sync_all()
        .map_err(|_| "刷新诊断文件失败".to_string())?;
    Ok(())
}

const README: &str = "CablePilot 本机诊断\n\
\n\
本归档由用户在设置中选择保存路径后在本机生成，不会自动上传。\n\
diagnostic.json 仅包含应用版本、操作系统、部署方式、数据库/备份/附件目录的\n\
存在性与数量元数据、只读 SQLite 架构检查结果，以及许可版本和有效性状态。\n\
不包含 API 令牌、密码、服务器地址、环境变量、客户或业务数据、附件内容、\n\
许可接收方或组织标识，也不包含原始数据库错误。\n\
\n\
数据库检查失败只记录固定状态；请按诊断结果检查本机文件权限或联系技术支持。\n";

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

#[cfg(test)]
mod tests {
    use super::*;
    use cablepilot_core::domain::edition::License;
    use std::collections::BTreeSet;
    use std::io::Read;

    fn status_with(license: License, error: Option<&str>) -> crate::license::LicenseStatus {
        crate::license::LicenseStatus {
            license: Some(license),
            error: error.map(str::to_string),
        }
    }

    #[test]
    fn license_snapshot_redacts_identity_and_raw_errors() {
        let license = License {
            schema_version: 1,
            product: "CablePilot".into(),
            edition: Edition::Business,
            licensee: "PRIVATE-LICENSEE".into(),
            organization_id: Some(Uuid::new_v4()),
            valid_until: None,
            feature_flags: BTreeSet::new(),
        };
        let status = license_info(status_with(license, None), DeploymentMode::Business);
        let json = serde_json::to_string(&status).unwrap();
        assert!(json.contains("\"validity\":\"valid\""));
        assert!(!json.contains("PRIVATE-LICENSEE"));
        assert!(!json.contains("organization"));
        assert!(!json.contains("licensee"));

        for (error, expected) in [
            (None, "missing"),
            (Some("许可文件不是有效的 JSON"), "invalid"),
            (Some("许可已过期"), "expired"),
            (Some("secret-database-error"), "invalid"),
        ] {
            let info = license_info(
                crate::license::LicenseStatus {
                    license: None,
                    error: error.map(str::to_string),
                },
                DeploymentMode::Solo,
            );
            let json = serde_json::to_string(&info).unwrap();
            assert!(json.contains(expected));
            assert!(!json.contains("secret-database-error"));
        }
    }

    #[test]
    fn archive_has_only_safe_root_entries_and_redacted_json() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("diagnostics.zip");
        let license = License {
            schema_version: 1,
            product: "CablePilot".into(),
            edition: Edition::Solo,
            licensee: "PRIVATE-LICENSEE".into(),
            organization_id: Some(Uuid::new_v4()),
            valid_until: None,
            feature_flags: BTreeSet::new(),
        };
        export_blocking(
            target.clone(),
            DeploymentMode::Business,
            status_with(license, None),
        )
        .unwrap();
        let mut archive = zip::ZipArchive::new(File::open(&target).unwrap()).unwrap();
        let mut names: Vec<_> = archive.file_names().map(str::to_string).collect();
        names.sort();
        assert_eq!(names, vec![DIAGNOSTIC_ENTRY, README_ENTRY]);
        for name in &names {
            validate_archive_entry(name).unwrap();
            let path = Path::new(name);
            assert_eq!(path.components().count(), 1);
            assert!(!path.is_absolute());
        }
        let mut json = String::new();
        archive
            .by_name(DIAGNOSTIC_ENTRY)
            .unwrap()
            .read_to_string(&mut json)
            .unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["schema_version"], 1);
        assert_eq!(value["deployment_mode"], "business");
        assert_eq!(value["database"]["applicable"], false);
        assert_eq!(value["attachment_directory"]["status"], "server_managed");
        for forbidden in [
            "PRIVATE-LICENSEE",
            "organization_id",
            "licensee",
            "server_url",
            "api_token",
            "password",
            "env",
            "CABLEPILOT_DATA_DIR",
            "temp\\",
        ] {
            assert!(!json.contains(forbidden), "{forbidden}: {json}");
        }
        let mut readme = String::new();
        archive
            .by_name(README_ENTRY)
            .unwrap()
            .read_to_string(&mut readme)
            .unwrap();
        assert!(readme.contains("不会自动上传"));
        assert!(readme.contains("diagnostic.json"));

        // 重复导出不能覆盖已有归档，也不能遗留临时文件。
        let before = fs::read(&target).unwrap();
        assert!(export_blocking(
            target.clone(),
            DeploymentMode::Business,
            crate::license::LicenseStatus {
                license: None,
                error: None
            }
        )
        .is_err());
        assert_eq!(fs::read(&target).unwrap(), before);
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[test]
    fn sqlite_failures_are_fixed_statuses_without_paths_or_raw_errors() {
        let temp = tempfile::tempdir().unwrap();
        let database = temp.path().join("PRIVATE-DATABASE.sqlite");
        fs::write(&database, b"not a sqlite database").unwrap();
        let before = fs::read(&database).unwrap();
        let info = database_info(Some(&database));
        let json = serde_json::to_string(&info).unwrap();
        assert!(json.contains("\"status\":\"unavailable\""));
        assert!(!json.contains("PRIVATE-DATABASE"));
        assert!(!json.contains("file is not a database"));
        assert_eq!(fs::read(&database).unwrap(), before);
    }

    #[test]
    fn failed_archive_creation_preserves_existing_target() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("existing.zip");
        fs::write(&target, b"keep-me").unwrap();
        assert!(write_archive(&target, b"{}").is_err());
        assert_eq!(fs::read(&target).unwrap(), b"keep-me");
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    #[test]
    fn archive_entry_paths_reject_traversal_and_non_allowlisted_entries() {
        for name in [
            "../diagnostic.json",
            "/diagnostic.json",
            "C:/diagnostic.json",
            "..\\diagnostic.json",
            "nested/diagnostic.json",
            "attachments/object.txt",
            "database.db",
            "README.txt\n",
            "./README.txt",
        ] {
            assert!(validate_archive_entry(name).is_err(), "{name:?}");
        }
        validate_archive_entry(DIAGNOSTIC_ENTRY).unwrap();
        validate_archive_entry(README_ENTRY).unwrap();
    }

    #[test]
    fn invalid_targets_fail_before_creating_output() {
        let temp = tempfile::tempdir().unwrap();
        for name in ["diagnostics.txt", "diagnostics"] {
            let target = temp.path().join(name);
            assert!(validate_target(&target).is_err());
            assert!(!target.exists());
        }
        let missing_parent = temp.path().join("missing").join("diagnostics.zip");
        assert!(export_blocking(
            missing_parent,
            DeploymentMode::Solo,
            crate::license::LicenseStatus {
                license: None,
                error: None
            }
        )
        .is_err());
        assert_eq!(fs::read_dir(temp.path()).unwrap().count(), 0);
    }
}
