//! 将 read 工具的内联图片 JSON 映射为各 provider 的线缆格式。
//!
//! read 工具结果在 session 中仍以 JSON 字符串存储；仅在送模边界借用序列化为图片块，
//! 避免为多 MB 图片和工具输出先分配 `serde_json::Value` 树或整段 `data:` URL 字符串。

use std::borrow::Cow;

use astrcode_core::tool::read_image::ReadToolInlinePayload;
use serde::{Serialize, Serializer};

/// 流式序列化 `data:<media_type>;base64,<data>`，不额外分配拼接字符串。
pub(crate) struct DataUri<'a> {
    pub(crate) media_type: &'a str,
    pub(crate) base64: &'a str,
}

impl Serialize for DataUri<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&format_args!(
            "data:{};base64,{}",
            self.media_type, self.base64
        ))
    }
}

/// 流式序列化 `[unhydrated blob: <blob_id>]` 占位文本。
pub(crate) struct UnhydratedBlobText<'a>(pub(crate) &'a str);

impl Serialize for UnhydratedBlobText<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&format_args!("[unhydrated blob: {}]", self.0))
    }
}

#[derive(Serialize)]
pub(crate) struct AnthropicImageSource<'a> {
    #[serde(rename = "type")]
    pub(crate) kind: &'static str,
    pub(crate) data: Cow<'a, str>,
    pub(crate) media_type: Cow<'a, str>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum AnthropicToolResultBlock<'a> {
    Text { text: &'a str },
    Image { source: AnthropicImageSource<'a> },
    ToolReference { tool_name: &'a str },
}

/// Anthropic `tool_result.content`：纯文本直接序列化为字符串，图片或携带 `tool_reference`
/// 时序列化为块数组。
#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum AnthropicToolResultContent<'a> {
    Text(&'a str),
    Blocks(Vec<AnthropicToolResultBlock<'a>>),
}

pub(crate) fn anthropic_tool_result_content<'a>(
    content: &'a str,
    tool_references: &[&'a str],
) -> AnthropicToolResultContent<'a> {
    let parsed_image = ReadToolInlinePayload::parse_image_borrowed(content);
    if tool_references.is_empty() {
        return match parsed_image {
            Some((base64, media_type)) => {
                AnthropicToolResultContent::Blocks(vec![AnthropicToolResultBlock::Image {
                    source: AnthropicImageSource {
                        kind: "base64",
                        data: base64,
                        media_type,
                    },
                }])
            },
            None => AnthropicToolResultContent::Text(content),
        };
    }

    let mut blocks = Vec::with_capacity(tool_references.len() + 1);
    if let Some((base64, media_type)) = parsed_image {
        blocks.push(AnthropicToolResultBlock::Image {
            source: AnthropicImageSource {
                kind: "base64",
                data: base64,
                media_type,
            },
        });
    } else if !content.is_empty() {
        blocks.push(AnthropicToolResultBlock::Text { text: content });
    }
    for &tool_name in tool_references {
        blocks.push(AnthropicToolResultBlock::ToolReference { tool_name });
    }
    AnthropicToolResultContent::Blocks(blocks)
}

#[derive(Serialize)]
#[serde(tag = "type")]
enum OpenAiResponsesImagePart<'a> {
    #[serde(rename = "input_text")]
    InputText { text: &'static str },
    #[serde(rename = "input_image")]
    InputImage { image_url: DataUri<'a> },
}

/// OpenAI Responses `function_call_output.output`（支持 input_text + input_image 数组）。
pub(crate) enum OpenAiResponsesToolResultOutput<'a> {
    Text(&'a str),
    Image {
        base64: Cow<'a, str>,
        media_type: Cow<'a, str>,
    },
}

impl Serialize for OpenAiResponsesToolResultOutput<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Text(text) => serializer.serialize_str(text),
            Self::Image { base64, media_type } => {
                let parts = [
                    OpenAiResponsesImagePart::InputText {
                        text: "Read image file.",
                    },
                    OpenAiResponsesImagePart::InputImage {
                        image_url: DataUri { media_type, base64 },
                    },
                ];
                parts.serialize(serializer)
            },
        }
    }
}

pub(crate) fn openai_responses_tool_result_output(
    content: &str,
) -> OpenAiResponsesToolResultOutput<'_> {
    match ReadToolInlinePayload::parse_image_borrowed(content) {
        Some((base64, media_type)) => OpenAiResponsesToolResultOutput::Image { base64, media_type },
        None => OpenAiResponsesToolResultOutput::Text(content),
    }
}

#[derive(Serialize)]
struct OpenAiChatImageUrl<'a> {
    url: DataUri<'a>,
}

#[derive(Serialize)]
#[serde(tag = "type")]
enum OpenAiChatImagePart<'a> {
    #[serde(rename = "text")]
    Text { text: &'static str },
    #[serde(rename = "image_url")]
    ImageUrl { image_url: OpenAiChatImageUrl<'a> },
}

/// OpenAI Chat Completions `role: tool` 的 content（支持 text + image_url 数组）。
pub(crate) enum OpenAiChatToolResultContent<'a> {
    Text(&'a str),
    Image {
        base64: Cow<'a, str>,
        media_type: Cow<'a, str>,
    },
}

impl Serialize for OpenAiChatToolResultContent<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Text(text) => serializer.serialize_str(text),
            Self::Image { base64, media_type } => {
                let parts = [
                    OpenAiChatImagePart::Text {
                        text: "Read image file.",
                    },
                    OpenAiChatImagePart::ImageUrl {
                        image_url: OpenAiChatImageUrl {
                            url: DataUri { media_type, base64 },
                        },
                    },
                ];
                parts.serialize(serializer)
            },
        }
    }
}

pub(crate) fn openai_chat_tool_result_content(content: &str) -> OpenAiChatToolResultContent<'_> {
    match ReadToolInlinePayload::parse_image_borrowed(content) {
        Some((base64, media_type)) => OpenAiChatToolResultContent::Image { base64, media_type },
        None => OpenAiChatToolResultContent::Text(content),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_image_json() -> String {
        ReadToolInlinePayload::image("image/png", "aGVsbG8=")
            .to_content_string()
            .expect("serialize sample image")
    }

    #[test]
    fn anthropic_content_uses_image_block() {
        let raw = sample_image_json();
        let content = serde_json::to_value(anthropic_tool_result_content(&raw, &[])).unwrap();
        let blocks = content.as_array().expect("array");
        assert_eq!(blocks[0]["type"], "image");
        assert_eq!(blocks[0]["source"]["type"], "base64");
    }

    #[test]
    fn openai_content_uses_image_url() {
        let raw = sample_image_json();
        let content = serde_json::to_value(openai_chat_tool_result_content(&raw)).unwrap();
        let parts = content.as_array().expect("array");
        assert!(parts.iter().any(|p| p["type"] == "image_url"));
    }

    #[test]
    fn responses_output_uses_input_image() {
        let raw = sample_image_json();
        let output = serde_json::to_value(openai_responses_tool_result_output(&raw)).unwrap();
        let parts = output.as_array().expect("array");
        assert!(parts.iter().any(|p| p["type"] == "input_image"));
    }

    #[test]
    fn responses_output_keeps_plain_text() {
        let output =
            serde_json::to_value(openai_responses_tool_result_output("line 1\nline 2")).unwrap();
        assert_eq!(output, serde_json::json!("line 1\nline 2"));
    }
}
