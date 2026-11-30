use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};
use zip::ZipArchive;

use crate::auth::{verify_manifest_signature, AuthenticodeEvidence, SignatureVerifier};
use crate::error::{Result, UpdaterError};
use crate::policy::{check_update, InstalledRelease, UpdateDecision};
use crate::{
    parse_sha256, validate_relative_path, Channel, Distribution, ExecutableArtifact,
    UpdateManifest, PORTABLE_EXECUTABLE,
};

/// A verified package and (for portable ZIPs) verified signed executable. The
/// temporary directory is owned here and removed on drop.
pub struct StagedArtifact {
    _directory: tempfile::TempDir,
    pub signed_path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplyAction {
    InstallerCompleted,
    InstallerRestartRequired,
    PortableReplaced,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplyReport {
    pub version: semver::Version,
    pub channel: Channel,
    pub action: ApplyAction,
    /// Kept only if cleanup of the pre-update executable backup failed.
    pub backup_path: Option<PathBuf>,
}

pub struct ApplyOptions {
    pub installed: InstalledRelease,
    pub install_dir: PathBuf,
    /// Supply the actual data directory and/or database path. A local database
    /// requires `backup_confirmed`; this updater never opens or migrates it.
    pub data_dir: Option<PathBuf>,
    pub database_path: Option<PathBuf>,
    pub backup_confirmed: bool,
}

pub fn load_manifest(path: &Path) -> Result<UpdateManifest> {
    let manifest: UpdateManifest = serde_json::from_slice(&fs::read(path)?)?;
    manifest.validate()?;
    Ok(manifest)
}

/// Verifies size, SHA-256, path policy and Authenticode after copying into a
/// caller-controlled staging root. Portable ZIPs get their inner executable
/// checked; installers are checked directly.
pub fn stage_artifact(
    package: &Path,
    manifest: &UpdateManifest,
    trusted_signature: &crate::SignatureExpectation,
    staging_root: &Path,
    verifier: &dyn SignatureVerifier,
) -> Result<StagedArtifact> {
    manifest.validate()?;
    manifest.validate_trust_anchor(trusted_signature)?;
    fs::create_dir_all(staging_root)?;
    let directory = tempfile::Builder::new()
        .prefix(".cablepilot-update-")
        .tempdir_in(staging_root)
        .map_err(UpdaterError::Io)?;
    let staged_package = directory.path().join(match manifest.distribution {
        Distribution::Installer => "CablePilot-update.exe",
        Distribution::PortableZip => "update-package.zip",
    });
    verify_file_metadata(package, manifest.size_bytes, &manifest.artifact)?;
    fs::copy(package, &staged_package)?;
    verify_file_metadata(&staged_package, manifest.size_bytes, &manifest.artifact)?;
    verify_file_hash(&staged_package, &manifest.sha256, &manifest.artifact)?;

    let signed_path = match manifest.distribution {
        Distribution::Installer => {
            let evidence = verifier.verify(&staged_package, &manifest.signature)?;
            ensure_valid_evidence(&evidence)?;
            verify_manifest_signature(manifest, &manifest_signer_key(&evidence)?)?;
            staged_package
        }
        Distribution::PortableZip => {
            let executable = manifest.expected_executable().ok_or_else(|| {
                UpdaterError::Manifest("portable manifest is missing executable".into())
            })?;
            let signed_path = directory.path().join(PORTABLE_EXECUTABLE);
            extract_portable_executable(&staged_package, executable, &signed_path)?;
            verify_file_metadata(&signed_path, executable.size_bytes, &executable.path)?;
            verify_file_hash(&signed_path, &executable.sha256, &executable.path)?;
            let evidence = verifier.verify(&signed_path, &manifest.signature)?;
            ensure_valid_evidence(&evidence)?;
            verify_manifest_signature(manifest, &manifest_signer_key(&evidence)?)?;
            signed_path
        }
    };
    Ok(StagedArtifact {
        _directory: directory,
        signed_path,
    })
}

pub fn verify_artifact(
    package: &Path,
    manifest: &UpdateManifest,
    trusted_signature: &crate::SignatureExpectation,
    staging_root: &Path,
    verifier: &dyn SignatureVerifier,
) -> Result<()> {
    stage_artifact(package, manifest, trusted_signature, staging_root, verifier).map(|_| ())
}

pub fn apply_manifest(
    manifest: &UpdateManifest,
    package: &Path,
    trusted_signature: &crate::SignatureExpectation,
    options: &ApplyOptions,
    verifier: &dyn SignatureVerifier,
) -> Result<ApplyReport> {
    manifest.validate_trust_anchor(trusted_signature)?;
    match check_update(manifest, &options.installed)? {
        UpdateDecision::UpToDate => {
            return Err(UpdaterError::Manifest(
                "refusing to reinstall the currently installed version".into(),
            ))
        }
        UpdateDecision::UpdateAvailable => {}
    }
    ensure_backup_policy(options)?;
    fs::create_dir_all(&options.install_dir)?;
    let staged = stage_artifact(
        package,
        manifest,
        trusted_signature,
        &options.install_dir,
        verifier,
    )?;
    // Recheck immediately before execution/replacement to narrow the staged-file
    // TOCTOU window. The hash binds the bytes that were Authenticode-verified.
    let signed_hash = match manifest.distribution {
        Distribution::Installer => &manifest.sha256,
        Distribution::PortableZip => {
            &manifest
                .expected_executable()
                .ok_or_else(|| {
                    UpdaterError::Manifest("portable manifest is missing executable".into())
                })?
                .sha256
        }
    };
    verify_file_hash(&staged.signed_path, signed_hash, "staged signed artifact")?;
    fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&staged.signed_path)?
        .sync_all()?;

    let (action, backup_path) = match manifest.distribution {
        Distribution::Installer => (
            launch_installer(
                &staged.signed_path,
                &options.install_dir,
                options.backup_confirmed,
                options.data_dir.as_deref(),
            )?,
            None,
        ),
        Distribution::PortableZip => {
            let target = options.install_dir.join(PORTABLE_EXECUTABLE);
            let executable = manifest.expected_executable().ok_or_else(|| {
                UpdaterError::Manifest("portable manifest is missing executable".into())
            })?;
            let backup =
                replace_portable_executable(&staged.signed_path, &target, &executable.sha256)?;
            (ApplyAction::PortableReplaced, backup)
        }
    };
    Ok(ApplyReport {
        version: manifest.version.clone(),
        channel: manifest.channel,
        action,
        backup_path,
    })
}

pub fn apply_update(
    manifest_path: &Path,
    package: &Path,
    trusted_signature: &crate::SignatureExpectation,
    options: &ApplyOptions,
    verifier: &dyn SignatureVerifier,
) -> Result<ApplyReport> {
    let manifest = load_manifest(manifest_path)?;
    apply_manifest(&manifest, package, trusted_signature, options, verifier)
}

fn ensure_valid_evidence(evidence: &AuthenticodeEvidence) -> Result<()> {
    // A custom verifier is a test/integration boundary, but it may not claim a
    // successful verification without reporting a valid signature and identity.
    if evidence.status != crate::auth::AuthenticodeStatus::Valid {
        return Err(UpdaterError::InvalidSignature {
            status: format!("{:?}", evidence.status),
        });
    }
    Ok(())
}

fn manifest_signer_key(evidence: &AuthenticodeEvidence) -> Result<crate::RsaSignerPublicKey> {
    evidence
        .signer_public_key
        .clone()
        .ok_or(UpdaterError::ManifestSignatureKeyMissing)
}

fn ensure_backup_policy(options: &ApplyOptions) -> Result<()> {
    let database = options.database_path.clone().unwrap_or_else(|| {
        options
            .data_dir
            .as_ref()
            .map(|directory| directory.join("data").join("cablepilot.db"))
            .unwrap_or_default()
    });
    if !database.as_os_str().is_empty() && database.exists() && !options.backup_confirmed {
        return Err(UpdaterError::BackupRequired);
    }
    Ok(())
}

fn verify_file_metadata(path: &Path, expected: u64, name: &str) -> Result<()> {
    let actual = fs::metadata(path)?.len();
    if actual != expected {
        return Err(UpdaterError::SizeMismatch { expected, actual });
    }
    if actual == 0 {
        return Err(UpdaterError::HashMismatch {
            name: name.to_owned(),
        });
    }
    Ok(())
}

pub fn file_sha256(path: &Path) -> Result<[u8; 32]> {
    let mut file = File::open(path)?;
    let mut hash = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    Ok(hash.finalize().into())
}

pub fn verify_file_hash(path: &Path, expected: &str, name: &str) -> Result<()> {
    let actual = file_sha256(path)?;
    if actual != parse_sha256(expected)? {
        return Err(UpdaterError::HashMismatch {
            name: name.to_owned(),
        });
    }
    Ok(())
}

fn extract_portable_executable(
    package: &Path,
    executable: &ExecutableArtifact,
    destination: &Path,
) -> Result<()> {
    let file = File::open(package)?;
    let mut archive =
        ZipArchive::new(file).map_err(|error| UpdaterError::Zip(error.to_string()))?;
    let mut found = false;
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|error| UpdaterError::Zip(error.to_string()))?;
        let raw_name = entry.name();
        let path_name = raw_name.trim_end_matches('/');
        validate_relative_path(path_name)?;
        let unix_mode = entry.unix_mode().unwrap_or(0);
        if unix_mode & 0o170000 == 0o120000 {
            return Err(UpdaterError::UnsafePath(raw_name.to_owned()));
        }
        if entry.is_dir() {
            continue;
        }
        if raw_name != PORTABLE_EXECUTABLE {
            continue;
        }
        if found {
            return Err(UpdaterError::Manifest(
                "portable ZIP contains duplicate CablePilot.exe entries".into(),
            ));
        }
        found = true;
        if entry.size() != executable.size_bytes {
            return Err(UpdaterError::SizeMismatch {
                expected: executable.size_bytes,
                actual: entry.size(),
            });
        }
        let mut output = fs::File::create(destination)?;
        let copied = io::copy(&mut entry.take(executable.size_bytes + 1), &mut output)?;
        if copied != executable.size_bytes {
            return Err(UpdaterError::SizeMismatch {
                expected: executable.size_bytes,
                actual: copied,
            });
        }
        output.flush()?;
    }
    if !found {
        return Err(UpdaterError::MissingExecutable);
    }
    Ok(())
}

