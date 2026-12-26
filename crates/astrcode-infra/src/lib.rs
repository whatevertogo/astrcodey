//! Process-level infrastructure primitives shared across entrypoints and core crates.
//!
//! Keeps directory discovery (`paths`) free of domain dependencies while providing
//! optional process logging initialization (`log`) behind the `log` Cargo feature.

#[cfg(feature = "daemon")]
pub mod daemon;
pub mod fs;
#[cfg(feature = "log")]
pub mod log;
pub mod paths;
pub mod sandbox;

#[cfg(target_os = "macos")]
pub use paths::trusted_tmp_launch_path;
pub use paths::{astrcode_dir, extension_data_dir, user_home_dir};

/// Appends a UTF-16 argument escaped per Windows `CommandLineToArgvW` rules.
#[cfg(all(windows, any(feature = "daemon", feature = "sandbox")))]
pub(crate) fn append_windows_escaped_arg(out: &mut Vec<u16>, units: &[u16]) {
    let needs_quotes = units.is_empty()
        || units
            .iter()
            .any(|&u| u == b' ' as u16 || u == b'\t' as u16 || u == b'"' as u16);
    if !needs_quotes {
        out.extend_from_slice(units);
        return;
    }
    out.push(b'"' as u16);
    let mut backslashes = 0usize;
    for &u in units {
        if u == b'\\' as u16 {
            backslashes += 1;
        } else if u == b'"' as u16 {
            for _ in 0..(backslashes * 2 + 1) {
                out.push(b'\\' as u16);
            }
            out.push(b'"' as u16);
            backslashes = 0;
        } else {
            for _ in 0..backslashes {
                out.push(b'\\' as u16);
            }
            out.push(u);
            backslashes = 0;
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push(b'\\' as u16);
    }
    out.push(b'"' as u16);
}

/// Encode raw bytes as a lowercase hexadecimal string without intermediate formatting allocations.
pub fn encode_lower_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::encode_lower_hex;

    #[test]
    fn encodes_bytes_as_lowercase_hex() {
        assert_eq!(encode_lower_hex(b""), "");
        assert_eq!(encode_lower_hex(&[0x00, 0x0f, 0xa5, 0xff]), "000fa5ff");
    }
}
