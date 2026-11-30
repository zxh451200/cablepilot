//! 本机配置：数据目录和已确认的使用方式。
//!
//! 只有向导里点了“确认并继续”才会写 `setup.json`；文件不存在就表示还没选择，下次启动继续显示向导。
//! Business 模式配对成功后，服务器地址和加密后的访问令牌也保存在这个文件里。

use crate::backend::ServerConfig;
use cablepilot_core::domain::deployment::DeploymentMode;
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SoloOperator {
    #[default]
    Operator,
    Reviewer,
}

impl SoloOperator {
    pub fn user_id(self) -> uuid::Uuid {
        let name = match self {
            Self::Operator => "cablepilot:solo:operator",
            Self::Reviewer => "cablepilot:solo:reviewer",
        };
        uuid::Uuid::new_v5(&uuid::Uuid::NAMESPACE_URL, name.as_bytes())
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Operator => "本机操作员",
            Self::Reviewer => "本机复核员",
        }
    }
}

#[derive(Debug, Clone)]
pub struct LocalConfig {
    pub mode: DeploymentMode,
    /// Business 模式配对成功后写入；Solo 模式为空。
    pub business: Option<ServerConfig>,
    /// 恢复备份后启用新的 SQLite 文件；原数据库保留不覆盖。
    pub solo_database: Option<PathBuf>,
    pub solo_operator: SoloOperator,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowState {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub maximized: bool,
}

impl WindowState {
    pub fn clamped_to_displays(mut self, displays: &[(f32, f32, f32, f32)]) -> Self {
        let Some((left, top, right, bottom)) = displays.iter().copied().max_by(|a, b| {
            visible_area(self, *a)
                .partial_cmp(&visible_area(self, *b))
                .unwrap_or(std::cmp::Ordering::Equal)
        }) else {
            return self;
        };
        let display_width = (right - left).max(1.);
        let display_height = (bottom - top).max(1.);
        self.width = self
            .width
            .clamp(960_f32.min(display_width), display_width.max(1.));
        self.height = self
            .height
            .clamp(640_f32.min(display_height), display_height.max(1.));
        let max_x = (right - 120.).max(left);
        let max_y = (bottom - 80.).max(top);
        self.x = self.x.clamp((left - self.width + 120.).min(max_x), max_x);
        self.y = self.y.clamp((top - self.height + 80.).min(max_y), max_y);
        self
    }
}

fn visible_area(window: WindowState, display: (f32, f32, f32, f32)) -> f32 {
    let width = (window.x + window.width).min(display.2) - window.x.max(display.0);
    let height = (window.y + window.height).min(display.3) - window.y.max(display.1);
    width.max(0.) * height.max(0.)
}

fn window_state_path() -> PathBuf {
    data_dir().join("window-state.json")
}

pub fn load_window_state() -> Option<WindowState> {
    let state: WindowState =
        serde_json::from_str(&std::fs::read_to_string(window_state_path()).ok()?).ok()?;
    ([state.x, state.y, state.width, state.height]
        .iter()
        .all(|value| value.is_finite())
        && state.width > 0.
        && state.height > 0.)
        .then_some(state)
}

pub fn save_window_state(state: WindowState) -> std::io::Result<()> {
    std::fs::create_dir_all(data_dir())?;
    let text = serde_json::to_string_pretty(&state).map_err(std::io::Error::other)?;
    std::fs::write(window_state_path(), text)
}

pub fn current_solo_operator() -> SoloOperator {
    load()
        .map(|config| config.solo_operator)
        .unwrap_or_default()
}

pub const DEFAULT_BACKUP_RETENTION: u32 = 14;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BackupFrequency {
    #[default]
    Daily,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoBackupConfig {
    #[serde(default = "default_auto_backup_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub frequency: BackupFrequency,
    #[serde(default = "default_backup_retention")]
    pub retention: u32,
    #[serde(default = "default_backup_directory")]
    pub directory: PathBuf,
}

impl Default for AutoBackupConfig {
    fn default() -> Self {
        Self {
            enabled: default_auto_backup_enabled(),
            frequency: BackupFrequency::default(),
            retention: default_backup_retention(),
            directory: default_backup_directory(),
        }
    }
}

fn default_auto_backup_enabled() -> bool {
    true
}

fn default_backup_retention() -> u32 {
    DEFAULT_BACKUP_RETENTION
}

fn default_backup_directory() -> PathBuf {
    data_dir().join("backups")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateChannel {
    #[default]
    Stable,
    Beta,
}

impl UpdateChannel {
    pub fn label(self) -> &'static str {
        match self {
            Self::Stable => "稳定版",
            Self::Beta => "测试版",
        }
    }

    pub(crate) fn as_updater(self) -> cablepilot_updater::Channel {
        match self {
            Self::Stable => cablepilot_updater::Channel::Stable,
            Self::Beta => cablepilot_updater::Channel::Beta,
        }
    }
}

/// 更新源只保存公开端点、渠道和调用者固定的签名身份；不保存令牌、证书或私钥。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateConfig {
    pub manifest_url: String,
    pub channel: UpdateChannel,
    pub publisher: String,
    pub certificate_sha256: String,
    pub install_dir: Option<PathBuf>,
    pub auto_check: bool,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            manifest_url: String::new(),
            channel: UpdateChannel::Stable,
            publisher: String::new(),
            certificate_sha256: String::new(),
            install_dir: None,
            auto_check: false,
        }
    }
}

