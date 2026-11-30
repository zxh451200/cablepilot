//! 桌面更新客户端：严格 HTTPS 下载、调用者固定签名身份、策略与 Authenticode 校验。
//!
//! 更新清单不包含下载地址；包名只能相对清单 URL 解析，并且始终限制在同源 HTTPS。
//! 自动检查只产生通知，下载和安装永远是单独的用户操作。

use crate::app::CablePilotApp;
use crate::config::{self, validate_https_url, UpdateChannel, UpdateConfig};
use cablepilot_core::domain::deployment::DeploymentMode;
use cablepilot_updater::{
    apply_update, check_update, load_manifest, stage_artifact, validate_file_name, ApplyAction,
    ApplyOptions, ApplyReport, Distribution, InstalledRelease, UpdateDecision, UpdateManifest,
    UpdaterError, WindowsAuthenticodeVerifier, MAX_ARTIFACT_BYTES, PORTABLE_EXECUTABLE,
    SUPPORTED_TARGET,
};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::gpui_base::Selectable;
use gpui_kit::{AnyElement, AppContext, Context, Entity, Styled, Subscription, Window};
use reqwest::header::{ACCEPT, USER_AGENT};
use reqwest::{Client, StatusCode, Url};
use std::fmt::Write as _;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::TempDir;
use tokio::fs::File;
use tokio::io::AsyncWriteExt;

pub(crate) const MAX_MANIFEST_BYTES: u64 = 64 * 1024;
const MAX_REDIRECTS: usize = 5;
const MANIFEST_TIMEOUT: Duration = Duration::from_secs(30);
const ARTIFACT_TIMEOUT: Duration = Duration::from_secs(30 * 60);

#[derive(Debug)]
pub(crate) enum UpdateError {
    Config(String),
    Network(String),
    Http(u16),
    Redirect(String),
    DeclaredSize { actual: u64, limit: u64 },
    SizeMismatch { expected: u64, actual: u64 },
    Io(String),
    Json(String),
    Policy(UpdaterError),
    PortableRunning,
    Task(String),
}

impl UpdateError {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Config(message) => message.clone(),
            Self::Network(message) => format!("更新网络请求失败：{message}"),
            Self::Http(status) => format!("更新服务器返回 HTTP {status}"),
            Self::Redirect(message) => format!("更新重定向不安全：{message}"),
            Self::DeclaredSize { actual, limit } => {
                format!("更新文件声明大小 {actual} 字节，超过 {limit} 字节上限")
            }
            Self::SizeMismatch { expected, actual } => {
                format!("更新文件大小不一致：预期 {expected} 字节，实际 {actual} 字节")
            }
            Self::Io(message) => format!("更新文件操作失败：{message}"),
            Self::Json(message) => format!("更新清单解析失败：{message}"),
            Self::Policy(error) => policy_message(error),
            Self::PortableRunning => {
                "便携版正在运行，不能替换当前 CablePilot.exe；请完全退出后使用外部更新程序".into()
            }
            Self::Task(message) => format!("更新任务异常：{message}"),
        }
    }
}

impl From<UpdaterError> for UpdateError {
    fn from(error: UpdaterError) -> Self {
        match error {
            UpdaterError::Io(error) => Self::Io(error.to_string()),
            UpdaterError::Json(error) => Self::Json(error.to_string()),
            other => Self::Policy(other),
        }
    }
}

