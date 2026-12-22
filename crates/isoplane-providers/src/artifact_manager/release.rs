//! Offline release contract. The policy comes from the operator. A
//! signature supplied with an artifact can never select its own authority.
use super::{ArtifactError, BaselineImage};
use isoplane_contracts::identity::BaselineId;
use ring::signature::{UnparsedPublicKey, ED25519};
use serde::{Deserialize, Serialize};

const FORMAT: u16 = 1;
const DOMAIN: &[u8] = b"isoplane.runtime-release\0";

/// The admitted portable runtime, policy and native consumer.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BaselineProfile {
    /// Digest of the portable runtime before native compilation.
    pub input_hash: [u8; 32],
    /// Digest of the requested runtime version.
    pub runtime_profile: [u8; 32],
    /// Digest of the runtime policy, engine settings and platform files used for capture.
    pub initialization_hash: [u8; 32],
    /// Native target triple of the consuming sandbox.
    pub target: String,
    /// Compiler compatibility fingerprint required to reopen the image.
    pub engine: String,
    /// Guest interface revision supported by the consumer.
    pub abi: u32,
    /// Bit set of WebAssembly features admitted by this sandbox.
    pub features: u64,
}

/// Operator approval that can be checked without opening a runtime.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleasePin {
    name: String,
    signer: [u8; 32],
}

impl ReleasePin {
    /// Validate a release name and public key before opening the installation.
    pub fn new(name: &str, signer: [u8; 32]) -> Result<Self, ArtifactError> {
        if name.is_empty()
            || name.len() > 128
            || name.trim() != name
            || name.chars().any(char::is_control)
            || signer == [0; 32]
        {
            return Err(ArtifactError::Denied);
        }
        Ok(Self {
            name: name.to_owned(),
            signer,
        })
    }

    /// Bind this approval to the exact build selected by the host.
    pub fn bind(self, profile: BaselineProfile) -> ReleaseAuthority {
        ReleaseAuthority { pin: self, profile }
    }
}

/// A single authorization for both the offline publisher and independent
/// consumers. The release name is unique within an installation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReleaseAuthority {
    pin: ReleasePin,
    profile: BaselineProfile,
}

impl ReleaseAuthority {
    /// Bind a configured name and Ed25519 public key to an exact build.
    pub fn new(
        name: &str,
        signer: [u8; 32],
        profile: BaselineProfile,
    ) -> Result<Self, ArtifactError> {
        Ok(ReleasePin::new(name, signer)?.bind(profile))
    }

    /// The fixed length storage key excludes the output. Reissuing the same
    /// name for a different build must contend for the same installation.
    pub fn storage_key(&self) -> [u8; 32] {
        blake3::derive_key("isoplane runtime release name v1", self.pin.name.as_bytes())
    }

    /// Public verification key pinned by the operator.
    pub fn signer(&self) -> &[u8; 32] {
        &self.pin.signer
    }

    /// Exact source, ABI and engine configuration approved for this name.
    pub fn profile(&self) -> &BaselineProfile {
        &self.profile
    }

    /// Produce the full versioned message for the offline signer. The
    /// digest covers the prepared manifest and all referenced payloads.
    pub fn message(&self, manifest_sha256: [u8; 32]) -> Result<Vec<u8>, ArtifactError> {
        Binding::new(self, manifest_sha256).message()
    }

    /// Accept a signature from the offline signer only after checking it
    /// under the configured public key. Return the verified identity for
    /// the caller to compare with the installation acknowledgement.
    pub fn authenticate(
        &self,
        manifest_sha256: [u8; 32],
        signature: &[u8],
    ) -> Result<(Manifest, BaselineId), ArtifactError> {
        let manifest = Manifest {
            binding: Binding::new(self, manifest_sha256),
            signature: signature.to_vec(),
        };
        let id = manifest.verify(self)?;
        Ok((manifest, id))
    }
}

/// Only fixed-order fields, byte arrays and length-prefixed values appear
/// in signed bytes. Changing this layout requires a new format version.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Binding {
    version: u16,
    name: String,
    signer: [u8; 32],
    profile: BaselineProfile,
    manifest_sha256: [u8; 32],
}

impl Binding {
    fn new(authority: &ReleaseAuthority, manifest_sha256: [u8; 32]) -> Self {
        Self {
            version: FORMAT,
            name: authority.pin.name.clone(),
            signer: authority.pin.signer,
            profile: authority.profile.clone(),
            manifest_sha256,
        }
    }

    fn message(&self) -> Result<Vec<u8>, ArtifactError> {
        let mut message = DOMAIN.to_vec();
        message.extend(postcard::to_allocvec(self).map_err(|_| ArtifactError::Corrupt)?);
        Ok(message)
    }
}

/// Signed runtime binding. Decoding authenticates under a separate policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    binding: Binding,
    signature: Vec<u8>,
}

impl Manifest {
    /// Check the installed authority, version, source, engine, ABI and
    /// signature afresh. Return the identity the publisher must acknowledge.
    pub fn verify(&self, authority: &ReleaseAuthority) -> Result<BaselineId, ArtifactError> {
        if self.binding.name != authority.pin.name || self.binding.signer != authority.pin.signer {
            return Err(ArtifactError::Denied);
        }
        if self.binding.version != FORMAT || self.binding.profile != authority.profile {
            return Err(ArtifactError::Incompatible);
        }
        let message = self.binding.message()?;
        UnparsedPublicKey::new(&ED25519, authority.pin.signer)
            .verify(&message, &self.signature)
            .map_err(|_| ArtifactError::Denied)?;
        Ok(BaselineId::from_release_digest(
            *blake3::hash(&message).as_bytes(),
        ))
    }