impl UpdateConfig {
    pub fn sanitized(mut self) -> Self {
        self.manifest_url = self.manifest_url.trim().to_string();
        self.publisher = self.publisher.trim().to_string();
        self.certificate_sha256 = self.certificate_sha256.trim().to_ascii_lowercase();
        self
    }

    pub fn validate(&self) -> Result<(), String> {
        if !self.manifest_url.trim().is_empty() {
            validate_https_url(&self.manifest_url)?;
        }
        let has_publisher = !self.publisher.trim().is_empty();
        let has_fingerprint = !self.certificate_sha256.trim().is_empty();
        if has_publisher || has_fingerprint || !self.manifest_url.trim().is_empty() {
            let signature = cablepilot_updater::SignatureExpectation {
                publisher: self.publisher.trim().to_string(),
                certificate_sha256: self.certificate_sha256.trim().to_string(),
            };
            cablepilot_updater::validate_signature_expectation(&signature).map_err(|error| {
                if !has_publisher {
                    "请填写签名发布者主题".to_string()
                } else if !has_fingerprint {
                    "请填写签名证书 SHA-256".to_string()
                } else {
                    format!("签名固定信息无效：{error}")
                }
            })?;
        }
        if let Some(directory) = &self.install_dir {
            if directory.as_os_str().is_empty() || !directory.is_absolute() {
                return Err("安装目录必须是绝对路径".to_string());
            }
        }
        Ok(())
    }

    pub fn validate_for_check(&self) -> Result<(), String> {
        self.validate()?;
        if self.manifest_url.trim().is_empty() {
            return Err("尚未配置 HTTPS 更新清单地址".to_string());
        }
        Ok(())
    }

    pub fn trusted_signature(&self) -> Result<cablepilot_updater::SignatureExpectation, String> {
        self.validate_for_check()?;
        Ok(cablepilot_updater::SignatureExpectation {
            publisher: self.publisher.trim().to_string(),
            certificate_sha256: self.certificate_sha256.trim().to_string(),
        })
    }
}

