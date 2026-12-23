//! Linux bubblewrap (`bwrap`) process sandbox launcher (Codex-style).
//!
//! The argument builder is compiled on all platforms so unit tests verify the mount ordering and
//! namespace flags regardless of host OS.

use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

#[cfg(target_os = "linux")]
use super::{OsSandboxBackendKind, OsSandboxProbe};
use super::{OsSandboxError, OsSandboxMode, OsSandboxNetwork, OsSandboxPolicy, SandboxCommandSpec};

fn resolve_existing_path(path: &Path) -> Option<PathBuf> {
    std::fs::canonicalize(path)
        .ok()
        .or_else(|| path.exists().then(|| path.to_path_buf()))
}

/// Build `bwrap` command-line arguments enforcing `policy` for `spec`.
///
/// Mount layering invariant:
/// 1. `--ro-bind / /` mounts the host filesystem read-only.
/// 2. `--dev /dev`, `--proc /proc`, and `--tmpfs /tmp` provide standard process sinks and a private
///    temporary directory isolated from host `/tmp`.
/// 3. In `WorkspaceWrite`, `working_dir` and `extra_writable_roots` are `--bind` mounted RW,
///    followed by `--ro-bind` overlays on existing `protected_readonly_subpaths` so `.git/hooks`,
///    `.git/config`, and `.astrcode` are read-only (`EROFS`) even inside the writable workspace. In
///    `ReadOnly`, any workspace/cwd strictly beneath `/tmp` is re-bound `--ro-bind` so `--chdir`
///    into `/tmp`-hosted workspaces remains readable despite the private `/tmp` tmpfs.
/// 4. Existing `denied_read_paths` are masked LAST with an empty tmpfs (dirs) or `/dev/null`
///    (files) so sensitive paths remain hidden even if `working_dir` is an ancestor (e.g. `$HOME`).
pub fn build_bwrap_args(
    policy: &OsSandboxPolicy,
    spec: &SandboxCommandSpec,
) -> Result<Vec<OsString>, OsSandboxError> {
    build_bwrap_args_with_resolver(policy, spec, |path| {
        let resolved = resolve_existing_path(path)?;
        Some((resolved.clone(), resolved.is_dir()))
    })
}

fn is_strict_child_of_tmp(path: &Path) -> bool {
    let tmp = Path::new("/tmp");
    path != tmp && path.starts_with(tmp)
}

fn build_bwrap_args_with_resolver(
    policy: &OsSandboxPolicy,
    spec: &SandboxCommandSpec,
    mut inspect: impl FnMut(&Path) -> Option<(PathBuf, bool)>,
) -> Result<Vec<OsString>, OsSandboxError> {
    let mut args: Vec<OsString> = vec![
        "--die-with-parent".into(),
        "--ro-bind".into(),
        "/".into(),
        "/".into(),
        "--dev".into(),
        "/dev".into(),
        "--proc".into(),
        "/proc".into(),
        "--tmpfs".into(),
        "/tmp".into(),
    ];

    if policy.network == OsSandboxNetwork::Disabled {
        args.push("--unshare-net".into());
    }

    let resolved_cwd = inspect(&spec.cwd)
        .map(|(resolved, _)| resolved)
        .unwrap_or_else(|| spec.cwd.clone());

    match policy.mode {
        OsSandboxMode::WorkspaceWrite => {
            let mut writable_roots = vec![policy.working_dir.clone()];
            writable_roots.extend(policy.extra_writable_roots.iter().cloned());
            for root in writable_roots {
                if let Some((resolved, _)) = inspect(&root) {
                    args.push("--bind".into());
                    args.push(resolved.as_os_str().to_os_string());
                    args.push(resolved.into_os_string());
                }
            }

            // Overlay protected subpaths as read-only AFTER the writable bind mount.
            for protected in &policy.protected_readonly_subpaths {
                if let Some((resolved, _)) = inspect(protected) {
                    args.push("--ro-bind".into());
                    args.push(resolved.as_os_str().to_os_string());
                    args.push(resolved.into_os_string());
                }
            }
        },
        OsSandboxMode::ReadOnly => {
            // `--tmpfs /tmp` hides host `/tmp`; re-expose `/tmp`-hosted workspaces read-only so
            // `--chdir` and reads succeed while writes still fail with `EROFS`.
            let mut ro_tmp_roots: Vec<PathBuf> = Vec::new();
            if let Some((resolved_ws, _)) = inspect(&policy.working_dir)
                && is_strict_child_of_tmp(&resolved_ws)
            {
                ro_tmp_roots.push(resolved_ws);
            }
            if is_strict_child_of_tmp(&resolved_cwd)
                && !ro_tmp_roots
                    .iter()
                    .any(|root| resolved_cwd.starts_with(root))
            {
                ro_tmp_roots.push(resolved_cwd.clone());
            }
            for root in ro_tmp_roots {
                args.push("--ro-bind".into());
                args.push(root.as_os_str().to_os_string());
                args.push(root.into_os_string());
            }
        },
    }

    // Mask denied read paths LAST so they remain hidden even if `working_dir` is an ancestor.
    for denied in &policy.denied_read_paths {
        if let Some((resolved, is_dir)) = inspect(denied) {
            if is_dir {
                args.push("--tmpfs".into());
                args.push(resolved.into_os_string());
            } else {
                args.push("--ro-bind".into());
                args.push("/dev/null".into());
                args.push(resolved.into_os_string());
            }
        }
    }

    args.push("--chdir".into());
    args.push(resolved_cwd.into_os_string());
    args.push("--".into());
    args.push(spec.program.clone());
    args.extend(spec.args.iter().cloned());
    Ok(args)
}

