//! 不进入 provider context 的稳定展示事实。

use astrcode_core::event::{DurableEventPayload, StoredEvent};

/// 用于会话命名、但不进入 provider context 的展示状态。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SessionPresentation {
    pub first_user_message: Option<String>,
}

pub(crate) fn apply_event(event: &StoredEvent, presentation: &mut SessionPresentation) {
    match &event.payload {
        DurableEventPayload::UserMessage { text, .. } => {
            if presentation.first_user_message.is_none() {
                presentation.first_user_message = Some(text.clone());
            }
        },
        DurableEventPayload::SessionForked {
            first_user_message, ..
        } => {
            presentation.first_user_message = first_user_message.clone();
        },
        _ => {},
    }
}
