use isoplane_contracts::{
    identity::{HostGrant, Revision},
    lifecycle::TemplateReference,
};
#[cfg(any(unix, test))]
use isoplane_providers::application_secret_source::valid_destination;
#[cfg(unix)]
use isoplane_providers::application_secret_source::GuestSettings;
use isoplane_providers::application_secret_source::InvalidSettings;
use isoplane_providers::application_secret_source::{SettingsError, SettingsSnapshot};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::path::PathBuf;

/// Local configuration source and endpoint exceptions for one established application owner.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationSettings {
    /// Application name, matched exactly within the host owner.
    pub application: String,
    /// Owner-only flat string-valued JSON, using colon-delimited .NET configuration keys.
    /// Values may include secrets and are never included in node diagnostics.
    pub configuration_file: Option<PathBuf>,
    /// Exact additional destinations reachable by this application's instances.
    #[serde(default)]
    pub allowed_destinations: Vec<SocketAddr>,
}

/// A source cannot provide a valid private snapshot for the requested owner.
#[derive(Debug, thiserror::Error)]
pub enum SourceError {
    /// Owner attribution is missing or duplicated in the source configuration.
    #[error("application settings need unique nonempty application identities")]
    Owner,
    /// Endpoint exceptions must name individual IP/port pairs.
    #[error("application destinations need a concrete IP address and nonzero port")]
    Destination,
    /// A selected file is missing, inaccessible or insufficiently protected.
    #[error(transparent)]
    File(#[from] crate::protected::PrivateFileError),
    /// A file is corrupt or exceeds the bounded configuration format.
    #[error("invalid application settings for `{tenant}/{application}`: {source}")]
    Configuration {
        /// Established owner; configuration values are omitted.
        tenant: String,
        /// Established application name.
        application: String,
        /// A bounded error which never echoes input JSON.
        source: InvalidSettings,
    },
}

/// Verified declarations for one operator. A borrow cannot outlive or
/// diverge from the inputs checked by the host. No file is opened here.
#[cfg(unix)]
pub struct ValidatedSources<'a> {
    owner: &'a str,
    entries: &'a [ApplicationSettings],
}

#[cfg(unix)]
impl<'a> ValidatedSources<'a> {
    /// Check application identities and individual endpoint rules.
    pub fn new(owner: &'a str, entries: &'a [ApplicationSettings]) -> Result<Self, SourceError> {
        if owner.trim().is_empty() {
            return Err(SourceError::Owner);
        }
        validate(entries)?;
        Ok(Self { owner, entries })
    }
}

#[cfg(any(unix, test))]
fn validate(entries: &[ApplicationSettings]) -> Result<(), SourceError> {
    let mut owners = std::collections::HashSet::new();
    for entry in entries {
        if entry.application.trim().is_empty() || !owners.insert(&entry.application) {
            return Err(SourceError::Owner);
        }
        for address in &entry.allowed_destinations {
            if !valid_destination(address) {
                return Err(SourceError::Destination);
            }
        }
    }
    Ok(())
}

/// An empty declaration still has an explicit application owner.
#[cfg(unix)]
#[derive(Clone, Copy)]
pub(super) struct PrivateSource<'a> {
    pub(super) tenant: &'a str,
    pub(super) application: &'a str,
}

#[cfg(unix)]
pub(super) struct Input {
    pub(super) configuration: GuestSettings,
    pub(super) allowed_destinations: Vec<SocketAddr>,
}

/// A reader is bound once. Only a producer's reader has operations
/// that can reach declared source paths.
pub(super) struct SettingsReader<Access = RevisionInput>(Access);

#[cfg(unix)]
pub(super) struct Sources {
    owner: String,
    entries: Vec<ApplicationSettings>,
}

pub(super) enum RevisionInput {
    Frozen {
        settings: SettingsSnapshot,
        session_owner: Option<String>,
    },
    #[cfg(unix)]
    Sealed(std::sync::Arc<super::envelope::Installed>),
}

