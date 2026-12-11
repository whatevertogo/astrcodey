//! File-system config store with atomic writes.

use std::path::{Path, PathBuf};

use astrcode_core::{
    config::{Config, ConfigOverlay, ConfigStore, ConfigStoreError, defaults::astrcode_dir},
    hostpaths::write_file_atomic_bytes_with_mode,
};
use serde::{Serialize, de::DeserializeOwned};

const CONFIG_FILE_UNIX_MODE: Option<u32> = Some(0o600);

/// File-system implementation of ConfigStore.
///
/// Reads/writes `~/.astrcode/config.toml` with atomic write semantics
/// (write and sync a temporary file, rename, then sync the directory).
pub struct FileConfigStore {
    path: PathBuf,
}

impl FileConfigStore {
    /// Create a new store with the default config path.
    pub fn default_path() -> Self {
        Self {
            path: astrcode_dir().join("config.toml"),
        }
    }

    /// Create a store with a custom path.
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn last_known_good_path(&self) -> PathBuf {
        self.path
            .parent()
            .map(|dir| dir.join(".last-known-good.toml"))
            .unwrap_or_else(|| self.path.with_file_name(".last-known-good.toml"))
    }

    pub async fn save_last_known_good(&self, config: &Config) -> Result<(), ConfigStoreError> {
        write_config_value(self.last_known_good_path(), config).await
    }

    pub async fn load_last_known_good(&self) -> Result<Option<Config>, ConfigStoreError> {
        let path = self.last_known_good_path();
        run_blocking_io(move || {
            if !path.exists() {
                return Ok(None);
            }
            read_config_value(&path).map(Some)
        })
        .await
    }
}

async fn run_blocking_io<F, T>(f: F) -> Result<T, ConfigStoreError>
where
    F: FnOnce() -> Result<T, ConfigStoreError> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| ConfigStoreError::Io(std::io::Error::other(e)))?
}

fn read_config_value<T: DeserializeOwned>(path: &Path) -> Result<T, ConfigStoreError> {
    let data = std::fs::read_to_string(path)?;
    let mut value: toml::Value =
        toml::from_str(&data).map_err(|error| friendly_deser_error(error.to_string(), path))?;
    // 兼容已移除的 `activeSmallProfile` / `activeSmallModel` 旧配置键：加载时剥离，
    // 让老 config.toml / overlay 无需手工编辑即可平滑迁移。
    if let Some(table) = value.as_table_mut() {
        table.remove("activeSmallProfile");
        table.remove("activeSmallModel");
    }
    value
        .try_into()
        .map_err(|error| friendly_deser_error(error.to_string(), path))
}

fn serialize_config_value<T: Serialize>(
    value: &T,
    path: &Path,
) -> Result<String, ConfigStoreError> {
    toml::to_string_pretty(value).map_err(|error| {
        ConfigStoreError::Invalid(format!(
            "配置文件 {} 序列化为 TOML 失败: {error}",
            path.display()
        ))
    })
}

async fn write_config_value<T: Serialize>(
    path: PathBuf,
    value: &T,
) -> Result<(), ConfigStoreError> {
    let data = serialize_config_value(value, &path)?;
    run_blocking_io(move || {
        Ok(write_file_atomic_bytes_with_mode(
            &path,
            data.as_bytes(),
            CONFIG_FILE_UNIX_MODE,
        )?)
    })
    .await
}

#[async_trait::async_trait]
impl ConfigStore for FileConfigStore {
    async fn load(&self) -> Result<Config, ConfigStoreError> {
        let path = self.path.clone();
        run_blocking_io(move || {
            if !path.exists() {
                let config = Config::default();
                let data = serialize_config_value(&config, &path)?;
                write_file_atomic_bytes_with_mode(&path, data.as_bytes(), CONFIG_FILE_UNIX_MODE)?;
                return Ok(config);
            }
            read_config_value(&path)
        })
        .await
    }

    async fn save(&self, config: &Config) -> Result<(), ConfigStoreError> {
        write_config_value(self.path.clone(), config).await
    }

    fn path(&self) -> PathBuf {
        self.path.clone()
    }