fn launch_installer(
    installer: &Path,
    install_dir: &Path,
    backup_confirmed: bool,
    data_dir: Option<&Path>,
) -> Result<ApplyAction> {
    let mut directory_argument = std::ffi::OsString::from("/DIR=");
    directory_argument.push(install_dir);
    let mut command = Command::new(installer);
    command.args([
        "/VERYSILENT",
        "/SUPPRESSMSGBOXES",
        "/NORESTART",
        "/SP-",
        "/CLOSEAPPLICATIONS",
    ]);
    command.arg(directory_argument);
    if backup_confirmed {
        command.arg("/CABLEPILOT_BACKUP_CONFIRMED=1");
    }
    if let Some(data_dir) = data_dir {
        command.env("CABLEPILOT_DATA_DIR", data_dir);
    }
    let status = command
        .status()
        .map_err(|error| UpdaterError::InstallerStart(error.to_string()))?;
    match status.code() {
        Some(0) => Ok(ApplyAction::InstallerCompleted),
        Some(3010) => Ok(ApplyAction::InstallerRestartRequired),
        other => Err(UpdaterError::InstallerFailed(other.unwrap_or(-1))),
    }
}

fn replace_portable_executable(
    staged: &Path,
    target: &Path,
    expected_sha256: &str,
) -> Result<Option<PathBuf>> {
    if !target.is_file() {
        return Err(UpdaterError::PortableReplaceFailed {
            message: "the installed CablePilot.exe does not exist".into(),
            backup_path: None,
        });
    }
    let original_hash = file_sha256(target)?;
    let backup = unique_backup_path(target)?;
    let replacement = replace_file(staged, target, &backup);
    if let Err(error) = replacement {
        let recovery = recover_failed_replacement(target, &backup, &original_hash, false);
        return Err(match recovery {
            Ok(Some(kept)) => UpdaterError::PortableReplaceFailed {
                message: error.to_string(),
                backup_path: Some(kept),
            },
            Ok(None) => UpdaterError::PortableReplaceFailed {
                message: format!("{error}; original executable was left intact"),
                backup_path: None,
            },
            Err(_) => UpdaterError::PortableReplaceFailed {
                message: format!("{error}; rollback failed or is indeterminate"),
                backup_path: Some(backup),
            },
        });
    }

    // Verify the bytes at the final path before declaring success.
    if let Err(error) = verify_file_hash(target, expected_sha256, "CablePilot.exe") {
        let recovery = recover_failed_replacement(target, &backup, &original_hash, true);
        return Err(match recovery {
            Ok(Some(kept)) => UpdaterError::PortableReplaceFailed {
                message: error.to_string(),
                backup_path: Some(kept),
            },
            Ok(None) => UpdaterError::PortableReplaceFailed {
                message: format!("{error}; original executable was restored"),
                backup_path: None,
            },
            Err(_) => UpdaterError::PortableReplaceFailed {
                message: format!("{error}; rollback failed or is indeterminate"),
                backup_path: Some(backup),
            },
        });
    }
    match fs::remove_file(&backup) {
        Ok(()) => Ok(None),
        Err(_) => Ok(Some(backup)),
    }
}

