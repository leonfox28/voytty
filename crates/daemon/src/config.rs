//! Versioned daemon configuration and infrastructure profile validation.

use std::fmt;
use std::fs;

use iroh::RelayUrl;
use serde::{Deserialize, Deserializer, Serialize};
use voytty_core::DomainErrorKind;
use voytty_platform::user_state::{UserPaths, atomic_write, validate_regular_file};

use crate::error::DaemonError;

pub use voytty_platform::pty::TerminalIdentity;

/// Current configuration schema.
pub const CONFIG_SCHEMA_VERSION: u32 = 1;

/// Serializable configuration schema version one.
#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigV1 {
    /// Configuration schema owner.
    pub schema_version: u32,
    /// User-facing device name.
    pub device_name: String,
    /// Child-program identity for newly created sessions; older configs use voytty.
    #[serde(default)]
    pub terminal_identity: TerminalIdentity,
    /// Local UDP port for both IP families; zero keeps automatic allocation.
    #[serde(default)]
    pub udp_port: u16,
    /// Mutually exclusive infrastructure selection.
    pub infrastructure: InfrastructureConfig,
}

/// Serializable infrastructure selection; mixed maps are unrepresentable.
#[derive(Clone, Eq, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case", tag = "profile")]
pub enum InfrastructureConfig {
    /// Iroh's pinned official n0 production map.
    OfficialN0,
    /// One explicit Relay-only deployment with QAD disabled.
    SelfHosted {
        /// HTTPS Iroh Relay URL.
        relay_url: String,
    },
}

impl fmt::Debug for InfrastructureConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OfficialN0 => formatter.write_str("OfficialN0"),
            Self::SelfHosted { relay_url } => formatter
                .debug_struct("SelfHosted")
                .field("relay_url", &"[REDACTED]")
                .field("relay_url_len", &relay_url.len())
                .finish(),
        }
    }
}

impl<'de> Deserialize<'de> for InfrastructureConfig {
    fn deserialize<DeserializerType>(
        deserializer: DeserializerType,
    ) -> Result<Self, DeserializerType::Error>
    where
        DeserializerType: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct WireConfig {
            profile: String,
            relay_url: Option<String>,
        }

        let wire = WireConfig::deserialize(deserializer)?;
        match (wire.profile.as_str(), wire.relay_url) {
            ("official-n0", None) => Ok(Self::OfficialN0),
            ("official-n0", Some(_)) => Err(serde::de::Error::custom(
                "official-n0 must not contain relay_url",
            )),
            ("self-hosted", Some(relay_url)) => Ok(Self::SelfHosted { relay_url }),
            ("self-hosted", None) => Err(serde::de::Error::missing_field("relay_url")),
            (profile, _) => Err(serde::de::Error::unknown_variant(
                profile,
                &["official-n0", "self-hosted"],
            )),
        }
    }
}

/// Infrastructure selection after semantic validation.
#[derive(Clone, Eq, PartialEq)]
pub enum ValidatedInfrastructure {
    /// Official n0 production map.
    OfficialN0,
    /// One explicit self-hosted Relay URL.
    SelfHosted(RelayUrl),
}

impl fmt::Debug for ValidatedInfrastructure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::OfficialN0 => formatter.write_str("OfficialN0"),
            Self::SelfHosted(_) => formatter
                .debug_tuple("SelfHosted")
                .field(&"[REDACTED]")
                .finish(),
        }
    }
}

impl ValidatedInfrastructure {
    /// Stable config/diagnostic profile name.
    #[must_use]
    pub const fn profile_name(&self) -> &'static str {
        match self {
            Self::OfficialN0 => "official-n0",
            Self::SelfHosted(_) => "self-hosted",
        }
    }

    /// Optional self-hosted URL.
    #[must_use]
    pub fn relay_url(&self) -> Option<&RelayUrl> {
        match self {
            Self::OfficialN0 => None,
            Self::SelfHosted(url) => Some(url),
        }
    }
}

/// Configuration after syntax, schema, name, and profile validation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ValidatedConfig {
    /// Trimmed user-facing device name.
    pub device_name: String,
    /// Child-program identity for newly created sessions.
    pub terminal_identity: TerminalIdentity,
    /// Local UDP port applied at daemon startup; zero keeps automatic allocation.
    pub udp_port: u16,
    /// Validated mutually exclusive infrastructure choice.
    pub infrastructure: ValidatedInfrastructure,
}

