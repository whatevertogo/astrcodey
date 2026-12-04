//! Transcript data types: Message, MessageBody, ScrollbackEntry.

use crate::tui::render::RenderSpec;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MessageRole {
    User,
    Assistant,
    Tool,
    System,
    Error,
}

#[derive(Debug, Clone)]
pub(crate) struct MessageBody {
    plain: String,
    render: Option<RenderSpec>,
}

impl MessageBody {
    pub(crate) fn text(text: String) -> Self {
        Self {
            plain: text,
            render: None,
        }
    }

    pub(crate) fn render(spec: RenderSpec, fallback: String) -> Self {
        let plain = if fallback.is_empty() {
            spec.plain_text_fallback()
        } else {
            fallback
        };
        Self {
            plain,
            render: Some(spec),
        }
    }

    pub(crate) fn plain_text(&self) -> &str {
        &self.plain
    }

    pub(crate) fn render_spec(&self) -> Option<&RenderSpec> {
        self.render.as_ref()
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Message {
    pub(crate) role: MessageRole,
    pub(crate) label: String,
    pub(crate) body: MessageBody,
    pub(crate) is_streaming: bool,
}

#[derive(Debug, Clone)]
pub(crate) enum ScrollbackEntry {
    Message(Box<Message>),
    StreamHeader,
    StreamText { role: MessageRole, text: String },
    AssistantStreamHeader,
    AssistantStreamText { text: String },
    BlankLine,
}