    async fn load_overlay(
        &self,
        working_dir: &str,
    ) -> Result<Option<ConfigOverlay>, ConfigStoreError> {
        let base_path = self.path.clone();
        let overlay_path = PathBuf::from(working_dir)
            .join(".astrcode")
            .join("config.toml");
        run_blocking_io(move || {
            if is_same_config_path(&base_path, &overlay_path) || !overlay_path.exists() {
                return Ok(None);
            }
            read_config_value(&overlay_path).map(Some)
        })
        .await
    }

    async fn save_overlay(
        &self,
        working_dir: &str,
        overlay: &ConfigOverlay,
    ) -> Result<(), ConfigStoreError> {
        let overlay_path = PathBuf::from(working_dir)
            .join(".astrcode")
            .join("config.toml");
        write_config_value(overlay_path, overlay).await
    }
}

/// 将 serde 反序列化错误转换为更友好的提示。
///
/// 针对 "unknown field" 错误，提示 camelCase 命名约定并建议可能的正确字段名。
fn friendly_deser_error(msg: String, path: &Path) -> ConfigStoreError {
    if msg.contains("unknown field") {
        let hint = msg
            .split('`')
            .nth(1)
            .and_then(|field| {
                let camel = to_camel_case(field);
                if !camel.is_empty() && camel != field {
                    Some(format!("，是否应为 `{camel}`？"))
                } else {
                    None
                }
            })
            .unwrap_or_default();

        ConfigStoreError::Invalid(format!(
            "配置文件 {} 解析失败: {msg}\n提示: 字段名使用 camelCase 命名约定（如 maxTokens 而非 \
             max_tokens）{hint}",
            path.display(),
        ))
    } else {
        ConfigStoreError::Invalid(format!("配置文件 {} 解析失败: {msg}", path.display(),))
    }
}

/// snake_case → camelCase 转换，用于猜测用户意图。
fn to_camel_case(s: &str) -> String {
    let mut result = String::with_capacity(s.len());
    let mut upper = false;
    for c in s.chars() {
        if c == '_' {
            upper = !result.is_empty();
        } else if upper {
            result.push(c.to_ascii_uppercase());
            upper = false;
        } else {
            result.push(c);
        }
    }
    result
}

