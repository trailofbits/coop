//! Machine-readable (`--json`) output shared across read/query commands.
//!
//! Every command that supports `--json` builds a single `Serialize` view
//! model and hands it to [`render_json`]; the human formatter reads the
//! same value, so the two representations cannot disagree about the data.
//! See `docs/commands.md` for the supported commands and JSON shapes.

use std::io::Write as _;

use serde::Serialize;

use crate::{backend, config};

/// Serialize `value` as pretty JSON to stdout, with a trailing newline.
///
/// This is the only place JSON output reaches stdout; tracing and human
/// decoration stay on stderr so `coop … --json | jq` sees clean JSON.
pub(crate) fn render_json<T: Serialize>(value: &T) -> anyhow::Result<()> {
    let mut out = std::io::stdout();
    serde_json::to_writer_pretty(&mut out, value)
        .map_err(|e| anyhow::anyhow!("Failed to write JSON: {e}"))?;
    writeln!(out).map_err(|e| anyhow::anyhow!("Failed to write JSON: {e}"))?;
    Ok(())
}

/// Instance run state serialized as `"running"` or `"stopped"`.
#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub(crate) enum InstanceState {
    Running,
    Stopped,
}

impl InstanceState {
    /// Project a backend `is_running` boolean into the enum.
    pub(crate) fn from_running(running: bool) -> Self {
        if running {
            Self::Running
        } else {
            Self::Stopped
        }
    }
}

/// Which VM backend is in use. Like [`backend::PlatformBackend`] and
/// [`crate::secret_store::Backend`], the variants are `#[cfg]`-gated per
/// OS — only the host's backend can ever be selected, so only its token
/// (`"firecracker"` on Linux, `"lima"` on macOS) is ever serialized.
#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub(crate) enum BackendKind {
    #[cfg(not(target_os = "macos"))]
    Firecracker,
    #[cfg(target_os = "macos")]
    Lima,
}

impl BackendKind {
    /// The backend kind for the current platform. `PlatformBackend` is a
    /// compile-time type alias, so this is fixed per target OS.
    pub(crate) fn of(_be: &backend::PlatformBackend) -> Self {
        #[cfg(target_os = "macos")]
        {
            Self::Lima
        }
        #[cfg(not(target_os = "macos"))]
        {
            Self::Firecracker
        }
    }
}

// ── status / list ────────────────────────────────────────────

/// `coop status --json` single-instance / array element. `usage` is
/// `None` for a stopped instance or when the SSH usage query failed on a
/// running guest.
#[derive(Serialize)]
pub(crate) struct InstanceStatus<'a> {
    pub name: &'a config::InstanceName,
    pub state: InstanceState,
    pub image: &'a config::ImageName,
    pub agents: crate::agents::AgentSet,
    pub restore_pending: Option<crate::restore_intent::RestorePhase>,
    pub disk_growth_pending: bool,
    pub model_apply_pending: bool,
    pub backend: BackendKind,
    pub network: Option<config::FirecrackerNetworkMode>,
    pub usage: Option<backend::ResourceUsage>,
}

/// `coop list --json` array element — deliberately smaller than
/// [`InstanceStatus`]: `list` never runs the per-instance usage query.
#[derive(Serialize)]
pub(crate) struct InstanceSummary<'a> {
    pub name: &'a config::InstanceName,
    pub state: InstanceState,
    pub network: Option<config::FirecrackerNetworkMode>,
}

// ── images ───────────────────────────────────────────────────

/// `coop images --json` array element. The human path collapses absence
/// to `"none"` / `"unknown"`; JSON models it as `[]` / `null`, and emits
/// the raw byte count instead of a formatted GiB string.
#[derive(Serialize)]
pub(crate) struct ImageInfo<'a> {
    pub name: &'a config::ImageName,
    pub profiles: &'a [String],
    pub agents: Option<&'a crate::agents::AgentSet>,
    pub created: Option<&'a str>,
    pub size_bytes: u64,
}

// ── profiles list ────────────────────────────────────────────

/// `coop profiles --json`.
#[derive(Serialize)]
pub(crate) struct ProfilesList {
    pub builtin: Vec<ProfileEntry>,
    pub custom: Vec<ProfileEntry>,
}

/// One profile row. `name` is `String` because profile names have no
/// newtype; `summary` is the same free-text the human path prints.
#[derive(Serialize)]
pub(crate) struct ProfileEntry {
    pub name: String,
    pub summary: String,
}

#[cfg(test)]
#[expect(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code — panics are assertions"
)]
mod tests {
    use super::{
        BackendKind, ImageInfo, InstanceState, InstanceStatus, InstanceSummary, ProfileEntry,
        ProfilesList,
    };
    use crate::{backend, config};
    use serde_json::{Value, json};

