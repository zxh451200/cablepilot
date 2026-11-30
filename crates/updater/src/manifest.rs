use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};

use crate::error::{Result, UpdaterError};

pub const PRODUCT: &str = "CablePilot";
pub const SUPPORTED_TARGET: &str = "x86_64-pc-windows-msvc";
pub const PORTABLE_EXECUTABLE: &str = "CablePilot.exe";
pub const MAX_ARTIFACT_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const MAX_EXECUTABLE_BYTES: u64 = 512 * 1024 * 1024;
pub const MANIFEST_SIGNATURE_VERSION: u32 = 1;
pub const MANIFEST_SIGNATURE_ALGORITHM: &str = "rsa-sha256";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    Stable,
    Beta,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Distribution {
    Installer,
    #[serde(rename = "portable-zip")]
    PortableZip,
}

/// Authenticode leaf signer identity. `publisher` is the exact certificate
/// subject returned by Get-AuthenticodeSignature (outer whitespace/case are
/// ignored); no wildcard matching is performed. The SHA-256 fingerprint is
/// mandatory and is the primary pin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignatureExpectation {
    pub publisher: String,
    pub certificate_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestSignature {
    pub version: u32,
    pub algorithm: String,
    /// Standard padded base64 containing an RSA PKCS#1 v1.5 SHA-256 signature.
    pub signature: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutableArtifact {
    pub path: String,
    pub size_bytes: u64,
    pub sha256: String,
}

/// Versioned update descriptor fetched by the caller from its configured TLS
/// endpoint. It intentionally contains no download URL or executable arguments.
/// The detached manifest signature is verified only after the artifact's pinned
/// Authenticode signature supplies the exact RSA signer public key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateManifest {
    pub schema_version: u32,
    pub product: String,
    pub version: semver::Version,
    pub channel: Channel,
    pub target: String,
    pub distribution: Distribution,
    pub artifact: String,
    pub size_bytes: u64,
    pub sha256: String,
    pub executable: Option<ExecutableArtifact>,
    pub signature: SignatureExpectation,
    pub manifest_signature: ManifestSignature,
}

impl UpdateManifest {
    pub fn validate(&self) -> Result<()> {
        if self.schema_version != 1 {
            return Err(UpdaterError::Manifest(format!(
                "unsupported schema_version {}",
                self.schema_version
            )));
        }
        if self.product != PRODUCT {
            return Err(UpdaterError::Manifest(format!(
                "unexpected product {}",
                self.product
            )));
        }
        if self.target != SUPPORTED_TARGET {
            return Err(UpdaterError::UnsupportedTarget(self.target.clone()));
        }
        validate_file_name(&self.artifact)?;
        if self.size_bytes == 0 || self.size_bytes > MAX_ARTIFACT_BYTES {
            return Err(UpdaterError::Manifest(format!(
                "artifact size {} is outside the supported range",
                self.size_bytes
            )));
        }
        parse_sha256(&self.sha256)?;
        validate_signature_expectation(&self.signature)?;
        validate_manifest_signature(&self.manifest_signature)?;

        match self.distribution {
            Distribution::Installer => {
                if !self.artifact.ends_with(".exe") {
                    return Err(UpdaterError::Manifest(
                        "installer artifact must have an .exe extension".into(),
                    ));
                }
                if self.executable.is_some() {
                    return Err(UpdaterError::Manifest(
                        "installer manifests must not declare an inner executable".into(),
                    ));
                }
            }
            Distribution::PortableZip => {
                if !self.artifact.ends_with(".zip") {
                    return Err(UpdaterError::Manifest(
                        "portable artifact must have a .zip extension".into(),
                    ));
                }
                let executable = self.executable.as_ref().ok_or_else(|| {
                    UpdaterError::Manifest("portable manifest is missing executable".into())
                })?;
                validate_relative_path(&executable.path)?;
                if executable.path != PORTABLE_EXECUTABLE {
                    return Err(UpdaterError::Manifest(format!(
                        "portable executable path must be {PORTABLE_EXECUTABLE}"
                    )));
                }
                if executable.size_bytes == 0 || executable.size_bytes > MAX_EXECUTABLE_BYTES {
                    return Err(UpdaterError::Manifest(format!(
                        "executable size {} is outside the supported range",
                        executable.size_bytes
                    )));
                }
                parse_sha256(&executable.sha256)?;
            }
        }
        Ok(())
    }

