//! Pure updater state model and failure classification.
//!
//! No I/O, Tauri, `AppKit` or Sparkle dependencies: the wire shapes crossing the Tauri bridge
//! (`updater_state`, `updater_act`, `updater_set_auto_check` and the `updater-changed` event) are
//! defined and unit-tested here.

use std::cmp::Ordering;
use std::net::IpAddr;

use serde::{Deserialize, Serialize};

/// Largest integer represented losslessly by JavaScript `number` (`2^53 - 1`).
pub const MAX_SAFE_JS_INTEGER: u64 = (1_u64 << 53) - 1;

/// Embedded release metadata for a configured Mac build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateConfig {
    /// Installed display version string (for example `"0.1.0"`).
    pub installed_version: String,
    /// Installed positive decimal build string (for example `"30"`).
    pub installed_build: String,
}

/// Update phase where an error occurred.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdateErrorKind {
    /// Checking the update feed failed.
    Check,
    /// Downloading the offered release archive failed.
    Download,
    /// Verifying the release signature or publisher identity failed.
    Verify,
    /// Replacing the installed app bundle failed.
    Swap,
    /// Relaunching the updated app failed after replacement.
    Relaunch,
}

/// Safe, explicit classification of an update check failure (no raw error text).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CheckFailure {
    /// An unreachable private/local-network update feed, eligible for a Local Network hint.
    UnreachablePrivateFeed,
    /// Any other update check failure.
    Other,
}

/// Safe, explicit classification of an update failure across all phases.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UpdateFailure {
    /// Feed check failed with an explicit classification.
    Check(CheckFailure),
    /// Release archive download failed.
    Download,
    /// Release signature or identity verification failed.
    Verify,
    /// App bundle replacement failed.
    Swap,
    /// Post-update relaunch failed.
    Relaunch,
}

impl UpdateFailure {
    /// The wire [`UpdateErrorKind`] for this failure.
    #[must_use]
    pub const fn kind(self) -> UpdateErrorKind {
        match self {
            Self::Check(_) => UpdateErrorKind::Check,
            Self::Download => UpdateErrorKind::Download,
            Self::Verify => UpdateErrorKind::Verify,
            Self::Swap => UpdateErrorKind::Swap,
            Self::Relaunch => UpdateErrorKind::Relaunch,
        }
    }

    /// Whether Setup may show a Local Network permission hint: true only for an unreachable
    /// private feed during a check.
    #[must_use]
    pub const fn local_network_hint_eligible(self) -> bool {
        match self {
            Self::Check(CheckFailure::UnreachablePrivateFeed) => true,
            Self::Check(CheckFailure::Other)
            | Self::Download
            | Self::Verify
            | Self::Swap
            | Self::Relaunch => false,
        }
    }
}

/// Metadata for a newer compatible release offered by an update check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OfferedUpdate {
    /// Offered display version string.
    pub version: String,
    /// Offered positive decimal build string.
    pub build: String,
    /// Optional plain-text release notes (`null` on the wire when absent).
    pub release_notes: Option<String>,
}

/// Explicit user actions accepted by `updater_act`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdaterAction {
    /// Check the update feed now.
    Check,
    /// Download and verify the offered release.
    Download,
    /// Install the verified release and relaunch.
    Install,
}