fn replace_file(staged: &Path, target: &Path, backup: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        replace_file_windows(staged, target, backup)
    }
    #[cfg(not(windows))]
    {
        let mut source = File::open(staged)?;
        let mut destination = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(backup)?;
        io::copy(&mut source, &mut destination)?;
        destination.flush()?;
        drop(destination);
        fs::rename(staged, target)
    }
}

#[cfg(windows)]
fn replace_file_windows(staged: &Path, target: &Path, backup: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;

    fn wide(value: &Path) -> Vec<u16> {
        value.as_os_str().encode_wide().chain(Some(0)).collect()
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn ReplaceFileW(
            replaced: *const u16,
            replacement: *const u16,
            backup: *const u16,
            flags: u32,
            exclude: *const core::ffi::c_void,
            reserved: *const core::ffi::c_void,
        ) -> i32;
    }
    let replaced = wide(target);
    let replacement = wide(staged);
    let backup_wide = wide(backup);
    // SAFETY: all pointers are NUL-terminated, live for the synchronous call,
    // and the final two arguments are explicitly documented as unused/NULL.
    let result = unsafe {
        ReplaceFileW(
            replaced.as_ptr(),
            replacement.as_ptr(),
            backup_wide.as_ptr(),
            0,
            ptr::null(),
            ptr::null(),
        )
    };
    if result == 0 {
        let error = io::Error::last_os_error();
        Err(io::Error::new(
            error.kind(),
            format!(
                "ReplaceFileW failed for {} <- {} (backup {}): {error}",
                target.display(),
                staged.display(),
                backup.display()
            ),
        ))
    } else {
        Ok(())
    }
}

