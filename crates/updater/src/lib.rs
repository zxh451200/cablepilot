//! CablePilot secure Windows update primitives.
//!
//! Callers are responsible for fetching `update.json` and its artifact from
//! their configured HTTPS endpoint. This crate deliberately has no downloader
//! and no built-in URL. Callers supply a separately pinned release identity;
//! on Windows every applied artifact must pass byte checks and Authenticode
//! publisher/SHA-256 certificate-pin validation, then the detached manifest must
//! verify with that exact signer certificate's RSA public key.

pub mod apply;
pub mod auth;
pub mod error;
pub mod manifest;
pub mod policy;

pub use apply::{
    apply_manifest, apply_update, load_manifest, stage_artifact, verify_artifact, ApplyAction,
    ApplyOptions, ApplyReport, StagedArtifact,
};
pub use auth::{
    validate_signature_evidence, verify_manifest_signature, AuthenticodeEvidence,
    AuthenticodeStatus, RsaSignerPublicKey, SignatureVerifier, WindowsAuthenticodeVerifier,
};
pub use error::{Result, UpdaterError};
pub use manifest::{
    canonical_manifest_payload, parse_manifest_signature, parse_sha256, validate_file_name,
    validate_manifest_signature, validate_relative_path, validate_signature_expectation, Channel,
    Distribution, ExecutableArtifact, ManifestSignature, SignatureExpectation, UpdateManifest,
    MANIFEST_SIGNATURE_ALGORITHM, MANIFEST_SIGNATURE_VERSION, MAX_ARTIFACT_BYTES,
    MAX_EXECUTABLE_BYTES, PORTABLE_EXECUTABLE, PRODUCT, SUPPORTED_TARGET,
};
pub use policy::{check_update, InstalledRelease, UpdateDecision};
