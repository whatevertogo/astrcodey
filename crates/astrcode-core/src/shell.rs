//! Cross-platform shell detection for extensions and tools.
//!
//! Automatically detects the current shell type (POSIX, PowerShell, CMD, WSL) from the running
//! environment, and also supports manual override via the `ASTRCODE_SHELL` environment variable.

use std::{env, path::Path, sync::OnceLock};

/// Shell family classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellFamily {
    /// POSIX-compatible shells: bash, zsh, sh, etc.
    Posix,
    /// PowerShell (Windows or cross-platform version)
    PowerShell,
    /// Windows command prompt (cmd.exe)
    Cmd,
    /// Windows Subsystem for Linux
    Wsl,
}

/// Resolved shell information.
#[derive(Debug, Clone)]
pub struct ShellInfo {
    /// Shell family classification
    pub family: ShellFamily,
    /// Shell display name
    pub name: String,
    /// Path to the shell executable
    pub path: String,
}

/// Resolve the shell currently in use.
///
/// Checks the `ASTRCODE_SHELL` environment variable first; if unset, auto-detects based on the
/// platform. The auto-detected result is cached, so detection runs only once per process.
pub fn resolve_shell() -> ShellInfo {
    // Allow override via the environment variable; ignore empty/whitespace-only values.
    if let Ok(override_shell) = env::var("ASTRCODE_SHELL") {
        let trimmed = override_shell.trim();
        if !trimmed.is_empty() {
            return classify_shell_override(trimmed);
        }
    }

    CACHED_SHELL.get_or_init(detect_shell).clone()
}

fn normalized_shell_stem(raw: &str) -> String {
    // On Unix, `Path::file_name` does not split on `\`, so also split on Windows separators
    // when classifying explicit override paths.
    let file_name = Path::new(raw)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(raw);
    let file_name = file_name.rsplit(['/', '\\']).next().unwrap_or(file_name);
    let lower = file_name.to_ascii_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_owned()
}

fn classify_shell_override(override_shell: &str) -> ShellInfo {
    let stem = normalized_shell_stem(override_shell);
    let has_explicit_path = override_shell.contains(['/', '\\']);
    let resolved_path = |default_bare: &str| {
        if has_explicit_path {
            override_shell.to_owned()
        } else {
            default_bare.to_owned()
        }
    };

    match stem.as_str() {
        "bash" | "zsh" | "sh" => ShellInfo {
            family: ShellFamily::Posix,
            name: stem,
            path: override_shell.to_owned(),
        },
        "pwsh" => {
            let explicit_exe = override_shell.len() >= 4
                && override_shell.as_bytes()[override_shell.len() - 4..]
                    .eq_ignore_ascii_case(b".exe");
            let bare_default = if cfg!(windows) || explicit_exe {
                "pwsh.exe"
            } else {
                "pwsh"
            };
            ShellInfo {
                family: ShellFamily::PowerShell,
                name: "pwsh".into(),
                path: resolved_path(bare_default),
            }
        },
        "powershell" => ShellInfo {
            family: ShellFamily::PowerShell,
            name: "powershell".into(),
            path: resolved_path("powershell.exe"),
        },
        "cmd" => ShellInfo {
            family: ShellFamily::Cmd,
            name: "cmd".into(),
            path: resolved_path("cmd.exe"),
        },
        "wsl" => ShellInfo {
            family: ShellFamily::Wsl,
            name: "wsl".into(),
            path: resolved_path("wsl.exe"),
        },
        _ => ShellInfo {
            family: ShellFamily::Posix,
            name: if stem.is_empty() {
                override_shell.to_owned()
            } else {
                stem
            },
            path: override_shell.to_owned(),
        },
    }
}

static CACHED_SHELL: OnceLock<ShellInfo> = OnceLock::new();

fn detect_shell() -> ShellInfo {
    if cfg!(windows) {
        detect_windows_shell()
    } else {
        detect_posix_shell()
    }
}