/// Tagged updater status crossing the bridge (`status` discriminator).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum UpdateStatus {
    /// Build lacks embedded update metadata (local or open-source build).
    Unconfigured {
        /// Installed display version string from the app's package info.
        installed_version: String,
    },
    /// Configured build before any check result is displayed.
    Idle {
        /// Embedded release metadata.
        config: UpdateConfig,
        /// Last successful check (Unix seconds), or `None`.
        last_successful_check: Option<u64>,
    },
    /// An update feed check is in flight.
    Checking {
        /// Embedded release metadata.
        config: UpdateConfig,
        /// Last successful check (Unix seconds), or `None`.
        last_successful_check: Option<u64>,
    },
    /// The installed build is up to date.
    UpToDate {
        /// Embedded release metadata.
        config: UpdateConfig,
        /// Last successful check (Unix seconds), or `None`.
        last_successful_check: Option<u64>,
    },
    /// A newer release is available.
    Available {
        /// Embedded release metadata.
        config: UpdateConfig,
        /// Last successful check (Unix seconds), or `None`.
        last_successful_check: Option<u64>,
        /// Offered display version string.
        version: String,
        /// Offered positive decimal build string.
        build: String,
        /// Optional plain-text release notes.
        release_notes: Option<String>,
    },
    /// The offered release archive is downloading.
    Downloading {
        /// Embedded release metadata.
        config: UpdateConfig,
        /// Last successful check (Unix seconds), or `None`.
        last_successful_check: Option<u64>,
        /// Bytes downloaded so far.
        bytes_downloaded: u64,
        /// Expected total byte count when known, else `None`.
        bytes_total: Option<u64>,
    },
    /// The downloaded release is being verified.
    Verifying {
        /// Embedded release metadata.
        config: UpdateConfig,
        /// Last successful check (Unix seconds), or `None`.
        last_successful_check: Option<u64>,
    },
    /// A verified release is ready for an explicit install.
    ReadyToRestart {
        /// Embedded release metadata.
        config: UpdateConfig,
        /// Last successful check (Unix seconds), or `None`.
        last_successful_check: Option<u64>,
    },
    /// An install was refused because a live conversation is running.
    Blocked {
        /// Embedded release metadata.
        config: UpdateConfig,
        /// Last successful check (Unix seconds), or `None`.
        last_successful_check: Option<u64>,
    },
    /// The install gate passed and the install handoff is underway.
    Installing {
        /// Embedded release metadata.
        config: UpdateConfig,
        /// Last successful check (Unix seconds), or `None`.
        last_successful_check: Option<u64>,
    },
    /// An update operation failed in a specific phase.
    Error {
        /// Embedded release metadata.
        config: UpdateConfig,
        /// Last successful check (Unix seconds), or `None`.
        last_successful_check: Option<u64>,
        /// Phase where the failure occurred.
        kind: UpdateErrorKind,
        /// Whether Setup may show a Local Network permission hint.
        local_network_hint_eligible: bool,
    },
}

impl UpdateStatus {
    /// Builds [`UpdateStatus::Error`] from a safe [`UpdateFailure`] classification.
    #[must_use]
    pub const fn error(
        config: UpdateConfig,
        last_successful_check: Option<u64>,
        failure: UpdateFailure,
    ) -> Self {
        Self::Error {
            config,
            last_successful_check,
            kind: failure.kind(),
            local_network_hint_eligible: failure.local_network_hint_eligible(),
        }
    }
}

/// Bridge snapshot: the tagged status, the retained offer and Sparkle's automatic-check setting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdaterSnapshot {
    /// Current tagged updater status.
    pub status: UpdateStatus,
    /// Retained metadata for the offered release, or `null` when no offer applies.
    pub offer: Option<OfferedUpdate>,
    /// Whether Sparkle's automatic daily check is on (`false` when unconfigured).
    pub auto_check: bool,
}

/// Validates a strict positive base-10 build number string (`^[1-9][0-9]*$`).
#[must_use]
pub fn is_positive_decimal_build(value: &str) -> bool {
    !value.is_empty() && !value.starts_with('0') && value.bytes().all(|b| b.is_ascii_digit())
}

/// Compares two validated positive base-10 build strings numerically (arbitrary precision).
#[must_use]
pub fn compare_positive_decimal_builds(a: &str, b: &str) -> Option<Ordering> {
    if !is_positive_decimal_build(a) || !is_positive_decimal_build(b) {
        return None;
    }
    Some(a.len().cmp(&b.len()).then_with(|| a.cmp(b)))
}

const PRIVATE_DNS_SUFFIXES: [&str; 6] = [
    ".local",
    ".home.arpa",
    ".lan",
    ".home",
    ".internal",
    ".localdomain",
];