impl SettingsReader {
    pub(super) fn frozen(settings: SettingsSnapshot, session_owner: Option<String>) -> Self {
        Self(RevisionInput::Frozen {
            settings,
            session_owner,
        })
    }

    #[cfg(unix)]
    pub(super) fn sealed(installed: std::sync::Arc<super::envelope::Installed>) -> Self {
        Self(RevisionInput::Sealed(installed))
    }

    pub(super) fn read(&self, revision: &Revision) -> Result<SettingsSnapshot, SettingsError> {
        let settings = match &self.0 {
            RevisionInput::Frozen { settings, .. } => settings,
            #[cfg(unix)]
            RevisionInput::Sealed(_) => return Err(SettingsError::Denied),
        };
        if settings.revision().app != revision.app {
            return Err(SettingsError::Denied);
        }
        if settings.revision() != revision {
            return Err(SettingsError::WrongEpoch);
        }
        Ok(settings.clone())
    }

    pub(super) async fn host_grant(
        &self,
        revision: &Revision,
        receipt: &TemplateReference,
    ) -> Result<HostGrant, SettingsError> {
        match &self.0 {
            #[cfg(unix)]
            RevisionInput::Sealed(installed) => {
                let installed = installed.clone();
                let receipt = receipt.clone();
                let revision = revision.clone();
                tokio::task::spawn_blocking(move || installed.verify(&revision, &receipt))
                    .await
                    .map_err(|_| SettingsError::Unavailable)?
            }
            RevisionInput::Frozen {
                session_owner: Some(owner),
                settings,
            } => {
                let grant = settings.authorize(owner, revision)?;
                grant.verify(owner, receipt)?;
                Ok(grant)
            }
            RevisionInput::Frozen { .. } => Err(SettingsError::Denied),
        }
    }
}

#[cfg(unix)]
impl SettingsReader<Sources> {
    pub(super) fn configured(sources: ValidatedSources<'_>) -> Self {
        Self(Sources {
            owner: sources.owner.to_owned(),
            entries: sources.entries.to_vec(),
        })
    }

    pub(super) fn owner(&self) -> &str {
        &self.0.owner
    }

