//! 沙箱策略模型与路径/网络边界判定。
//!
//! 定义跨 crate 共享的纯策略类型（[`SandboxMode`]、[`NetworkPolicy`]、[`EscalationPolicy`]、
//! [`SandboxSection`]、[`SandboxSettings`]、[`SandboxPolicy`]），不包含具体 OS 进程拉起或
//! HostRouter 路由逻辑。OS 级进程隔离原语见 `astrcode_infra::sandbox`，Host 边界强制执行见
//! `astrcode_extensions::host_router`。

use std::{
    fmt,
    path::{Path, PathBuf},
};

use astrcode_infra::sandbox::{OsSandboxMode, OsSandboxNetwork, OsSandboxPolicy};
pub use astrcode_infra::sandbox::{
    looks_like_network_sandbox_denial, looks_like_sandbox_denial, probe_os_sandbox,
};
use serde::{Deserialize, Serialize};

use crate::{
    config::defaults::{astrcode_dir, user_home_dir},
    hostpaths::{is_path_within, normalize_lexical_path},
};

/// 沙箱拒绝消息统一前缀（用于 HostRouter 与 session 交互式提权检测对齐）。
pub const SANDBOX_DENIED_PREFIX: &str = "[SANDBOX_DENIED]";

/// `WorkspaceWrite` 模式下默认禁止写入的工作区敏感子路径。
///
/// 即使工具获准写入当前工作区，仍必须阻止改写 git hooks / config 或 `.astrcode` 托管目录，
/// 防止通过钩子注入或配置篡改逃逸沙箱。
pub const DEFAULT_PROTECTED_SUBPATHS: &[&str] = &[".git/hooks", ".git/config", ".astrcode"];

/// 默认禁止读取的宿主机敏感路径模板（与 [`default_denied_read_paths`] 语义一致，供配置展示复用）。
pub const DEFAULT_DENIED_READ_PATH_SPECS: &[&str] = &[
    "~/.ssh",
    "~/.aws",
    "~/.gnupg",
    "~/.kube",
    "~/.astrcode/config.toml",
];

/// 默认在非 `FullAccess` 模式下禁止工具读取的宿主机敏感路径。
pub fn default_denied_read_paths() -> Vec<PathBuf> {
    let home = user_home_dir();
    vec![
        home.join(".ssh"),
        home.join(".aws"),
        home.join(".gnupg"),
        home.join(".kube"),
        astrcode_dir().join("config.toml"),
    ]
}

/// 沙箱文件系统隔离级别。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxMode {
    /// 只读模式：拒绝一切文件系统写入（包括工作区内）。
    ReadOnly,
    /// 工作区可写模式：仅允许写入当前工作区、显式 `writable_roots` 与沙箱临时目录，
    /// 同时保护 `.git/hooks`、`.git/config`、`.astrcode` 不被改写。
    WorkspaceWrite,
    /// 完全访问模式（默认）：不启用沙箱隔离，保留原有人工进程审批；需通过 `[sandbox]` 配置或
    /// `/sandbox mode workspace_write` 显式开启隔离。
    #[default]
    FullAccess,
}

impl SandboxMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::WorkspaceWrite => "workspace_write",
            Self::FullAccess => "full_access",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "read_only" | "read-only" | "readonly" => Some(Self::ReadOnly),
            "workspace_write" | "workspace-write" => Some(Self::WorkspaceWrite),
            "full_access" | "full-access" | "danger-full-access" => Some(Self::FullAccess),
            _ => None,
        }
    }
}

impl fmt::Display for SandboxMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 沙箱网络访问策略。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkPolicy {
    /// 禁止工具发起出站网络请求（默认）。
    #[default]
    Disabled,
    /// 允许工具发起出站网络请求。
    Unrestricted,
}

impl NetworkPolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Unrestricted => "unrestricted",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "disabled" | "off" | "none" => Some(Self::Disabled),
            "unrestricted" | "enabled" | "allow" => Some(Self::Unrestricted),
            _ => None,
        }
    }
}

impl fmt::Display for NetworkPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 沙箱受阻时的提权交互策略。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EscalationPolicy {
    /// 永不提权：直接向模型返回沙箱拒绝原因。
    Never,
    /// 仅当命令在沙箱内因权限受阻失败后才允许请求提权。
    OnFailure,
    /// 允许工具显式申请提权（默认，配合交互式确认）。
    #[default]
    OnRequest,
}

