use cablepilot_core::domain::edition::{Edition, License};
use std::fs::File;
use std::io::{Read, Write as _};
use std::path::{Path, PathBuf};
use time::OffsetDateTime;

const MAX_LICENSE_BYTES: u64 = 65_536;

#[derive(Debug, Clone, Default)]
pub struct LicenseStatus {
    pub license: Option<License>,
    pub error: Option<String>,
}

pub fn path() -> PathBuf {
    crate::config::data_dir().join("license.json")
}

pub fn load_at(now: OffsetDateTime) -> LicenseStatus {
    load_from_at(&path(), now)
}

fn load_from_at(path: &Path, now: OffsetDateTime) -> LicenseStatus {
    let bytes = match read_bounded(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return LicenseStatus {
                license: None,
                error: None,
            };
        }
        Err(error) => {
            return LicenseStatus {
                license: None,
                error: Some(format!("无法读取许可文件：{error}")),
            };
        }
    };
    match parse_bytes(&bytes, now) {
        Ok(license) => LicenseStatus {
            license: Some(license),
            error: None,
        },
        Err(error) => LicenseStatus {
            license: None,
            error: Some(error),
        },
    }
}

fn read_bounded(path: &Path) -> std::io::Result<Vec<u8>> {
    let file = File::open(path)?;
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut bytes = Vec::new();
    file.take(MAX_LICENSE_BYTES + 1).read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn parse_bytes(bytes: &[u8], now: OffsetDateTime) -> Result<License, String> {
    if bytes.len() > 65_536 {
        return Err("许可文件超过 64 KiB 限制".to_string());
    }
    let json = std::str::from_utf8(bytes).map_err(|_| "许可文件必须使用 UTF-8".to_string())?;
    License::parse(json, now)
}

pub fn import(source: &Path) -> Result<License, String> {
    let bytes = read_bounded(source).map_err(|error| format!("无法读取许可文件：{error}"))?;
    let license = parse_bytes(&bytes, OffsetDateTime::now_utc())?;
    let directory = crate::config::data_dir();
    std::fs::create_dir_all(&directory).map_err(|error| format!("无法创建配置目录：{error}"))?;
    let mut temporary = tempfile::NamedTempFile::new_in(&directory)
        .map_err(|error| format!("无法保存许可文件：{error}"))?;
    temporary
        .write_all(&bytes)
        .and_then(|_| temporary.as_file().sync_all())
        .map_err(|error| format!("无法保存许可文件：{error}"))?;
    temporary
        .persist(crate::license::path())
        .map_err(|_| "无法替换许可文件".to_string())?;
    Ok(license)
}

pub fn status_text(status: &LicenseStatus, edition: Edition) -> String {
    match (&status.license, &status.error) {
        (Some(license), _) if !license.edition.supports(edition) => format!(
            "许可版本 {} 低于当前部署 {}；仅作提示，不阻止数据访问",
            license.edition.label(),
            edition.label()
        ),
        (Some(license), _) => format!(
            "{} · {} · {} 项功能",
            license.edition.label(),
            license.licensee,
            license.feature_flags.len()
        ),
        (None, Some(error)) => error.clone(),
        (None, None) => format!("未导入；当前按 {} 基础功能运行", edition.label()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use time::macros::datetime;

    #[test]
    fn missing_and_expired_files_are_distinguished() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("license.json");
        let missing = load_from_at(&path, datetime!(2026-11-30 00:00 UTC));
        assert!(missing.license.is_none() && missing.error.is_none());
        std::fs::write(
            &path,
            r#"{"schema_version":1,"product":"CablePilot","edition":"solo","licensee":"示例","valid_until":"2026-01-01"}"#,
        )
        .unwrap();
        let expired = load_from_at(&path, datetime!(2026-11-30 00:00 UTC));
        assert!(expired.license.is_none());
        assert!(expired.error.as_deref().unwrap().contains("过期"));
    }
}