    pub fn expected_executable(&self) -> Option<&ExecutableArtifact> {
        self.executable.as_ref()
    }

    /// The trust anchor is supplied by the desktop/build deployment, not by the
    /// downloaded descriptor. This prevents a compromised update endpoint from
    /// replacing both the manifest fingerprint and the signed package.
    pub fn validate_trust_anchor(&self, trusted: &SignatureExpectation) -> Result<()> {
        validate_signature_expectation(trusted)?;
        if !self
            .signature
            .publisher
            .trim()
            .eq_ignore_ascii_case(trusted.publisher.trim())
            || !self
                .signature
                .certificate_sha256
                .eq_ignore_ascii_case(trusted.certificate_sha256.trim())
        {
            return Err(UpdaterError::TrustAnchorMismatch);
        }
        Ok(())
    }
}

pub fn parse_sha256(value: &str) -> Result<[u8; 32]> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(UpdaterError::Manifest(
            "SHA-256 must be exactly 64 hexadecimal characters".into(),
        ));
    }
    let decoded = hex::decode(value)
        .map_err(|_| UpdaterError::Manifest("invalid SHA-256 encoding".into()))?;
    let mut hash = [0_u8; 32];
    hash.copy_from_slice(&decoded);
    Ok(hash)
}

pub fn parse_manifest_signature(value: &str) -> Result<Vec<u8>> {
    let decoded = STANDARD.decode(value).map_err(|_| {
        UpdaterError::Manifest("manifest signature must use standard padded base64".into())
    })?;
    // 1024-bit through 4096-bit RSA signatures. Authenticode signer keys are
    // normally 2048 or 4096 bits; larger keys are rejected rather than guessed.
    if !(128..=512).contains(&decoded.len()) {
        return Err(UpdaterError::Manifest(
            "manifest RSA signature must decode to 128 through 512 bytes".into(),
        ));
    }
    Ok(decoded)
}

pub fn validate_manifest_signature(signature: &ManifestSignature) -> Result<()> {
    if signature.version != MANIFEST_SIGNATURE_VERSION {
        return Err(UpdaterError::Manifest(format!(
            "unsupported manifest_signature version {}",
            signature.version
        )));
    }
    if signature.algorithm != MANIFEST_SIGNATURE_ALGORITHM {
        return Err(UpdaterError::Manifest(format!(
            "unsupported manifest signature algorithm {}",
            signature.algorithm
        )));
    }
    parse_manifest_signature(&signature.signature)?;
    Ok(())
}

/// Emits domain || u32be(field count) || repeated {u8 type, u32be length, bytes}.
/// Types are 0=null, 1=UTF-8 text, 2=decimal UTF-8; the 14 fields follow struct order.
pub fn canonical_manifest_payload(manifest: &UpdateManifest) -> Result<Vec<u8>> {
    const FIELD_COUNT: u32 = 14;
    let mut payload = b"CablePilot/update-manifest/v1\0".to_vec();
    payload.extend_from_slice(&FIELD_COUNT.to_be_bytes());
    push_field(
        &mut payload,
        2,
        Some(manifest.schema_version.to_string().as_str()),
    )?;
    push_field(&mut payload, 1, Some(&manifest.product))?;
    push_field(&mut payload, 1, Some(manifest.version.to_string().as_str()))?;
    push_field(&mut payload, 1, Some(channel_name(manifest.channel)))?;
    push_field(&mut payload, 1, Some(&manifest.target))?;
    push_field(
        &mut payload,
        1,
        Some(distribution_name(manifest.distribution)),
    )?;
    push_field(&mut payload, 1, Some(&manifest.artifact))?;
    push_field(
        &mut payload,
        2,
        Some(manifest.size_bytes.to_string().as_str()),
    )?;
    push_field(&mut payload, 1, Some(&manifest.sha256))?;
    if let Some(executable) = &manifest.executable {
        push_field(&mut payload, 1, Some(&executable.path))?;
        push_field(
            &mut payload,
            2,
            Some(executable.size_bytes.to_string().as_str()),
        )?;
        push_field(&mut payload, 1, Some(&executable.sha256))?;
    } else {
        push_field(&mut payload, 0, None)?;
        push_field(&mut payload, 0, None)?;
        push_field(&mut payload, 0, None)?;
    }
    push_field(&mut payload, 1, Some(&manifest.signature.publisher))?;
    push_field(
        &mut payload,
        1,
        Some(&manifest.signature.certificate_sha256),
    )?;
    Ok(payload)
}

