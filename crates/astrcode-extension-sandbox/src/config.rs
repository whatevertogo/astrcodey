//! Configuration model, validation, secret-redacted view, and partial updates for
//! `extensions.astrcode-sandbox`.

use astrcode_extension_sdk::{
    config::{
        apply_optional_string_field, apply_secret_pair, merge_serializable_patch,
        mutate_object_section, non_empty_trimmed, redact_secret_preview, resolve_secret_value,
    },
    extension::{ExtensionConfig, ExtensionConfigUpdate, ExtensionError},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub(crate) const EXTENSION_ID: &str = "astrcode-sandbox";

const DEFAULT_DOCKER_BINARY: &str = "docker";
const DEFAULT_DOCKER_IMAGE: &str = "python:3.12-slim";
const DEFAULT_CONTAINER_WORKDIR: &str = "/workspace";
const DEFAULT_SHIPYARD_PROFILE: &str = "python-default";
const DEFAULT_MEMORY_MB: u64 = 512;
const DEFAULT_CPU_COUNT: f64 = 1.0;
const DEFAULT_PIDS_LIMIT: u32 = 256;
const DEFAULT_TTL_SECS: u64 = 1800;
const DEFAULT_TIMEOUT_SECS: u64 = 60;

/// Container runtime backend selected for `sandbox_*` tools and `sandbox.container.*@1` services.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SandboxBackendKind {
    /// No container runtime: only host OS sandbox control (`/sandbox`, Workbench,
    /// `sandbox.status@1`).
    #[default]
    None,
    /// Local Docker or Podman CLI container execution.
    Docker,
    /// Remote AstrBot Shipyard Bay HTTP API container execution.
    Shipyard,
}

impl SandboxBackendKind {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Docker => "docker",
            Self::Shipyard => "shipyard",
        }
    }
}

/// Configuration for the local Docker/Podman CLI driver.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub(crate) struct DockerConfig {
    /// Docker-compatible executable name or path (e.g. `"docker"` or `"podman"`).
    pub binary: String,
    /// Container image used when creating session containers.
    pub image: String,
    /// Hard memory limit in MiB (`64..=65536`).
    pub memory_mb: u64,
    /// CPU quota (`0.1..=64.0`).
    pub cpu_count: f64,
    /// Maximum PIDs inside the container (`16..=8192`).
    pub pids_limit: u32,
    /// Attach `--network=none` so the container has no outbound network access (default `true`).
    pub network_disabled: bool,
    /// Bind-mount the host session working directory into `container_workdir` (default `false`).
    pub mount_workspace: bool,
    /// Default working directory inside the container (absolute POSIX path, default
    /// `"/workspace"`).
    pub container_workdir: String,
    /// Idle container lifetime in seconds before eviction (`30..=86400`).
    pub ttl_secs: u64,
    /// Default per-command timeout in seconds (`1..=600`).
    pub timeout_secs: u64,
}

impl Default for DockerConfig {
    fn default() -> Self {
        Self {
            binary: DEFAULT_DOCKER_BINARY.to_owned(),
            image: DEFAULT_DOCKER_IMAGE.to_owned(),
            memory_mb: DEFAULT_MEMORY_MB,
            cpu_count: DEFAULT_CPU_COUNT,
            pids_limit: DEFAULT_PIDS_LIMIT,
            network_disabled: true,
            mount_workspace: false,
            container_workdir: DEFAULT_CONTAINER_WORKDIR.to_owned(),
            ttl_secs: DEFAULT_TTL_SECS,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
        }
    }
}

