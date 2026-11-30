use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use base64::{engine::general_purpose::STANDARD, Engine};
use cablepilot_updater::auth::{
    validate_signature_evidence, AuthenticodeEvidence, AuthenticodeStatus, SignatureVerifier,
};
use cablepilot_updater::{
    apply_manifest, canonical_manifest_payload, check_update, stage_artifact, Channel,
    Distribution, InstalledRelease, ManifestSignature, RsaSignerPublicKey, SignatureExpectation,
    UpdateDecision, UpdateManifest, UpdaterError, PRODUCT, SUPPORTED_TARGET,
};
use rand::rngs::OsRng;
use rsa::pkcs1v15::SigningKey;
use rsa::signature::Signer;
use rsa::traits::PublicKeyParts;
use rsa::RsaPrivateKey;
use sha2::{Digest, Sha256};
use std::sync::OnceLock;
use zip::write::FileOptions;
use zip::ZipWriter;

const PUBLISHER: &str = "CN=CablePilot Test, O=Example";
const FINGERPRINT: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

#[derive(Debug, Clone, Copy)]
enum Behavior {
    Valid,
    Unsigned,
    Invalid,
}

struct MockVerifier(Behavior);

impl SignatureVerifier for MockVerifier {
    fn verify(
        &self,
        _file: &Path,
        expected: &SignatureExpectation,
    ) -> cablepilot_updater::Result<AuthenticodeEvidence> {
        let status = match self.0 {
            Behavior::Valid => AuthenticodeStatus::Valid,
            Behavior::Unsigned => AuthenticodeStatus::Unsigned,
            Behavior::Invalid => AuthenticodeStatus::Invalid("HashMismatch".into()),
        };
        let evidence = AuthenticodeEvidence {
            status,
            publisher: Some(PUBLISHER.into()),
            certificate_sha256: Some(FINGERPRINT.into()),
            signer_public_key: Some(test_public_key()),
        };
        validate_signature_evidence(&evidence, expected)?;
        Ok(evidence)
    }
}

fn signature() -> SignatureExpectation {
    SignatureExpectation {
        publisher: PUBLISHER.into(),
        certificate_sha256: FINGERPRINT.into(),
    }
}

fn installed(version: &str, channel: Channel) -> InstalledRelease {
    InstalledRelease {
        version: version.parse().unwrap(),
        channel,
        target: SUPPORTED_TARGET.into(),
    }
}

fn test_private_key() -> &'static RsaPrivateKey {
    static KEY: OnceLock<RsaPrivateKey> = OnceLock::new();
    KEY.get_or_init(|| RsaPrivateKey::new(&mut OsRng, 2048).unwrap())
}

fn test_public_key() -> RsaSignerPublicKey {
    let key = test_private_key().to_public_key();
    let modulus = key.n().to_bytes_be();
    let exponent = key.e().to_bytes_be();
    RsaSignerPublicKey::from_components(&modulus, &exponent).unwrap()
}

fn sign_manifest(manifest: &mut UpdateManifest) {
    manifest.manifest_signature = ManifestSignature {
        version: cablepilot_updater::MANIFEST_SIGNATURE_VERSION,
        algorithm: cablepilot_updater::MANIFEST_SIGNATURE_ALGORITHM.into(),
        signature: STANDARD.encode(vec![0_u8; 128]),
    };
    let payload = canonical_manifest_payload(manifest).unwrap();
    let signature = SigningKey::<Sha256>::new(test_private_key().clone()).sign(&payload);
    let signature: Box<[u8]> = signature.into();
    manifest.manifest_signature.signature = STANDARD.encode(signature);
}

fn installer_manifest(version: &str) -> UpdateManifest {
    let mut manifest = UpdateManifest {
        schema_version: 1,
        product: PRODUCT.into(),
        version: version.parse().unwrap(),
        channel: Channel::Stable,
        target: SUPPORTED_TARGET.into(),
        distribution: Distribution::Installer,
        artifact: "CablePilot-test.exe".into(),
        size_bytes: 3,
        sha256: sha256_hex(b"new"),
        executable: None,
        signature: signature(),
        manifest_signature: ManifestSignature {
            version: 1,
            algorithm: "rsa-sha256".into(),
            signature: STANDARD.encode(vec![0_u8; 128]),
        },
    };
    sign_manifest(&mut manifest);
    manifest
}