/// Explicit host preference changes; omitted values preserve the saved choice.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct SetupPreferences {
    /// Child-program identity for new sessions.
    pub terminal_identity: Option<TerminalIdentity>,
    /// UDP port for the next daemon start; zero selects automatic allocation.
    pub udp_port: Option<u16>,
}

impl SetupPreferences {
    pub(crate) fn apply(self, config: &mut ValidatedConfig) {
        if let Some(identity) = self.terminal_identity {
            config.terminal_identity = identity;
        }
        if let Some(port) = self.udp_port {
            config.udp_port = port;
        }
    }
}

impl ValidatedConfig {
    /// Setup owns device identity and infrastructure, not mutable host preferences.
    pub(crate) fn same_setup(&self, other: &Self) -> bool {
        self.device_name == other.device_name && self.infrastructure == other.infrastructure
    }
}

impl ConfigV1 {
    /// Creates a serializable v1 configuration from validated values.
    #[must_use]
    pub fn from_validated(config: &ValidatedConfig) -> Self {
        let infrastructure = match &config.infrastructure {
            ValidatedInfrastructure::OfficialN0 => InfrastructureConfig::OfficialN0,
            ValidatedInfrastructure::SelfHosted(url) => InfrastructureConfig::SelfHosted {
                relay_url: url.to_string(),
            },
        };
        Self {
            schema_version: CONFIG_SCHEMA_VERSION,
            device_name: config.device_name.clone(),
            terminal_identity: config.terminal_identity,
            udp_port: config.udp_port,
            infrastructure,
        }
    }

    /// Applies voytty's semantic configuration validation.
    pub fn validate(self) -> Result<ValidatedConfig, DaemonError> {
        if self.schema_version != CONFIG_SCHEMA_VERSION {
            return Err(DaemonError::new(
                DomainErrorKind::ConfigVersion,
                format!(
                    "unsupported config schema {}, expected {}",
                    self.schema_version, CONFIG_SCHEMA_VERSION
                ),
            ));
        }
        validate_device_name(&self.device_name)?;
        let device_name = self.device_name.trim().to_owned();
        let infrastructure = match self.infrastructure {
            InfrastructureConfig::OfficialN0 => ValidatedInfrastructure::OfficialN0,
            InfrastructureConfig::SelfHosted { relay_url } => {
                let relay_url: RelayUrl = relay_url.parse().map_err(|error| {
                    DaemonError::new(
                        DomainErrorKind::ConfigProfile,
                        format!("invalid self-hosted Relay URL: {error}"),
                    )
                })?;
                if relay_url.scheme() != "https" {
                    return Err(DaemonError::new(
                        DomainErrorKind::ConfigProfile,
                        "self-hosted Relay URL must use https",
                    ));
                }
                ValidatedInfrastructure::SelfHosted(relay_url)
            }
        };
        Ok(ValidatedConfig {
            device_name,
            terminal_identity: self.terminal_identity,
            udp_port: self.udp_port,
            infrastructure,
        })
    }
}

/// Constructs validated setup input before any persistent mutation.
pub fn validate_setup_input(
    device_name: &str,
    infrastructure: ValidatedInfrastructure,
) -> Result<ValidatedConfig, DaemonError> {
    validate_device_name(device_name)?;
    Ok(ValidatedConfig {
        device_name: device_name.trim().to_owned(),
        terminal_identity: TerminalIdentity::default(),
        udp_port: 0,
        infrastructure,
    })
}

