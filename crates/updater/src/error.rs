use thiserror::Error;

#[derive(Debug, Error)]
pub enum UpdaterError {
    #[error("invalid update manifest: {0}")]
    Manifest(String),
    #[error("unsafe update path: {0}")]
    UnsafePath(String),
    #[error("invalid semantic version: {0}")]
    Version(String),
    #[error("update channel mismatch: installed={installed:?}, offered={offered:?}")]
    ChannelMismatch {
        installed: crate::Channel,
        offered: crate::Channel,
    },
    #[error("downgrade rejected: installed={installed}, offered={offered}")]
    DowngradeRejected {
        installed: semver::Version,
        offered: semver::Version,
    },
    #[error("unsupported update target: {0}")]
    UnsupportedTarget(String),
    #[error("artifact size mismatch: expected={expected}, actual={actual}")]
    SizeMismatch { expected: u64, actual: u64 },
    #[error("SHA-256 mismatch for {name}")]
    HashMismatch { name: String },
    #[error("update package is not Authenticode-signed")]
    Unsigned,
    #[error("Authenticode signature is not valid: {status}")]
    InvalidSignature { status: String },
    #[error("Authenticode publisher mismatch: expected={expected}, actual={actual}")]
    PublisherMismatch { expected: String, actual: String },
    #[error("Authenticode certificate fingerprint mismatch: expected={expected}, actual={actual}")]
    CertificateMismatch { expected: String, actual: String },
    #[error("update manifest signer does not match the caller-pinned release identity")]
    TrustAnchorMismatch,
    #[error("detached update manifest signature is invalid")]
    InvalidManifestSignature,
    #[error("verified Authenticode signer did not provide an RSA manifest public key")]
    ManifestSignatureKeyMissing,
    #[error("Authenticode verification is only supported on Windows")]
    AuthenticodeUnavailable,
    #[error("could not invoke Windows Authenticode verification: {0}")]
    AuthenticodeTool(String),
    #[error("invalid ZIP update package: {0}")]
    Zip(String),
    #[error("portable update is missing CablePilot.exe")]
    MissingExecutable,
    #[error("a consistent application backup is required before updating local business data")]
    BackupRequired,
    #[error("installer failed with exit code {0}; Inno Setup rollback is the recovery boundary")]
    InstallerFailed(i32),
    #[error("could not start installer: {0}")]
    InstallerStart(String),
    #[error("portable executable replacement failed: {message}")]
    PortableReplaceFailed {
        message: String,
        backup_path: Option<std::path::PathBuf>,
    },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

pub type Result<T> = std::result::Result<T, UpdaterError>;
