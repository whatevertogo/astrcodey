//! macOS Seatbelt (`sandbox-exec`) SBPL policy compiler (Codex-style).
//!
//! The SBPL compiler is platform-independent so unit tests verify the generated policy on every
//! OS; only process invocation probing is macOS-gated.

#[cfg(target_os = "macos")]
use std::ffi::OsString;
use std::path::{Path, PathBuf};

#[cfg(target_os = "macos")]
use super::{
    OsSandboxBackendKind, OsSandboxProbe, SandboxCommandSpec, SandboxTempDir,
    UnixConfinedInvocation,
};
use super::{OsSandboxError, OsSandboxMode, OsSandboxNetwork, OsSandboxPolicy};

#[cfg(target_os = "macos")]
pub(crate) const SEATBELT_EXECUTABLE: &str = "/usr/bin/sandbox-exec";

/// Escape a path for inclusion inside an SBPL double-quoted string literal.
fn sbpl_escape(path: &Path) -> Result<String, OsSandboxError> {
    let raw = path.to_str().ok_or_else(|| {
        OsSandboxError::InvalidPolicy(format!("non-UTF-8 path in Seatbelt policy: {path:?}"))
    })?;
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' | '\r' | '\0' => {
                return Err(OsSandboxError::InvalidPolicy(format!(
                    "control character in Seatbelt path: {raw:?}"
                )));
            },
            other => out.push(other),
        }
    }
    Ok(out)
}

fn push_unique_paths(target: &mut Vec<PathBuf>, path: &Path) {
    if !path.as_os_str().is_empty() && !target.iter().any(|existing| existing == path) {
        target.push(path.to_path_buf());
    }
    // On macOS `/var`, `/tmp`, `/etc` symlink to `/private/...`; emit canonical form alongside
    // the logical path so Seatbelt subpath rules match regardless of symlink resolution.
    if let Ok(canon) = std::fs::canonicalize(path)
        && !target.iter().any(|existing| existing == &canon)
    {
        target.push(canon);
    }
}

/// Compile an [`OsSandboxPolicy`] into a Seatbelt SBPL profile string.
///
/// Seatbelt evaluates rules with last-match-wins precedence:
/// 1. `(deny default)` establishes a fail-closed baseline.
/// 2. Baseline read access and process/IPC operations required by CLI toolchains are allowed.
/// 3. `denied_read_paths` are explicitly denied *after* `(allow file-read*)`.
/// 4. In `WorkspaceWrite`, writable roots are allowed, followed by explicit `(deny file-write*)`
///    for `protected_readonly_subpaths` so `.git/hooks`, `.git/config`, and `.astrcode` stay
///    immutable even inside a writable workspace.
pub fn render_seatbelt_profile(
    policy: &OsSandboxPolicy,
    temp_roots: &[PathBuf],
) -> Result<String, OsSandboxError> {
    let mut profile = String::from(
        "(version 1)\n(deny default)\n(allow process-exec)\n(allow process-fork)\n(allow signal \
         (target self))\n(allow sysctl-read)\n(allow mach-lookup)\n(allow ipc-posix-shm)\n(allow \
         file-read*)\n(allow file-write* (literal \"/dev/null\") (literal \"/dev/zero\") (literal \
         \"/dev/tty\") (literal \"/dev/dtracehelper\"))\n",
    );

    if policy.network == OsSandboxNetwork::Unrestricted {
        profile
            .push_str("(allow network-outbound)\n(allow network-inbound)\n(allow system-socket)\n");
    }

    let mut denied_reads = Vec::new();
    for path in &policy.denied_read_paths {
        push_unique_paths(&mut denied_reads, path);
    }
    for path in &denied_reads {
        let escaped = sbpl_escape(path)?;
        profile.push_str(&format!(
            "(deny file-read* (subpath \"{escaped}\") (literal \"{escaped}\"))\n"
        ));
    }

    if policy.mode == OsSandboxMode::WorkspaceWrite {
        let mut writable = Vec::new();
        push_unique_paths(&mut writable, &policy.working_dir);
        for extra in &policy.extra_writable_roots {
            push_unique_paths(&mut writable, extra);
        }
        for tmp in temp_roots {
            push_unique_paths(&mut writable, tmp);
        }
        for path in &writable {
            let escaped = sbpl_escape(path)?;
            profile.push_str(&format!(
                "(allow file-write* (subpath \"{escaped}\") (literal \"{escaped}\"))\n"
            ));
        }

        // Protected subpaths and denied sensitive paths are emitted AFTER writable roots so
        // last-match-wins blocks writes even when a denied path (e.g. `~/.ssh`) lives under a
        // writable root (e.g. `$HOME`).
        let mut write_denied = Vec::new();
        for path in &policy.protected_readonly_subpaths {
            push_unique_paths(&mut write_denied, path);
        }
        for path in &policy.denied_read_paths {
            push_unique_paths(&mut write_denied, path);
        }
        for path in &write_denied {
            let escaped = sbpl_escape(path)?;
            profile.push_str(&format!(
                "(deny file-write* (subpath \"{escaped}\") (literal \"{escaped}\"))\n"
            ));
        }
    }

    Ok(profile)
}