/// 所有请求与重定向都只能使用无凭据的 HTTPS URL。
pub(crate) fn validate_https_url(value: &str) -> Result<reqwest::Url, String> {
    let url = reqwest::Url::parse(value.trim()).map_err(|_| "更新地址不是有效 URL".to_string())?;
    if url.scheme() != "https" {
        return Err("更新地址和重定向必须使用 HTTPS".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("更新地址不能包含账号或密码".to_string());
    }
    if url.host_str().is_none_or(|host| host.trim().is_empty()) {
        return Err("更新地址缺少有效主机名".to_string());
    }
    Ok(url)
}

#[derive(Serialize, Deserialize)]
struct StoredLocalConfig {
    mode: DeploymentMode,
    #[serde(default)]
    business: Option<StoredServerConfig>,
    #[serde(default)]
    solo_database: Option<PathBuf>,
    #[serde(default)]
    solo_operator: SoloOperator,
    /// 旧 setup.json 没有这个字段时启用默认的每日自动备份。
    #[serde(default)]
    auto_backup: AutoBackupConfig,
    /// 公开更新配置；老配置没有更新源时保持为空。
    #[serde(default)]
    update: UpdateConfig,
}

#[derive(Serialize, Deserialize)]
struct StoredServerConfig {
    server_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    api_token_encrypted: Option<String>,
    #[serde(default, skip_serializing)]
    api_token: Option<String>,
}

impl TryFrom<&LocalConfig> for StoredLocalConfig {
    type Error = String;

    fn try_from(config: &LocalConfig) -> Result<Self, Self::Error> {
        let business = config
            .business
            .as_ref()
            .map(|business| {
                Ok::<StoredServerConfig, String>(StoredServerConfig {
                    server_url: business.server_url.clone(),
                    api_token_encrypted: Some(protect_token(&business.api_token)?),
                    api_token: None,
                })
            })
            .transpose()?;
        Ok(StoredLocalConfig {
            mode: config.mode,
            business,
            solo_database: config.solo_database.clone(),
            solo_operator: config.solo_operator,
            auto_backup: AutoBackupConfig::default(),
            update: UpdateConfig::default(),
        })
    }
}

impl StoredLocalConfig {
    fn into_config(self) -> Option<LocalConfig> {
        let business = self.business.as_ref().and_then(|business| {
            let token = if let Some(encrypted) = business.api_token_encrypted.as_deref() {
                unprotect_token(encrypted).ok()?
            } else {
                business.api_token.clone()?
            };
            Some(ServerConfig {
                server_url: business.server_url.clone(),
                api_token: token,
            })
        });
        if self.business.is_some() && business.is_none() {
            return None;
        }
        Some(LocalConfig {
            mode: self.mode,
            business,
            solo_database: self.solo_database,
            solo_operator: self.solo_operator,
        })
    }
}

impl Serialize for LocalConfig {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        StoredLocalConfig::try_from(self)
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for LocalConfig {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        StoredLocalConfig::deserialize(deserializer)?
            .into_config()
            .ok_or_else(|| serde::de::Error::custom("企业访问令牌无法解密，请重新配对"))
    }
}

/// 数据目录：
/// - Windows：`%LOCALAPPDATA%\CablePilot`
/// - macOS：`~/Library/Application Support/CablePilot`
/// - Linux：`~/.local/share/CablePilot`
///
/// 开发时可以用环境变量 `CABLEPILOT_DATA_DIR` 指定别的目录。
pub fn data_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("CABLEPILOT_DATA_DIR") {
        return PathBuf::from(dir);
    }
    let dirs = ProjectDirs::from("com", "CablePilot", "CablePilot");
    match dirs {
        Some(dirs) => dirs.data_local_dir().to_path_buf(),
        None => PathBuf::from("./cablepilot-data"),
    }
}

/// SQLite 数据库文件位置（Solo 模式）。
pub fn database_path() -> PathBuf {
    load()
        .and_then(|config| config.solo_database)
        .unwrap_or_else(|| data_dir().join("data").join("cablepilot.db"))
}

/// Solo 附件对象根目录。桌面端与附件后端必须使用同一个派生规则。
pub fn attachments_path() -> PathBuf {
    attachments_path_for(&database_path())
}

/// 任意账套数据库对应的附件对象根目录，例如 `books.sqlite` → `books.attachments`。
pub fn attachments_path_for(database: &Path) -> PathBuf {
    database.with_extension("attachments")
}

fn config_path() -> PathBuf {
    data_dir().join("setup.json")
}

/// 读取配置；没有配置（还没走过向导）时返回 `None`。
pub fn load() -> Option<LocalConfig> {
    let text = std::fs::read_to_string(config_path());
    if text.is_err() {
        return None;
    }
    serde_json::from_str(&text.unwrap()).ok()
}

