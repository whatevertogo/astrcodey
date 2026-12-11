//! Declarative workbench views and static webview assets registered by extensions.

use serde::{Deserialize, Serialize};

const MAX_WORKBENCH_ID_LEN: usize = 64;
const MAX_WORKBENCH_TITLE_CHARS: usize = 64;
const MAX_WORKBENCH_ICON_CHARS: usize = 32;
pub const MAX_WORKBENCH_ASSET_BYTES: usize = 2 * 1024 * 1024;

/// Preferred UI slot for a contributed workbench view.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkbenchPlacement {
    /// Promoted into the primary top navigation beside Plugins (e.g. Future Tasks).
    PrimaryNav,
    /// Standard extension view in the sidebar navigation.
    #[default]
    Extension,
    /// Opens inside the right-hand collapsible Workspace Dock alongside the conversation.
    DockTab,
}

/// A top-level workbench view contributed by an extension to the sidebar and main workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkbenchView {
    pub id: String,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    #[serde(default)]
    pub order: i32,
    #[serde(default)]
    pub placement: WorkbenchPlacement,
    pub surface: WorkbenchViewSurface,
}

/// How the frontend host renders an extension's workbench view.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkbenchViewSurface {
    /// Self-hosted plugin HTML/JS/CSS served at `/api/extensions/{id}/ui{entry}` in a sandboxed
    /// iframe with host theme injection and scoped `postMessage` bridge.
    Webview { entry: String },
    /// Declarative `RenderSpec` JSON fetched from an authenticated extension HTTP GET route.
    RenderSpec { path: String },
}

/// Static asset registered by an extension for its sandboxed workbench webview.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkbenchAsset {
    pub path: String,
    pub content_type: String,
    pub bytes: Vec<u8>,
}

impl WorkbenchAsset {
    pub fn html(path: impl Into<String>, text: impl Into<String>) -> Self {
        Self::bytes(path, "text/html; charset=utf-8", text.into().into_bytes())
    }

    pub fn js(path: impl Into<String>, text: impl Into<String>) -> Self {
        Self::bytes(
            path,
            "application/javascript; charset=utf-8",
            text.into().into_bytes(),
        )
    }

    pub fn css(path: impl Into<String>, text: impl Into<String>) -> Self {
        Self::bytes(path, "text/css; charset=utf-8", text.into().into_bytes())
    }

    pub fn bytes(path: impl Into<String>, content_type: impl Into<String>, bytes: Vec<u8>) -> Self {
        Self {
            path: path.into(),
            content_type: content_type.into(),
            bytes,
        }
    }

    pub fn normalize(&mut self) {
        self.path = self.path.trim().to_owned();
        self.content_type = self.content_type.trim().to_owned();
    }
}

impl WorkbenchView {
    /// Declare a workbench view hosted inside a sandboxed webview iframe at `entry` (e.g.
    /// `"/index.html"`).
    pub fn webview(
        id: impl Into<String>,
        title: impl Into<String>,
        entry: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            icon: None,
            order: 0,
            placement: WorkbenchPlacement::Extension,
            surface: WorkbenchViewSurface::Webview {
                entry: entry.into(),
            },
        }
    }

    /// Declare a workbench view rendered by fetching a `RenderSpec` document from an authenticated
    /// extension HTTP GET route.
    pub fn render_spec(
        id: impl Into<String>,
        title: impl Into<String>,
        path: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            icon: None,
            order: 0,
            placement: WorkbenchPlacement::Extension,
            surface: WorkbenchViewSurface::RenderSpec { path: path.into() },
        }
    }

    /// Set the optional sidebar icon name (e.g. `"radio"`, `"plug"`, `"globe"`, `"clock"`).
    pub fn icon(mut self, icon: impl Into<String>) -> Self {
        let trimmed = icon.into().trim().to_owned();
        self.icon = (!trimmed.is_empty()).then_some(trimmed);
        self
    }

    /// Set sidebar sort priority (lower numbers appear earlier).
    pub const fn order(mut self, order: i32) -> Self {
        self.order = order;
        self
    }

    /// Set the preferred host UI slot (`primary_nav`, `extension`, or `dock_tab`).
    pub const fn placement(mut self, placement: WorkbenchPlacement) -> Self {
        self.placement = placement;
        self
    }

    /// Normalize surrounding whitespace on editable string fields before validation.
    pub fn normalize(&mut self) {
        self.id = self.id.trim().to_owned();
        self.title = self.title.trim().to_owned();
        self.icon = self
            .icon
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        match &mut self.surface {
            WorkbenchViewSurface::Webview { entry } => {
                *entry = entry.trim().to_owned();
            },
            WorkbenchViewSurface::RenderSpec { path } => {
                *path = path.trim().to_owned();
            },
        }
    }
}

fn validate_safe_relative_route(raw: &str, label: &str) -> Result<(), String> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('/') || trimmed.len() < 2 {
        return Err(format!(
            "{label} `{trimmed}` must start with `/` and be non-root"
        ));
    }
    if trimmed.chars().any(char::is_whitespace)
        || trimmed.contains('?')
        || trimmed.contains("..")
        || trimmed.contains('\\')
    {
        return Err(format!(
            "{label} `{trimmed}` must not contain whitespace, `?`, `\\`, or `..`"
        ));
    }
    Ok(())
}