fn policy_message(error: &UpdaterError) -> String {
    match error {
        UpdaterError::ChannelMismatch { .. } => "更新渠道与当前客户端不一致".into(),
        UpdaterError::DowngradeRejected { .. } => "安全策略拒绝安装较低版本".into(),
        UpdaterError::UnsupportedTarget(_) => "更新包不支持当前 Windows 目标".into(),
        UpdaterError::TrustAnchorMismatch => "更新清单的签名身份与固定发布者不一致".into(),
        UpdaterError::Unsigned => "更新包没有有效 Authenticode 签名".into(),
        UpdaterError::InvalidSignature { status } => {
            format!("更新包 Authenticode 签名无效：{status}")
        }
        UpdaterError::PublisherMismatch { .. } => "更新包签名发布者与固定值不一致".into(),
        UpdaterError::CertificateMismatch { .. } => "更新包签名证书 SHA-256 与固定值不一致".into(),
        UpdaterError::BackupRequired => "安装前必须确认本地 SQLite 账套已完成一致备份".into(),
        UpdaterError::PortableReplaceFailed {
            message,
            backup_path,
        } => {
            let mut text = format!("便携版替换失败：{message}");
            if let Some(path) = backup_path {
                let _ = write!(text, "；原程序备份保留在 {}", path.display());
            }
            text.push_str("。若程序正在运行，请完全退出并使用外部更新程序");
            text
        }
        UpdaterError::HashMismatch { .. } => "更新包 SHA-256 校验失败".into(),
        UpdaterError::SizeMismatch { .. } => "更新包大小校验失败".into(),
        UpdaterError::UnsafePath(_) => "更新包路径不安全".into(),
        UpdaterError::Manifest(message) => format!("更新清单无效：{message}"),
        UpdaterError::AuthenticodeUnavailable => "当前平台不支持 Authenticode 更新验证".into(),
        UpdaterError::InstallerFailed(code) => format!("安装程序失败，退出码 {code}").into(),
        UpdaterError::InstallerStart(message) => format!("无法启动安装程序：{message}"),
        UpdaterError::MissingExecutable => "便携更新包缺少 CablePilot.exe".into(),
        UpdaterError::Zip(message) => format!("便携更新包 ZIP 无效：{message}"),
        UpdaterError::Version(message) => format!("版本号无效：{message}"),
        UpdaterError::InvalidManifestSignature => "更新清单的分离签名无效".into(),
        UpdaterError::ManifestSignatureKeyMissing => "签名证书未提供清单 RSA 公钥".into(),
        UpdaterError::AuthenticodeTool(message) => format!("Authenticode 验证工具失败：{message}"),
        UpdaterError::Io(message) => format!("更新文件操作失败：{message}"),
        UpdaterError::Json(message) => format!("更新清单解析失败：{message}"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UpdateCheck {
    pub(crate) decision: UpdateDecision,
    pub(crate) manifest: UpdateManifest,
}

pub(crate) struct PreparedArtifact {
    _directory: TempDir,
    manifest_path: PathBuf,
    package_path: PathBuf,
    pub(crate) manifest: UpdateManifest,
    pub(crate) source: UpdateConfig,
    pub(crate) installed: InstalledRelease,
}

struct FetchedManifest {
    _directory: TempDir,
    path: PathBuf,
    url: Url,
    manifest: UpdateManifest,
}

pub(crate) fn client() -> Result<Client, UpdateError> {
    Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .build()
        .map_err(|error| UpdateError::Network(error.without_url().to_string()))
}

pub(crate) fn installed_release(channel: UpdateChannel) -> Result<InstalledRelease, UpdateError> {
    Ok(InstalledRelease {
        version: env!("CARGO_PKG_VERSION")
            .parse()
            .map_err(|error| UpdateError::Config(format!("当前客户端版本无效：{error}")))?,
        channel: channel.as_updater(),
        target: SUPPORTED_TARGET.to_string(),
    })
}

pub(crate) async fn check_for_update(
    client: Client,
    update: UpdateConfig,
    installed: InstalledRelease,
) -> Result<UpdateCheck, UpdateError> {
    let fetched = fetch_manifest(client, &update).await?;
    let decision = evaluate_manifest(&fetched.manifest, &update, &installed)?;
    Ok(UpdateCheck {
        decision,
        manifest: fetched.manifest,
    })
}

pub(crate) async fn download_and_verify(
    client: Client,
    update: UpdateConfig,
    installed: InstalledRelease,
) -> Result<PreparedArtifact, UpdateError> {
    let fetched = fetch_manifest(client, &update).await?;
    evaluate_manifest(&fetched.manifest, &update, &installed)?;
    let artifact_url = resolve_artifact_url(&fetched.url, &fetched.manifest.artifact)?;
    let package_path = fetched._directory.path().join(&fetched.manifest.artifact);
    let response = send(
        client.clone(),
        artifact_url,
        "application/octet-stream",
        ARTIFACT_TIMEOUT,
    )
    .await?;
    stream_response(
        response,
        &package_path,
        MAX_ARTIFACT_BYTES,
        Some(fetched.manifest.size_bytes),
    )
    .await?;

    let trusted = update.trusted_signature().map_err(UpdateError::Config)?;
    let manifest = fetched.manifest.clone();
    let staging_root = fetched._directory.path().to_path_buf();
    let package = package_path.clone();
    tokio::task::spawn_blocking(move || {
        stage_artifact(
            &package,
            &manifest,
            &trusted,
            &staging_root,
            &WindowsAuthenticodeVerifier,
        )
        .map(|_| ())
    })
    .await
    .map_err(|error| UpdateError::Task(error.to_string()))??;

    Ok(PreparedArtifact {
        _directory: fetched._directory,
        manifest_path: fetched.path,
        package_path,
        manifest: fetched.manifest,
        source: update,
        installed,
    })
}

/// 安装开始后，任何 I/O/安装器错误都不能证明目标未改变；必须锁定本次更新。
fn installation_outcome_unknown(error: &UpdateError) -> bool {
    match error {
        UpdateError::Io(_) | UpdateError::Task(_) => true,
        UpdateError::Policy(
            UpdaterError::InstallerFailed(_)
            | UpdaterError::InstallerStart(_)
            | UpdaterError::PortableReplaceFailed { .. },
        ) => true,
        _ => false,
    }
}

pub(crate) fn apply_prepared(
    prepared: std::sync::Arc<PreparedArtifact>,
    mode: DeploymentMode,
    backup_confirmed: bool,
) -> Result<ApplyReport, UpdateError> {
    let update = &prepared.source;
    let trusted = update.trusted_signature().map_err(UpdateError::Config)?;
    let installed = installed_release(update.channel)?;
    let current_exe =
        std::env::current_exe().map_err(|error| UpdateError::Io(error.to_string()))?;
    let install_dir = update.install_dir.clone().unwrap_or_else(|| {
        current_exe
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf()
    });
    if prepared.manifest.distribution == Distribution::PortableZip {
        ensure_portable_not_running(&install_dir.join(PORTABLE_EXECUTABLE), &current_exe)?;
    }
    let options = ApplyOptions {
        installed,
        install_dir,
        data_dir: (mode == DeploymentMode::Solo).then(config::data_dir),
        database_path: (mode == DeploymentMode::Solo).then(config::database_path),
        backup_confirmed: backup_confirmed && mode == DeploymentMode::Solo,
    };
    apply_update(
        &prepared.manifest_path,
        &prepared.package_path,
        &trusted,
        &options,
        &WindowsAuthenticodeVerifier,
    )
    .map_err(UpdateError::from)
}

async fn fetch_manifest(
    client: Client,
    update: &UpdateConfig,
) -> Result<FetchedManifest, UpdateError> {
    let url = validate_https_url(&update.manifest_url).map_err(UpdateError::Config)?;
    update.trusted_signature().map_err(UpdateError::Config)?;
    let response = send(client, url, "application/json", MANIFEST_TIMEOUT).await?;
    let manifest_url = response.url().clone();
    let directory = tempfile::tempdir().map_err(|error| UpdateError::Io(error.to_string()))?;
    let path = directory.path().join("update.json");
    stream_response(response, &path, MAX_MANIFEST_BYTES, None).await?;
    let manifest = load_manifest(&path)?;
    manifest.validate_trust_anchor(&update.trusted_signature().map_err(UpdateError::Config)?)?;
    Ok(FetchedManifest {
        _directory: directory,
        path,
        url: manifest_url,
        manifest,
    })
}

fn evaluate_manifest(
    manifest: &UpdateManifest,
    update: &UpdateConfig,
    installed: &InstalledRelease,
) -> Result<UpdateDecision, UpdateError> {
    manifest.validate_trust_anchor(&update.trusted_signature().map_err(UpdateError::Config)?)?;
    Ok(check_update(manifest, installed)?)
}

/// 手动处理每个重定向，拒绝 HTTPS 降级、凭据和跨源跳转。
async fn send(
    client: Client,
    initial: Url,
    accept: &str,
    timeout: Duration,
) -> Result<reqwest::Response, UpdateError> {
    let origin = initial.origin().ascii_serialization();
    let mut current = initial;
    for redirect_count in 0..=MAX_REDIRECTS {
        let response = client
            .get(current.clone())
            .header(ACCEPT, accept)
            .header(
                USER_AGENT,
                concat!("CablePilot/", env!("CARGO_PKG_VERSION")),
            )
            .timeout(timeout)
            .send()
            .await
            .map_err(|error| UpdateError::Network(error.without_url().to_string()))?;
        let response_url = response.url().clone();
        validate_https_url(response_url.as_str()).map_err(UpdateError::Redirect)?;
        if !same_origin(&origin, &response_url) {
            return Err(UpdateError::Redirect("重定向离开了更新源同源范围".into()));
        }
        if response.status().is_redirection() {
            if redirect_count == MAX_REDIRECTS {
                return Err(UpdateError::Redirect("重定向次数过多".into()));
            }
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| UpdateError::Redirect("重定向缺少 Location".into()))?;
            let next = current
                .join(location)
                .map_err(|_| UpdateError::Redirect("Location 不是有效 URL".into()))?;
            validate_https_url(next.as_str()).map_err(UpdateError::Redirect)?;
            validate_redirect_origin(&origin, &current, &next)?;
            current = next;
            continue;
        }
        let status = response.status();
        if status != StatusCode::OK {
            return Err(UpdateError::Http(status.as_u16()));
        }
        return Ok(response);
    }
    Err(UpdateError::Redirect("重定向次数过多".into()))
}

fn same_origin(origin: &str, url: &Url) -> bool {
    url.origin().ascii_serialization() == origin
}

fn validate_redirect_origin(origin: &str, current: &Url, next: &Url) -> Result<(), UpdateError> {
    if !same_origin(origin, current) || !same_origin(origin, next) {
        return Err(UpdateError::Redirect("只允许同源 HTTPS 重定向".into()));
    }
    Ok(())
}

pub(crate) fn resolve_artifact_url(manifest_url: &Url, artifact: &str) -> Result<Url, UpdateError> {
    validate_file_name(artifact)?;
    if artifact.contains(['%', '?', '#']) {
        return Err(UpdateError::Policy(UpdaterError::UnsafePath(
            artifact.to_string(),
        )));
    }
    let resolved = manifest_url
        .join(artifact)
        .map_err(|_| UpdateError::Policy(UpdaterError::UnsafePath(artifact.to_string())))?;
    validate_https_url(resolved.as_str()).map_err(UpdateError::Config)?;
    if !same_origin(&manifest_url.origin().ascii_serialization(), &resolved) {
        return Err(UpdateError::Redirect("更新包必须与清单同源".into()));
    }
    if resolved.query().is_some() || resolved.fragment().is_some() {
        return Err(UpdateError::Policy(UpdaterError::UnsafePath(
            artifact.to_string(),
        )));
    }
    Ok(resolved)
}

async fn stream_response(
    mut response: reqwest::Response,
    destination: &Path,
    limit: u64,
    expected: Option<u64>,
) -> Result<(), UpdateError> {
    validate_declared_length(response.content_length(), limit, expected)?;
    let mut file = File::create(destination)
        .await
        .map_err(|error| UpdateError::Io(error.to_string()))?;
    let mut total = 0_u64;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| UpdateError::Network(error.without_url().to_string()))?
    {
        advance_length(&mut total, chunk.len(), limit, expected)?;
        file.write_all(&chunk)
            .await
            .map_err(|error| UpdateError::Io(error.to_string()))?;
    }
    file.flush()
        .await
        .map_err(|error| UpdateError::Io(error.to_string()))?;
    if let Some(expected) = expected {
        if total != expected {
            return Err(UpdateError::SizeMismatch {
                expected,
                actual: total,
            });
        }
    }
    Ok(())
}

fn validate_declared_length(
    declared: Option<u64>,
    limit: u64,
    expected: Option<u64>,
) -> Result<(), UpdateError> {
    if let Some(actual) = declared {
        if actual > limit {
            return Err(UpdateError::DeclaredSize { actual, limit });
        }
        if let Some(expected) = expected {
            if actual != expected {
                return Err(UpdateError::SizeMismatch { expected, actual });
            }
        }
    }
    Ok(())
}

fn advance_length(
    total: &mut u64,
    chunk_len: usize,
    limit: u64,
    expected: Option<u64>,
) -> Result<(), UpdateError> {
    let next = total
        .checked_add(chunk_len as u64)
        .ok_or_else(|| UpdateError::DeclaredSize {
            actual: u64::MAX,
            limit,
        })?;
    if next > limit {
        return Err(UpdateError::DeclaredSize {
            actual: next,
            limit,
        });
    }
    if let Some(expected) = expected {
        if next > expected {
            return Err(UpdateError::SizeMismatch {
                expected,
                actual: next,
            });
        }
    }
    *total = next;
    Ok(())
}

fn ensure_portable_not_running(target: &Path, current_exe: &Path) -> Result<(), UpdateError> {
    if same_executable(target, current_exe) {
        return Err(UpdateError::PortableRunning);
    }
    Ok(())
}

fn same_executable(left: &Path, right: &Path) -> bool {
    let equal = match (fs::canonicalize(left), fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    };
    if equal {
        return true;
    }
    #[cfg(windows)]
    {
        left.as_os_str()
            .to_string_lossy()
            .eq_ignore_ascii_case(&right.to_string_lossy())
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum UpdateOperation {
    #[default]
    Idle,
    Checking,
    Downloading,
    Ready,
    Applying,
    Unknown,
    Completed,
}

impl UpdateOperation {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Idle => "",
            Self::Checking => "正在检查更新…",
            Self::Downloading => "正在下载并验证更新…",
            Self::Ready => "更新包已下载并通过校验，等待安装确认。",
            Self::Applying => "正在安装更新，请勿关闭程序…",
            Self::Unknown => "安装结果未知，已锁定更新；请人工核对安装版本后重启。",
            Self::Completed => "更新操作已完成。",
        }
    }

    pub(crate) fn is_idle(self) -> bool {
        self == Self::Idle
    }

    pub(crate) fn is_unknown(self) -> bool {
        self == Self::Unknown
    }
}

pub(crate) struct UpdateForm {
    pub(crate) manifest_url: Entity<InputState>,
    pub(crate) publisher: Entity<InputState>,
    pub(crate) certificate_sha256: Entity<InputState>,
    pub(crate) install_dir: Entity<InputState>,
}

pub(crate) struct UpdateState {
    pub(crate) config: UpdateConfig,
    pub(crate) draft_channel: UpdateChannel,
    pub(crate) form: Option<UpdateForm>,
    subscriptions: Vec<Subscription>,
    pub(crate) config_expanded: bool,
    pub(crate) operation: UpdateOperation,
    generation: u64,
    pub(crate) prepared: Option<std::sync::Arc<PreparedArtifact>>,
    pub(crate) backup_confirmed: bool,
    pub(crate) notice: Option<String>,
    pub(crate) error: Option<String>,
    auto_check_started: bool,
}

impl Default for UpdateState {
    fn default() -> Self {
        let config = config::update_config();
        Self {
            draft_channel: config.channel,
            config,
            form: None,
            subscriptions: Vec::new(),
            config_expanded: false,
            operation: UpdateOperation::Idle,
            generation: 0,
            prepared: None,
            backup_confirmed: false,
            notice: None,
            error: None,
            auto_check_started: false,
        }
    }
}

impl UpdateState {
    pub(crate) fn ensure_form(&mut self, window: &mut Window, cx: &mut Context<CablePilotApp>) {
        if self.form.is_some() {
            return;
        }
        let config = self.config.clone();
        let form = UpdateForm {
            manifest_url: cx.new(|cx| {
                InputState::new(window, cx).placeholder("https://example.com/update.json")
            }),
            publisher: cx
                .new(|cx| InputState::new(window, cx).placeholder("Authenticode 证书 Subject")),
            certificate_sha256: cx
                .new(|cx| InputState::new(window, cx).placeholder("64 位十六进制证书 SHA-256")),
            install_dir: cx
                .new(|cx| InputState::new(window, cx).placeholder("留空则使用当前程序目录")),
        };
        form.manifest_url.update(cx, |state, cx| {
            state.set_value(config.manifest_url, window, cx)
        });
        form.publisher.update(cx, |state, cx| {
            state.set_value(config.publisher, window, cx)
        });
        form.certificate_sha256.update(cx, |state, cx| {
            state.set_value(config.certificate_sha256, window, cx)
        });
        if let Some(directory) = config.install_dir {
            form.install_dir.update(cx, |state, cx| {
                state.set_value(directory.display().to_string(), window, cx)
            });
        }
        for field in [
            &form.manifest_url,
            &form.publisher,
            &form.certificate_sha256,
            &form.install_dir,
        ] {
            let subscription = cx.subscribe(field, |_, _, _: &InputEvent, cx| cx.notify());
            self.subscriptions.push(subscription);
        }
        self.form = Some(form);
    }

    pub(crate) fn draft_config(&self, cx: &Context<CablePilotApp>) -> UpdateConfig {
        let Some(form) = &self.form else {
            return self.config.clone();
        };
        let install_dir = form.install_dir.read(cx).value().trim();
        UpdateConfig {
            manifest_url: form.manifest_url.read(cx).value().to_string(),
            channel: self.draft_channel,
            publisher: form.publisher.read(cx).value().to_string(),
            certificate_sha256: form.certificate_sha256.read(cx).value().to_string(),
            install_dir: (!install_dir.is_empty()).then(|| PathBuf::from(install_dir)),
            auto_check: self.config.auto_check,
        }
        .sanitized()
    }

    pub(crate) fn has_unsaved_config(&self, cx: &Context<CablePilotApp>) -> bool {
        self.draft_config(cx) != self.config
    }

    pub(crate) fn begin(&mut self, operation: UpdateOperation) -> Option<u64> {
        if !self.operation.is_idle() {
            return None;
        }
        self.generation = self.generation.wrapping_add(1);
        self.operation = operation;
        self.prepared = None;
        self.backup_confirmed = false;
        self.notice = None;
        self.error = None;
        Some(self.generation)
    }

    pub(crate) fn finish(&mut self, generation: u64) -> bool {
        if self.generation != generation
            || !matches!(
                self.operation,
                UpdateOperation::Checking | UpdateOperation::Downloading
            )
        {
            return false;
        }
        self.operation = UpdateOperation::Idle;
        true
    }

    pub(crate) fn invalidate(&mut self) {
        // 结果未知是跨配置修改的锁存状态，不能通过改设置重试同一次安装。
        if self.operation.is_unknown() {
            self.prepared = None;
            self.backup_confirmed = false;
            return;
        }
        self.generation = self.generation.wrapping_add(1);
        self.operation = UpdateOperation::Idle;
        self.prepared = None;
        self.backup_confirmed = false;
        self.notice = None;
        self.error = None;
    }

    pub(crate) fn complete_success(&mut self, generation: u64, report: ApplyReport) -> bool {
        if self.generation != generation {
            return false;
        }
        let backup = report
            .backup_path
            .map(|path| format!("；原程序备份：{}", path.display()))
            .unwrap_or_default();
        self.notice = Some(match report.action {
            ApplyAction::InstallerCompleted => "安装程序已报告完成；请重启并核对版本。".into(),
            ApplyAction::InstallerRestartRequired => {
                "安装程序已报告完成，需要重启；请核对版本。".into()
            }
            ApplyAction::PortableReplaced => {
                format!("便携版程序已替换；请重新启动后核对版本{backup}")
            }
        });
        self.operation = UpdateOperation::Completed;
        self.prepared = None;
        self.backup_confirmed = false;
        true
    }

    pub(crate) fn complete_error(&mut self, generation: u64, error: UpdateError) -> bool {
        if self.generation != generation {
            return false;
        }
        let message = error.message();
        self.error = Some(message.clone());
        self.prepared = None;
        self.backup_confirmed = false;
        // 安装命令已发出后，失败可能发生在回滚边界之外；锁定直到用户人工核对。
        self.operation = if installation_outcome_unknown(&error) {
            UpdateOperation::Unknown
        } else {
            UpdateOperation::Idle
        };
        if self.operation.is_unknown() {
            self.error = Some(format!(
                "{message}。不要重复安装；请核对安装目录、备份和系统版本后重启。"
            ));
        }
        true
    }
}

impl CablePilotApp {
    pub(crate) fn save_update_config(&mut self, cx: &mut Context<Self>) {
        if !self.update.operation.is_idle() {
            self.update.error = Some("更新任务进行中，不能修改更新源".into());
            cx.notify();
            return;
        }
        let draft = self.update.draft_config(cx);
        if let Err(error) = config::set_update_config(draft.clone()) {
            self.update.error = Some(format!("保存更新设置失败：{error}"));
            cx.notify();
            return;
        }
        self.update.config = draft;
        self.update.draft_channel = self.update.config.channel;
        self.update.invalidate();
        self.update.notice = Some("更新设置已保存到本机".into());
        cx.notify();
    }

    pub(crate) fn set_update_auto_check(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let unknown = self.update.operation.is_unknown();
        if (!self.update.operation.is_idle() && !(unknown && !enabled))
            || (!unknown && self.update.has_unsaved_config(cx))
        {
            self.update.error = Some("请先完成或保存当前更新设置".into());
            cx.notify();
            return;
        }
        let mut next = self.update.config.clone();
        next.auto_check = enabled;
        if enabled {
            if let Err(error) = next.validate_for_check() {
                self.update.error = Some(error);
                cx.notify();
                return;
            }
        }
        if let Err(error) = config::set_update_config(next) {
            self.update.error = Some(format!("保存自动检查设置失败：{error}"));
            cx.notify();
            return;
        }
        self.update.config.auto_check = enabled;
        self.update.invalidate();
        self.update.auto_check_started = false;
        self.update.notice = Some(
            if enabled {
                "自动检查已开启；只检查并提示，不自动下载或安装"
            } else {
                "自动检查已关闭"
            }
            .into(),
        );
        cx.notify();
    }

    pub(crate) fn start_update_check(&mut self, cx: &mut Context<Self>) {
        if !self.update.operation.is_idle() || self.update.operation.is_unknown() {
            return;
        }
        if self.update.has_unsaved_config(cx) {
            self.update.error = Some("请先保存更新设置".into());
            cx.notify();
            return;
        }
        let update = self.update.config.clone();
        let installed = match installed_release(update.channel) {
            Ok(installed) => installed,
            Err(error) => {
                self.update.error = Some(error.message());
                cx.notify();
                return;
            }
        };
        let Ok(client) = client() else {
            self.update.error = Some("无法创建 HTTPS 更新客户端".into());
            cx.notify();
            return;
        };
        let Some(generation) = self.update.begin(UpdateOperation::Checking) else {
            return;
        };
        cx.notify();
        cx.spawn(async move |view, cx| {
            let result = cx
                .background_spawn(async move { check_for_update(client, update, installed).await })
                .await;
            let _ = view.update(cx, |app, cx| {
                if app.update.finish(generation) {
                    match result {
                        Ok(checked) => {
                            app.update.notice =
                                Some(if checked.decision == UpdateDecision::UpToDate {
                                    "当前已是更新渠道中的最新版本".into()
                                } else {
                                    format!(
                                        "发现版本 {}；请先下载验证，再确认安装",
                                        checked.manifest.version
                                    )
                                })
                        }
                        Err(error) => app.update.error = Some(error.message()),
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// 启动后最多执行一次；没有配置远端或关闭自动检查时完全不发请求。
    pub(crate) fn ensure_auto_update_check(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.page, crate::app::Page::Workbench)
            || self.update.auto_check_started
            || !self.update.config.auto_check
        {
            return;
        }
        if self.update.config.validate_for_check().is_err() {
            self.update.error = Some("自动检查设置无效，请检查更新源和签名固定信息".into());
            return;
        }
        self.update.auto_check_started = true;
        self.start_update_check(cx);
    }

    pub(crate) fn start_update_download(&mut self, cx: &mut Context<Self>) {
        if !self.update.operation.is_idle()
            || self.update.operation.is_unknown()
            || self.data_operation != crate::app::DataOperation::Idle
        {
            return;
        }
        if self.update.has_unsaved_config(cx) {
            self.update.error = Some("请先保存更新设置".into());
            cx.notify();
            return;
        }
        let update = self.update.config.clone();
        let installed = match installed_release(update.channel) {
            Ok(installed) => installed,
            Err(error) => {
                self.update.error = Some(error.message());
                cx.notify();
                return;
            }
        };
        let Ok(client) = client() else {
            self.update.error = Some("无法创建 HTTPS 更新客户端".into());
            cx.notify();
            return;
        };
        let Some(generation) = self.update.begin(UpdateOperation::Downloading) else {
            return;
        };
        cx.notify();
        cx.spawn(async move |view, cx| {
            let result = cx
                .background_spawn(
                    async move { download_and_verify(client, update, installed).await },
                )
                .await;
            let _ = view.update(cx, |app, cx| {
                if !app.update.finish(generation) {
                    return;
                }
                match result {
                    Ok(prepared) => {
                        let version = prepared.manifest.version.clone();
                        app.update.prepared = Some(std::sync::Arc::new(prepared));
                        app.update.operation = UpdateOperation::Ready;
                        app.update.notice = Some(format!(
                            "版本 {version} 已通过清单、SHA-256 与 Authenticode 校验；安装仍需确认"
                        ));
                    }
                    Err(error) => app.update.error = Some(error.message()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(crate) fn install_verified_update(&mut self, cx: &mut Context<Self>) {
        if self.update.operation != UpdateOperation::Ready
            || self.update.operation.is_unknown()
            || self.data_operation != crate::app::DataOperation::Idle
        {
            return;
        }
        let Some(prepared) = self.update.prepared.clone() else {
            return;
        };
        // 确认必须绑定下载时的源、渠道、版本和当前安装目标，不能安装过期准备包。
        if prepared.source != self.update.config
            || !matches!(
                check_update(&prepared.manifest, &prepared.installed),
                Ok(UpdateDecision::UpdateAvailable)
            )
        {
            self.update.error = Some("更新源或版本已变化，请重新下载验证".into());
            self.update.operation = UpdateOperation::Idle;
            self.update.prepared = None;
            cx.notify();
            return;
        }
        let mode = match config::load().map(|config| config.mode) {
            Some(mode) => mode,
            None => {
                self.update.error = Some("无法确认当前使用方式，已取消安装".into());
                cx.notify();
                return;
            }
        };
        let local_database_exists =
            mode == DeploymentMode::Solo && config::database_path().exists();
        if local_database_exists && !self.update.backup_confirmed {
            self.update.error = Some("本地账套存在，必须先确认已一致备份数据库和附件".into());
            cx.notify();
            return;
        }
        let Some(generation) = self.update.begin(UpdateOperation::Applying) else {
            return;
        };
        cx.notify();
        cx.spawn(async move |view, cx| {
            let result = cx
                .background_spawn(async move {
                    tokio::task::spawn_blocking(move || {
                        apply_prepared(prepared.clone(), mode, local_database_exists)
                    })
                    .await
                    .unwrap_or_else(|error| Err(UpdateError::Task(error.to_string())))
                })
                .await;
            let _ = view.update(cx, |app, cx| {
                match result {
                    Ok(report) => {
                        app.update.complete_success(generation, report);
                    }
                    Err(error) => {
                        app.update.complete_error(generation, error);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

/// 原生紧凑设置页；配置默认折叠，安装确认始终是独立步骤。
pub(crate) fn settings_section(
    app: &mut CablePilotApp,
    window: &mut Window,
    cx: &mut Context<CablePilotApp>,
) -> gpui_kit::AnyElement {
    use crate::theme::{self, color};
    use gpui_kit::assets::IconName;
    use gpui_kit::base::Disableable;
    use gpui_kit::component::button::*;
    use gpui_kit::prelude::FluentBuilder as _;
    use gpui_kit::{div, px, FontWeight};

    app.update.ensure_form(window, cx);
    let state = &app.update;
    let form = state.form.as_ref().expect("更新表单已初始化");
    let busy = !state.operation.is_idle();
    let unknown = state.operation.is_unknown();
    let ready = state.operation == UpdateOperation::Ready;
    let configured = state.config.validate_for_check().is_ok();
    let unsaved = state.has_unsaved_config(cx);
    let is_solo = config::load().is_some_and(|config| config.mode == DeploymentMode::Solo);
    let backup_required = is_solo && config::database_path().exists();
    let backup_confirmed = state.backup_confirmed;
    let auto_check = state.config.auto_check;
    let channel = state.draft_channel;
    let expanded = state.config_expanded;
    let version = state
        .prepared
        .as_ref()
        .map(|prepared| prepared.manifest.version.to_string());

    let checking = state.operation == UpdateOperation::Checking;
    let downloading = state.operation == UpdateOperation::Downloading;
    let data_idle = app.data_operation == crate::app::DataOperation::Idle;
    let notice = state.notice.clone();
    let error = state.error.clone();
    let status = state.operation.label();

    let mut root = div()
        .flex()
        .flex_col()
        .gap_1()
        .child(crate::workbench::section_title("安全更新"))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap_2()
                .flex_wrap()
                .child(
                    Button::new("settings-update-expand")
                        .icon(if expanded {
                            IconName::RefreshCw
                        } else {
                            IconName::ArrowLeftRight
                        })
                        .label(if expanded {
                            "收起更新设置"
                        } else {
                            "配置更新源"
                        })
                        .ghost()
                        .compact()
                        .disabled(busy || unknown)
                        .on_click(cx.listener(|app, _, _, cx| {
                            app.update.config_expanded = !app.update.config_expanded;
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("settings-update-check")
                        .icon(IconName::RefreshCw)
                        .label(if checking {
                            "正在检查…"
                        } else {
                            "检查更新"
                        })
                        .compact()
                        .disabled(busy || unknown || unsaved)
                        .on_click(cx.listener(|app, _, _, cx| app.start_update_check(cx))),
                )
                .child(
                    Button::new("settings-update-auto-check")
                        .label(if auto_check {
                            "关闭自动检查"
                        } else {
                            "开启自动检查"
                        })
                        .ghost()
                        .compact()
                        .selected(auto_check)
                        .disabled(
                            (busy && !(unknown && !auto_check))
                                || unsaved
                                || (auto_check && unknown),
                        )
                        .on_click(cx.listener(move |app, _, _, cx| {
                            app.set_update_auto_check(!auto_check, cx)
                        })),
                )
                .child(
                    Button::new("settings-update-download")
                        .icon(IconName::Download)
                        .label(if downloading {
                            "正在下载验证…"
                        } else {
                            "下载并验证"
                        })
                        .primary()
                        .compact()
                        .disabled(busy || unknown || unsaved || !configured || !data_idle)
                        .on_click(cx.listener(|app, _, _, cx| app.start_update_download(cx))),
                ),
        );

    root = root.child(div().text_size(px(12.)).text_color(color(theme::TEXT_SECONDARY))
        .child("更新源需由组织预先配置；不提供默认远端。请求和重定向仅限 HTTPS 同源，清单最大 64 KiB，安装包最大 2 GiB。自动检查只提示，绝不自动下载或安装。"));
    if expanded {
        root = root.child(div().flex().flex_col().gap_2().mt_2().p_2().rounded_sm().bg(color(theme::SURFACE))
            .child(field("HTTPS 清单地址", form.manifest_url.clone()))
            .child(div().flex().flex_row().items_center().gap_2()
                .child(div().w(px(150.)).text_size(px(12.5)).text_color(color(theme::TEXT_SECONDARY)).child("更新渠道"))
                .child(Button::new("settings-update-stable").label(UpdateChannel::Stable.label())
                    .compact().selected(channel == UpdateChannel::Stable).toggled(channel == UpdateChannel::Stable)
                    .on_click(cx.listener(|app, _, _, cx| { app.update.draft_channel = UpdateChannel::Stable; cx.notify(); })))
                .child(Button::new("settings-update-beta").label(UpdateChannel::Beta.label())
                    .compact().selected(channel == UpdateChannel::Beta).toggled(channel == UpdateChannel::Beta)
                    .on_click(cx.listener(|app, _, _, cx| { app.update.draft_channel = UpdateChannel::Beta; cx.notify(); }))))
            .child(field("签名发布者 Subject", form.publisher.clone()))
            .child(field("签名证书 SHA-256", form.certificate_sha256.clone()))
            .child(field("安装目录（可选）", form.install_dir.clone()))
            .child(div().text_size(px(12.)).text_color(color(theme::TEXT_SECONDARY))
                .child("发布者主题与证书 SHA-256 必须由可信渠道预先取得。它们固定清单及安装包的 Authenticode 身份；此处不接受证书文件或私钥。"))
            .child(Button::new("settings-update-save").icon(IconName::Check).label("保存更新设置")
                .primary().compact().disabled(busy || unknown)
                .on_click(cx.listener(|app, _, _, cx| app.save_update_config(cx)))));
    }
    if let Some(error) = error {
        root = root.child(
            div()
                .mt_1()
                .text_size(px(12.))
                .text_color(color(theme::WARNING))
                .child(error),
        );
    }
    if let Some(notice) = notice {
        root = root.child(
            div()
                .mt_1()
                .text_size(px(12.))
                .text_color(color(theme::TEXT_SECONDARY))
                .child(notice),
        );
    }
    if !status.is_empty() {
        root = root.child(div().mt_1().text_size(px(12.)).child(status));
    }
    if ready {
        let description = version.map(|version| format!("版本 {version} 已通过校验。安装会替换程序文件，且不能在更新来源或版本变化后继续。")).unwrap_or_default();
        let mut panel = div()
            .mt_2()
            .p_2()
            .flex()
            .flex_col()
            .gap_2()
            .border_1()
            .border_color(color(theme::BORDER))
            .child(
                div()
                    .text_size(px(13.))
                    .font_weight(FontWeight::BOLD)
                    .child("确认安装更新"),
            )
            .child(
                div()
                    .text_size(px(12.))
                    .text_color(color(theme::TEXT_SECONDARY))
                    .child(description),
            );
        if backup_required {
            panel = panel.child(div().text_size(px(12.)).text_color(color(theme::WARNING))
                .child("本地 SQLite 账套：安装前必须完成数据库与附件的一致备份。仅勾选不会自动创建备份。"))
                .child(Button::new("settings-update-backup-confirmed")
                    .label(if backup_confirmed { "已确认本地账套一致备份" } else { "确认已一致备份本地数据库和附件" })
                    .compact().selected(backup_confirmed).toggled(backup_confirmed)
                    .on_click(cx.listener(|app, _, _, cx| {
                        app.update.backup_confirmed = !app.update.backup_confirmed;
                        cx.notify();
                    })));
        } else {
            panel = panel.child(
                div()
                    .text_size(px(12.))
                    .text_color(color(theme::TEXT_SECONDARY))
                    .child("当前使用方式没有本地业务数据库；仍会显式确认后安装。"),
            );
        }
        panel = panel.child(
            div()
                .flex()
                .flex_row()
                .gap_2()
                .child(
                    Button::new("settings-update-install")
                        .icon(IconName::Check)
                        .label("确认并安装")
                        .primary()
                        .compact()
                        .disabled(backup_required && !backup_confirmed)
                        .on_click(cx.listener(|app, _, _, cx| app.install_verified_update(cx))),
                )
                .child(
                    Button::new("settings-update-discard")
                        .label("取消本次安装")
                        .ghost()
                        .compact()
                        .on_click(cx.listener(|app, _, _, cx| {
                            app.update.invalidate();
                            cx.notify();
                        })),
                ),
        );
        root = root.child(panel);
    }
    root.into_any_element()
}

fn field(label: &'static str, state: Entity<InputState>) -> AnyElement {
    use crate::theme::{self, color};
    use gpui_kit::{div, px};
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .text_size(px(12.5))
                .text_color(color(theme::TEXT_SECONDARY))
                .child(label),
        )
        .child(Input::new(state).w_full())
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use cablepilot_updater::{ApplyAction, Distribution, SignatureExpectation, PRODUCT};

    fn manifest() -> UpdateManifest {
        UpdateManifest {
            schema_version: 1,
            product: PRODUCT.into(),
            version: "2.5.0".parse().unwrap(),
            channel: cablepilot_updater::Channel::Stable,
            target: SUPPORTED_TARGET.into(),
            distribution: Distribution::Installer,
            artifact: "CablePilot-stable-windows-x64-installer.exe".into(),
            size_bytes: 100,
            sha256: "ab".repeat(32),
            executable: None,
            signature: SignatureExpectation {
                publisher: "CN=CablePilot Release".into(),
                certificate_sha256: "cd".repeat(32),
            },
            manifest_signature: cablepilot_updater::ManifestSignature {
                version: cablepilot_updater::MANIFEST_SIGNATURE_VERSION,
                algorithm: cablepilot_updater::MANIFEST_SIGNATURE_ALGORITHM.into(),
                signature: base64::engine::general_purpose::STANDARD.encode(vec![0_u8; 128]),
            },
        }
    }

    fn update() -> UpdateConfig {
        UpdateConfig {
            manifest_url: "https://updates.example.com/releases/update.json".into(),
            channel: UpdateChannel::Stable,
            publisher: "CN=CablePilot Release".into(),
            certificate_sha256: "cd".repeat(32),
            install_dir: None,
            auto_check: false,
        }
    }

    #[test]
    fn redirects_require_https_credentials_free_same_origin_urls() {
        let root = Url::parse("https://updates.example.com/releases/update.json").unwrap();
        let current = Url::parse("https://updates.example.com/releases/redirect").unwrap();
        let same = Url::parse("https://updates.example.com/files/update.json").unwrap();
        assert_eq!(root.origin(), current.origin());
        validate_redirect_origin(&root.origin().ascii_serialization(), &current, &same).unwrap();

        for value in [
            "http://updates.example.com/files/update.json",
            "https://other.example.com/files/update.json",
            "https://user:secret@updates.example.com/files/update.json",
        ] {
            let next = Url::parse(value).unwrap();
            assert!(validate_https_url(value).is_err());
            assert!(validate_redirect_origin(
                &root.origin().ascii_serialization(),
                &current,
                &next
            )
            .is_err());
        }
    }

    #[test]
    fn artifact_names_are_safe_and_resolve_only_on_manifest_origin() {
        let base = Url::parse("https://updates.example.com/releases/update.json").unwrap();
        assert_eq!(
            resolve_artifact_url(&base, "CablePilot-stable.exe")
                .unwrap()
                .as_str(),
            "https://updates.example.com/releases/CablePilot-stable.exe"
        );
        for name in [
            "../CablePilot.exe",
            "/CablePilot.exe",
            "C:\\CablePilot.exe",
            "safe/CablePilot.exe",
            "CablePilot%2f..%2fescape.exe",
            "CablePilot.exe?token=x",
            "CablePilot.exe#fragment",
            "NUL.exe",
        ] {
            assert!(
                resolve_artifact_url(&base, name).is_err(),
                "accepted {name}"
            );
        }
        let other = Url::parse("https://other.example.com/releases/update.json").unwrap();
        let resolved = other.join("CablePilot.exe").unwrap();
        assert!(!same_origin(
            &base.origin().ascii_serialization(),
            &resolved
        ));
    }

    #[test]
    fn declared_and_streamed_sizes_enforce_manifest_and_artifact_limits() {
        validate_declared_length(Some(MAX_MANIFEST_BYTES), MAX_MANIFEST_BYTES, None).unwrap();
        assert!(matches!(
            validate_declared_length(Some(MAX_MANIFEST_BYTES + 1), MAX_MANIFEST_BYTES, None),
            Err(UpdateError::DeclaredSize { .. })
        ));
        assert!(matches!(
            validate_declared_length(Some(101), MAX_ARTIFACT_BYTES, Some(100)),
            Err(UpdateError::SizeMismatch { .. })
        ));
        let mut total = 0;
        advance_length(&mut total, 60, MAX_ARTIFACT_BYTES, Some(100)).unwrap();
        assert!(matches!(
            advance_length(&mut total, 41, MAX_ARTIFACT_BYTES, Some(100)),
            Err(UpdateError::SizeMismatch { .. })
        ));
        assert!(matches!(
            advance_length(
                &mut total,
                MAX_ARTIFACT_BYTES as usize + 1,
                MAX_ARTIFACT_BYTES,
                None
            ),
            Err(UpdateError::DeclaredSize { .. })
        ));
    }

    #[test]
    fn updater_policy_and_caller_pin_are_wired_before_download() {
        let installed = InstalledRelease {
            version: "2.4.0".parse().unwrap(),
            channel: cablepilot_updater::Channel::Stable,
            target: SUPPORTED_TARGET.into(),
        };
        let offered = manifest();
        assert_eq!(
            evaluate_manifest(&offered, &update(), &installed).unwrap(),
            UpdateDecision::UpdateAvailable
        );

        let mut wrong_pin = update();
        wrong_pin.certificate_sha256 = "ab".repeat(32);
        assert!(matches!(
            evaluate_manifest(&offered, &wrong_pin, &installed),
            Err(UpdateError::Policy(UpdaterError::TrustAnchorMismatch))
        ));

        let mut downgrade = offered.clone();
        downgrade.version = "2.3.0".parse().unwrap();
        assert!(matches!(
            evaluate_manifest(&downgrade, &update(), &installed),
            Err(UpdateError::Policy(UpdaterError::DowngradeRejected { .. }))
        ));
    }

    #[test]
    fn running_portable_executable_is_rejected_before_replacement() {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join(PORTABLE_EXECUTABLE);
        fs::write(&executable, b"running").unwrap();
        assert!(matches!(
            ensure_portable_not_running(&executable, &executable),
            Err(UpdateError::PortableRunning)
        ));
        assert!(
            ensure_portable_not_running(&directory.path().join("other.exe"), &executable).is_ok()
        );
    }

    #[test]
    fn duplicate_stale_and_unknown_update_completions_are_ignored() {
        let mut state = UpdateState {
            config: update(),
            ..UpdateState::default()
        };
        let first = state.begin(UpdateOperation::Checking).unwrap();
        assert!(state.begin(UpdateOperation::Downloading).is_none());
        state.invalidate();
        let second = state.begin(UpdateOperation::Downloading).unwrap();
        assert!(!state.finish(first));
        assert_eq!(state.operation, UpdateOperation::Downloading);
        assert!(state.finish(second));
        assert_eq!(state.operation, UpdateOperation::Idle);

        let applying = state.begin(UpdateOperation::Applying).unwrap();
        assert!(state.complete_error(
            applying,
            UpdateError::Policy(UpdaterError::InstallerFailed(1))
        ));
        assert_eq!(state.operation, UpdateOperation::Unknown);
        assert!(state.begin(UpdateOperation::Downloading).is_none());
        assert!(!state.complete_error(applying, UpdateError::Io("late worker".into())));
        state.invalidate();
        assert_eq!(
            state.operation,
            UpdateOperation::Unknown,
            "配置变化不能解除未知结果锁"
        );
    }

    #[test]
    fn known_preflight_failures_can_be_retried_but_io_during_install_cannot() {
        assert!(!installation_outcome_unknown(&UpdateError::Policy(
            UpdaterError::BackupRequired
        )));
        assert!(!installation_outcome_unknown(&UpdateError::Policy(
            UpdaterError::InvalidManifestSignature
        )));
        assert!(installation_outcome_unknown(&UpdateError::Io(
            "write failed".into()
        )));
        assert!(installation_outcome_unknown(&UpdateError::Policy(
            UpdaterError::PortableReplaceFailed {
                message: "rollback indeterminate".into(),
                backup_path: None,
            }
        )));
    }

    #[test]
    fn successful_install_report_clears_backup_confirmation_and_package() {
        let mut state = UpdateState::default();
        let generation = state.begin(UpdateOperation::Applying).unwrap();
        state.backup_confirmed = true;
        assert!(state.complete_success(
            generation,
            ApplyReport {
                version: "2.5.0".parse().unwrap(),
                channel: cablepilot_updater::Channel::Stable,
                action: ApplyAction::InstallerRestartRequired,
                backup_path: None,
            }
        ));
        assert_eq!(state.operation, UpdateOperation::Completed);
        assert!(!state.backup_confirmed);
        assert!(state.prepared.is_none());
        assert!(state.notice.as_deref().unwrap().contains("重启"));
    }
}