/// Detect the shell type on Windows.
///
/// Detection order: MSYS2 session → Git Bash → PowerShell 7 (pwsh) → Windows PowerShell 5.x.
/// Looks for an actually available shell via PATH and common install paths instead of relying on
/// `PSModulePath` (which exists on almost every Windows system and cannot distinguish shell
/// types).
fn detect_windows_shell() -> ShellInfo {
    // MSYS2 / MinGW / Git Bash terminal session
    if env::var("MSYSTEM").is_ok() {
        return ShellInfo {
            family: ShellFamily::Posix,
            name: "bash (MSYS2)".into(),
            path: "bash.exe".into(),
        };
    }

    // Git Bash — common in dev environments; prefer it when present
    if let Some(path) = find_git_bash() {
        return ShellInfo {
            family: ShellFamily::Posix,
            name: "bash (Git Bash)".into(),
            path,
        };
    }

    // PowerShell 7+ (pwsh) — supports &&, cross-platform
    if let Some(path) = find_pwsh() {
        return ShellInfo {
            family: ShellFamily::PowerShell,
            name: "pwsh".into(),
            path,
        };
    }

    // Windows PowerShell 5.x — always available on modern Windows
    ShellInfo {
        family: ShellFamily::PowerShell,
        name: "powershell".into(),
        path: "powershell.exe".into(),
    }
}

/// Find an executable in PATH.
fn find_in_path(name: &str) -> Option<String> {
    let path_var = env::var("PATH").ok()?;
    for dir in std::env::split_paths(&path_var) {
        let full = dir.join(name);
        if full.is_file() {
            return Some(full.to_string_lossy().into_owned());
        }
    }
    None
}

/// Find PowerShell 7+ (pwsh), searching PATH first and then the default install path.
fn find_pwsh() -> Option<String> {
    if let Some(p) = find_in_path("pwsh.exe") {
        return Some(p);
    }
    env::var("ProgramFiles").ok().and_then(|pf| {
        let p = Path::new(&pf).join("PowerShell").join("7").join("pwsh.exe");
        p.is_file().then(|| p.to_string_lossy().into_owned())
    })
}

/// Find Git Bash, checking install paths under ProgramFiles and LOCALAPPDATA.
fn find_git_bash() -> Option<String> {
    for var in &["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)"] {
        if let Ok(pf) = env::var(var) {
            let p = Path::new(&pf).join("Git").join("bin").join("bash.exe");
            if p.is_file() {
                return Some(p.to_string_lossy().into_owned());
            }
        }
    }
    if let Ok(local) = env::var("LOCALAPPDATA") {
        let p = Path::new(&local)
            .join("Programs")
            .join("Git")
            .join("bin")
            .join("bash.exe");
        if p.is_file() {
            return Some(p.to_string_lossy().into_owned());
        }
    }
    None
}

/// Detect the shell type on POSIX platforms.
///
/// Uses the `SHELL` environment variable's file name to determine whether it is zsh, bash, or
/// generic sh.
fn detect_posix_shell() -> ShellInfo {
    let shell_path = env::var("SHELL")
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "/bin/sh".into());
    let name = posix_shell_name(&shell_path);
    ShellInfo {
        family: ShellFamily::Posix,
        name: name.into(),
        path: shell_path,
    }
}