#[cfg(target_os = "linux")]
pub(super) fn find_bwrap() -> Option<PathBuf> {
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let candidate = dir.join("bwrap");
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let fallback = PathBuf::from("/usr/bin/bwrap");
    fallback.is_file().then_some(fallback)
}

#[cfg(target_os = "linux")]
pub(super) fn probe() -> OsSandboxProbe {
    match find_bwrap() {
        Some(path) => OsSandboxProbe {
            available: true,
            backend: Some(OsSandboxBackendKind::LinuxBubblewrap),
            enforces_filesystem_writes: true,
            enforces_protected_subpaths: true,
            enforces_network_isolation: true,
            detail: format!("Linux bubblewrap ({})", path.display()),
        },
        None => OsSandboxProbe {
            available: false,
            backend: None,
            enforces_filesystem_writes: false,
            enforces_protected_subpaths: false,
            enforces_network_isolation: false,
            detail: "bubblewrap (bwrap) not found in PATH or /usr/bin/bwrap".into(),
        },
    }
}

#[cfg(target_os = "linux")]
pub(super) fn build_invocation(
    policy: &OsSandboxPolicy,
    spec: &SandboxCommandSpec,
) -> Result<(OsString, Vec<OsString>), OsSandboxError> {
    let bwrap = find_bwrap().ok_or_else(|| {
        OsSandboxError::Unavailable(
            "bubblewrap (bwrap) not found in PATH; install bubblewrap to run confined Linux \
             processes"
                .into(),
        )
    })?;
    let args = build_bwrap_args(policy, spec)?;
    Ok((bwrap.into_os_string(), args))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bwrap_args_layer_writable_workspace_then_readonly_protected_subpaths() {
        let policy = OsSandboxPolicy {
            mode: OsSandboxMode::WorkspaceWrite,
            network: OsSandboxNetwork::Disabled,
            working_dir: PathBuf::from("/work/repo"),
            extra_writable_roots: Vec::new(),
            protected_readonly_subpaths: vec![PathBuf::from("/work/repo/.git/hooks")],
            denied_read_paths: vec![
                PathBuf::from("/home/dev/.ssh"),
                PathBuf::from("/home/dev/.netrc"),
            ],
        };
        let spec = SandboxCommandSpec {
            program: OsString::from("/bin/sh"),
            args: vec![OsString::from("-c"), OsString::from("echo hi")],
            cwd: PathBuf::from("/work/repo"),
            env: Vec::new(),
            stdin_piped: false,
        };

        let args = build_bwrap_args_with_resolver(&policy, &spec, |path| {
            let is_dir = path != Path::new("/home/dev/.netrc");
            Some((path.to_path_buf(), is_dir))
        })
        .expect("build bwrap args");
        let rendered: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();

        assert!(rendered.contains(&"--unshare-net".to_string()));
        let bind_ws = rendered
            .windows(3)
            .position(|w| w == ["--bind", "/work/repo", "/work/repo"])
            .expect("rw workspace bind");
        let ro_hooks = rendered
            .windows(3)
            .position(|w| {
                w == [
                    "--ro-bind",
                    "/work/repo/.git/hooks",
                    "/work/repo/.git/hooks",
                ]
            })
            .expect("ro hooks overlay");
        assert!(ro_hooks > bind_ws);
        assert!(
            rendered
                .windows(2)
                .any(|w| w == ["--tmpfs", "/home/dev/.ssh"])
        );
        assert!(
            rendered
                .windows(3)
                .any(|w| w == ["--ro-bind", "/dev/null", "/home/dev/.netrc"])
        );
    }

    #[test]
    fn bwrap_read_only_omits_writable_bind_and_unrestricted_omits_unshare_net() {
        let policy = OsSandboxPolicy {
            mode: OsSandboxMode::ReadOnly,
            network: OsSandboxNetwork::Unrestricted,
            working_dir: PathBuf::from("/work/repo"),
            extra_writable_roots: Vec::new(),
            protected_readonly_subpaths: Vec::new(),
            denied_read_paths: Vec::new(),
        };
        let spec = SandboxCommandSpec {
            program: OsString::from("/bin/echo"),
            args: vec![OsString::from("ok")],
            cwd: PathBuf::from("/work/repo"),
            env: Vec::new(),
            stdin_piped: false,
        };

        let args =
            build_bwrap_args_with_resolver(&policy, &spec, |p| Some((p.to_path_buf(), true)))
                .expect("build bwrap args");
        let rendered: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();

        assert!(!rendered.contains(&"--unshare-net".to_string()));
        assert!(!rendered.contains(&"--bind".to_string()));
    }

    #[test]
    fn bwrap_masks_denied_paths_after_workspace_bind_and_rebinds_tmp_workspace_in_readonly() {
        let home_ws_policy = OsSandboxPolicy {
            mode: OsSandboxMode::WorkspaceWrite,
            network: OsSandboxNetwork::Disabled,
            working_dir: PathBuf::from("/home/dev"),
            extra_writable_roots: Vec::new(),
            protected_readonly_subpaths: Vec::new(),
            denied_read_paths: vec![PathBuf::from("/home/dev/.ssh")],
        };
        let home_spec = SandboxCommandSpec {
            program: OsString::from("/bin/sh"),
            args: vec![OsString::from("-c"), OsString::from("ls")],
            cwd: PathBuf::from("/home/dev"),
            env: Vec::new(),
            stdin_piped: false,
        };
        let args = build_bwrap_args_with_resolver(&home_ws_policy, &home_spec, |p| {
            Some((p.to_path_buf(), true))
        })
        .expect("build args");
        let rendered: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let bind_home = rendered
            .windows(3)
            .position(|w| w == ["--bind", "/home/dev", "/home/dev"])
            .expect("bind home");
        let mask_ssh = rendered
            .windows(2)
            .position(|w| w == ["--tmpfs", "/home/dev/.ssh"])
            .expect("mask ssh");
        assert!(
            mask_ssh > bind_home,
            "denied_read_paths must overlay AFTER --bind working_dir so $HOME workspaces cannot \
             unmask ~/.ssh"
        );

        let tmp_ro_policy = OsSandboxPolicy {
            mode: OsSandboxMode::ReadOnly,
            network: OsSandboxNetwork::Disabled,
            working_dir: PathBuf::from("/tmp/project-ro"),
            extra_writable_roots: Vec::new(),
            protected_readonly_subpaths: Vec::new(),
            denied_read_paths: Vec::new(),
        };
        let tmp_spec = SandboxCommandSpec {
            program: OsString::from("/bin/cat"),
            args: vec![OsString::from("README.md")],
            cwd: PathBuf::from("/tmp/project-ro"),
            env: Vec::new(),
            stdin_piped: false,
        };
        let ro_args = build_bwrap_args_with_resolver(&tmp_ro_policy, &tmp_spec, |p| {
            Some((p.to_path_buf(), true))
        })
        .expect("build ro args");
        let ro_rendered: Vec<String> = ro_args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let tmpfs_tmp = ro_rendered
            .windows(2)
            .position(|w| w == ["--tmpfs", "/tmp"])
            .expect("private /tmp tmpfs");
        let ro_tmp_ws = ro_rendered
            .windows(3)
            .position(|w| w == ["--ro-bind", "/tmp/project-ro", "/tmp/project-ro"])
            .expect("ro-bind /tmp workspace");
        assert!(ro_tmp_ws > tmpfs_tmp);
        assert!(!ro_rendered.contains(&"--bind".to_string()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn real_bwrap_enforces_readonly_workspace_write_protected_subpaths_and_denied_reads() {
        use std::process::Command;

        let Some(bwrap) = find_bwrap() else {
            eprintln!("skipping real bwrap test: bwrap not installed");
            return;
        };
        let smoke = Command::new(&bwrap)
            .args(["--ro-bind", "/", "/", "--", "/bin/true"])
            .output();
        let Ok(smoke) = smoke else {
            eprintln!("skipping real bwrap test: failed to invoke bwrap");
            return;
        };
        if !smoke.status.success() {
            eprintln!(
                "skipping real bwrap test: unprivileged userns restricted: {}",
                String::from_utf8_lossy(&smoke.stderr)
            );
            return;
        }

        let ws = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let hooks_dir = ws.path().join(".git").join("hooks");
        let secret_dir = ws.path().join(".secret-dir");
        std::fs::create_dir_all(&hooks_dir).unwrap();
        std::fs::create_dir_all(&secret_dir).unwrap();
        std::fs::write(ws.path().join("existing.txt"), "hello").unwrap();
        std::fs::write(secret_dir.join("id_rsa"), "PRIVATE").unwrap();

        let run_bwrap = |policy: &OsSandboxPolicy, script: &str| {
            let spec = SandboxCommandSpec {
                program: OsString::from("/bin/sh"),
                args: vec![OsString::from("-c"), OsString::from(script)],
                cwd: ws.path().to_path_buf(),
                env: Vec::new(),
                stdin_piped: false,
            };
            let (prog, args) = build_invocation(policy, &spec).unwrap();
            Command::new(prog).args(args).output().unwrap()
        };

        // 1. ReadOnly blocks writes inside workspace (even under /tmp) while permitting reads.
        let ro_policy = OsSandboxPolicy {
            mode: OsSandboxMode::ReadOnly,
            network: OsSandboxNetwork::Disabled,
            working_dir: ws.path().to_path_buf(),
            extra_writable_roots: Vec::new(),
            protected_readonly_subpaths: Vec::new(),
            denied_read_paths: Vec::new(),
        };
        let ro_read = run_bwrap(&ro_policy, "cat existing.txt");
        assert!(ro_read.status.success());
        assert_eq!(String::from_utf8_lossy(&ro_read.stdout), "hello");

        let ro_write = run_bwrap(&ro_policy, "echo nope > blocked.txt");
        assert!(!ro_write.status.success());
        assert!(crate::sandbox::looks_like_sandbox_denial(
            &String::from_utf8_lossy(&ro_write.stderr),
            ro_write.status.code()
        ));
        assert!(!ws.path().join("blocked.txt").exists());

        // 2. WorkspaceWrite allows workspace writes, blocks outside & .git/hooks, and masks
        //    denied_read_paths even when nested inside working_dir.
        let ww_policy = OsSandboxPolicy {
            mode: OsSandboxMode::WorkspaceWrite,
            network: OsSandboxNetwork::Disabled,
            working_dir: ws.path().to_path_buf(),
            extra_writable_roots: Vec::new(),
            protected_readonly_subpaths: vec![hooks_dir.clone()],
            denied_read_paths: vec![secret_dir.clone()],
        };
        assert!(
            run_bwrap(&ww_policy, "echo ok > inside.txt")
                .status
                .success()
        );
        assert!(ws.path().join("inside.txt").exists());

        let outside_file = outside.path().join("escape.txt");
        let ww_outside = run_bwrap(
            &ww_policy,
            &format!("echo bad > '{}'", outside_file.display()),
        );
        assert!(!ww_outside.status.success());
        assert!(crate::sandbox::looks_like_sandbox_denial(
            &String::from_utf8_lossy(&ww_outside.stderr),
            ww_outside.status.code()
        ));
        assert!(!outside_file.exists());

        let hook_file = hooks_dir.join("pre-commit");
        let ww_hook = run_bwrap(
            &ww_policy,
            &format!("echo evil > '{}'", hook_file.display()),
        );
        assert!(!ww_hook.status.success());
        assert!(crate::sandbox::looks_like_sandbox_denial(
            &String::from_utf8_lossy(&ww_hook.stderr),
            ww_hook.status.code()
        ));
        assert!(!hook_file.exists());

        let secret_read = run_bwrap(
            &ww_policy,
            &format!("cat '{}'", secret_dir.join("id_rsa").display()),
        );
        assert!(!secret_read.status.success());
        assert!(secret_read.stdout.is_empty());
    }
}