/// 保存配置。
pub fn save(config: &LocalConfig) -> std::io::Result<()> {
    std::fs::create_dir_all(data_dir())?;
    let mut stored = StoredLocalConfig::try_from(config).map_err(std::io::Error::other)?;
    // LocalConfig 不持有备份偏好；其他模块保存连接或恢复位置时不能把用户设置重置。
    stored.auto_backup = existing_auto_backup_config();
    stored.update = existing_update_config();
    save_stored(&stored)
}

pub fn set_solo_operator(operator: SoloOperator) -> std::io::Result<()> {
    let mut config = load()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "本机账套配置不存在"))?;
    config.solo_operator = operator;
    save(&config)
}

/// 读取自动备份偏好；旧配置或配置尚未创建时使用产品默认值。
pub fn auto_backup_config() -> AutoBackupConfig {
    existing_auto_backup_config()
}

/// 只更新自动备份开关，保留 setup.json 中的企业令牌、数据库位置和其他字段。
pub fn set_auto_backup_enabled(enabled: bool) -> std::io::Result<()> {
    let path = config_path();
    let text = std::fs::read_to_string(&path).map_err(|e| {
        std::io::Error::new(
            e.kind(),
            format!("读取本机配置失败：{}（{}）", path.display(), e),
        )
    })?;
    let mut stored: StoredLocalConfig = serde_json::from_str(&text).map_err(|e| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("解析本机配置失败：{e}"),
        )
    })?;
    stored.auto_backup.enabled = enabled;
    save_stored(&stored)
}

fn existing_auto_backup_config() -> AutoBackupConfig {
    std::fs::read_to_string(config_path())
        .ok()
        .and_then(|text| serde_json::from_str::<StoredLocalConfig>(&text).ok())
        .map(|stored| stored.auto_backup)
        .unwrap_or_default()
}

pub fn update_config() -> UpdateConfig {
    existing_update_config()
}

/// 只更新公开更新配置，保留企业 DPAPI 令牌、数据库位置和备份偏好。
pub fn set_update_config(update: UpdateConfig) -> std::io::Result<()> {
    update.validate().map_err(std::io::Error::other)?;
    let path = config_path();
    let text = std::fs::read_to_string(&path).map_err(|error| {
        std::io::Error::new(
            error.kind(),
            format!("读取本机配置失败：{}（{}）", path.display(), error),
        )
    })?;
    let mut stored: StoredLocalConfig = serde_json::from_str(&text).map_err(|error| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("解析本机配置失败：{error}"),
        )
    })?;
    stored.update = update.sanitized();
    save_stored(&stored)
}

fn existing_update_config() -> UpdateConfig {
    std::fs::read_to_string(config_path())
        .ok()
        .and_then(|text| serde_json::from_str::<StoredLocalConfig>(&text).ok())
        .map(|stored| stored.update)
        .unwrap_or_default()
}

fn save_stored(stored: &StoredLocalConfig) -> std::io::Result<()> {
    let text =
        serde_json::to_string_pretty(&stored).map_err(|e| std::io::Error::other(e.to_string()))?;
    std::fs::write(config_path(), text)
}

#[cfg(target_os = "windows")]
fn protect_token(token: &str) -> Result<String, String> {
    dpapi(true, token.as_bytes()).map(hex::encode)
}

#[cfg(target_os = "windows")]
fn unprotect_token(token: &str) -> Result<String, String> {
    let bytes = hex::decode(token).map_err(|e| format!("令牌编码无效：{e}"))?;
    let plain = dpapi(false, &bytes)?;
    String::from_utf8(plain).map_err(|e| format!("令牌内容无效：{e}"))
}