    fn to_value<T: serde::Serialize>(v: &T) -> Value {
        serde_json::to_value(v).expect("view model serializes")
    }

    #[test]
    fn instance_state_tokens() {
        assert_eq!(to_value(&InstanceState::Running), json!("running"));
        assert_eq!(to_value(&InstanceState::Stopped), json!("stopped"));
        assert_eq!(InstanceState::from_running(true), InstanceState::Running);
        assert_eq!(InstanceState::from_running(false), InstanceState::Stopped);
    }

    /// The backend token for the host — the only variant that exists in
    /// this build.
    fn platform_backend_token() -> &'static str {
        if cfg!(target_os = "macos") {
            "lima"
        } else {
            "firecracker"
        }
    }

    #[test]
    fn backend_kind_token_matches_platform() {
        let be = backend::PlatformBackend::new();
        assert_eq!(
            to_value(&BackendKind::of(&be)),
            json!(platform_backend_token())
        );
    }

    #[test]
    fn instance_status_running_with_usage() {
        let name = config::InstanceName::new("web").unwrap();
        let image = config::default_image_name();
        let view = InstanceStatus {
            name: &name,
            state: InstanceState::Running,
            image: &image,
            agents: crate::agents::AgentSet::default(),
            restore_pending: None,
            disk_growth_pending: false,
            model_apply_pending: false,
            backend: BackendKind::of(&backend::PlatformBackend::new()),
            network: Some(config::FirecrackerNetworkMode::Isolated),
            usage: Some(backend::ResourceUsage {
                load_1m: 0.12,
                mem_used_mib: 512,
                mem_total_mib: 2048,
                disk_used_mib: 8192,
                disk_total_mib: 20480,
            }),
        };
        assert_eq!(
            to_value(&view),
            json!({
                "name": "web",
                "state": "running",
                "image": "default",
                "agents": ["claude", "codex", "grok"],
                "restore_pending": null,
                "disk_growth_pending": false,
                "model_apply_pending": false,
                "backend": platform_backend_token(),
                "network": "isolated",
                "usage": {
                    "load_1m": 0.12,
                    "mem_used_mib": 512,
                    "mem_total_mib": 2048,
                    "disk_used_mib": 8192,
                    "disk_total_mib": 20480
                }
            })
        );
    }

    #[test]
    fn instance_status_stopped_has_null_usage() {
        let name = config::InstanceName::new("db").unwrap();
        let image = config::default_image_name();
        let view = InstanceStatus {
            name: &name,
            state: InstanceState::Stopped,
            image: &image,
            agents: crate::agents::AgentSet::default(),
            restore_pending: None,
            disk_growth_pending: false,
            model_apply_pending: false,
            backend: BackendKind::of(&backend::PlatformBackend::new()),
            network: None,
            usage: None,
        };
        assert_eq!(to_value(&view)["usage"], Value::Null);
        assert_eq!(to_value(&view)["state"], json!("stopped"));
    }

    #[test]
    fn instance_summary_shape() {
        let name = config::InstanceName::new("web").unwrap();
        let view = InstanceSummary {
            name: &name,
            state: InstanceState::Running,
            network: Some(config::FirecrackerNetworkMode::Open),
        };
        assert_eq!(
            to_value(&view),
            json!({ "name": "web", "state": "running", "network": "open" })
        );
    }

    #[test]
    fn image_info_empty_profiles_and_null_created() {
        let name = config::default_image_name();
        let view = ImageInfo {
            name: &name,
            profiles: &[],
            agents: None,
            created: None,
            size_bytes: 0,
        };
        assert_eq!(
            to_value(&view),
            json!({ "name": "default", "profiles": [], "agents": Value::Null, "created": Value::Null, "size_bytes": 0 })
        );
    }

    #[test]
    fn image_info_with_profiles_and_created() {
        let name = config::default_image_name();
        let profiles = vec!["python".to_string(), "node".to_string()];
        let view = ImageInfo {
            name: &name,
            profiles: &profiles,
            agents: Some(&crate::agents::AgentSet::default()),
            created: Some("2026-06-01T12:00:00Z"),
            size_bytes: 8_589_934_592,
        };
        assert_eq!(
            to_value(&view),
            json!({
                "name": "default",
                "profiles": ["python", "node"],
                "agents": ["claude", "codex", "grok"],
                "created": "2026-06-01T12:00:00Z",
                "size_bytes": 8_589_934_592u64
            })
        );
    }

    #[test]
    fn profiles_list_shape() {
        let view = ProfilesList {
            builtin: vec![ProfileEntry {
                name: "python".to_string(),
                summary: "python3".to_string(),
            }],
            custom: Vec::new(),
        };
        assert_eq!(
            to_value(&view),
            json!({
                "builtin": [{ "name": "python", "summary": "python3" }],
                "custom": []
            })
        );
    }
}