/// Validates CLI/profile strings through the one configuration parser.
pub fn validate_setup_profile(
    device_name: &str,
    profile: &str,
    relay_url: Option<&str>,
) -> Result<ValidatedConfig, DaemonError> {
    let infrastructure = match (profile, relay_url) {
        ("official-n0", None) => InfrastructureConfig::OfficialN0,
        ("official-n0", Some(_)) => {
            return Err(DaemonError::new(
                DomainErrorKind::ConfigProfile,
                "official-n0 must not include --relay-url",
            ));
        }
        ("self-hosted", Some(relay_url)) => InfrastructureConfig::SelfHosted {
            relay_url: relay_url.to_owned(),
        },
        ("self-hosted", None) => {
            return Err(DaemonError::new(
                DomainErrorKind::ConfigProfile,
                "self-hosted requires --relay-url <https-url>",
            ));
        }
        (unknown, _) => {
            return Err(DaemonError::new(
                DomainErrorKind::ConfigProfile,
                format!("unknown infrastructure profile {unknown:?}"),
            ));
        }
    };
    ConfigV1 {
        schema_version: CONFIG_SCHEMA_VERSION,
        device_name: device_name.to_owned(),
        terminal_identity: TerminalIdentity::default(),
        udp_port: 0,
        infrastructure,
    }
    .validate()
}

/// Loads and validates the committed configuration.
pub fn load_config(paths: &UserPaths) -> Result<ValidatedConfig, DaemonError> {
    validate_regular_file(paths.config(), paths.uid())
        .map_err(|error| DaemonError::new(DomainErrorKind::PathUnsafe, error.to_string()))?;
    let bytes = fs::read(paths.config())
        .map_err(|error| DaemonError::new(DomainErrorKind::ConfigSyntax, error.to_string()))?;
    let config: ConfigV1 = toml::from_slice(&bytes)
        .map_err(|error| DaemonError::new(DomainErrorKind::ConfigSyntax, error.to_string()))?;
    config.validate()
}

/// Atomically writes a validated configuration.
pub fn write_config(paths: &UserPaths, config: &ValidatedConfig) -> Result<(), DaemonError> {
    let bytes = toml::to_string_pretty(&ConfigV1::from_validated(config))
        .map_err(|error| DaemonError::new(DomainErrorKind::ConfigSyntax, error.to_string()))?;
    atomic_write(paths.config(), paths.uid(), |file| {
        use std::io::Write;
        file.write_all(bytes.as_bytes())
    })
    .map_err(|error| DaemonError::new(DomainErrorKind::PathUnsafe, error.to_string()))
}

fn validate_device_name(name: &str) -> Result<(), DaemonError> {
    let trimmed = name.trim();
    if trimmed.is_empty() || trimmed.len() > 128 || trimmed.chars().any(char::is_control) {
        Err(DaemonError::new(
            DomainErrorKind::ConfigProfile,
            "device name must contain 1-128 UTF-8 bytes and no control characters",
        ))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configuration_debug_redacts_relay_url_without_changing_access_or_serde() {
        let relay_sentinel = "https://CONFIG_RELAY_SENTINEL_b952.example.test/private";
        let raw = ConfigV1 {
            schema_version: CONFIG_SCHEMA_VERSION,
            device_name: "config-debug-host".to_owned(),
            terminal_identity: TerminalIdentity::default(),
            udp_port: 0,
            infrastructure: InfrastructureConfig::SelfHosted {
                relay_url: relay_sentinel.to_owned(),
            },
        };
        let serialized = toml::to_string(&raw).expect("configuration serializes");
        let validated = raw.clone().validate().expect("sentinel Relay validates");
        // Iroh treats the Relay path as a directory when joining its endpoints.
        let canonical_relay = "https://config_relay_sentinel_b952.example.test/private/";

        let rendered = format!("{raw:?} {validated:?}");
        assert!(!rendered.contains(relay_sentinel));
        assert!(!rendered.contains(canonical_relay.trim_end_matches('/')));
        assert!(rendered.contains("[REDACTED]"));
        assert!(rendered.contains("config-debug-host"));
        assert!(serialized.contains(relay_sentinel));
        assert_eq!(
            toml::from_str::<ConfigV1>(&serialized).expect("round trip"),
            raw
        );
        assert_eq!(
            validated
                .infrastructure
                .relay_url()
                .map(ToString::to_string),
            Some(canonical_relay.to_owned())
        );
        assert_eq!(
            ConfigV1::from_validated(&validated)
                .validate()
                .expect("canonical Relay validates"),
            validated
        );

        let invalid_sentinel = "https://CONFIG_INVALID_RELAY_SENTINEL_843d .example.test";
        let error =
            validate_setup_profile("config-debug-host", "self-hosted", Some(invalid_sentinel))
                .expect_err("invalid Relay URL is rejected");
        assert!(!error.to_string().contains(invalid_sentinel));
    }
}
