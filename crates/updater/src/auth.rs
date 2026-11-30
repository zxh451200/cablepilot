use std::path::Path;
use std::process::Command;

use rsa::pkcs1::DecodeRsaPublicKey;
use rsa::pkcs1v15::{Signature, VerifyingKey};
use rsa::signature::Verifier;
use rsa::traits::PublicKeyParts;
use rsa::{BigUint, RsaPublicKey};
use sha2::Sha256;

use crate::error::{Result, UpdaterError};
use crate::{
    canonical_manifest_payload, parse_manifest_signature, SignatureExpectation, UpdateManifest,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AuthenticodeStatus {
    Valid,
    Unsigned,
    Invalid(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthenticodeEvidence {
    pub status: AuthenticodeStatus,
    pub publisher: Option<String>,
    pub certificate_sha256: Option<String>,
    /// PKCS#1 DER public key from the exact leaf certificate that was verified.
    /// This binds the detached manifest signature to the package signer.
    pub signer_public_key: Option<RsaSignerPublicKey>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RsaSignerPublicKey(RsaPublicKey);

impl RsaSignerPublicKey {
    pub fn from_pkcs1_der(der: &[u8]) -> Result<Self> {
        let key = RsaPublicKey::from_pkcs1_der(der)
            .map_err(|_| UpdaterError::ManifestSignatureKeyMissing)?;
        Ok(Self(key))
    }

    pub fn from_components(modulus: &[u8], exponent: &[u8]) -> Result<Self> {
        if modulus.is_empty() || exponent.is_empty() {
            return Err(UpdaterError::ManifestSignatureKeyMissing);
        }
        RsaPublicKey::new(
            BigUint::from_bytes_be(modulus),
            BigUint::from_bytes_be(exponent),
        )
        .map(Self)
        .map_err(|_| UpdaterError::ManifestSignatureKeyMissing)
    }
}

/// Verify PKCS#1 v1.5 SHA-256 over the canonical manifest bytes. Callers must
/// obtain `signer` from the already verified, pinned Authenticode leaf signer.
pub fn verify_manifest_signature(
    manifest: &UpdateManifest,
    signer: &RsaSignerPublicKey,
) -> Result<()> {
    manifest.validate()?;
    if signer.0.n().bits() < 2048 {
        return Err(UpdaterError::InvalidManifestSignature);
    }
    let payload = canonical_manifest_payload(manifest)?;
    let signature = Signature::try_from(
        parse_manifest_signature(&manifest.manifest_signature.signature)?.as_slice(),
    )
    .map_err(|_| UpdaterError::InvalidManifestSignature)?;
    VerifyingKey::<Sha256>::new(signer.0.clone())
        .verify(&payload, &signature)
        .map_err(|_| UpdaterError::InvalidManifestSignature)
}

/// Injectable boundary for unit tests. Production always uses
/// `WindowsAuthenticodeVerifier`; there is intentionally no accepting default.
pub trait SignatureVerifier: Send + Sync {
    fn verify(&self, file: &Path, expected: &SignatureExpectation) -> Result<AuthenticodeEvidence>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsAuthenticodeVerifier;

impl SignatureVerifier for WindowsAuthenticodeVerifier {
    fn verify(&self, file: &Path, expected: &SignatureExpectation) -> Result<AuthenticodeEvidence> {
        let evidence = read_windows_signature(file)?;
        validate_signature_evidence(&evidence, expected)?;
        Ok(evidence)
    }
}

pub fn validate_signature_evidence(
    evidence: &AuthenticodeEvidence,
    expected: &SignatureExpectation,
) -> Result<()> {
    match &evidence.status {
        AuthenticodeStatus::Unsigned => return Err(UpdaterError::Unsigned),
        AuthenticodeStatus::Invalid(status) => {
            return Err(UpdaterError::InvalidSignature {
                status: status.clone(),
            })
        }
        AuthenticodeStatus::Valid => {}
    }
    let publisher = evidence.publisher.as_deref().unwrap_or_default();
    if publisher.trim().is_empty()
        || !publisher
            .trim()
            .eq_ignore_ascii_case(expected.publisher.trim())
    {
        return Err(UpdaterError::PublisherMismatch {
            expected: expected.publisher.clone(),
            actual: publisher.to_owned(),
        });
    }
    let fingerprint = evidence.certificate_sha256.as_deref().unwrap_or_default();
    if !fingerprint.eq_ignore_ascii_case(expected.certificate_sha256.trim()) {
        return Err(UpdaterError::CertificateMismatch {
            expected: expected.certificate_sha256.clone(),
            actual: fingerprint.to_owned(),
        });
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn read_windows_signature(file: &Path) -> Result<AuthenticodeEvidence> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use std::path::PathBuf;

    // base64 avoids code-page corruption in non-ASCII certificate subjects.
    // The file name is passed in a child-scoped environment variable, never in
    // command text. No certificates, keys, or passwords are read here.
    let command = r#"
$ErrorActionPreference = 'Stop'
try {
    $path = $env:CABLEPILOT_UPDATER_SIGNATURE_FILE
    if ([string]::IsNullOrWhiteSpace($path)) { throw 'signature file was not supplied' }
    $signature = Get-AuthenticodeSignature -LiteralPath $path
    $certificate = $signature.SignerCertificate
    $status = [string]$signature.Status
    $subject = $null
    $fingerprint = $null
    $publicKey = $null
    if ($null -ne $certificate) {
        $subject = [string]$certificate.Subject
        $fingerprint = [string]$certificate.GetCertHashString([System.Security.Cryptography.HashAlgorithmName]::SHA256)
        # PublicKey.EncodedKeyValue is PKCS#1 RSAPublicKey DER for an RSA signer.
        $publicKey = [Convert]::ToBase64String([byte[]]$certificate.PublicKey.EncodedKeyValue.RawData)
    }
    $report = [ordered]@{
        status = $status
        publisher = $subject
        certificate_sha256 = $fingerprint
        signer_public_key = $publicKey
    }
    $json = $report | ConvertTo-Json -Compress
    [Convert]::ToBase64String([System.Text.Encoding]::UTF8.GetBytes($json))
} catch {
    exit 71
}
"#;
    let system_root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let powershell = system_root
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    if !powershell.is_file() {
        return Err(UpdaterError::AuthenticodeTool(
            "Windows PowerShell is unavailable".into(),
        ));
    }
    let output = Command::new(powershell)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            command,
        ])
        .env("CABLEPILOT_UPDATER_SIGNATURE_FILE", file.as_os_str())
        .output()
        .map_err(|error| UpdaterError::AuthenticodeTool(error.to_string()))?;
    if !output.status.success() {
        return Err(UpdaterError::AuthenticodeTool(format!(
            "Get-AuthenticodeSignature exited with {}",
            output.status
        )));
    }
    let encoded = String::from_utf8(output.stdout)
        .map_err(|_| UpdaterError::AuthenticodeTool("invalid tool output encoding".into()))?;
    let decoded = STANDARD
        .decode(encoded.trim())
        .map_err(|_| UpdaterError::AuthenticodeTool("invalid tool output encoding".into()))?;
    let json = String::from_utf8(decoded)
        .map_err(|_| UpdaterError::AuthenticodeTool("invalid tool output encoding".into()))?;
    let report: SignatureReport = serde_json::from_str(&json)
        .map_err(|error| UpdaterError::AuthenticodeTool(error.to_string()))?;
    let status = match report.status.as_str() {
        "Valid" => AuthenticodeStatus::Valid,
        "NotSigned" => AuthenticodeStatus::Unsigned,
        other => AuthenticodeStatus::Invalid(other.to_owned()),
    };
    let key = report
        .signer_public_key
        .as_deref()
        .and_then(|encoded| STANDARD.decode(encoded).ok());
    Ok(AuthenticodeEvidence {
        status,
        publisher: report.publisher,
        certificate_sha256: report.certificate_sha256,
        signer_public_key: key.and_then(|der| RsaSignerPublicKey::from_pkcs1_der(&der).ok()),
    })
}

#[cfg(not(target_os = "windows"))]
fn read_windows_signature(_file: &Path) -> Result<AuthenticodeEvidence> {
    Err(UpdaterError::AuthenticodeUnavailable)
}

#[derive(Debug, serde::Deserialize)]
struct SignatureReport {
    status: String,
    publisher: Option<String>,
    certificate_sha256: Option<String>,
    signer_public_key: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expected() -> SignatureExpectation {
        SignatureExpectation {
            publisher: "CN=CablePilot Test, O=Example".into(),
            certificate_sha256: "ab".repeat(32),
        }
    }

    fn evidence(status: AuthenticodeStatus) -> AuthenticodeEvidence {
        AuthenticodeEvidence {
            status,
            publisher: Some("cn=cablepilot test, o=example".into()),
            certificate_sha256: Some("AB".repeat(32)),
            signer_public_key: None,
        }
    }

    #[test]
    fn rejects_unsigned_and_invalid_signatures_even_with_matching_hash_metadata() {
        assert!(matches!(
            validate_signature_evidence(&evidence(AuthenticodeStatus::Unsigned), &expected()),
            Err(UpdaterError::Unsigned)
        ));
        assert!(matches!(
            validate_signature_evidence(
                &evidence(AuthenticodeStatus::Invalid("HashMismatch".into())),
                &expected()
            ),
            Err(UpdaterError::InvalidSignature { .. })
        ));
    }

    #[test]
    fn requires_both_publisher_and_certificate_pin() {
        assert!(
            validate_signature_evidence(&evidence(AuthenticodeStatus::Valid), &expected()).is_ok()
        );

        let mut wrong_publisher = evidence(AuthenticodeStatus::Valid);
        wrong_publisher.publisher = Some("CN=Someone Else".into());
        assert!(matches!(
            validate_signature_evidence(&wrong_publisher, &expected()),
            Err(UpdaterError::PublisherMismatch { .. })
        ));

        let mut wrong_certificate = evidence(AuthenticodeStatus::Valid);
        wrong_certificate.certificate_sha256 = Some("cd".repeat(32));
        assert!(matches!(
            validate_signature_evidence(&wrong_certificate, &expected()),
            Err(UpdaterError::CertificateMismatch { .. })
        ));
    }
}