#[cfg(target_os = "windows")]
fn dpapi(protect: bool, input: &[u8]) -> Result<Vec<u8>, String> {
    use windows_sys::Win32::Foundation::{GetLastError, LocalFree, BOOL};
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    let source = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(input.len()).map_err(|_| "令牌过长".to_string())?,
        pbData: input.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    let ok: BOOL = unsafe {
        if protect {
            CryptProtectData(
                &source,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &source,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
    };
    if ok == 0 {
        return Err(format!("Windows 令牌保护失败：{}", unsafe {
            GetLastError()
        }));
    }
    let result = unsafe {
        if output.cbData == 0 {
            LocalFree(output.pbData.cast());
            return Ok(Vec::new());
        }
        let bytes = std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec();
        LocalFree(output.pbData.cast());
        bytes
    };
    Ok(result)
}

#[cfg(not(target_os = "windows"))]
fn protect_token(_token: &str) -> Result<String, String> {
    Err("当前平台不支持安全保存企业访问令牌，请使用 Windows 客户端".into())
}

#[cfg(not(target_os = "windows"))]
fn unprotect_token(_token: &str) -> Result<String, String> {
    Err("当前平台不支持解密企业访问令牌，请使用 Windows 客户端".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_state_restores_visible_geometry() {
        let state = WindowState {
            x: 80.,
            y: 60.,
            width: 1100.,
            height: 760.,
            maximized: false,
        };
        let restored: WindowState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert_eq!(restored, state);
    }

    #[test]
    fn window_state_moves_back_from_disconnected_display() {
        let state = WindowState {
            x: -5000.,
            y: 80.,
            width: 1280.,
            height: 800.,
            maximized: false,
        };
        let restored = state.clamped_to_displays(&[(0., 0., 1920., 1080.)]);
        assert_eq!(restored.x, -1160.);
        assert_eq!(restored.y, 80.);
        assert_eq!(restored.width, 1280.);
        assert_eq!(restored.height, 800.);
    }

    #[test]
    fn window_state_fits_smaller_display() {
        let state = WindowState {
            x: 2000.,
            y: 100.,
            width: 2000.,
            height: 1400.,
            maximized: true,
        };
        let restored = state.clamped_to_displays(&[(0., 0., 1280., 720.)]);
        assert_eq!(restored.width, 1280.);
        assert_eq!(restored.height, 720.);
        assert!(restored.x <= 1160.);
        assert!(restored.y <= 640.);
        assert!(restored.maximized);
    }

    #[test]
    fn window_state_fits_display_smaller_than_preferred_minimum() {
        let state = WindowState {
            x: 0.,
            y: 0.,
            width: 1280.,
            height: 800.,
            maximized: false,
        };
        let restored = state.clamped_to_displays(&[(0., 0., 640., 480.)]);
        assert_eq!(restored.width, 640.);
        assert_eq!(restored.height, 480.);
    }

    #[test]
    fn solo_operators_have_stable_distinct_identities() {
        assert_eq!(
            SoloOperator::Operator.user_id(),
            SoloOperator::Operator.user_id()
        );
        assert_ne!(
            SoloOperator::Operator.user_id(),
            SoloOperator::Reviewer.user_id()
        );
    }

    #[test]
    fn attachment_directory_is_derived_from_database_extension() {
        assert_eq!(
            attachments_path_for(Path::new("data/books.sqlite")),
            PathBuf::from("data/books.attachments")
        );
        assert_eq!(
            attachments_path_for(Path::new("data/cablepilot.db")),
            PathBuf::from("data/cablepilot.attachments")
        );
    }

    #[test]
    fn legacy_plain_token_config_still_loads() {
        let config: LocalConfig = serde_json::from_str(
            r#"{"mode":"business","business":{"server_url":"http://localhost:8080","api_token":"legacy-token"}}"#,
        )
        .unwrap();
        assert_eq!(config.business.unwrap().api_token, "legacy-token");
    }

    #[test]
    fn legacy_config_gets_default_auto_backup_and_no_update_endpoint() {
        let stored: StoredLocalConfig = serde_json::from_str(r#"{"mode":"solo"}"#).unwrap();
        assert!(stored.auto_backup.enabled);
        assert_eq!(stored.auto_backup.frequency, BackupFrequency::Daily);
        assert_eq!(stored.auto_backup.retention, 14);
        assert_eq!(stored.auto_backup.directory, data_dir().join("backups"));
        assert!(stored.update.manifest_url.is_empty());
        assert!(!stored.update.auto_check);
        assert_eq!(stored.update.channel, UpdateChannel::Stable);
    }

    #[test]
    fn update_config_validates_endpoint_and_caller_pinned_signer() {
        let mut update = UpdateConfig {
            manifest_url: "https://updates.example.com/releases/update.json".into(),
            channel: UpdateChannel::Beta,
            publisher: "CN=CablePilot Release, O=Example".into(),
            certificate_sha256: "AB".repeat(32),
            install_dir: Some(std::env::temp_dir().join("CablePilot")),
            auto_check: true,
        }
        .sanitized();
        update.validate().unwrap();
        update.validate_for_check().unwrap();
        assert_eq!(update.certificate_sha256, "ab".repeat(32));
        assert_eq!(
            update.trusted_signature().unwrap().publisher,
            update.publisher
        );

        for url in [
            "http://updates.example.com/update.json",
            "https://user:secret@updates.example.com/update.json",
            "https://user@updates.example.com/update.json",
            "https:///update.json",
            "not-a-url",
        ] {
            update.manifest_url = url.into();
            assert!(update.validate().is_err(), "accepted {url}");
        }

        update.manifest_url = "https://updates.example.com/update.json".into();
        update.publisher.clear();
        assert!(update.validate().is_err());
        update.publisher = "CN=CablePilot Release".into();
        update.certificate_sha256 = "ab".repeat(31);
        assert!(update.validate().is_err());
        update.certificate_sha256 = "ab".repeat(32);
        update.install_dir = Some(PathBuf::from("relative/path"));
        assert!(update.validate().is_err());
    }

    #[test]
    fn update_settings_round_trip_without_credentials_or_certificate_blobs() {
        let update = UpdateConfig {
            manifest_url: "https://updates.example.com/update.json".into(),
            channel: UpdateChannel::Beta,
            publisher: "CN=CablePilot Release".into(),
            certificate_sha256: "cd".repeat(32),
            install_dir: None,
            auto_check: true,
        };
        let stored = StoredLocalConfig {
            mode: DeploymentMode::Solo,
            business: None,
            solo_database: None,
            solo_operator: SoloOperator::default(),
            auto_backup: AutoBackupConfig::default(),
            update: update.clone(),
        };
        let json = serde_json::to_string(&stored).unwrap();
        assert!(!json.contains("api_token"));
        assert!(!json.contains("private_key"));
        let loaded: StoredLocalConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.update, update);
        assert!(loaded.auto_backup.enabled);
    }

    #[test]
    fn partial_auto_backup_config_uses_missing_field_defaults() {
        let stored: StoredLocalConfig =
            serde_json::from_str(r#"{"mode":"solo","auto_backup":{"enabled":false}}"#).unwrap();
        assert!(!stored.auto_backup.enabled);
        assert_eq!(stored.auto_backup.frequency, BackupFrequency::Daily);
        assert_eq!(stored.auto_backup.retention, 14);
        assert_eq!(stored.auto_backup.directory, data_dir().join("backups"));
    }

    #[test]
    fn auto_backup_config_round_trips() {
        let settings = AutoBackupConfig {
            enabled: false,
            frequency: BackupFrequency::Daily,
            retention: 14,
            directory: PathBuf::from("backups"),
        };
        let stored = StoredLocalConfig {
            mode: DeploymentMode::Solo,
            business: None,
            solo_database: None,
            solo_operator: SoloOperator::default(),
            auto_backup: settings.clone(),
            update: UpdateConfig::default(),
        };
        let loaded: StoredLocalConfig =
            serde_json::from_str(&serde_json::to_string(&stored).unwrap()).unwrap();
        assert_eq!(loaded.auto_backup, settings);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn business_token_is_encrypted_on_disk_and_round_trips() {
        let config = LocalConfig {
            mode: DeploymentMode::Business,
            business: Some(ServerConfig {
                server_url: "http://localhost:8080".into(),
                api_token: "用户令牌-123".into(),
            }),
            solo_database: None,
            solo_operator: SoloOperator::Reviewer,
        };
        let json = serde_json::to_string(&config).unwrap();
        assert!(!json.contains("用户令牌-123"));
        assert!(json.contains("api_token_encrypted"));
        let loaded: LocalConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.business.unwrap().api_token, "用户令牌-123");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn dpapi_rejects_modified_ciphertext() {
        let encrypted = protect_token("secret").unwrap();
        let mut bytes = hex::decode(&encrypted).unwrap();
        bytes[0] ^= 0xff;
        assert!(unprotect_token(&hex::encode(bytes)).is_err());
    }
}
