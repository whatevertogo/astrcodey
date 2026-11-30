use std::path::PathBuf;

pub fn astrcode_home() -> PathBuf {
    astrcode_paths::astrcode_dir()
}

pub fn instance_lock_path() -> PathBuf {
    astrcode_home().join("desktop.lock")
}

pub fn instance_info_path() -> PathBuf {
    astrcode_home().join("desktop-instance.json")
}