    /// SHA-256 of the prepared manifest containing all payload digests.
    pub fn output(&self) -> [u8; 32] {
        self.binding.manifest_sha256
    }

    /// Canonical storage representation. Measurement and log fields never
    /// enter the signed message.
    pub fn encode(&self) -> Result<Vec<u8>, ArtifactError> {
        postcard::to_allocvec(&(&self.binding, &self.signature)).map_err(|_| ArtifactError::Corrupt)
    }

    /// Reject trailing, noncanonical, incompatible or unauthenticated data.
    /// Return the identity established by that same verification.
    pub fn decode(
        bytes: &[u8],
        authority: &ReleaseAuthority,
    ) -> Result<(Self, BaselineId), ArtifactError> {
        let (binding, signature) =
            postcard::from_bytes(bytes).map_err(|_| ArtifactError::Corrupt)?;
        let manifest = Self { binding, signature };
        if manifest.encode()? != bytes {
            return Err(ArtifactError::Corrupt);
        }
        let id = manifest.verify(authority)?;
        Ok((manifest, id))
    }
}

/// Offline installation capability. A serving artifact manager cannot
/// accept a release. An uncertain acknowledgement can be reconciled by
/// resubmitting the same authenticated image.
#[async_trait::async_trait]
pub trait BaselinePublisher<I, P>: Send + Sync
where
    I: Send + 'static,
    P: Send + 'static,
{
    /// Publish once, or confirm an identical, durable installation.
    async fn publish_baseline(
        &self,
        manifest: Manifest,
        image: BaselineImage<I, P>,
    ) -> Result<BaselineId, ArtifactError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{Ed25519KeyPair, KeyPair};

    fn release() -> (ReleaseAuthority, Manifest) {
        let document = Ed25519KeyPair::generate_pkcs8(&ring::rand::SystemRandom::new()).unwrap();
        let key = Ed25519KeyPair::from_pkcs8(document.as_ref()).unwrap();
        let authority = ReleaseAuthority::new(
            "stable",
            key.public_key().as_ref().try_into().unwrap(),
            BaselineProfile {
                input_hash: [1; 32],
                runtime_profile: [2; 32],
                initialization_hash: [3; 32],
                target: "native".into(),
                engine: "consumer".into(),
                abi: 123,
                features: 5,
            },
        )
        .unwrap();
        let output = [4; 32];
        let message = authority.message(output).unwrap();
        let (manifest, _) = authority
            .authenticate(output, key.sign(&message).as_ref())
            .unwrap();
        (authority, manifest)
    }

    #[test]
    fn the_signature_covers_every_input_even_when_the_consumer_expects_the_changed_profile() {
        let (policy, manifest) = release();
        let encoded = manifest.encode().unwrap();
        let (restored, id) = Manifest::decode(&encoded, &policy).unwrap();
        assert_eq!(Ok(id), manifest.verify(&policy));
        assert_eq!(restored, manifest);
        assert_eq!(restored.verify(&policy), manifest.verify(&policy));
        for alter in [
            |value: &mut BaselineProfile| value.input_hash[0] ^= 1,
            |value: &mut BaselineProfile| value.runtime_profile[0] ^= 1,
            |value: &mut BaselineProfile| value.initialization_hash[0] ^= 1,
            |value: &mut BaselineProfile| value.target.push('x'),
            |value: &mut BaselineProfile| value.engine.push('y'),
            |value: &mut BaselineProfile| value.abi += 1,
            |value: &mut BaselineProfile| value.features ^= 1,
        ] {
            let mut changed = manifest.clone();
            alter(&mut changed.binding.profile);
            assert_eq!(changed.verify(&policy), Err(ArtifactError::Incompatible));
            let mut changed_policy = policy.clone();
            alter(&mut changed_policy.profile);
            assert_eq!(changed.verify(&changed_policy), Err(ArtifactError::Denied));
        }
        let mut other = manifest.clone();
        other.binding.name.push('2');
        let mut policy2 = policy.clone();
        policy2.pin.name.push('2');
        assert_eq!(other.verify(&policy2), Err(ArtifactError::Denied));
        assert_ne!(policy.storage_key(), policy2.storage_key());
        let mut changed = manifest;
        changed.binding.manifest_sha256[1] ^= 1;
        assert_eq!(changed.verify(&policy), Err(ArtifactError::Denied));
    }

    #[test]
    fn unknown_signers_missing_signatures_and_noncanonical_releases_are_refused() {
        let (policy, manifest) = release();
        let (unknown, _) = release();
        assert_eq!(policy.storage_key(), unknown.storage_key());
        assert_eq!(manifest.verify(&unknown), Err(ArtifactError::Denied));
        assert_eq!(
            policy.authenticate(manifest.output(), &[]),
            Err(ArtifactError::Denied)
        );
        let mut corrupted = manifest.clone();
        corrupted.signature[2] ^= 1;
        assert_eq!(
            Manifest::decode(&corrupted.encode().unwrap(), &policy),
            Err(ArtifactError::Denied)
        );
        let mut encoded = manifest.encode().unwrap();
        encoded.push(0);
        assert_eq!(
            Manifest::decode(&encoded, &policy),
            Err(ArtifactError::Corrupt)
        );
        let mut next = manifest;
        next.binding.version += 1;
        assert_eq!(next.verify(&policy), Err(ArtifactError::Incompatible));
    }
}
