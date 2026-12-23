//! 工具调用的资源规划与执行租约。
//!
//! 工具负责把最终参数解释成 [`ToolPlan`]；session 基于 plan 做权限决策并签发
//! [`ResourceLease`]；真正的 Host 操作必须再次用 lease 校验实际访问。这里仅定义
//! 领域原语，不包含审批、锁或 Host 实现。

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::sandbox::SandboxPolicy;

/// 文件操作类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileOperation {
    Read,
    Search,
    Write,
    ReadWrite,
}

/// 非文件 Host 能力的最小资源域。
///
/// 这些值只表示本次调用获准接触的能力族。更细的请求约束仍由对应 Host DTO 与
/// capability policy 校验；文件访问则由 [`ResourceAccess::File`] 精确到路径。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostResource {
    Process,
    ToolResultArtifact,
    Session,
    Model,
    Network,
    ExtensionHttp,
    ExtensionService,
    Storage,
}

/// 单次工具调用声明的资源访问。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourceAccess {
    File {
        operation: FileOperation,
        path: String,
        recursive: bool,
    },
    Host(HostResource),
    /// 不经过 Host、因而无法由 lease 细分或强制执行的外部副作用。
    Opaque,
}

impl ResourceAccess {
    pub fn read_file(path: impl AsRef<Path>) -> Self {
        Self::File {
            operation: FileOperation::Read,
            path: path_to_access_string(path.as_ref()),
            recursive: false,
        }
    }

    pub fn search_file(path: impl AsRef<Path>, recursive: bool) -> Self {
        Self::File {
            operation: FileOperation::Search,
            path: path_to_access_string(path.as_ref()),
            recursive,
        }
    }

    pub fn write_file(path: impl AsRef<Path>) -> Self {
        Self::File {
            operation: FileOperation::Write,
            path: path_to_access_string(path.as_ref()),
            recursive: false,
        }
    }

    pub fn read_write_file(path: impl AsRef<Path>) -> Self {
        Self::File {
            operation: FileOperation::ReadWrite,
            path: path_to_access_string(path.as_ref()),
            recursive: false,
        }
    }

    pub const fn host(resource: HostResource) -> Self {
        Self::Host(resource)
    }
}

/// 工具对最终参数的纯资源规划结果。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ToolPlan {
    resources: Vec<ResourceAccess>,
}

impl ToolPlan {
    pub fn new(resources: impl IntoIterator<Item = ResourceAccess>) -> Self {
        Self {
            resources: resources.into_iter().collect(),
        }
    }

    pub fn opaque() -> Self {
        Self::new([ResourceAccess::Opaque])
    }

    pub fn host(resource: HostResource) -> Self {
        Self::new([ResourceAccess::host(resource)])
    }

    pub fn resources(&self) -> &[ResourceAccess] {
        &self.resources
    }
}

/// Host 为一次已经通过权限决策的工具调用签发的不可变资源租约。
///
/// lease 不可由 Extension 作者构造；它随工具调用上下文传到 HostRouter，并在调用结束时
/// 一并释放。当前类型只编码授权集合，资源互斥调度仍由 session 的执行模式负责。
#[derive(Debug, Clone)]
pub struct ResourceLease {
    resources: Arc<[ResourceAccess]>,
    sandbox: Arc<SandboxPolicy>,
}

impl ResourceLease {
    pub fn from_plan(plan: &ToolPlan) -> Self {
        Self::with_sandbox(plan, SandboxPolicy::full_access(PathBuf::new()))
    }

    pub fn with_sandbox(plan: &ToolPlan, sandbox: SandboxPolicy) -> Self {
        Self {
            resources: Arc::from(plan.resources()),
            sandbox: Arc::new(sandbox),
        }
    }

    pub fn resources(&self) -> &[ResourceAccess] {
        &self.resources
    }

    pub fn sandbox(&self) -> &SandboxPolicy {
        &self.sandbox
    }

    pub fn permits(&self, required: &ResourceAccess) -> bool {
        self.resources
            .iter()
            .any(|granted| resource_covers(granted, required))
    }
}

fn resource_covers(granted: &ResourceAccess, required: &ResourceAccess) -> bool {
    match (granted, required) {
        (ResourceAccess::Opaque, ResourceAccess::Opaque) => true,
        (ResourceAccess::Host(granted), ResourceAccess::Host(required)) => granted == required,
        (
            ResourceAccess::File {
                operation: granted_operation,
                path: granted_path,
                recursive,
            },
            ResourceAccess::File {
                operation: required_operation,
                path: required_path,
                recursive: required_recursive,
            },
        ) => {
            file_operation_covers(*granted_operation, *required_operation)
                && path_covers(granted_path, *recursive, required_path, *required_recursive)
        },
        _ => false,
    }
}

fn file_operation_covers(granted: FileOperation, required: FileOperation) -> bool {
    match (granted, required) {
        (
            FileOperation::ReadWrite,
            FileOperation::Read | FileOperation::Write | FileOperation::ReadWrite,
        ) => true,
        _ => granted == required,
    }
}

