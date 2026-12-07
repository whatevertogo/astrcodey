use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

fn main() {
    let manifest_dir = match std::env::var_os("CARGO_MANIFEST_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => return emit_version(None, false),
    };

    if let Some(git_dir) = locate_git_dir(&manifest_dir) {
        emit_git_rerun_hints(&git_dir);
    } else {
        println!("cargo:rerun-if-changed=build.rs");
    }

    let git_sha = run_git(&manifest_dir, &["rev-parse", "--short=8", "HEAD"]);
    let is_dirty = git_sha.is_some()
        && run_git(
            &manifest_dir,
            &["status", "--porcelain", "--untracked-files=no"],
        )
        .is_some_and(|out| !out.is_empty());

    emit_version(git_sha.as_deref(), is_dirty);
}

fn emit_version(git_sha: Option<&str>, is_dirty: bool) {
    let pkg_version = std::env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_string());
    let display = match git_sha {
        Some(sha) if is_dirty => format!("{pkg_version} ({sha}-dirty)"),
        Some(sha) => format!("{pkg_version} ({sha})"),
        None => pkg_version,
    };
    let target = std::env::var("TARGET").unwrap_or_else(|_| "unknown".to_string());

    println!("cargo:rustc-env=ASTRCODE_VERSION_DISPLAY={display}");
    println!("cargo:rustc-env=ASTRCODE_BUILD_TARGET={target}");
}

fn run_git(cwd: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    Some(text.trim().to_string())
}

fn locate_git_dir(start: &Path) -> Option<PathBuf> {
    for ancestor in start.ancestors() {
        let dot_git = ancestor.join(".git");
        if dot_git.is_dir() {
            return Some(dot_git);
        }
        if dot_git.is_file() {
            let content = fs::read_to_string(&dot_git).ok()?;
            let gitdir = content.trim().strip_prefix("gitdir:")?.trim();
            let resolved = Path::new(gitdir);
            return Some(if resolved.is_absolute() {
                resolved.to_path_buf()
            } else {
                ancestor.join(resolved)
            });
        }
    }
    None
}

fn emit_git_rerun_hints(git_dir: &Path) {
    let head_path = git_dir.join("HEAD");
    if !head_path.is_file() {
        println!("cargo:rerun-if-changed=build.rs");
        return;
    }

    println!("cargo:rerun-if-changed={}", head_path.display());
    if let Ok(head) = fs::read_to_string(&head_path)
        && let Some(ref_name) = head.trim().strip_prefix("ref:").map(str::trim)
    {
        let ref_path = git_dir.join(ref_name);
        if ref_path.is_file() {
            println!("cargo:rerun-if-changed={}", ref_path.display());
        } else {
            let packed = git_dir.join("packed-refs");
            if packed.is_file() {
                println!("cargo:rerun-if-changed={}", packed.display());
            }
        }
    }
}
