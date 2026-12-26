//! Transcript 前缀指纹：rewrite 乐观并发校验用的跨进程稳定哈希。

use std::io;

use serde::{
    Serialize, Serializer,
    ser::{SerializeMap, SerializeSeq},
};

use crate::llm::{LlmContent, LlmMessage, LlmRole};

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

    /// 追加段间分隔符 `0xff`，与 [`transcript_prefix_fingerprint`] 保持一致。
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

/// 覆盖结构化 system prompt（保留 stable/dynamic 边界）与将被替换的 transcript 前缀
/// （provider 视角消息）。
///
/// 指纹持久化在 `TranscriptRewritten` 事件里，由提交时的 projection 重算比较。
///
/// 跨版本不变式：工具参数的 JSON 对象按键排序，消息段取自派生序列化。
/// `LlmMessage` / `LlmContent` 的字段名与字段顺序直接决定哈希输入。
/// 改名、重排或新增非可省略字段会使新旧进程对同一前缀算出不同指纹，
/// 这类变更必须显式决策，不能当作普通重构。
///
/// 当前 `LlmContent` 只含 `String`/`bool`/`serde_json::Value`，序列化实际不会失败；
/// 但该不变量未被类型系统编码——未来新增字段（如裸 `f64`）可能引入 JSON 无法编码
/// 的值。因此返回 `Result`，把潜在失败交由调用方显式处理，而非在持久化路径上 panic。
pub fn transcript_prefix_fingerprint<M: std::borrow::Borrow<LlmMessage>>(
    system_prompt: &crate::event::RenderedSystemPrompt,
    messages: &[M],
) -> Result<String, serde_json::Error> {
    let mut hasher = Fnv1a64::new();
    hasher.update_str(&system_prompt.stable);
    hasher.finish_segment();
    hasher.update_str(&system_prompt.dynamic);
    hasher.finish_segment();
    for message in messages {
        let message = message.borrow();
        if message
            .content
            .iter()
            .any(|content| matches!(content, LlmContent::ToolCall { .. }))
        {
            serde_json::to_writer(&mut hasher, &CanonicalLlmMessage::new(message))?;
        } else {
            serde_json::to_writer(&mut hasher, message)?;
        }
        hasher.finish_segment();
    }
    Ok(hasher.finish_hex())
}

#[derive(Serialize)]
struct CanonicalLlmMessage<'a> {
    role: LlmRole,
    content: CanonicalContentSlice<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_content: Option<&'a str>,
}

impl<'a> CanonicalLlmMessage<'a> {
    fn new(message: &'a LlmMessage) -> Self {
        let LlmMessage {
            role,
            content,
            name,
            reasoning_content,
        } = message;
        Self {
            role: *role,
            content: CanonicalContentSlice(content),
            name: name.as_deref(),
            reasoning_content: reasoning_content.as_deref(),
        }
    }
}

struct CanonicalContentSlice<'a>(&'a [LlmContent]);

impl Serialize for CanonicalContentSlice<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut seq = serializer.serialize_seq(Some(self.0.len()))?;
        for item in self.0 {
            match item {
                LlmContent::ToolCall {
                    call_id,
                    provider_call_id,
                    name,
                    arguments,
                    raw_arguments,
                } => {
                    #[derive(Serialize)]
                    struct CanonicalToolCall<'a> {
                        #[serde(rename = "type")]
                        kind: &'static str,
                        call_id: &'a str,
                        #[serde(skip_serializing_if = "Option::is_none")]
                        provider_call_id: Option<&'a str>,
                        name: &'a str,
                        arguments: CanonicalJson<'a>,
                        #[serde(skip_serializing_if = "Option::is_none")]
                        raw_arguments: Option<&'a str>,
                    }
                    seq.serialize_element(&CanonicalToolCall {
                        kind: "tool_call",
                        call_id,
                        provider_call_id: provider_call_id.as_deref(),
                        name,
                        arguments: CanonicalJson(arguments),
                        raw_arguments: raw_arguments.as_deref(),
                    })?;
                },
                other => seq.serialize_element(other)?,
            }
        }
        seq.end()
    }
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
    fn fingerprint_is_stable_and_content_sensitive() {
        let prompt = RenderedSystemPrompt::new("stable", "dynamic");
        let messages = vec![LlmMessage::user("hello")];
        let first = transcript_prefix_fingerprint(&prompt, &messages).unwrap();
        assert_eq!(
            first,
            transcript_prefix_fingerprint(&prompt, &messages).unwrap()
        );
        // 区分 stable/dynamic 边界，避免与 combined_text 拼接碰撞。
        assert_ne!(
            first,
            transcript_prefix_fingerprint(
                &RenderedSystemPrompt::dynamic_only("stable\n\ndynamic"),
                &messages
            )
            .unwrap()
        );
        assert_ne!(
            first,
            transcript_prefix_fingerprint(&prompt, &[LlmMessage::user("changed")]).unwrap()
        );
    }

    #[test]
    fn fingerprint_matches_reference_fnv1a() {
        // 独立参考实现，锁定持久化格式：字段序或算法变动都必须显式决策。
        fn reference(parts: &[&str]) -> String {
            let mut hash = FNV1A64_OFFSET;
            for part in parts {
                for &byte in part.as_bytes() {
                    hash ^= u64::from(byte);
                    hash = hash.wrapping_mul(FNV1A64_PRIME);
                }
                hash ^= u64::from(SEGMENT_SEPARATOR);
                hash = hash.wrapping_mul(FNV1A64_PRIME);
            }
            format!("{hash:016x}")
        }

        let prompt = RenderedSystemPrompt::new("stable-sys", "dynamic-sys");
        let message = LlmMessage::user("hello");
        let serialized = serde_json::to_string(&message).unwrap();
        assert_eq!(
            transcript_prefix_fingerprint(&prompt, &[message]).unwrap(),
            reference(&["stable-sys", "dynamic-sys", &serialized])
        );
    }

    #[test]
    fn tool_arguments_preserve_fingerprint_independent_of_key_order() {
        let prompt = RenderedSystemPrompt::dynamic_only("system");
        let mut results = Vec::new();
        for arguments in [
            r#"{"z":2,"a":[{"d":4,"c":3}]}"#,
            r#"{"a":[{"c":3,"d":4}],"z":2}"#,
        ] {
            let message: LlmMessage = serde_json::from_str(&format!(
                r#"{{"role":"assistant","content":[{{"type":"tool_call","call_id":"call-1","name":"read","arguments":{arguments}}}]}}"#
            ))
            .unwrap();
            results.push(transcript_prefix_fingerprint(&prompt, &[message]).unwrap());
        }
        assert_eq!(results[0], results[1]);
    }

    #[test]
    fn fingerprint_inputs_are_locked_to_llm_message_serialization() {
        let prompt = RenderedSystemPrompt::dynamic_only("system");
        let message = LlmMessage::user("hello");
        assert_eq!(
            serde_json::to_string(&message).unwrap(),
            r#"{"role":"user","content":[{"type":"text","text":"hello"}]}"#
        );
        assert_eq!(
            transcript_prefix_fingerprint(&prompt, &[message]).unwrap(),
            transcript_prefix_fingerprint(&prompt, &[LlmMessage::user("hello")]).unwrap()
        );
    }
}
