//! First-party coding tools authored as a normal AstrCode Extension.

mod compact;
mod files;
mod process;

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

#[cfg(test)]
use astrcode_extension_sdk::extension::internal::extension_config;
use astrcode_extension_sdk::{
    builder::manifest,
    config::take_object_map,
    extension::{
        Extension, ExtensionCapability, ExtensionConfig, ExtensionConfigUpdate, ExtensionError,
        ExtensionManifest, ExtensionStartContext, Registrar, WorkbenchAsset, WorkbenchView,
    },
};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value};

const EXTENSION_ID: &str = "astrcode-coding";
const MAX_SHELL_TIMEOUT_SECS: u64 = 600;
const UI_INDEX_HTML: &str = include_str!("../ui/index.html");
const UI_APP_JS: &str = include_str!("../ui/app.js");

/// Shared `InvalidInput` error constructor so tool modules keep one consistent hint shape.
pub(crate) fn invalid_input(message: impl Into<String>, hint: &str) -> ExtensionError {
    ExtensionError::invalid_input(message, Some(hint.into()))
}

pub fn extension() -> Arc<dyn Extension> {
    Arc::new(CodingExtension::default())
}

/// Validate a candidate configuration without constructing extension runtime state.
pub fn validate_config(config: &ExtensionConfig) -> Result<(), ExtensionError> {
    CodingExtension::parse_config(config).map(|_| ())
}

struct CodingExtension {
    // Zero means no configured execution deadline; explicit values are validated on input.
    default_shell_timeout_secs: Arc<AtomicU64>,
}