/// Returns `true` when `host` identifies a private/local-network host eligible for the macOS
/// Local Network permission hint (RFC 1918 IPv4, IPv4 link-local, IPv6 ULA/link-local,
/// single-label non-localhost hostnames, or local DNS suffixes), and `false` for public hosts
/// and loopback.
#[must_use]
pub fn is_private_network_host(host: &str) -> bool {
    let trimmed = host.trim();
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    let lowered = unbracketed.to_ascii_lowercase();
    let normalized = lowered.trim_end_matches('.');
    if normalized.is_empty() || normalized == "localhost" || normalized.ends_with(".localhost") {
        return false;
    }
    if let Ok(ip) = normalized.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => !v4.is_loopback() && (v4.is_private() || v4.is_link_local()),
            IpAddr::V6(v6) => {
                if v6.is_loopback() {
                    return false;
                }
                if let Some(v4) = v6.to_ipv4_mapped() {
                    return !v4.is_loopback() && (v4.is_private() || v4.is_link_local());
                }
                let seg0 = v6.segments()[0];
                let is_ula = (seg0 & 0xfe00) == 0xfc00;
                let is_link_local = (seg0 & 0xffc0) == 0xfe80;
                is_ula || is_link_local
            }
        };
    }
    if !normalized.contains('.') {
        return true;
    }
    PRIVATE_DNS_SUFFIXES
        .iter()
        .any(|suffix| normalized.ends_with(suffix))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn config() -> UpdateConfig {
        UpdateConfig {
            installed_version: "0.1.0".to_owned(),
            installed_build: "30".to_owned(),
        }
    }

    fn json_of(status: &UpdateStatus) -> Value {
        serde_json::to_value(status).expect("serialize status")
    }

    fn base() -> Value {
        json!({"config": {"installedVersion": "0.1.0", "installedBuild": "30"}, "lastSuccessfulCheck": 1_700_000_000_u64})
    }

    fn with(tag: &str, extra: &Value) -> Value {
        let mut value = base();
        let map = value.as_object_mut().expect("object");
        let _status: Option<Value> = map.insert("status".to_owned(), json!(tag));
        for (key, val) in extra.as_object().expect("extra object") {
            let _previous: Option<Value> = map.insert(key.clone(), val.clone());
        }
        value
    }

    #[test]
    fn every_status_variant_serializes_to_the_pinned_camel_case_shape() {
        let last = Some(1_700_000_000_u64);
        let cases = [
            (
                UpdateStatus::Unconfigured {
                    installed_version: "0.1.0".to_owned(),
                },
                json!({"status": "unconfigured", "installedVersion": "0.1.0"}),
            ),
            (
                UpdateStatus::Idle {
                    config: config(),
                    last_successful_check: last,
                },
                with("idle", &json!({})),
            ),
            (
                UpdateStatus::Checking {
                    config: config(),
                    last_successful_check: last,
                },
                with("checking", &json!({})),
            ),
            (
                UpdateStatus::UpToDate {
                    config: config(),
                    last_successful_check: last,
                },
                with("upToDate", &json!({})),
            ),
            (
                UpdateStatus::Available {
                    config: config(),
                    last_successful_check: last,
                    version: "0.2.0".to_owned(),
                    build: "31".to_owned(),
                    release_notes: None,
                },
                with(
                    "available",
                    &json!({"version": "0.2.0", "build": "31", "releaseNotes": null}),
                ),
            ),
            (
                UpdateStatus::Downloading {
                    config: config(),
                    last_successful_check: last,
                    bytes_downloaded: 10,
                    bytes_total: None,
                },
                with(
                    "downloading",
                    &json!({"bytesDownloaded": 10, "bytesTotal": null}),
                ),
            ),
            (
                UpdateStatus::Verifying {
                    config: config(),
                    last_successful_check: last,
                },
                with("verifying", &json!({})),
            ),
            (
                UpdateStatus::ReadyToRestart {
                    config: config(),
                    last_successful_check: last,
                },
                with("readyToRestart", &json!({})),
            ),
            (
                UpdateStatus::Blocked {
                    config: config(),
                    last_successful_check: last,
                },
                with("blocked", &json!({})),
            ),
            (
                UpdateStatus::Installing {
                    config: config(),
                    last_successful_check: last,
                },
                with("installing", &json!({})),
            ),
            (
                UpdateStatus::error(
                    config(),
                    last,
                    UpdateFailure::Check(CheckFailure::UnreachablePrivateFeed),
                ),
                with(
                    "error",
                    &json!({"kind": "check", "localNetworkHintEligible": true}),
                ),
            ),
        ];
        for (status, expected) in cases {
            assert_eq!(json_of(&status), expected, "wire shape of {status:?}");
        }
    }

    #[test]
    fn last_successful_check_serializes_as_null_when_absent() {
        let status = UpdateStatus::Idle {
            config: config(),
            last_successful_check: None,
        };
        assert_eq!(
            json_of(&status)["lastSuccessfulCheck"],
            Value::Null,
            "absent last check is null"
        );
    }

    #[test]
    fn error_kinds_serialize_in_camel_case() {
        for (failure, kind, hint) in [
            (UpdateFailure::Check(CheckFailure::Other), "check", false),
            (UpdateFailure::Download, "download", false),
            (UpdateFailure::Verify, "verify", false),
            (UpdateFailure::Swap, "swap", false),
            (UpdateFailure::Relaunch, "relaunch", false),
        ] {
            let status = UpdateStatus::error(config(), None, failure);
            let value = json_of(&status);
            assert_eq!(value["kind"], kind, "kind of {failure:?}");
            assert_eq!(
                value["localNetworkHintEligible"], hint,
                "hint of {failure:?}"
            );
        }
    }

    #[test]
    fn snapshot_serializes_status_offer_and_auto_check() {
        let snapshot = UpdaterSnapshot {
            status: UpdateStatus::Available {
                config: config(),
                last_successful_check: Some(5),
                version: "0.2.0".to_owned(),
                build: "31".to_owned(),
                release_notes: Some("Fixes".to_owned()),
            },
            offer: Some(OfferedUpdate {
                version: "0.2.0".to_owned(),
                build: "31".to_owned(),
                release_notes: Some("Fixes".to_owned()),
            }),
            auto_check: true,
        };
        let value = serde_json::to_value(&snapshot).expect("serialize snapshot");
        assert_eq!(
            value["offer"],
            json!({"version": "0.2.0", "build": "31", "releaseNotes": "Fixes"}),
            "offer shape"
        );
        assert_eq!(value["autoCheck"], json!(true), "autoCheck field");
        assert_eq!(value["status"]["status"], "available", "status tag");

        let unconfigured = UpdaterSnapshot {
            status: UpdateStatus::Unconfigured {
                installed_version: "0.1.0".to_owned(),
            },
            offer: None,
            auto_check: false,
        };
        assert_eq!(
            serde_json::to_value(&unconfigured).expect("serialize"),
            json!({"status": {"status": "unconfigured", "installedVersion": "0.1.0"}, "offer": null, "autoCheck": false}),
            "unconfigured snapshot"
        );
    }

    #[test]
    fn actions_deserialize_from_camel_case() {
        let check: UpdaterAction = serde_json::from_str("\"check\"").expect("check");
        let download: UpdaterAction = serde_json::from_str("\"download\"").expect("download");
        let install: UpdaterAction = serde_json::from_str("\"install\"").expect("install");
        assert_eq!(
            [check, download, install],
            [
                UpdaterAction::Check,
                UpdaterAction::Download,
                UpdaterAction::Install
            ],
            "all actions"
        );
    }

    #[test]
    fn positive_decimal_builds_reject_zero_prefix_and_non_digits() {
        for bad in ["", "0", "01", "1.0", "-1", "1a", " 1"] {
            assert!(!is_positive_decimal_build(bad), "{bad:?} must be rejected");
        }
        for good in ["1", "30", "9007199254740993"] {
            assert!(is_positive_decimal_build(good), "{good:?} must be accepted");
        }
        assert_eq!(
            compare_positive_decimal_builds("9", "10"),
            Some(Ordering::Less),
            "numeric not lexical"
        );
        assert_eq!(
            compare_positive_decimal_builds("10", "10"),
            Some(Ordering::Equal),
            "equal"
        );
        assert_eq!(
            compare_positive_decimal_builds("0", "1"),
            None,
            "invalid yields None"
        );
    }

    #[test]
    fn private_network_hosts_are_classified() {
        for private in [
            "192.168.1.5",
            "10.0.0.1",
            "172.16.0.9",
            "169.254.1.1",
            "fd00::1",
            "fe80::1",
            "nas",
            "artifacts.lab.example.lan",
            "printer.local",
            "[fd00::1]",
        ] {
            assert!(is_private_network_host(private), "{private} is private");
        }
        for public in [
            "example.com",
            "localhost",
            "127.0.0.1",
            "::1",
            "8.8.8.8",
            "",
            "a.localhost",
        ] {
            assert!(
                !is_private_network_host(public),
                "{public:?} is not private"
            );
        }
    }
}