impl EscalationPolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Never => "never",
            Self::OnFailure => "on_failure",
            Self::OnRequest => "on_request",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "never" => Some(Self::Never),
            "on_failure" | "on-failure" => Some(Self::OnFailure),
            "on_request" | "on-request" => Some(Self::OnRequest),
            _ => None,
        }
    }
}

impl fmt::Display for EscalationPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `config.toml` 中 `[sandbox]` 原始配置段。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SandboxSection {
    /// 默认沙箱隔离级别。
    pub mode: Option<SandboxMode>,
    /// 默认网络策略。
    pub network: Option<NetworkPolicy>,
    /// 默认提权策略。
    pub escalation: Option<EscalationPolicy>,
    /// 除工作区外额外允许写入的目录列表（支持 `~` 展开）。
    pub writable_roots: Option<Vec<String>>,
    /// 相对于工作区根的写保护子路径列表（未设置时使用 [`DEFAULT_PROTECTED_SUBPATHS`]）。
    pub protected_subpaths: Option<Vec<String>>,
    /// 禁止读取的宿主机敏感路径列表（未设置时使用 [`default_denied_read_paths`]）。
    pub denied_read_paths: Option<Vec<String>>,
    /// 当宿主机缺少 OS 沙箱后端时是否严格失败关闭（默认 `true`）。
    pub fail_closed: Option<bool>,
}

/// 已解析的全局沙箱配置（进入 [`crate::config::EffectiveConfig`]）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxSettings {
    pub mode: SandboxMode,
    pub network: NetworkPolicy,
    pub escalation: EscalationPolicy,
    pub writable_roots: Vec<PathBuf>,
    pub protected_subpaths: Vec<String>,
    pub denied_read_paths: Vec<PathBuf>,
    pub fail_closed: bool,
}

impl Default for SandboxSettings {
    fn default() -> Self {
        Self {
            mode: SandboxMode::default(),
            network: NetworkPolicy::default(),
            escalation: EscalationPolicy::default(),
            writable_roots: Vec::new(),
            protected_subpaths: DEFAULT_PROTECTED_SUBPATHS
                .iter()
                .map(|s| (*s).to_owned())
                .collect(),
            denied_read_paths: default_denied_read_paths(),
            fail_closed: true,
        }
    }
}

/// 会话级动态沙箱覆写（由宿主控制面或授权扩展通过 `astrcode.sandbox.set_policy` 设置）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SandboxPolicyOverride {
    pub mode: Option<SandboxMode>,
    pub network: Option<NetworkPolicy>,
    pub escalation: Option<EscalationPolicy>,
    pub extra_writable_roots: Vec<PathBuf>,
}

/// 沙箱拒绝原因（供 HostRouter 转为 `WireErrorCode::SandboxDenied` 与模型可读反馈）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SandboxDenial {
    #[error("write blocked in read_only sandbox mode: {}", path.display())]
    ReadOnlyMode { path: PathBuf },
    #[error(
        "write outside sandbox writable roots: {} (working_dir: {})",
        path.display(),
        working_dir.display()
    )]
    OutsideWritableRoots { path: PathBuf, working_dir: PathBuf },
    #[error(
        "write to protected subpath blocked by sandbox: {} (protected: {})",
        path.display(),
        protected_root.display()
    )]
    ProtectedSubpath {
        path: PathBuf,
        protected_root: PathBuf,
    },
    #[error(
        "access to sensitive path blocked by sandbox: {} (protected: {})",
        path.display(),
        protected_root.display()
    )]
    DeniedReadPath {
        path: PathBuf,
        protected_root: PathBuf,
    },
    #[error("network access blocked by sandbox (network=disabled)")]
    NetworkDisabled,
}

impl SandboxDenial {
    /// 格式化给模型阅读的结构化错误信息，明确指出原因和合法边界。
    pub fn format_llm_error(&self) -> String {
        match self {
            Self::ReadOnlyMode { path } => format!(
                "{SANDBOX_DENIED_PREFIX} Current session sandbox mode is `read_only`; cannot \
                 write `{}`.",
                path.display()
            ),
            Self::OutsideWritableRoots { path, working_dir } => format!(
                "{SANDBOX_DENIED_PREFIX} Path `{}` is outside the writable workspace `{}`.",
                path.display(),
                working_dir.display()
            ),
            Self::ProtectedSubpath {
                path,
                protected_root,
            } => format!(
                "{SANDBOX_DENIED_PREFIX} Path `{}` is inside protected read-only subpath `{}`.",
                path.display(),
                protected_root.display()
            ),
            Self::DeniedReadPath {
                path,
                protected_root,
            } => format!(
                "{SANDBOX_DENIED_PREFIX} Path `{}` is inside denied sensitive path `{}`.",
                path.display(),
                protected_root.display()
            ),
            Self::NetworkDisabled => format!(
                "{SANDBOX_DENIED_PREFIX} Outbound network access is disabled by the current \
                 session sandbox policy."
            ),
        }
    }
}