fn posix_shell_name(shell_path: &str) -> &'static str {
    let file_name = Path::new(shell_path)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    if file_name.eq_ignore_ascii_case("zsh") {
        "zsh"
    } else if file_name.eq_ignore_ascii_case("bash") {
        "bash"
    } else {
        "sh"
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, OnceLock};

    use super::*;

    #[test]
    fn test_resolve_shell_override() {
        let _guard = env_lock().lock().unwrap();
        // SAFETY: every test in this process that reads or writes this variable holds `env_lock`.
        unsafe { env::set_var("ASTRCODE_SHELL", "bash") };
        let shell = resolve_shell();
        assert_eq!(shell.family, ShellFamily::Posix);
        assert_eq!(shell.name, "bash");
        // SAFETY: every test in this process that reads or writes this variable holds `env_lock`.
        unsafe { env::remove_var("ASTRCODE_SHELL") };
    }

    #[test]
    fn test_resolve_shell_wsl_override() {
        let _guard = env_lock().lock().unwrap();
        for value in ["wsl", "WSL.EXE"] {
            // SAFETY: every test in this process that reads or writes this variable holds
            // `env_lock`.
            unsafe { env::set_var("ASTRCODE_SHELL", value) };
            let shell = resolve_shell();
            assert_eq!(shell.family, ShellFamily::Wsl);
            assert_eq!(shell.name, "wsl");
            assert_eq!(shell.path, "wsl.exe");
        }
        // SAFETY: every test in this process that reads or writes this variable holds `env_lock`.
        unsafe { env::remove_var("ASTRCODE_SHELL") };
    }

    #[test]
    fn test_resolve_shell_default() {
        let _guard = env_lock().lock().unwrap();
        let shell = resolve_shell();
        // Should always return valid shell information
        assert!(!shell.name.is_empty());
        assert!(!shell.path.is_empty());
    }

    #[test]
    fn test_resolve_shell_empty_and_whitespace_override_falls_back() {
        let _guard = env_lock().lock().unwrap();
        let previous = env::var_os("ASTRCODE_SHELL");
        // SAFETY: every test in this process that reads or writes this variable holds `env_lock`.
        unsafe { env::remove_var("ASTRCODE_SHELL") };
        let baseline = resolve_shell();
        for blank in ["", "   \t "] {
            // SAFETY: every test in this process that reads or writes this variable holds
            // `env_lock`.
            unsafe { env::set_var("ASTRCODE_SHELL", blank) };
            let shell = resolve_shell();
            assert_eq!(shell.family, baseline.family);
            assert_eq!(shell.name, baseline.name);
            assert_eq!(shell.path, baseline.path);
        }
        match previous {
            // SAFETY: every test in this process that reads or writes this variable holds
            // `env_lock`.
            Some(value) => unsafe { env::set_var("ASTRCODE_SHELL", value) },
            // SAFETY: every test in this process that reads or writes this variable holds
            // `env_lock`.
            None => unsafe { env::remove_var("ASTRCODE_SHELL") },
        }
    }

    #[test]
    fn test_classify_shell_override_handles_exe_suffixes_and_full_paths() {
        let pwsh_exe = classify_shell_override("pwsh.exe");
        assert_eq!(pwsh_exe.family, ShellFamily::PowerShell);
        assert_eq!(pwsh_exe.name, "pwsh");
        assert_eq!(pwsh_exe.path, "pwsh.exe");

        let ps_exe = classify_shell_override("PowerShell.EXE");
        assert_eq!(ps_exe.family, ShellFamily::PowerShell);
        assert_eq!(ps_exe.name, "powershell");
        assert_eq!(ps_exe.path, "powershell.exe");

        let cmd_exe = classify_shell_override("cmd.exe");
        assert_eq!(cmd_exe.family, ShellFamily::Cmd);
        assert_eq!(cmd_exe.name, "cmd");
        assert_eq!(cmd_exe.path, "cmd.exe");

        let full_pwsh = classify_shell_override(r"C:\Program Files\PowerShell\7\pwsh.exe");
        assert_eq!(full_pwsh.family, ShellFamily::PowerShell);
        assert_eq!(full_pwsh.name, "pwsh");
        assert_eq!(full_pwsh.path, r"C:\Program Files\PowerShell\7\pwsh.exe");

        let full_zsh = classify_shell_override("/usr/local/bin/zsh");
        assert_eq!(full_zsh.family, ShellFamily::Posix);
        assert_eq!(full_zsh.name, "zsh");
        assert_eq!(full_zsh.path, "/usr/local/bin/zsh");
    }

    #[test]
    fn test_posix_shell_name_uses_file_name_only() {
        assert_eq!(posix_shell_name("/bin/zsh"), "zsh");
        assert_eq!(posix_shell_name("/usr/bin/bash"), "bash");
        assert_eq!(posix_shell_name("/Users/bashir/bin/sh"), "sh");
        assert_eq!(posix_shell_name("/opt/zsh-tools/bin/dash"), "sh");
    }

    fn env_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }
}