fn push_field(payload: &mut Vec<u8>, kind: u8, value: Option<&str>) -> Result<()> {
    let bytes = value.map(str::as_bytes).unwrap_or_default();
    let length = u32::try_from(bytes.len())
        .map_err(|_| UpdaterError::Manifest("canonical field is too large".into()))?;
    payload.push(kind);
    payload.extend_from_slice(&length.to_be_bytes());
    payload.extend_from_slice(bytes);
    Ok(())
}

fn channel_name(channel: Channel) -> &'static str {
    match channel {
        Channel::Stable => "stable",
        Channel::Beta => "beta",
    }
}

fn distribution_name(distribution: Distribution) -> &'static str {
    match distribution {
        Distribution::Installer => "installer",
        Distribution::PortableZip => "portable-zip",
    }
}

pub fn validate_signature_expectation(signature: &SignatureExpectation) -> Result<()> {
    if signature.publisher.trim().is_empty() || signature.publisher.chars().any(char::is_control) {
        return Err(UpdaterError::Manifest(
            "Authenticode publisher must be non-empty and contain no control characters".into(),
        ));
    }
    parse_sha256(&signature.certificate_sha256)?;
    Ok(())
}

/// Validates a slash-separated relative package path without consulting the
/// host filesystem, so the same checks work on Windows and non-Windows hosts.
pub fn validate_relative_path(value: &str) -> Result<()> {
    if value.is_empty()
        || value.contains('\\')
        || value.contains(char::is_control)
        || value.starts_with('/')
        || value
            .split('/')
            .any(|part| part.is_empty() || part == "." || part == ".." || part.contains(':'))
    {
        return Err(UpdaterError::UnsafePath(value.to_owned()));
    }
    for part in value.split('/') {
        validate_windows_component(part)?;
    }
    Ok(())
}

pub fn validate_file_name(value: &str) -> Result<()> {
    validate_relative_path(value)?;
    if value.contains('/') {
        return Err(UpdaterError::Manifest(format!(
            "artifact must be a file name, not a path: {value}"
        )));
    }
    Ok(())
}

fn validate_windows_component(value: &str) -> Result<()> {
    let invalid = value.contains(['<', '>', '"', '|', '?', '*'])
        || value.ends_with('.')
        || value.ends_with(' ');
    let stem = value.split('.').next().unwrap_or_default();
    let reserved = matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if invalid || reserved {
        return Err(UpdaterError::UnsafePath(value.to_owned()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_traversal_absolute_and_windows_paths() {
        for value in [
            "../CablePilot.exe",
            "safe/../../CablePilot.exe",
            "/CablePilot.exe",
            "C:\\CablePilot.exe",
            "safe//CablePilot.exe",
            "./CablePilot.exe",
            "safe/CablePilot.exe:stream",
            "safe/NUL.exe",
            "safe/trailing.",
        ] {
            assert!(validate_relative_path(value).is_err(), "accepted {value}");
        }
        assert!(validate_relative_path("safe/CablePilot.exe").is_ok());
    }

    #[test]
    fn signature_expectations_require_a_real_pin() {
        let mut signature = SignatureExpectation {
            publisher: "CN=CablePilot Test, O=Example".into(),
            certificate_sha256: "ab".repeat(32),
        };
        assert!(validate_signature_expectation(&signature).is_ok());
        signature.publisher = " ".into();
        assert!(validate_signature_expectation(&signature).is_err());
        signature.publisher = "CN=Test".into();
        signature.certificate_sha256 = "ab".repeat(31);
        assert!(validate_signature_expectation(&signature).is_err());
    }
}