fn path_covers(
    granted: &str,
    granted_recursive: bool,
    required: &str,
    required_recursive: bool,
) -> bool {
    let granted = path_to_access_string(Path::new(granted));
    if granted.is_empty() {
        return false;
    }
    let required = path_to_access_string(Path::new(required));
    if granted == required {
        return granted_recursive || !required_recursive;
    }
    // On Unix `std::path::Path` collapses a leading `//` into a single `RootDir`,
    // which would otherwise let UNC paths (`//server/share/...`) match POSIX paths
    // (`/server/share/...`).
    if granted.starts_with("//") != required.starts_with("//") {
        return false;
    }
    granted_recursive && Path::new(&required).starts_with(Path::new(&granted))
}

fn path_to_access_string(path: &Path) -> String {
    let raw_input = path.to_string_lossy();
    // Preserve UNC (`\\server\share` / `//server/share`) across repeated normalization:
    // on Unix `normalize_lexical_path` collapses a leading `//` into a single `RootDir`.
    let is_unc = raw_input.starts_with(r"\\")
        || (raw_input.starts_with("//") && !raw_input.starts_with("///"));
    let normalized = crate::hostpaths::normalize_lexical_path(path);
    let raw = normalized.display().to_string().replace('\\', "/");
    let (prefix, rest) = if is_unc {
        ("//", raw.trim_start_matches('/'))
    } else if let Some(stripped) = raw.strip_prefix("//") {
        ("//", stripped)
    } else {
        ("", raw.as_str())
    };
    let mut path = String::with_capacity(raw.len());
    path.push_str(prefix);
    let mut prev_slash = !prefix.is_empty();
    for ch in rest.chars() {
        if ch == '/' {
            if !prev_slash {
                path.push('/');
            }
            prev_slash = true;
        } else {
            path.push(ch);
            prev_slash = false;
        }
    }
    if cfg!(windows) {
        path.make_ascii_lowercase();
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resource_lease_enforces_domain_operation_and_recursive_path_boundaries() {
        let lease = ResourceLease::from_plan(&ToolPlan::new([
            ResourceAccess::search_file("/workspace/src", true),
            ResourceAccess::read_write_file("/workspace/Cargo.toml"),
            ResourceAccess::host(HostResource::Process),
            ResourceAccess::host(HostResource::ToolResultArtifact),
        ]));

        let cases = [
            (
                ResourceAccess::search_file("/workspace/src/lib.rs", false),
                true,
            ),
            (ResourceAccess::search_file("/workspace/src", true), true),
            (ResourceAccess::search_file("/workspace/tests", true), false),
            (ResourceAccess::read_file("/workspace/Cargo.toml"), true),
            (ResourceAccess::write_file("/workspace/Cargo.toml"), true),
            (
                ResourceAccess::search_file("/workspace/Cargo.toml", false),
                false,
            ),
            (ResourceAccess::write_file("/workspace/src/lib.rs"), false),
            (ResourceAccess::host(HostResource::Process), true),
            (ResourceAccess::host(HostResource::ToolResultArtifact), true),
            (ResourceAccess::host(HostResource::Network), false),
        ];

        for (required, expected) in cases {
            assert_eq!(lease.permits(&required), expected, "{required:?}");
        }

        let non_recursive =
            ResourceLease::from_plan(&ToolPlan::new([ResourceAccess::search_file(
                "/workspace/src",
                false,
            )]));
        assert!(!non_recursive.permits(&ResourceAccess::search_file("/workspace/src", true)));
        assert!(
            !non_recursive.permits(&ResourceAccess::search_file("/workspace/src/lib.rs", false,))
        );

        // Direct `ResourceAccess::File` literals with raw separators still normalize identically.
        let raw_lease = ResourceLease::from_plan(&ToolPlan::new([ResourceAccess::File {
            operation: FileOperation::ReadWrite,
            path: "/workspace//nested/./dir".into(),
            recursive: true,
        }]));
        assert!(raw_lease.permits(&ResourceAccess::read_file(
            "/workspace/nested/dir/probe.txt"
        )));
    }

    #[test]
    fn path_normalization_preserves_parent_dir_and_unc_and_rejects_empty_grants() {
        assert_eq!(path_to_access_string(Path::new("../secret")), "../secret");
        let secret_lease =
            ResourceLease::from_plan(&ToolPlan::new([ResourceAccess::read_file("secret")]));
        assert!(!secret_lease.permits(&ResourceAccess::read_file("../secret")));

        let unc = path_to_access_string(Path::new(r"\\server\share\dir"));
        assert_eq!(unc, "//server/share/dir");
        assert_eq!(path_to_access_string(Path::new(&unc)), "//server/share/dir");
        let unc_lease = ResourceLease::from_plan(&ToolPlan::new([ResourceAccess::search_file(
            r"\\server\share\dir",
            true,
        )]));
        assert!(unc_lease.permits(&ResourceAccess::search_file(
            r"\\server\share\dir\file.txt",
            false,
        )));
        assert!(!unc_lease.permits(&ResourceAccess::search_file(
            "/server/share/dir/file.txt",
            false,
        )));
        let root_lease =
            ResourceLease::from_plan(&ToolPlan::new([ResourceAccess::search_file("/", true)]));
        assert!(!root_lease.permits(&ResourceAccess::search_file(r"\\server\share\dir", false,)));

        let dot_lease =
            ResourceLease::from_plan(&ToolPlan::new([ResourceAccess::search_file(".", true)]));
        assert!(!dot_lease.permits(&ResourceAccess::search_file("/etc/passwd", false)));
        assert!(!dot_lease.permits(&ResourceAccess::search_file("../outside", false)));
    }
}
