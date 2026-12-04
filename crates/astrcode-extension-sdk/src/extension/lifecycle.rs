//! Extension lifecycle contract.

use super::{
    ExtensionConfig, ExtensionError, ExtensionManifest, ExtensionStartContext,
    ExtensionStopContext, Registrar,
};

/// Result returned by [`Extension::apply_config_update`] after mutating an extension's
/// raw JSON configuration in place.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExtensionConfigUpdate {
    /// Optional toggle for `runtime.extensionStates[extension_id]`.
    pub enabled: Option<bool>,
    /// Optional non-fatal warning to return alongside the updated config view.
    pub warning: Option<String>,
}

#[async_trait::async_trait]
pub trait Extension: Send + Sync {
    fn manifest(&self) -> ExtensionManifest;

    /// Runtime-owned terminal failure signal, when the extension has an external driver.
    #[doc(hidden)]
    fn runtime_failure(&self) -> Option<tokio::sync::watch::Receiver<Option<String>>> {
        None
    }

    /// True when calls are forwarded to an out-of-process transport adapter that builds its own
    /// worker-side [`HostScope`](crate::host::internal::HostScope) and cancellation handling.
    #[doc(hidden)]
    fn uses_external_transport(&self) -> bool {
        false
    }

    fn register(&self, _registrar: &mut Registrar) {}

    /// Validate extension-owned configuration without changing runtime state.
    ///
    /// The host calls this before persisting or publishing a candidate config.
    /// Configuration parsing and invariant checks belong here; resource access
    /// and state mutation belong in [`Extension::start`]. A configuration change
    /// creates a fresh extension generation instead of mutating a published one.
    fn validate_config(&self, _config: &ExtensionConfig) -> Result<(), ExtensionError> {
        Ok(())
    }

    /// Project the extension's raw persisted configuration into a secret-safe JSON view for
    /// `GET /api/extensions/{id}/config`.
    ///
    /// Returning `None` tells the host to serve the default generic view with generic
    /// secret-field redaction.
    async fn config_view(
        &self,
        _raw: &serde_json::Value,
        _enabled: bool,
    ) -> Option<serde_json::Value> {
        None
    }

    /// Apply a partial or structured update from `POST /api/extensions/{id}/config` to the
    /// extension's raw persisted configuration in place before the host validates and saves it.
    ///
    /// Returning `None` tells the host to apply its default whole-object replacement behavior.
    async fn apply_config_update(
        &self,
        _current: &mut serde_json::Value,
        _patch: &serde_json::Value,
        _currently_enabled: bool,
    ) -> Option<Result<ExtensionConfigUpdate, ExtensionError>> {
        None
    }

    async fn start(&self, _ctx: ExtensionStartContext) -> Result<(), ExtensionError> {
        Ok(())
    }

    async fn stop(&self, _ctx: ExtensionStopContext) -> Result<(), ExtensionError> {
        Ok(())
    }

    async fn health(&self) -> Result<(), ExtensionError> {
        Ok(())
    }
}