fn portable_manifest(inner: &[u8], package: &[u8], version: &str) -> UpdateManifest {
    let mut manifest = UpdateManifest {
        schema_version: 1,
        product: PRODUCT.into(),
        version: version.parse().unwrap(),
        channel: Channel::Stable,
        target: SUPPORTED_TARGET.into(),
        distribution: Distribution::PortableZip,
        artifact: "CablePilot-test.zip".into(),
        size_bytes: package.len() as u64,
        sha256: sha256_hex(package),
        executable: Some(cablepilot_updater::ExecutableArtifact {
            path: "CablePilot.exe".into(),
            size_bytes: inner.len() as u64,
            sha256: sha256_hex(inner),
        }),
        signature: signature(),
        manifest_signature: ManifestSignature {
            version: 1,
            algorithm: "rsa-sha256".into(),
            signature: STANDARD.encode(vec![0_u8; 128]),
        },
    };
    sign_manifest(&mut manifest);
    manifest
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn write_zip(path: &Path, executable: Option<(&str, &[u8])>, traversal: bool) {
    let file = fs::File::create(path).unwrap();
    let mut zip = ZipWriter::new(file);
    if let Some((name, bytes)) = executable {
        zip.start_file(name, FileOptions::default()).unwrap();
        zip.write_all(bytes).unwrap();
    }
    if traversal {
        zip.start_file("../escape.exe", FileOptions::default())
            .unwrap();
        zip.write_all(b"escape").unwrap();
    }
    zip.finish().unwrap();
}

fn options(install_dir: PathBuf) -> cablepilot_updater::ApplyOptions {
    cablepilot_updater::ApplyOptions {
        installed: installed("2.4.0", Channel::Stable),
        install_dir,
        data_dir: None,
        database_path: None,
        backup_confirmed: false,
    }
}

#[test]
fn canonical_manifest_vector_is_stable_across_implementations() {
    let manifest = installer_manifest("2.4.1");
    assert_eq!(
        hex::encode(Sha256::digest(
            canonical_manifest_payload(&manifest).unwrap()
        )),
        "b1334fa7184eaecfe9016001f2397b45bc72480d989bd83519114e675e39f359"
    );
}

#[test]
fn channel_downgrade_and_unsupported_target_are_rejected() {
    let mut manifest = installer_manifest("2.4.1");
    assert_eq!(
        check_update(&manifest, &installed("2.4.0", Channel::Stable)).unwrap(),
        UpdateDecision::UpdateAvailable
    );
    assert!(matches!(
        check_update(&manifest, &installed("2.4.0", Channel::Beta)),
        Err(UpdaterError::ChannelMismatch { .. })
    ));
    manifest.version = "2.3.9".parse().unwrap();
    assert!(matches!(
        check_update(&manifest, &installed("2.4.0", Channel::Stable)),
        Err(UpdaterError::DowngradeRejected { .. })
    ));
    manifest.version = "2.4.1".parse().unwrap();
    manifest.target = "aarch64-pc-windows-msvc".into();
    assert!(matches!(
        check_update(&manifest, &installed("2.4.0", Channel::Stable)),
        Err(UpdaterError::UnsupportedTarget(_))
    ));
}

#[test]
fn downloaded_manifest_cannot_replace_the_caller_trust_anchor() {
    let manifest = installer_manifest("2.4.1");
    assert!(manifest.validate_trust_anchor(&signature()).is_ok());
    let mut attacker = signature();
    attacker.certificate_sha256 = "ff".repeat(32);
    assert!(matches!(
        manifest.validate_trust_anchor(&attacker),
        Err(UpdaterError::TrustAnchorMismatch)
    ));
}

#[test]
fn manifest_path_and_unknown_fields_are_rejected() {
    let mut manifest = installer_manifest("2.4.1");
    manifest.artifact = "../CablePilot.exe".into();
    assert!(matches!(
        manifest.validate(),
        Err(UpdaterError::UnsafePath(_))
    ));
    let json = serde_json::to_value(installer_manifest("2.4.1")).unwrap();
    assert!(serde_json::from_value::<UpdateManifest>(json).is_ok());
    let mut json = serde_json::to_value(installer_manifest("2.4.1")).unwrap();
    json["download_url"] = serde_json::json!("https://example.invalid/update.exe");
    assert!(serde_json::from_value::<UpdateManifest>(json).is_err());
}

#[test]
fn installer_with_valid_hash_but_unsigned_signature_is_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let package = temp.path().join("installer.exe");
    fs::write(&package, b"new").unwrap();
    assert!(matches!(
        stage_artifact(
            &package,
            &installer_manifest("2.4.1"),
            &signature(),
            temp.path(),
            &MockVerifier(Behavior::Unsigned)
        ),
        Err(UpdaterError::Unsigned)
    ));
}

#[test]
fn invalid_authenticode_is_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let package = temp.path().join("installer.exe");
    fs::write(&package, b"new").unwrap();
    assert!(matches!(
        stage_artifact(
            &package,
            &installer_manifest("2.4.1"),
            &signature(),
            temp.path(),
            &MockVerifier(Behavior::Invalid)
        ),
        Err(UpdaterError::InvalidSignature { .. })
    ));
}