#[cfg(target_os = "macos")]
pub(super) fn probe() -> OsSandboxProbe {
    let available = Path::new(SEATBELT_EXECUTABLE).is_file();
    OsSandboxProbe {
        available,
        backend: available.then_some(OsSandboxBackendKind::MacOsSeatbelt),
        enforces_filesystem_writes: available,
        enforces_protected_subpaths: available,
        enforces_denied_reads: available,
        enforces_network_isolation: available,
        detail: if available {
            format!("macOS Seatbelt ({SEATBELT_EXECUTABLE})")
        } else {
            format!("{SEATBELT_EXECUTABLE} not found")
        },
    }
}

#[cfg(target_os = "macos")]
pub(super) fn build_invocation(
    policy: &OsSandboxPolicy,
    spec: &SandboxCommandSpec,
) -> Result<UnixConfinedInvocation, OsSandboxError> {
    if !Path::new(SEATBELT_EXECUTABLE).is_file() {
        return Err(OsSandboxError::Unavailable(format!(
            "{SEATBELT_EXECUTABLE} is missing"
        )));
    }
    // Never grant ambient `TMPDIR` as a writable root (launching with `TMPDIR=$HOME` would open
    // the entire home directory). Allocate a private `0o700` temp directory under `/tmp` and
    // point the child's `TMPDIR` exclusively to it.
    let (temp_dir, temp_roots, env_overrides) = if policy.mode == OsSandboxMode::WorkspaceWrite {
        let dir = SandboxTempDir::create_under(Path::new("/tmp"))?;
        let effective_tmp =
            std::fs::canonicalize(dir.path()).unwrap_or_else(|_| dir.path().to_path_buf());
        let roots = vec![dir.path().to_path_buf()];
        let overrides = vec![(OsString::from("TMPDIR"), effective_tmp.into_os_string())];
        (Some(dir), roots, overrides)
    } else {
        (None, Vec::new(), Vec::new())
    };
    let profile = render_seatbelt_profile(policy, &temp_roots)?;
    let mut args = Vec::with_capacity(spec.args.len() + 4);
    args.push(OsString::from("-p"));
    args.push(OsString::from(profile));
    args.push(OsString::from("--"));
    args.push(spec.program.clone());
    args.extend(spec.args.iter().cloned());
    Ok(UnixConfinedInvocation {
        program: OsString::from(SEATBELT_EXECUTABLE),
        args,
        env_overrides,
        temp_dir,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seatbelt_profile_enforces_last_match_wins_and_network_policy() {
        let policy = OsSandboxPolicy {
            mode: OsSandboxMode::WorkspaceWrite,
            network: OsSandboxNetwork::Disabled,
            working_dir: PathBuf::from("/work/repo"),
            extra_writable_roots: vec![PathBuf::from("/work/cache")],
            protected_readonly_subpaths: vec![
                PathBuf::from("/work/repo/.git/hooks"),
                PathBuf::from("/work/repo/.astrcode"),
            ],
            denied_read_paths: vec![PathBuf::from("/Users/dev/.ssh")],
        };

        let profile =
            render_seatbelt_profile(&policy, &[PathBuf::from("/tmp")]).expect("render profile");
        assert!(profile.contains("(deny default)"));
        assert!(!profile.contains("(allow network-outbound)"));
        let allow_ws = profile
            .find("(allow file-write* (subpath \"/work/repo\")")
            .expect("workspace allow rule");
        let deny_hooks = profile
            .find("(deny file-write* (subpath \"/work/repo/.git/hooks\")")
            .expect("protected hooks deny rule");
        assert!(
            deny_hooks > allow_ws,
            "protected subpath deny must follow workspace allow for Seatbelt last-match-wins"
        );
        let allow_read = profile.find("(allow file-read*)").expect("read baseline");
        let deny_ssh = profile
            .find("(deny file-read* (subpath \"/Users/dev/.ssh\")")
            .expect("ssh deny rule");
        assert!(deny_ssh > allow_read);
        let deny_ssh_write = profile
            .find("(deny file-write* (subpath \"/Users/dev/.ssh\")")
            .expect("ssh write-deny rule");
        assert!(
            deny_ssh_write > allow_ws,
            "denied sensitive path write-deny must follow workspace allow for Seatbelt \
             last-match-wins"
        );
    }

    #[test]
    fn seatbelt_read_only_omits_workspace_writes_and_allows_network_when_enabled() {
        let policy = OsSandboxPolicy {
            mode: OsSandboxMode::ReadOnly,
            network: OsSandboxNetwork::Unrestricted,
            working_dir: PathBuf::from("/work/repo"),
            extra_writable_roots: Vec::new(),
            protected_readonly_subpaths: Vec::new(),
            denied_read_paths: Vec::new(),
        };

        let profile = render_seatbelt_profile(&policy, &[]).expect("render profile");
        assert!(!profile.contains("/work/repo"));
        assert!(profile.contains("(allow network-outbound)"));
    }
}