    pub(super) fn source(&self, owner: PrivateSource<'_>) -> Result<Input, SourceError> {
        if owner.tenant != self.0.owner || owner.application.trim().is_empty() {
            return Err(SourceError::Owner);
        }
        let entry = self
            .0
            .entries
            .iter()
            .find(|entry| entry.application == owner.application);
        let configuration = match entry.and_then(|s| s.configuration_file.as_deref()) {
            Some(path) => {
                let bytes = crate::protected::read(
                    path,
                    isoplane_contracts::guest::imports::MAX_RUNTIME_CONFIGURATION_BYTES + 1,
                )?;
                GuestSettings::from_json(&bytes).map_err(|source| SourceError::Configuration {
                    tenant: owner.tenant.to_owned(),
                    application: owner.application.to_owned(),
                    source,
                })?
            }
            None => GuestSettings::default(),
        };
        Ok(Input {
            configuration,
            allowed_destinations: entry
                .map(|entry| entry.allowed_destinations.clone())
                .unwrap_or_default(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::protected::PrivateFileError;
    #[cfg(unix)]
    use std::io::Write;

    fn entry(path: PathBuf) -> ApplicationSettings {
        ApplicationSettings {
            application: "app".into(),
            configuration_file: Some(path),
            allowed_destinations: vec!["127.0.0.1:5432".parse().unwrap()],
        }
    }
    #[cfg(unix)]
    fn owner() -> PrivateSource<'static> {
        PrivateSource {
            tenant: "owner",
            application: "app",
        }
    }
    #[cfg(unix)]
    fn bytes(settings: &Input) -> Vec<u8> {
        let mut bytes = Vec::new();
        settings.configuration.write_json(&mut bytes).unwrap();
        bytes
    }

    #[cfg(unix)]
    #[test]
    fn new_selections_reread_only_the_owner_while_existing_snapshots_remain_stable() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(br#"{"key":"private-first"}"#).unwrap();
        let source = SettingsReader::configured(
            ValidatedSources::new("owner", &[entry(file.path().to_owned())]).unwrap(),
        );
        let first = source.source(owner()).unwrap();
        std::fs::write(file.path(), br#"{"key":"private-second"}"#).unwrap();
        assert_eq!(bytes(&first), br#"{"key":"private-first"}"#);
        assert_eq!(
            bytes(&source.source(owner()).unwrap()),
            br#"{"key":"private-second"}"#
        );
        let sibling = source
            .source(PrivateSource {
                tenant: "owner",
                application: "another",
            })
            .unwrap();
        assert_eq!(bytes(&sibling), b"{}");
        assert!(sibling.allowed_destinations.is_empty());
        assert!(matches!(
            source.source(PrivateSource {
                tenant: "another",
                application: "app"
            }),
            Err(SourceError::Owner)
        ));
        assert!(matches!(
            source.source(PrivateSource {
                tenant: "",
                application: "app"
            }),
            Err(SourceError::Owner)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn missing_corrupt_and_unprotected_sources_are_distinct_and_do_not_echo_values() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(br#"{"private-value":42}"#).unwrap();
        let source = SettingsReader::configured(
            ValidatedSources::new("owner", &[entry(file.path().to_owned())]).unwrap(),
        );
        let error = source.source(owner()).err().unwrap();
        assert!(matches!(error, SourceError::Configuration { .. }));
        assert!(!error.to_string().contains("private-value"));
        std::fs::write(
            file.path(),
            vec![b' '; isoplane_contracts::guest::imports::MAX_RUNTIME_CONFIGURATION_BYTES + 1],
        )
        .unwrap();
        assert!(matches!(
            source.source(owner()),
            Err(SourceError::Configuration {
                source: InvalidSettings::TooLarge { .. },
                ..
            })
        ));
        {
            let _permissions =
                isoplane_test_support::TemporaryPermissions::mode(file.path(), 0o644).unwrap();
            assert!(matches!(
                source.source(owner()),
                Err(SourceError::File(PrivateFileError::Protection(_)))
            ));
        }
        let path = file.path().to_owned();
        drop(file);
        assert!(
            matches!(source.source(owner()), Err(SourceError::File(PrivateFileError::Missing(missing))) if missing == path)
        );
    }

    #[cfg(unix)]
    #[test]
    fn preparation_does_not_open_sibling_sources() {
        let first = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(first.path(), b"{}").unwrap();
        let second = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(second.path(), b"{}").unwrap();
        let mut sibling = entry(second.path().to_owned());
        sibling.application = "sibling".into();
        let entries = vec![entry(first.path().to_owned()), sibling];
        SettingsReader::configured(ValidatedSources::new("owner", &entries).unwrap());
        drop(second);

        let source = SettingsReader::configured(ValidatedSources::new("owner", &entries).unwrap());
        assert_eq!(bytes(&source.source(owner()).unwrap()), b"{}");
    }

    #[test]
    fn duplicate_or_blank_owners_and_inexact_destinations_are_rejected() {
        let mut first = entry("unused".into());
        assert!(matches!(
            validate(&[first.clone(), first.clone()]),
            Err(SourceError::Owner)
        ));
        for address in ["0.0.0.0:1", "224.0.0.1:1", "127.0.0.1:0"] {
            first.allowed_destinations = vec![address.parse().unwrap()];
            assert!(matches!(
                validate(&[first.clone()]),
                Err(SourceError::Destination)
            ));
        }
        first.allowed_destinations.clear();
        first.application = "  ".into();
        assert!(matches!(validate(&[first]), Err(SourceError::Owner)));
    }
}