impl Default for CodingExtension {
    fn default() -> Self {
        Self {
            default_shell_timeout_secs: Arc::new(AtomicU64::new(0)),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
struct CodingConfig {
    shell_timeout_secs: Option<u64>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UpdateCodingConfigPatch {
    /// `None` = untouched; `Some(None)` = clear (JSON `null`); `Some(Some(secs))` = set timeout.
    #[serde(default, deserialize_with = "deserialize_nullable_u64")]
    shell_timeout_secs: Option<Option<u64>>,
    #[serde(default)]
    clear_shell_timeout_secs: bool,
}

fn deserialize_nullable_u64<'de, D>(deserializer: D) -> Result<Option<Option<u64>>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<u64>::deserialize(deserializer).map(Some)
}

fn validate_shell_timeout(timeout: u64) -> Result<(), ExtensionError> {
    if !(1..=MAX_SHELL_TIMEOUT_SECS).contains(&timeout) {
        return Err(ExtensionError::invalid_input(
            format!("shellTimeoutSecs must be between 1 and {MAX_SHELL_TIMEOUT_SECS}"),
            Some(format!(
                "set extensions.{EXTENSION_ID}.shellTimeoutSecs to a valid number of seconds"
            )),
        ));
    }
    Ok(())
}

fn build_config_view(raw: &Value, enabled: bool) -> Value {
    let (shell_timeout_secs, config_error) = if raw.is_null() {
        (None, None)
    } else {
        match CodingConfig::deserialize(raw) {
            Ok(config) => {
                let err = config
                    .shell_timeout_secs
                    .and_then(|timeout| validate_shell_timeout(timeout).err())
                    .map(|error| error.to_string());
                (config.shell_timeout_secs, err)
            },
            Err(error) => (None, Some(format!("invalid coding config: {error}"))),
        }
    };
    let mut map = Map::new();
    map.insert("enabled".to_owned(), Value::Bool(enabled));
    if let Some(timeout) = shell_timeout_secs {
        map.insert("shellTimeoutSecs".to_owned(), Value::from(timeout));
    }
    map.insert(
        "maxShellTimeoutSecs".to_owned(),
        Value::from(MAX_SHELL_TIMEOUT_SECS),
    );
    if let Some(error) = config_error {
        map.insert("configError".to_owned(), Value::String(error));
    }
    Value::Object(map)
}

fn apply_config_patch(
    current: &mut Value,
    patch: &Value,
    currently_enabled: bool,
) -> Result<ExtensionConfigUpdate, ExtensionError> {
    let request = UpdateCodingConfigPatch::deserialize(patch).map_err(|error| {
        ExtensionError::invalid_input(
            error.to_string(),
            Some(format!(
                "set extensions.{EXTENSION_ID}.shellTimeoutSecs to 1..={MAX_SHELL_TIMEOUT_SECS} \
                 or clear it"
            )),
        )
    })?;

    if let Some(Some(timeout)) = request.shell_timeout_secs
        && !request.clear_shell_timeout_secs
    {
        validate_shell_timeout(timeout)?;
    }

    let mut root = take_object_map(current);

    if request.clear_shell_timeout_secs || matches!(request.shell_timeout_secs, Some(None)) {
        root.remove("shellTimeoutSecs");
    } else if let Some(Some(timeout)) = request.shell_timeout_secs {
        root.insert("shellTimeoutSecs".to_owned(), serde_json::json!(timeout));
    }

    *current = if root.is_empty() {
        Value::Null
    } else {
        Value::Object(root)
    };

    let warning = (!currently_enabled).then(|| {
        "astrcode-coding extension is currently disabled; enable it in Plugins to use coding tools"
            .to_owned()
    });
    Ok(ExtensionConfigUpdate {
        enabled: None,
        warning,
    })
}

impl CodingExtension {
    fn parse_config(config: &ExtensionConfig) -> Result<CodingConfig, ExtensionError> {
        let config = config.deserialize_or_default::<CodingConfig>()?;
        if let Some(timeout) = config.shell_timeout_secs {
            validate_shell_timeout(timeout)?;
        }
        Ok(config)
    }

    fn apply_config(&self, config: &ExtensionConfig) -> Result<(), ExtensionError> {
        let config = Self::parse_config(config)?;
        self.default_shell_timeout_secs
            .store(config.shell_timeout_secs.unwrap_or(0), Ordering::Release);
        Ok(())
    }
}

#[async_trait::async_trait]
impl Extension for CodingExtension {
    fn manifest(&self) -> ExtensionManifest {
        manifest(EXTENSION_ID)
            .version(env!("CARGO_PKG_VERSION"))
            .description(env!("CARGO_PKG_DESCRIPTION"))
            .capability(ExtensionCapability::WorkspaceRead)
            .capability(ExtensionCapability::WorkspaceWrite)
            .capability(ExtensionCapability::WorkspaceSensitivePaths)
            .capability(ExtensionCapability::ToolResultRead)
            .capability(ExtensionCapability::ProcessSpawn)
            .capability(ExtensionCapability::SessionHistory)
            .build()
    }

    fn register(&self, registrar: &mut Registrar) {
        compact::register(registrar);
        files::register(registrar);
        process::register(registrar, Arc::clone(&self.default_shell_timeout_secs));
        registrar.workbench_view(
            WorkbenchView::webview("coding", "编码工具", "/index.html")
                .icon("edit")
                .order(30),
        );
        registrar.workbench_asset(WorkbenchAsset::html("/index.html", UI_INDEX_HTML));
        registrar.workbench_asset(WorkbenchAsset::js("/app.js", UI_APP_JS));
    }

    fn validate_config(&self, config: &ExtensionConfig) -> Result<(), ExtensionError> {
        validate_config(config)
    }

    async fn config_view(&self, raw: &Value, enabled: bool) -> Option<Value> {
        Some(build_config_view(raw, enabled))
    }

    async fn apply_config_update(
        &self,
        current: &mut Value,
        patch: &Value,
        currently_enabled: bool,
    ) -> Option<Result<ExtensionConfigUpdate, ExtensionError>> {
        Some(apply_config_patch(current, patch, currently_enabled))
    }

    async fn start(&self, context: ExtensionStartContext) -> Result<(), ExtensionError> {
        self.apply_config(context.config())
    }
}

#[cfg(test)]
mod tests {
    use astrcode_extension_sdk::{
        extension::{ExtensionCapability, Registrar},
        tool::ToolOrigin,
    };

    use super::*;

    #[test]
    fn registration_exposes_only_host_backed_coding_tools() {
        let extension = extension();
        let manifest = extension.manifest();
        let mut registrar = Registrar::new();
        extension.register(&mut registrar);
        let (manifest, registrations) = registrar.finish(manifest).expect("valid registration");

        assert_eq!(manifest.id(), EXTENSION_ID);
        assert_eq!(
            manifest.capabilities(),
            [
                ExtensionCapability::WorkspaceRead,
                ExtensionCapability::WorkspaceWrite,
                ExtensionCapability::WorkspaceSensitivePaths,
                ExtensionCapability::ToolResultRead,
                ExtensionCapability::ProcessSpawn,
                ExtensionCapability::SessionHistory,
            ]
        );

        let tools = registrations.tools();
        assert_eq!(
            tools
                .iter()
                .map(|tool| tool.definition().name.as_str())
                .collect::<Vec<_>>(),
            [
                "read",
                "read_tool_result",
                "write",
                "edit",
                "patch",
                "glob",
                "grep",
                "shell",
                "shell_poll",
                "shell_session"
            ]
        );
        for tool in tools {
            let definition = tool.definition();
            assert!(definition.strict, "{} must remain strict", definition.name);
            assert_eq!(definition.origin, ToolOrigin::Bundled);
            assert!(
                definition.parameters.get("maxOutputTokens").is_none()
                    && !definition
                        .parameters
                        .to_string()
                        .contains("maxOutputTokens"),
                "{} must use the platform result budget",
                definition.name
            );
        }
    }

    #[test]
    fn coding_config_validation_is_pure_and_application_updates_the_timeout() {
        let extension = CodingExtension::default();
        assert_eq!(
            extension.default_shell_timeout_secs.load(Ordering::Acquire),
            0
        );
        extension
            .apply_config(&extension_config(
                EXTENSION_ID,
                serde_json::json!({ "shellTimeoutSecs": 180 }),
            ))
            .expect("valid coding config");
        assert_eq!(
            extension.default_shell_timeout_secs.load(Ordering::Acquire),
            180
        );

        let error = extension
            .validate_config(&extension_config(
                EXTENSION_ID,
                serde_json::json!({ "shellTimeoutSecs": 0 }),
            ))
            .expect_err("zero timeout must fail");
        assert!(matches!(error, ExtensionError::InvalidInput { .. }));
        assert_eq!(
            extension.default_shell_timeout_secs.load(Ordering::Acquire),
            180,
            "validation must not mutate the live timeout"
        );
        extension
            .apply_config(&extension_config(EXTENSION_ID, serde_json::json!({})))
            .unwrap();
        assert_eq!(
            extension.default_shell_timeout_secs.load(Ordering::Acquire),
            0
        );
    }

    #[test]
    fn coding_config_view_update_and_workbench_assets_roundtrip() {
        let mut raw = Value::Null;
        let view = build_config_view(&raw, true);
        assert_eq!(view["enabled"], true);
        assert!(view.get("shellTimeoutSecs").is_none());
        assert!(view.get("configError").is_none());
        assert_eq!(view["maxShellTimeoutSecs"], MAX_SHELL_TIMEOUT_SECS);

        let corrupt_view =
            build_config_view(&serde_json::json!({ "shellTimeoutSecs": "bad" }), true);
        assert!(
            corrupt_view
                .get("configError")
                .and_then(Value::as_str)
                .is_some_and(|msg| msg.contains("invalid coding config"))
        );
        let zero_timeout_view =
            build_config_view(&serde_json::json!({ "shellTimeoutSecs": 0 }), true);
        assert!(
            zero_timeout_view
                .get("configError")
                .and_then(Value::as_str)
                .is_some_and(|msg| msg.contains("shellTimeoutSecs"))
        );

        let update = apply_config_patch(
            &mut raw,
            &serde_json::json!({ "shellTimeoutSecs": 120 }),
            true,
        )
        .unwrap();
        assert!(update.warning.is_none());
        assert_eq!(raw["shellTimeoutSecs"], 120);
        assert_eq!(build_config_view(&raw, true)["shellTimeoutSecs"], 120);

        for bad in [
            serde_json::json!({ "shellTimeoutSecs": 0 }),
            serde_json::json!({ "shellTimeoutSecs": MAX_SHELL_TIMEOUT_SECS + 1 }),
            serde_json::json!({ "unknownField": true }),
        ] {
            let err = apply_config_patch(&mut raw, &bad, true).unwrap_err();
            assert!(matches!(err, ExtensionError::InvalidInput { .. }));
        }

        let cleared = apply_config_patch(
            &mut raw,
            &serde_json::json!({ "clearShellTimeoutSecs": true }),
            false,
        )
        .unwrap();
        assert!(raw.is_null());
        assert!(
            cleared
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("disabled"))
        );

        let ext = extension();
        let mut registrar = Registrar::new();
        ext.register(&mut registrar);
        let (_, registrations) = registrar.finish(ext.manifest()).unwrap();
        assert_eq!(registrations.workbench_views().len(), 1);
        assert_eq!(registrations.workbench_views()[0].id, "coding");
        assert!(
            registrations
                .workbench_assets()
                .iter()
                .any(|asset| asset.path == "/index.html")
        );
        assert!(
            registrations
                .workbench_assets()
                .iter()
                .any(|asset| asset.path == "/app.js")
        );
    }
}