fn is_same_config_path(left: &Path, right: &Path) -> bool {
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

#[cfg(test)]
mod tests {
    use astrcode_core::config::ConfigStore;

    use super::*;

    fn toml_config(active_profile: &str, active_model: &str) -> String {
        format!(
            r#"version = "1"
activeProfile = "{active_profile}"
activeModel = "{active_model}"

[[profiles]]
name = "{active_profile}"
providerKind = "openai"
wireFormat = "openai_chat_completions"
authScheme = "bearer"
baseUrl = "https://example.com"
apiKey = "test-key"

[[profiles.models]]
id = "{active_model}"
"#
        )
    }

    fn toml_overlay(active_profile: &str, active_model: &str) -> String {
        format!(
            r#"activeProfile = "{active_profile}"
activeModel = "{active_model}"
"#
        )
    }

    #[tokio::test]
    async fn load_overlay_skips_global_config_when_working_dir_is_home() {
        let temp = tempfile::tempdir().unwrap();
        let config_path = temp.path().join(".astrcode").join("config.toml");
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        std::fs::write(&config_path, toml_config("zhipu-coding", "glm-5.2")).unwrap();
        let store = FileConfigStore::new(config_path);

        let overlay = store
            .load_overlay(temp.path().to_str().unwrap())
            .await
            .unwrap();

        assert!(overlay.is_none());
    }

    #[tokio::test]
    async fn load_creates_default_toml_config_when_missing() {
        let temp = tempfile::tempdir().unwrap();
        let config_path = temp.path().join(".astrcode").join("config.toml");
        let store = FileConfigStore::new(config_path.clone());

        let config = store.load().await.unwrap();

        assert_eq!(config.version, "1");
        assert!(config_path.exists());
        assert!(!config_path.with_extension("json").exists());
    }

    #[tokio::test]
    async fn load_reads_toml_config() {
        let temp = tempfile::tempdir().unwrap();
        let config_path = temp.path().join(".astrcode").join("config.toml");
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        std::fs::write(&config_path, toml_config("configured", "configured-model")).unwrap();
        let store = FileConfigStore::new(config_path);

        let config = store.load().await.unwrap();

        assert_eq!(config.active_profile, "configured");
        assert_eq!(config.active_model, "configured-model");
    }

    #[tokio::test]
    async fn load_overlay_reads_toml_config() {
        let temp = tempfile::tempdir().unwrap();
        let global_path = temp
            .path()
            .join("home")
            .join(".astrcode")
            .join("config.toml");
        let workspace = temp.path().join("workspace");
        let overlay_path = workspace.join(".astrcode").join("config.toml");
        std::fs::create_dir_all(overlay_path.parent().unwrap()).unwrap();
        std::fs::write(&overlay_path, toml_overlay("toml-overlay", "toml-model")).unwrap();
        let store = FileConfigStore::new(global_path);

        let overlay = store
            .load_overlay(workspace.to_str().unwrap())
            .await
            .unwrap()
            .unwrap();

        assert_eq!(overlay.active_profile.as_deref(), Some("toml-overlay"));
        assert_eq!(overlay.active_model.as_deref(), Some("toml-model"));
    }

    #[tokio::test]
    async fn save_overlay_writes_toml_by_default() {
        let temp = tempfile::tempdir().unwrap();
        let global_path = temp
            .path()
            .join("home")
            .join(".astrcode")
            .join("config.toml");
        let workspace = temp.path().join("workspace");
        let store = FileConfigStore::new(global_path);
        let overlay = ConfigOverlay {
            active_profile: Some("openai".into()),
            active_model: Some("gpt-4.1".into()),
            ..ConfigOverlay::default()
        };

        store
            .save_overlay(workspace.to_str().unwrap(), &overlay)
            .await
            .unwrap();

        let overlay_path = workspace.join(".astrcode").join("config.toml");
        assert!(overlay_path.exists());
        assert!(!overlay_path.with_extension("json").exists());
        let saved = std::fs::read_to_string(overlay_path).unwrap();
        assert!(saved.contains("activeProfile = \"openai\""));
    }

    #[tokio::test]
    async fn last_known_good_round_trips_toml() {
        let temp = tempfile::tempdir().unwrap();
        let config_path = temp.path().join(".astrcode").join("config.toml");
        let store = FileConfigStore::new(config_path);
        let config = Config {
            active_profile: "snapshot".into(),
            active_model: "snapshot-model".into(),
            ..Config::default()
        };

        store.save_last_known_good(&config).await.unwrap();

        let snapshot_path = store.last_known_good_path();
        assert!(snapshot_path.exists());
        assert!(!snapshot_path.with_extension("json").exists());

        let loaded = store.load_last_known_good().await.unwrap().unwrap();
        assert_eq!(loaded.active_profile, "snapshot");
        assert_eq!(loaded.active_model, "snapshot-model");
    }

    #[tokio::test]
    async fn load_strips_legacy_small_model_keys_and_drops_on_save() {
        let temp = tempfile::tempdir().unwrap();
        let config_path = temp.path().join(".astrcode").join("config.toml");
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        let legacy = format!(
            "activeSmallProfile = \"legacy\"\nactiveSmallModel = \"legacy-small\"\n{}",
            toml_config("deepseek", "deepseek-chat")
        );
        std::fs::write(&config_path, legacy).unwrap();
        let store = FileConfigStore::new(config_path.clone());

        let loaded = store.load().await.unwrap();
        assert_eq!(loaded.active_profile, "deepseek");
        assert_eq!(loaded.active_model, "deepseek-chat");

        store.save(&loaded).await.unwrap();
        let saved = std::fs::read_to_string(&config_path).unwrap();
        assert!(!saved.contains("activeSmallProfile"));
        assert!(!saved.contains("activeSmallModel"));
    }

    #[test]
    fn to_camel_case_handles_snake_case_and_leading_underscores() {
        assert_eq!(to_camel_case("max_tokens"), "maxTokens");
        assert_eq!(to_camel_case("_foo"), "foo");
        assert_eq!(to_camel_case("__foo_bar"), "fooBar");
        assert_eq!(to_camel_case("foo__bar_baz"), "fooBarBaz");
        assert_eq!(to_camel_case("alreadyCamel"), "alreadyCamel");
        assert_eq!(to_camel_case("___"), "");
    }
}
