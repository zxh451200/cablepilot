use std::path::PathBuf;

use cablepilot_updater::{
    apply_update, check_update, load_manifest, stage_artifact, ApplyOptions, Channel,
    InstalledRelease, Result, SignatureExpectation, WindowsAuthenticodeVerifier, PRODUCT,
    SUPPORTED_TARGET,
};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "cablepilot-updater",
    version,
    about = "CablePilot signed Windows update checker and applier"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Check channel/version policy and optionally a downloaded artifact.
    Check {
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long)]
        current_version: String,
        #[arg(long, value_enum)]
        channel: ChannelArg,
        /// Caller-pinned Authenticode certificate subject.
        #[arg(long)]
        trusted_publisher: String,
        /// Caller-pinned signer leaf certificate SHA-256 (64 hex characters).
        #[arg(long)]
        trusted_certificate_sha256: String,
        /// If omitted, only the manifest policy is checked.
        #[arg(long)]
        package: Option<PathBuf>,
        /// Existing directory used for verification staging.
        #[arg(long)]
        staging_dir: Option<PathBuf>,
    },
    /// Verify and apply a signed installer or portable ZIP.
    Apply {
        #[arg(long)]
        manifest: PathBuf,
        #[arg(long)]
        package: PathBuf,
        #[arg(long)]
        current_version: String,
        #[arg(long, value_enum)]
        channel: ChannelArg,
        /// Caller-pinned Authenticode certificate subject.
        #[arg(long)]
        trusted_publisher: String,
        /// Caller-pinned signer leaf certificate SHA-256 (64 hex characters).
        #[arg(long)]
        trusted_certificate_sha256: String,
        #[arg(long)]
        install_dir: PathBuf,
        /// Pass the desktop's configured data directory (normally
        /// %LOCALAPPDATA%\CablePilot).
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Required when a custom Solo database path is configured.
        #[arg(long)]
        database_path: Option<PathBuf>,
        /// Set only after the application has created a consistent backup.
        #[arg(long)]
        backup_confirmed: bool,
    },
}

#[derive(Debug, Clone, Copy, clap::ValueEnum)]
enum ChannelArg {
    Stable,
    Beta,
}

impl From<ChannelArg> for Channel {
    fn from(value: ChannelArg) -> Self {
        match value {
            ChannelArg::Stable => Channel::Stable,
            ChannelArg::Beta => Channel::Beta,
        }
    }
}

fn main() {
    if let Err(error) = run() {
        eprintln!("cablepilot-updater: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Check {
            manifest,
            current_version,
            channel,
            trusted_publisher,
            trusted_certificate_sha256,
            package,
            staging_dir,
        } => {
            let manifest = load_manifest(&manifest)?;
            let trusted_signature = trust(trusted_publisher, trusted_certificate_sha256);
            manifest.validate_trust_anchor(&trusted_signature)?;
            let decision = check_update(&manifest, &installed(current_version, channel.into())?)?;
            let mut artifact_verified = false;
            if let Some(package) = package {
                let root = staging_dir.unwrap_or_else(std::env::temp_dir);
                stage_artifact(
                    &package,
                    &manifest,
                    &trusted_signature,
                    &root,
                    &WindowsAuthenticodeVerifier,
                )?;
                artifact_verified = true;
            }
            println!(
                "CHECK product={PRODUCT} version={} channel={:?} decision={decision:?} artifact_verified={artifact_verified}",
                manifest.version, manifest.channel
            );
        }
        Command::Apply {
            manifest,
            package,
            current_version,
            channel,
            trusted_publisher,
            trusted_certificate_sha256,
            install_dir,
            data_dir,
            database_path,
            backup_confirmed,
        } => {
            let trusted_signature = trust(trusted_publisher, trusted_certificate_sha256);
            let options = ApplyOptions {
                installed: installed(current_version, channel.into())?,
                install_dir,
                data_dir: data_dir.or_else(default_data_dir),
                database_path,
                backup_confirmed,
            };
            let report = apply_update(
                &manifest,
                &package,
                &trusted_signature,
                &options,
                &WindowsAuthenticodeVerifier,
            )?;
            println!(
                "APPLIED version={} channel={:?} action={:?} backup={:?}",
                report.version, report.channel, report.action, report.backup_path
            );
        }
    }
    Ok(())
}

fn trust(publisher: String, certificate_sha256: String) -> SignatureExpectation {
    SignatureExpectation {
        publisher,
        certificate_sha256,
    }
}

fn installed(version: String, channel: Channel) -> Result<InstalledRelease> {
    Ok(InstalledRelease {
        version: semver::Version::parse(&version)
            .map_err(|error| cablepilot_updater::UpdaterError::Version(error.to_string()))?,
        channel,
        target: SUPPORTED_TARGET.to_owned(),
    })
}

fn default_data_dir() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("LOCALAPPDATA").map(|directory| PathBuf::from(directory).join(PRODUCT))
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}
