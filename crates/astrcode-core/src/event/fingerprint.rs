//! 跨进程稳定的流式哈希与规范化 JSON 序列化原语。

use std::io;

use serde::{
    Serialize, Serializer,
    ser::{SerializeMap, SerializeSeq},
};

const FNV1A64_OFFSET: u64 = 0xcbf29ce484222325;
const FNV1A64_PRIME: u64 = 0x100000001b3;
/// 段间分隔符，防止字段边界处的拼接歧义。
const SEGMENT_SEPARATOR: u8 = 0xff;

/// 跨进程、跨构建稳定的流式 FNV-1a（64 位）哈希器。
///
/// 实现 `io::Write`，供 `serde_json::to_writer` 直接流式写入，避免构造临时 `String`。
#[derive(Debug, Clone)]
pub struct Fnv1a64 {
    hash: u64,
}

impl Default for Fnv1a64 {
    fn default() -> Self {
        Self::new()
    }
}

impl Fnv1a64 {
    pub const fn new() -> Self {
        Self {
            hash: FNV1A64_OFFSET,
        }
    }

    pub fn update(&mut self, bytes: &[u8]) {
        self.hash = fnv1a_update(self.hash, bytes);
    }

    pub fn update_str(&mut self, value: &str) {
        self.update(value.as_bytes());
    }

    /// 追加段间分隔符 `0xff`，防止相邻字段拼接产生哈希碰撞。
    pub fn finish_segment(&mut self) {
        self.update(&[SEGMENT_SEPARATOR]);
    }

    pub const fn finish(&self) -> u64 {
        self.hash
    }

    pub fn finish_hex(&self) -> String {
        format!("{:016x}", self.hash)
    }
}

impl io::Write for Fnv1a64 {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.update(buf);
        Ok(buf.len())
    }

    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        self.update(buf);
        Ok(())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// 按对象键字典序稳定序列化 `serde_json::Value`（零拷贝借用，不受 `preserve_order` 影响）。
pub struct CanonicalJson<'a>(pub &'a serde_json::Value);

impl Serialize for CanonicalJson<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            serde_json::Value::Array(items) => {
                let mut seq = serializer.serialize_seq(Some(items.len()))?;
                for item in items {
                    seq.serialize_element(&CanonicalJson(item))?;
                }
                seq.end()
            },
            serde_json::Value::Object(map) => {
                let mut out = serializer.serialize_map(Some(map.len()))?;
                if map.len() <= 1 || map.keys().is_sorted() {
                    for (key, value) in map {
                        out.serialize_entry(key.as_str(), &CanonicalJson(value))?;
                    }
                    return out.end();
                }
                if map.len() <= 8 {
                    let mut stack = [("", &serde_json::Value::Null); 8];
                    for (slot, (key, value)) in stack.iter_mut().zip(map.iter()) {
                        *slot = (key.as_str(), value);
                    }
                    let slice = &mut stack[..map.len()];
                    slice.sort_unstable_by_key(|(k, _)| *k);
                    for &(key, value) in slice.iter() {
                        out.serialize_entry(key, &CanonicalJson(value))?;
                    }
                    return out.end();
                }
                let mut entries: Vec<(&str, &serde_json::Value)> =
                    map.iter().map(|(k, v)| (k.as_str(), v)).collect();
                entries.sort_unstable_by_key(|(k, _)| *k);
                for (key, value) in entries {
                    out.serialize_entry(key, &CanonicalJson(value))?;
                }
                out.end()
            },
            primitive => primitive.serialize(serializer),
        }
    }
}

/// 结构化 system prompt 的持久化指纹（分别覆盖 stable 与 dynamic 段，保留边界语义）。
pub fn rendered_system_prompt_fingerprint(prompt: &crate::event::RenderedSystemPrompt) -> String {
    let mut hasher = Fnv1a64::new();
    hasher.update_str(&prompt.stable);
    hasher.finish_segment();
    hasher.update_str(&prompt.dynamic);
    hasher.finish_hex()
}

fn fnv1a_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV1A64_PRIME);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::RenderedSystemPrompt;

    #[test]
    fn rendered_system_prompt_fingerprint_distinguishes_tier_boundary() {
        let split = RenderedSystemPrompt::new("A", "B");
        let dynamic_only = RenderedSystemPrompt::dynamic_only("A\n\nB");
        assert_ne!(split.fingerprint(), dynamic_only.fingerprint());
        assert_eq!(
            split.fingerprint(),
            RenderedSystemPrompt::new("A", "B").fingerprint()
        );
    }

    #[test]
    fn canonical_json_serializes_object_keys_in_sorted_order() {
        let a: serde_json::Value = serde_json::from_str(r#"{"z":2,"a":[{"d":4,"c":3}]}"#).unwrap();
        let b: serde_json::Value = serde_json::from_str(r#"{"a":[{"c":3,"d":4}],"z":2}"#).unwrap();
        assert_eq!(
            serde_json::to_string(&CanonicalJson(&a)).unwrap(),
            serde_json::to_string(&CanonicalJson(&b)).unwrap()
        );
    }
}