fn recover_failed_replacement(
    target: &Path,
    backup: &Path,
    original_hash: &[u8; 32],
    new_file_expected_at_target: bool,
) -> std::io::Result<Option<PathBuf>> {
    if new_file_expected_at_target && target.exists() {
        fs::remove_file(target)?;
    }
    if !target.exists() {
        fs::rename(backup, target)?;
        return Ok(None);
    }
    // A failed rename normally leaves the original in place.
    if file_sha256(target)
        .map(|hash| hash == *original_hash)
        .unwrap_or(false)
    {
        fs::remove_file(backup)?;
        return Ok(None);
    }
    Ok(Some(backup.to_path_buf()))
}

fn unique_backup_path(target: &Path) -> Result<PathBuf> {
    let parent = target
        .parent()
        .ok_or_else(|| UpdaterError::PortableReplaceFailed {
            message: "installed executable has no parent directory".into(),
            backup_path: None,
        })?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let name = format!(".CablePilot.exe.previous-{}-{nonce}", std::process::id());
    Ok(parent.join(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_rename_with_original_intact_removes_redundant_backup() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("CablePilot.exe");
        let backup = temp.path().join("previous.exe");
        fs::write(&target, b"old").unwrap();
        fs::write(&backup, b"old").unwrap();
        let original_hash = file_sha256(&target).unwrap();
        assert!(
            recover_failed_replacement(&target, &backup, &original_hash, false)
                .unwrap()
                .is_none()
        );
        assert_eq!(fs::read(target).unwrap(), b"old");
        assert!(!backup.exists());
    }

    #[test]
    fn missing_target_is_restored_from_backup() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("CablePilot.exe");
        let backup = temp.path().join("previous.exe");
        fs::write(&backup, b"old").unwrap();
        let original_hash = file_sha256(&backup).unwrap();
        assert!(
            recover_failed_replacement(&target, &backup, &original_hash, false)
                .unwrap()
                .is_none()
        );
        assert_eq!(fs::read(target).unwrap(), b"old");
        assert!(!backup.exists());
    }

    #[test]
    fn indeterminate_replacement_preserves_the_backup_for_recovery() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("CablePilot.exe");
        let backup = temp.path().join("previous.exe");
        fs::write(&target, b"unexpected").unwrap();
        fs::write(&backup, b"old").unwrap();
        let original_hash = file_sha256(&backup).unwrap();
        let kept = recover_failed_replacement(&target, &backup, &original_hash, false)
            .unwrap()
            .unwrap();
        assert_eq!(kept, backup);
        assert_eq!(fs::read(backup).unwrap(), b"old");
    }
}