/// 单次工具调用生效的不可变沙箱策略，随 [`crate::tool::ResourceLease`] 传入 HostRouter。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxPolicy {
    pub mode: SandboxMode,
    pub network: NetworkPolicy,
    pub escalation: EscalationPolicy,
    pub working_dir: PathBuf,
    pub extra_writable_roots: Vec<PathBuf>,
    pub protected_readonly_subpaths: Vec<PathBuf>,
    pub denied_read_paths: Vec<PathBuf>,
    pub fail_closed: bool,
}

impl SandboxPolicy {
    /// 构造非隔离策略（用于 `FullAccess` 模式及不绑定沙箱的测试调用）。
    pub fn full_access(working_dir: impl Into<PathBuf>) -> Self {
        Self {
            mode: SandboxMode::FullAccess,
            network: NetworkPolicy::Unrestricted,
            escalation: EscalationPolicy::Never,
            working_dir: working_dir.into(),
            extra_writable_roots: Vec::new(),
            protected_readonly_subpaths: Vec::new(),
            denied_read_paths: Vec::new(),
            fail_closed: false,
        }
    }

    /// 合并全局 [`SandboxSettings`]、会话 `working_dir` 与可选会话级 [`SandboxPolicyOverride`]。
    pub fn resolve(
        settings: &SandboxSettings,
        working_dir: impl Into<PathBuf>,
        override_: Option<&SandboxPolicyOverride>,
    ) -> Self {
        let working_dir = normalize_lexical_path(&working_dir.into());
        let mode = override_.and_then(|o| o.mode).unwrap_or(settings.mode);
        let network = override_
            .and_then(|o| o.network)
            .unwrap_or(settings.network);
        let escalation = override_
            .and_then(|o| o.escalation)
            .unwrap_or(settings.escalation);

        let mut extra_writable_roots: Vec<PathBuf> = settings
            .writable_roots
            .iter()
            .map(|p| normalize_lexical_path(p))
            .collect();
        if let Some(ov) = override_ {
            for root in &ov.extra_writable_roots {
                let norm = normalize_lexical_path(root);
                if !extra_writable_roots.contains(&norm) {
                    extra_writable_roots.push(norm);
                }
            }
        }

        let protected_readonly_subpaths = settings
            .protected_subpaths
            .iter()
            .filter_map(|sub| {
                let rel = Path::new(sub);
                crate::hostpaths::validate_relative_path_components(rel)
                    .ok()
                    .map(|()| normalize_lexical_path(&working_dir.join(rel)))
            })
            .collect();

        let denied_read_paths = settings
            .denied_read_paths
            .iter()
            .map(|p| normalize_lexical_path(p))
            .collect();

        Self {
            mode,
            network,
            escalation,
            working_dir,
            extra_writable_roots,
            protected_readonly_subpaths,
            denied_read_paths,
            fail_closed: settings.fail_closed,
        }
    }

    pub const fn is_confined(&self) -> bool {
        !matches!(self.mode, SandboxMode::FullAccess)
    }

    /// 返回保持当前文件系统隔离边界不变、仅放开本次调用出站网络的策略副本（最小权限网络提权）。
    pub fn with_unrestricted_network(&self) -> Self {
        let mut next = self.clone();
        next.network = NetworkPolicy::Unrestricted;
        next
    }

    /// 当前策略在宿主机上是否对子进程强制生效（`ReadOnly` / `WorkspaceWrite` 且要么
    /// `fail_closed = true` 要么宿主机具备可用 OS 沙箱后端）。
    ///
    /// 为 `true` 时，子进程边界由内核沙箱兜底，无需每次 `shell` 命令前手动弹窗；为 `false`
    /// 时（如 `FullAccess` 或 `fail_closed = false` 且无后端），保留人工进程审批。
    pub fn enforces_process_sandbox(&self) -> bool {
        self.is_confined() && (self.fail_closed || probe_os_sandbox().available)
    }