#[test]
fn signed_package_cannot_authenticate_a_tampered_manifest() {
    let temp = tempfile::tempdir().unwrap();
    let package = temp.path().join("installer.exe");
    fs::write(&package, b"new").unwrap();
    let mut manifest = installer_manifest("2.4.1");
    // Keep artifact bytes/hash valid but change the signed release identity.
    manifest.version = "2.5.0".parse().unwrap();
    assert!(matches!(
        stage_artifact(
            &package,
            &manifest,
            &signature(),
            temp.path(),
            &MockVerifier(Behavior::Valid)
        ),
        Err(UpdaterError::InvalidManifestSignature)
    ));
}

#[test]
fn hash_and_size_mismatches_are_rejected() {
    let temp = tempfile::tempdir().unwrap();
    let package = temp.path().join("installer.exe");
    fs::write(&package, b"new").unwrap();
    let mut manifest = installer_manifest("2.4.1");
    manifest.sha256 = "00".repeat(32);
    assert!(matches!(
        stage_artifact(
            &package,
            &manifest,
            &signature(),
            temp.path(),
            &MockVerifier(Behavior::Valid)
        ),
        Err(UpdaterError::HashMismatch { .. })
    ));
    manifest.sha256 = sha256_hex(b"new");
    manifest.size_bytes = 99;
    assert!(matches!(
        stage_artifact(
            &package,
            &manifest,
            &signature(),
            temp.path(),
            &MockVerifier(Behavior::Valid)
        ),
        Err(UpdaterError::SizeMismatch { .. })
    ));
}

#[test]
fn portable_zip_traversal_is_rejected_before_extraction() {
    let temp = tempfile::tempdir().unwrap();
    let package = temp.path().join("portable.zip");
    write_zip(&package, Some(("CablePilot.exe", b"new executable")), true);
    let bytes = fs::read(&package).unwrap();
    let manifest = portable_manifest(b"new executable", &bytes, "2.4.1");
    assert!(matches!(
        stage_artifact(
            &package,
            &manifest,
            &signature(),
            temp.path(),
            &MockVerifier(Behavior::Valid)
        ),
        Err(UpdaterError::UnsafePath(_))
    ));
    assert!(!temp.path().join("escape.exe").exists());
}

#[test]
fn portable_update_replaces_only_the_program_and_keeps_user_data() {
    let temp = tempfile::tempdir().unwrap();
    let install_dir = temp.path().join("install");
    let data_dir = temp.path().join("data");
    fs::create_dir_all(&install_dir).unwrap();
    fs::create_dir_all(data_dir.join("data")).unwrap();
    fs::write(install_dir.join("CablePilot.exe"), b"old executable").unwrap();
    fs::write(data_dir.join("data/cablepilot.db"), b"user data").unwrap();

    let package = temp.path().join("portable.zip");
    write_zip(&package, Some(("CablePilot.exe", b"new executable")), false);
    let bytes = fs::read(&package).unwrap();
    let manifest = portable_manifest(b"new executable", &bytes, "2.4.1");
    let mut apply_options = options(install_dir.clone());
    apply_options.data_dir = Some(data_dir.clone());
    apply_options.backup_confirmed = true;

    let report = apply_manifest(
        &manifest,
        &package,
        &signature(),
        &apply_options,
        &MockVerifier(Behavior::Valid),
    )
    .unwrap();
    assert_eq!(
        report.action,
        cablepilot_updater::ApplyAction::PortableReplaced
    );
    assert_eq!(
        fs::read(install_dir.join("CablePilot.exe")).unwrap(),
        b"new executable"
    );
    assert_eq!(
        fs::read(data_dir.join("data/cablepilot.db")).unwrap(),
        b"user data"
    );
    assert!(report.backup_path.is_none());
}

#[test]
fn local_database_update_without_backup_confirmation_does_not_execute() {
    let temp = tempfile::tempdir().unwrap();
    let package = temp.path().join("installer.exe");
    fs::write(&package, b"new").unwrap();
    let database = temp.path().join("data/cablepilot.db");
    fs::create_dir_all(database.parent().unwrap()).unwrap();
    fs::write(&database, b"user data").unwrap();
    let mut apply_options = options(temp.path().join("install"));
    apply_options.database_path = Some(database);
    assert!(matches!(
        apply_manifest(
            &installer_manifest("2.4.1"),
            &package,
            &signature(),
            &apply_options,
            &MockVerifier(Behavior::Valid)
        ),
        Err(UpdaterError::BackupRequired)
    ));
    assert!(!apply_options.install_dir.exists());
}