/// Validate a [`WorkbenchView`] declaration at registration and S5R manifest boundaries.
pub fn validate_workbench_view(view: &WorkbenchView) -> Result<(), String> {
    let id = view.id.trim();
    if id.is_empty() || id.len() > MAX_WORKBENCH_ID_LEN {
        return Err(format!(
            "workbench view id must be 1..={MAX_WORKBENCH_ID_LEN} ASCII characters"
        ));
    }
    if matches!(id, "." | "..") {
        return Err(format!("workbench view id `{id}` is not allowed"));
    }
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(format!(
            "workbench view id `{id}` may only contain ASCII letters, digits, `.`, `_`, or `-`"
        ));
    }

    let title = view.title.trim();
    let title_chars = title.chars().count();
    if title.is_empty() || title_chars > MAX_WORKBENCH_TITLE_CHARS {
        return Err(format!(
            "workbench view title must be 1..={MAX_WORKBENCH_TITLE_CHARS} characters"
        ));
    }

    if let Some(icon) = view.icon.as_deref() {
        let icon = icon.trim();
        if icon.is_empty() || icon.chars().count() > MAX_WORKBENCH_ICON_CHARS {
            return Err(format!(
                "workbench view icon `{icon}` must be 1..={MAX_WORKBENCH_ICON_CHARS} characters"
            ));
        }
    }

    match &view.surface {
        WorkbenchViewSurface::Webview { entry } => {
            validate_safe_relative_route(entry, "workbench webview entry")?;
        },
        WorkbenchViewSurface::RenderSpec { path } => {
            validate_safe_relative_route(path, "workbench render_spec path")?;
        },
    }

    Ok(())
}

/// Validate a static [`WorkbenchAsset`] registered by an extension.
pub fn validate_workbench_asset(asset: &WorkbenchAsset) -> Result<(), String> {
    validate_safe_relative_route(&asset.path, "workbench asset path")?;
    if asset.content_type.trim().is_empty() {
        return Err(format!(
            "workbench asset `{}` requires a non-empty content_type",
            asset.path
        ));
    }
    if asset.bytes.len() > MAX_WORKBENCH_ASSET_BYTES {
        return Err(format!(
            "workbench asset `{}` exceeds {} bytes limit",
            asset.path, MAX_WORKBENCH_ASSET_BYTES
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workbench_view_roundtrips_both_surfaces_and_rejects_unknown_fields() {
        let webview = WorkbenchView::webview("channels", "消息平台", "/index.html")
            .icon("radio")
            .order(10);
        let json = serde_json::to_value(&webview).unwrap();
        let decoded: WorkbenchView = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(decoded, webview);
        assert!(validate_workbench_view(&decoded).is_ok());

        let spec = WorkbenchView::render_spec("dashboard", "概览", "/ui/dashboard").order(5);
        let spec_json = serde_json::to_value(&spec).unwrap();
        let decoded_spec: WorkbenchView = serde_json::from_value(spec_json).unwrap();
        assert_eq!(decoded_spec, spec);
        assert!(validate_workbench_view(&decoded_spec).is_ok());

        let mut with_extra = json;
        with_extra
            .as_object_mut()
            .unwrap()
            .insert("unknown".into(), serde_json::Value::Bool(true));
        assert!(serde_json::from_value::<WorkbenchView>(with_extra).is_err());
    }

    #[test]
    fn validate_workbench_view_and_asset_reject_invalid_inputs() {
        for bad in [
            WorkbenchView::webview("", "Title", "/index.html"),
            WorkbenchView::webview(".", "Title", "/index.html"),
            WorkbenchView::webview("..", "Title", "/index.html"),
            WorkbenchView::webview("bad id", "Title", "/index.html"),
            WorkbenchView::webview("ok", "", "/index.html"),
            WorkbenchView::webview("ok", "Title", "/"),
            WorkbenchView::webview("ok", "Title", "relative.html"),
            WorkbenchView::webview("ok", "Title", "/../secret.html"),
            WorkbenchView::render_spec("ok", "Title", "/"),
            WorkbenchView::render_spec("ok", "Title", "no-slash"),
            WorkbenchView::render_spec("ok", "Title", "/bad?query=1"),
            WorkbenchView::render_spec("ok", "Title", "/../escape"),
        ] {
            assert!(
                validate_workbench_view(&bad).is_err(),
                "expected invalid: {bad:?}"
            );
        }

        assert!(
            validate_workbench_asset(&WorkbenchAsset::html("/index.html", "<h1>ok</h1>")).is_ok()
        );
        assert!(
            validate_workbench_asset(&WorkbenchAsset::html("/../bad.html", "<h1>no</h1>")).is_err()
        );
        let empty_ct_err =
            validate_workbench_asset(&WorkbenchAsset::bytes("/a.bin", "", vec![1])).unwrap_err();
        assert!(empty_ct_err.contains("content_type"));
        assert!(
            validate_workbench_asset(&WorkbenchAsset::bytes(
                "/big.bin",
                "application/octet-stream",
                vec![0; MAX_WORKBENCH_ASSET_BYTES + 1]
            ))
            .is_err()
        );
    }
}