    /// 计算当前策略的确定性 64 位指纹，用于把持久 shell 句柄绑定到启动时的沙箱边界。
    pub fn fingerprint(&self) -> u64 {
        const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
        const FNV_PRIME: u64 = 0x0100_0000_01b3;

        fn feed(hash: &mut u64, bytes: &[u8]) {
            for &b in bytes {
                *hash ^= u64::from(b);
                *hash = hash.wrapping_mul(FNV_PRIME);
            }
            *hash ^= 0xff;
            *hash = hash.wrapping_mul(FNV_PRIME);
        }

        fn feed_paths(hash: &mut u64, paths: &[PathBuf]) {
            let mut normalized: Vec<String> = paths
                .iter()
                .map(|p| {
                    let s = normalize_lexical_path(p)
                        .to_string_lossy()
                        .replace('\\', "/");
                    if cfg!(windows) {
                        s.to_ascii_lowercase()
                    } else {
                        s
                    }
                })
                .collect();
            normalized.sort();
            normalized.dedup();
            for item in normalized {
                feed(hash, item.as_bytes());
            }
            feed(hash, b"--");
        }

        let mut h = FNV_OFFSET;
        feed(&mut h, self.mode.as_str().as_bytes());
        feed(&mut h, self.network.as_str().as_bytes());
        feed(&mut h, if self.fail_closed { b"1" } else { b"0" });
        feed_paths(&mut h, std::slice::from_ref(&self.working_dir));
        feed_paths(&mut h, &self.extra_writable_roots);
        feed_paths(&mut h, &self.protected_readonly_subpaths);
        feed_paths(&mut h, &self.denied_read_paths);
        h
    }

    /// 校验路径读取是否被沙箱允许。
    pub fn check_read(&self, candidate: &Path) -> Result<(), SandboxDenial> {
        if self.mode == SandboxMode::FullAccess {
            return Ok(());
        }
        for denied in &self.denied_read_paths {
            if is_path_within(candidate, denied) {
                return Err(SandboxDenial::DeniedReadPath {
                    path: candidate.to_path_buf(),
                    protected_root: denied.clone(),
                });
            }
        }
        Ok(())
    }

    /// 校验路径写入/删除是否被沙箱允许。
    pub fn check_write(&self, candidate: &Path) -> Result<(), SandboxDenial> {
        match self.mode {
            SandboxMode::FullAccess => Ok(()),
            SandboxMode::ReadOnly => Err(SandboxDenial::ReadOnlyMode {
                path: candidate.to_path_buf(),
            }),
            SandboxMode::WorkspaceWrite => {
                for protected in &self.protected_readonly_subpaths {
                    if is_path_within(candidate, protected) {
                        return Err(SandboxDenial::ProtectedSubpath {
                            path: candidate.to_path_buf(),
                            protected_root: protected.clone(),
                        });
                    }
                }
                for denied in &self.denied_read_paths {
                    if is_path_within(candidate, denied) {
                        return Err(SandboxDenial::DeniedReadPath {
                            path: candidate.to_path_buf(),
                            protected_root: denied.clone(),
                        });
                    }
                }
                if is_path_within(candidate, &self.working_dir)
                    || self
                        .extra_writable_roots
                        .iter()
                        .any(|root| is_path_within(candidate, root))
                {
                    Ok(())
                } else {
                    Err(SandboxDenial::OutsideWritableRoots {
                        path: candidate.to_path_buf(),
                        working_dir: self.working_dir.clone(),
                    })
                }
            },
        }
    }

    /// 校验出站网络访问是否被沙箱允许。
    pub fn check_network(&self) -> Result<(), SandboxDenial> {
        if self.mode == SandboxMode::FullAccess || self.network == NetworkPolicy::Unrestricted {
            Ok(())
        } else {
            Err(SandboxDenial::NetworkDisabled)
        }
    }

