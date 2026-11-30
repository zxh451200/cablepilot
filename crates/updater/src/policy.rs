use crate::error::{Result, UpdaterError};
use crate::{Channel, UpdateManifest, PRODUCT, SUPPORTED_TARGET};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledRelease {
    pub version: semver::Version,
    pub channel: Channel,
    pub target: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateDecision {
    UpToDate,
    UpdateAvailable,
}

/// Pure update policy: no network, filesystem, or signature shortcuts.
pub fn check_update(
    manifest: &UpdateManifest,
    installed: &InstalledRelease,
) -> Result<UpdateDecision> {
    manifest.validate()?;
    if manifest.product != PRODUCT || manifest.target != SUPPORTED_TARGET {
        return Err(UpdaterError::UnsupportedTarget(manifest.target.clone()));
    }
    if installed.target != SUPPORTED_TARGET {
        return Err(UpdaterError::UnsupportedTarget(installed.target.clone()));
    }
    if installed.channel != manifest.channel {
        return Err(UpdaterError::ChannelMismatch {
            installed: installed.channel,
            offered: manifest.channel,
        });
    }
    match manifest.version.cmp(&installed.version) {
        std::cmp::Ordering::Greater => Ok(UpdateDecision::UpdateAvailable),
        std::cmp::Ordering::Equal => Ok(UpdateDecision::UpToDate),
        std::cmp::Ordering::Less => Err(UpdaterError::DowngradeRejected {
            installed: installed.version.clone(),
            offered: manifest.version.clone(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Distribution;
    use base64::Engine;

    fn manifest(channel: Channel, version: &str) -> UpdateManifest {
        UpdateManifest {
            schema_version: 1,
            product: PRODUCT.into(),
            version: version.parse().unwrap(),
            channel,
            target: SUPPORTED_TARGET.into(),
            distribution: Distribution::Installer,
            artifact: "CablePilot-test.exe".into(),
            size_bytes: 100,
            sha256: "ab".repeat(32),
            executable: None,
            signature: crate::SignatureExpectation {
                publisher: "CN=CablePilot Test".into(),
                certificate_sha256: "cd".repeat(32),
            },
            manifest_signature: crate::ManifestSignature {
                version: crate::MANIFEST_SIGNATURE_VERSION,
                algorithm: crate::MANIFEST_SIGNATURE_ALGORITHM.into(),
                signature: base64::engine::general_purpose::STANDARD.encode(vec![0_u8; 128]),
            },
        }
    }

    #[test]
    fn semantic_version_ordering_and_equal_version() {
        let installed = InstalledRelease {
            version: "2.4.0".parse().unwrap(),
            channel: Channel::Stable,
            target: SUPPORTED_TARGET.into(),
        };
        assert_eq!(
            check_update(&manifest(Channel::Stable, "2.10.0"), &installed).unwrap(),
            UpdateDecision::UpdateAvailable
        );
        assert_eq!(
            check_update(&manifest(Channel::Stable, "2.4.0"), &installed).unwrap(),
            UpdateDecision::UpToDate
        );
        assert!(matches!(
            check_update(&manifest(Channel::Stable, "2.3.9"), &installed),
            Err(UpdaterError::DowngradeRejected { .. })
        ));
        assert!(matches!(
            check_update(&manifest(Channel::Beta, "2.5.0"), &installed),
            Err(UpdaterError::ChannelMismatch { .. })
        ));
    }
}