impl DockerConfig {
    pub(crate) fn validate(&self) -> Result<(), ExtensionError> {
        if self.binary.trim().is_empty() || self.binary.contains('\0') {
            return Err(invalid_sandbox_config(
                "docker.binary must be a non-empty command name or path",
            ));
        }
        if self.image.trim().is_empty()
            || self.image.contains('\0')
            || self.image.chars().any(char::is_whitespace)
        {
            return Err(invalid_sandbox_config(
                "docker.image must be a non-empty container image reference without whitespace",
            ));
        }
        if !(64..=65_536).contains(&self.memory_mb) {
            return Err(invalid_sandbox_config(
                "docker.memoryMb must be between 64 and 65536",
            ));
        }
        if !self.cpu_count.is_finite() || !(0.1..=64.0).contains(&self.cpu_count) {
            return Err(invalid_sandbox_config(
                "docker.cpuCount must be a finite number between 0.1 and 64.0",
            ));
        }
        if !(16..=8192).contains(&self.pids_limit) {
            return Err(invalid_sandbox_config(
                "docker.pidsLimit must be between 16 and 8192",
            ));
        }
        validate_container_workdir(&self.container_workdir, "docker.containerWorkdir")?;
        validate_ttl_and_timeout(self.ttl_secs, self.timeout_secs, "docker")?;
        Ok(())
    }
}

/// Configuration for the remote Shipyard Bay HTTP API driver.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub(crate) struct ShipyardConfig {
    /// Shipyard Bay HTTP base URL (e.g. `http://127.0.0.1:8123`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Optional inline bearer token (redacted in `config_view`; prefer `tokenEnv`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// Optional environment variable name holding the Shipyard bearer token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_env: Option<String>,
    /// Bay runtime profile identifier sent when allocating a container.
    pub bay_profile: String,
    /// Idle bay lifetime in seconds (`30..=86400`).
    pub ttl_secs: u64,
    /// Default per-command timeout in seconds (`1..=600`).
    pub timeout_secs: u64,
}

impl Default for ShipyardConfig {
    fn default() -> Self {
        Self {
            base_url: None,
            token: None,
            token_env: None,
            bay_profile: DEFAULT_SHIPYARD_PROFILE.to_owned(),
            ttl_secs: DEFAULT_TTL_SECS,
            timeout_secs: DEFAULT_TIMEOUT_SECS,
        }
    }
}

impl ShipyardConfig {
    pub(crate) fn resolved_token(&self) -> Option<String> {
        resolve_secret_value(self.token.as_deref(), self.token_env.as_deref())
    }

    pub(crate) fn validate(&self, required: bool) -> Result<(), ExtensionError> {
        let base_url = non_empty_trimmed(self.base_url.as_deref());
        if required && base_url.is_none() {
            return Err(invalid_sandbox_config(
                "shipyard.baseUrl is required when backend is `shipyard`",
            ));
        }
        if let Some(raw) = base_url {
            let parsed = url::Url::parse(&raw).map_err(|error| {
                invalid_sandbox_config(format!("shipyard.baseUrl is invalid: {error}"))
            })?;
            if !matches!(parsed.scheme(), "http" | "https") {
                return Err(invalid_sandbox_config(
                    "shipyard.baseUrl must use http or https",
                ));
            }
        }
        if self.bay_profile.trim().is_empty() {
            return Err(invalid_sandbox_config(
                "shipyard.bayProfile must not be empty",
            ));
        }
        validate_ttl_and_timeout(self.ttl_secs, self.timeout_secs, "shipyard")?;
        Ok(())
    }
}

/// Top-level extension configuration stored under `[extensions.astrcode-sandbox]`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default, deny_unknown_fields)]
pub(crate) struct SandboxExtensionConfig {
    pub backend: SandboxBackendKind,
    pub docker: DockerConfig,
    pub shipyard: ShipyardConfig,
}

impl SandboxExtensionConfig {
    pub(crate) fn from_extension_config(config: &ExtensionConfig) -> Result<Self, ExtensionError> {
        let parsed: Self = if config.is_empty() {
            Self::default()
        } else {
            config.deserialize()?
        };
        parsed.validate()?;
        Ok(parsed)
    }

    pub(crate) fn validate(&self) -> Result<(), ExtensionError> {
        self.docker.validate()?;
        self.shipyard
            .validate(self.backend == SandboxBackendKind::Shipyard)?;
        Ok(())
    }

    pub(crate) fn ttl_secs(&self) -> u64 {
        match self.backend {
            SandboxBackendKind::None => DEFAULT_TTL_SECS,
            SandboxBackendKind::Docker => self.docker.ttl_secs,
            SandboxBackendKind::Shipyard => self.shipyard.ttl_secs,
        }
    }