    /// 映射为 `astrcode_infra::sandbox::OsSandboxPolicy`。`FullAccess` 返回 `None`。
    pub fn to_os_policy(&self) -> Option<OsSandboxPolicy> {
        let mode = match self.mode {
            SandboxMode::ReadOnly => OsSandboxMode::ReadOnly,
            SandboxMode::WorkspaceWrite => OsSandboxMode::WorkspaceWrite,
            SandboxMode::FullAccess => return None,
        };
        let network = match self.network {
            NetworkPolicy::Disabled => OsSandboxNetwork::Disabled,
            NetworkPolicy::Unrestricted => OsSandboxNetwork::Unrestricted,
        };
        Some(OsSandboxPolicy {
            mode,
            network,
            working_dir: self.working_dir.clone(),
            extra_writable_roots: self.extra_writable_roots.clone(),
            protected_readonly_subpaths: self.protected_readonly_subpaths.clone(),
            denied_read_paths: self.denied_read_paths.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn workspace_write_allows_workspace_and_blocks_outside_protected_and_sensitive() {
        let ws = tempdir().unwrap();
        let outside = tempdir().unwrap();
        let denied_dir = tempdir().unwrap();
        assert_eq!(SandboxSettings::default().mode, SandboxMode::FullAccess);
        let settings = SandboxSettings {
            mode: SandboxMode::WorkspaceWrite,
            denied_read_paths: vec![denied_dir.path().to_path_buf()],
            ..SandboxSettings::default()
        };

        let policy = SandboxPolicy::resolve(&settings, ws.path(), None);
        assert!(policy.is_confined());
        assert!(policy.check_write(&ws.path().join("src/main.rs")).is_ok());
        assert!(matches!(
            policy.check_write(&outside.path().join("escape.txt")),
            Err(SandboxDenial::OutsideWritableRoots { .. })
        ));
        assert!(matches!(
            policy.check_write(&ws.path().join(".git/hooks/pre-commit")),
            Err(SandboxDenial::ProtectedSubpath { .. })
        ));
        assert!(matches!(
            policy.check_write(&ws.path().join(".astrcode/config.toml")),
            Err(SandboxDenial::ProtectedSubpath { .. })
        ));
        assert!(matches!(
            policy.check_read(&denied_dir.path().join("id_rsa")),
            Err(SandboxDenial::DeniedReadPath { .. })
        ));
        assert!(matches!(
            policy.check_network(),
            Err(SandboxDenial::NetworkDisabled)
        ));
    }

    #[test]
    fn read_only_blocks_all_writes_and_full_access_allows_all() {
        let ws = tempdir().unwrap();
        let ro_settings = SandboxSettings {
            mode: SandboxMode::ReadOnly,
            ..SandboxSettings::default()
        };
        let ro = SandboxPolicy::resolve(&ro_settings, ws.path(), None);
        assert!(matches!(
            ro.check_write(&ws.path().join("a.txt")),
            Err(SandboxDenial::ReadOnlyMode { .. })
        ));
        assert!(ro.to_os_policy().is_some());

        let full = SandboxPolicy::full_access(ws.path());
        assert!(!full.is_confined());
        assert!(full.to_os_policy().is_none());
        assert!(full.check_write(&ws.path().join(".git/hooks/x")).is_ok());
        assert!(full.check_network().is_ok());
    }

    #[test]
    fn fingerprint_changes_when_mode_network_or_roots_change() {
        let ws = tempdir().unwrap();
        let extra = tempdir().unwrap();
        let settings = SandboxSettings {
            mode: SandboxMode::WorkspaceWrite,
            ..SandboxSettings::default()
        };
        let base = SandboxPolicy::resolve(&settings, ws.path(), None);

        let with_net = SandboxPolicy::resolve(
            &settings,
            ws.path(),
            Some(&SandboxPolicyOverride {
                network: Some(NetworkPolicy::Unrestricted),
                ..Default::default()
            }),
        );
        let with_extra = SandboxPolicy::resolve(
            &settings,
            ws.path(),
            Some(&SandboxPolicyOverride {
                extra_writable_roots: vec![extra.path().to_path_buf()],
                ..Default::default()
            }),
        );
        let read_only = SandboxPolicy::resolve(
            &settings,
            ws.path(),
            Some(&SandboxPolicyOverride {
                mode: Some(SandboxMode::ReadOnly),
                ..Default::default()
            }),
        );

        assert_ne!(base.fingerprint(), with_net.fingerprint());
        assert_ne!(base.fingerprint(), with_extra.fingerprint());
        assert_ne!(base.fingerprint(), read_only.fingerprint());
        assert_eq!(
            base.fingerprint(),
            SandboxPolicy::resolve(&settings, ws.path(), None).fingerprint()
        );
    }
}
