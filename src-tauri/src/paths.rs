use std::path::PathBuf;

pub fn instance_lock_path() -> PathBuf {
    astrcode_infra::astrcode_dir().join("desktop.lock")
}

pub fn instance_info_path() -> PathBuf {
    astrcode_infra::astrcode_dir().join("desktop-instance.json")
}