    pub(crate) fn default_timeout_secs(&self) -> u64 {
        match self.backend {
            SandboxBackendKind::None => DEFAULT_TIMEOUT_SECS,
            SandboxBackendKind::Docker => self.docker.timeout_secs,
            SandboxBackendKind::Shipyard => self.shipyard.timeout_secs,
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateDockerPatch {
    #[serde(skip_serializing_if = "Option::is_none")]
    binary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory_mb: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    cpu_count: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pids_limit: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    network_disabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mount_workspace: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    container_workdir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ttl_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout_secs: Option<u64>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateShipyardPatch {
    #[serde(skip_serializing)]
    base_url: Option<String>,
    #[serde(skip_serializing)]
    token: Option<String>,
    #[serde(skip_serializing)]
    clear_token: Option<bool>,
    #[serde(skip_serializing)]
    token_env: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    bay_profile: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ttl_secs: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout_secs: Option<u64>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateSandboxConfigPatch {
    #[serde(skip_serializing)]
    enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    backend: Option<SandboxBackendKind>,
    #[serde(skip_serializing)]
    docker: Option<UpdateDockerPatch>,
    #[serde(skip_serializing)]
    shipyard: Option<UpdateShipyardPatch>,
}

pub(crate) fn config_view(raw: &Value, enabled: bool) -> Value {
    let settings = if raw.is_null() {
        SandboxExtensionConfig::default()
    } else {
        match SandboxExtensionConfig::deserialize(raw) {
            Ok(cfg) => cfg,
            Err(error) => {
                tracing::warn!(%error, "sandbox config_view failed to deserialize stored config; using defaults");
                SandboxExtensionConfig::default()
            },
        }
    };
    let mut map = match serde_json::to_value(&settings) {
        Ok(Value::Object(map)) => map,
        _ => Map::new(),
    };
    map.insert("enabled".to_owned(), Value::Bool(enabled));
    if let Some(Value::Object(shipyard)) = map.get_mut("shipyard") {
        let preview = shipyard
            .remove("token")
            .and_then(|value| non_empty_trimmed(value.as_str()))
            .map(|secret| redact_secret_preview(&secret));
        shipyard.insert(
            "tokenConfigured".to_owned(),
            Value::Bool(settings.shipyard.resolved_token().is_some()),
        );
        if let Some(preview) = preview {
            shipyard.insert("tokenPreview".to_owned(), Value::String(preview));
        }
    }
    Value::Object(map)
}

pub(crate) fn apply_config_update(
    current: &mut Value,
    patch: &Value,
    currently_enabled: bool,
) -> Result<ExtensionConfigUpdate, ExtensionError> {
    let request = UpdateSandboxConfigPatch::deserialize(patch)
        .map_err(|error| invalid_sandbox_config(error.to_string()))?;

    let mut root = current.as_object().cloned().unwrap_or_default();
    merge_serializable_patch(&mut root, &request)
        .map_err(|error| invalid_sandbox_config(error.to_string()))?;

    if let Some(docker_patch) = request.docker {
        mutate_object_section(&mut root, "docker", |section| {
            merge_serializable_patch(section, &docker_patch)
                .map_err(|error| invalid_sandbox_config(error.to_string()))
        })?;
    }
    if let Some(shipyard_patch) = request.shipyard {
        mutate_object_section(&mut root, "shipyard", |section| {
            merge_serializable_patch(section, &shipyard_patch)
                .map_err(|error| invalid_sandbox_config(error.to_string()))?;
            apply_optional_string_field(section, "baseUrl", shipyard_patch.base_url.as_deref());
            apply_secret_pair(
                section,
                "token",
                "tokenEnv",
                shipyard_patch.token.as_deref(),
                shipyard_patch.clear_token == Some(true),
                shipyard_patch.token_env.as_deref(),
            );
            Ok::<(), ExtensionError>(())
        })?;
    }

    let next_value = Value::Object(root);
    let candidate = SandboxExtensionConfig::deserialize(&next_value)
        .map_err(|error| invalid_sandbox_config(error.to_string()))?;
    candidate.validate()?;
    *current = next_value;

    let final_enabled = request.enabled.unwrap_or(currently_enabled);
    let warning = (!final_enabled).then(|| {
        "astrcode-sandbox extension is currently disabled; enable it in config or Plugins to \
         activate container sandbox tools and /sandbox"
            .to_owned()
    });
    Ok(ExtensionConfigUpdate {
        enabled: request.enabled,
        warning,
    })
}

fn validate_container_workdir(raw: &str, field_name: &str) -> Result<(), ExtensionError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || !trimmed.starts_with('/')
        || trimmed.contains('\0')
        || trimmed.split('/').any(|seg| seg == "..")
    {
        return Err(invalid_sandbox_config(format!(
            "{field_name} must be a normalized absolute POSIX path without `..`"
        )));
    }
    Ok(())
}

fn validate_ttl_and_timeout(
    ttl_secs: u64,
    timeout_secs: u64,
    prefix: &str,
) -> Result<(), ExtensionError> {
    if !(30..=86_400).contains(&ttl_secs) {
        return Err(invalid_sandbox_config(format!(
            "{prefix}.ttlSecs must be between 30 and 86400"
        )));
    }
    if !(1..=600).contains(&timeout_secs) {
        return Err(invalid_sandbox_config(format!(
            "{prefix}.timeoutSecs must be between 1 and 600"
        )));
    }
    Ok(())
}

pub(crate) fn invalid_sandbox_config(message: impl Into<String>) -> ExtensionError {
    ExtensionError::invalid_input(
        message.into(),
        "check `[extensions.astrcode-sandbox]` configuration values".to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use astrcode_extension_sdk::extension::internal::extension_config;
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn default_config_is_none_and_validation_enforces_bounds() {
        let cfg = SandboxExtensionConfig::from_extension_config(&extension_config(
            EXTENSION_ID,
            json!({}),
        ))
        .unwrap();
        assert_eq!(cfg.backend, SandboxBackendKind::None);
        assert!(cfg.docker.network_disabled);
        assert!(!cfg.docker.mount_workspace);

        for invalid in [
            json!({ "unknownField": true }),
            json!({ "backend": "shipyard" }),
            json!({ "backend": "shipyard", "shipyard": { "baseUrl": "ftp://bad" } }),
            json!({ "docker": { "memoryMb": 16 } }),
            json!({ "docker": { "cpuCount": 0.0 } }),
            json!({ "docker": { "containerWorkdir": "relative/path" } }),
            json!({ "docker": { "containerWorkdir": "/workspace/../etc" } }),
            json!({ "docker": { "timeoutSecs": 9999 } }),
        ] {
            let ext_cfg = extension_config(EXTENSION_ID, invalid.clone());
            assert!(
                SandboxExtensionConfig::from_extension_config(&ext_cfg).is_err(),
                "expected invalid config to fail: {invalid}"
            );
        }
    }

    #[test]
    fn config_view_redacts_shipyard_token_and_apply_config_update_supports_clear() {
        let mut current = json!({});
        let update = apply_config_update(
            &mut current,
            &json!({
                "enabled": true,
                "backend": "shipyard",
                "shipyard": {
                    "baseUrl": "https://bay.example.com",
                    "token": "sk-shipyard-secret-999"
                }
            }),
            false,
        )
        .unwrap();
        assert_eq!(update.enabled, Some(true));
        assert!(update.warning.is_none());

        let view = config_view(&current, true);
        assert_eq!(view["enabled"], Value::Bool(true));
        assert_eq!(view["backend"], Value::String("shipyard".into()));
        assert!(view["shipyard"].get("token").is_none());
        assert_eq!(view["shipyard"]["tokenConfigured"], Value::Bool(true));
        assert_eq!(view["shipyard"]["tokenPreview"], json!("sk-***999"));

        apply_config_update(
            &mut current,
            &json!({
                "shipyard": { "clearToken": true }
            }),
            true,
        )
        .unwrap();
        let cleared_view = config_view(&current, true);
        assert_eq!(
            cleared_view["shipyard"]["tokenConfigured"],
            Value::Bool(false)
        );
        assert!(cleared_view["shipyard"].get("tokenPreview").is_none());
    }
}
