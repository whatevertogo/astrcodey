//! 会话事件信封。

use std::ops::Deref;

use jiff::Timestamp;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Error as _};

use super::{
    ContextTokenAnchor,
    payload::{CustomEventData, DurableEventPayload, LiveEventPayload},
};
use crate::types::*;

/// 会话的执行阶段。
///
/// phase 是 reducer 的派生状态，不是 event log 中的权威事实。
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    #[default]
    Idle,
    Thinking,
    Streaming,
    CallingTool,
    Compacting,
    Error,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolOutputStream {
    Stdout,
    Stderr,
}

/// 尚未分配存储序号的事件信封。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EventEnvelope<P> {
    pub id: EventId,
    pub session_id: SessionId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    pub timestamp: Timestamp,
    pub payload: P,
}

impl<P> EventEnvelope<P> {
    pub fn new(session_id: SessionId, turn_id: Option<TurnId>, payload: P) -> Self {
        Self {
            id: new_event_id(),
            session_id,
            turn_id,
            timestamp: Timestamp::now(),
            payload,
        }
    }

    pub fn session(session_id: SessionId, payload: P) -> Self {
        Self::new(session_id, None, payload)
    }

    pub fn turn(session_id: SessionId, turn_id: TurnId, payload: P) -> Self {
        Self::new(session_id, Some(turn_id), payload)
    }
}

pub type DurableEvent = EventEnvelope<DurableEventPayload>;
pub type LiveEvent = EventEnvelope<LiveEventPayload>;

/// 已提交到 event log 的 durable 事件。
///
/// `seq` 在类型上必定存在，projection 不需要再处理未落盘事件或默认序号。
#[derive(Debug, Clone, PartialEq)]
pub struct StoredEvent {
    pub seq: u64,
    pub event: DurableEvent,
}

/// Version of the durable record and its payload tags.
///
/// - v3: externalizes image/binary attachments and image tool results into `<session>/blobs/`.
pub const EVENT_FORMAT_VERSION: u32 = 3;

impl Serialize for StoredEvent {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct StoredEventRef<'a> {
            format_version: u32,
            seq: u64,
            id: &'a EventId,
            session_id: &'a SessionId,
            #[serde(skip_serializing_if = "Option::is_none")]
            turn_id: Option<&'a TurnId>,
            timestamp: Timestamp,
            payload: &'a DurableEventPayload,
            #[serde(skip_serializing_if = "Option::is_none")]
            input_token_anchor: Option<&'a ContextTokenAnchor>,
        }
        let input_token_anchor = match &self.event.payload {
            DurableEventPayload::SessionForked {
                input_token_anchor, ..
            } => input_token_anchor.as_ref(),
            _ => None,
        };
        StoredEventRef {
            format_version: EVENT_FORMAT_VERSION,
            seq: self.seq,
            id: &self.event.id,
            session_id: &self.event.session_id,
            turn_id: self.event.turn_id.as_ref(),
            timestamp: self.event.timestamp,
            payload: &self.event.payload,
            input_token_anchor,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for StoredEvent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct StoredEventWire {
            format_version: u32,
            seq: u64,
            id: EventId,
            session_id: SessionId,
            #[serde(default)]
            turn_id: Option<TurnId>,
            timestamp: Timestamp,
            payload: DurableEventPayload,
            #[serde(default)]
            input_token_anchor: Option<ContextTokenAnchor>,
        }
        let mut wire = StoredEventWire::deserialize(deserializer)?;
        if wire.format_version != EVENT_FORMAT_VERSION {
            return Err(D::Error::custom(format!(
                "unsupported event format version {}; expected {EVENT_FORMAT_VERSION}",
                wire.format_version,
            )));
        }
        match &mut wire.payload {
            DurableEventPayload::SessionForked {
                input_token_anchor, ..
            } => {
                *input_token_anchor = wire.input_token_anchor;
            },
            _ if wire.input_token_anchor.is_some() => {
                return Err(D::Error::custom(
                    "input_token_anchor requires a session_forked event",
                ));
            },
            _ => {},
        }
        Ok(Self {
            seq: wire.seq,
            event: DurableEvent {
                id: wire.id,
                session_id: wire.session_id,
                turn_id: wire.turn_id,
                timestamp: wire.timestamp,
                payload: wire.payload,
            },
        })
    }
}

impl StoredEvent {
    pub fn new(seq: u64, event: DurableEvent) -> Self {
        Self { seq, event }
    }
}

impl Deref for StoredEvent {
    type Target = DurableEvent;

    fn deref(&self) -> &Self::Target {
        &self.event
    }
}

/// 进程内 fan-out 与 protocol 边界使用的事件联合。
///
/// storage 和 projection 不使用这个类型；它们只接受 [`DurableEvent`] /
/// [`StoredEvent`]。
#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub seq: Option<u64>,
    pub id: EventId,
    pub session_id: SessionId,
    pub turn_id: Option<TurnId>,
    pub timestamp: Timestamp,
    pub payload: EventPayload,
}

impl Serialize for Event {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct EventRef<'a> {
            #[serde(skip_serializing_if = "Option::is_none")]
            seq: Option<u64>,
            id: &'a EventId,
            session_id: &'a SessionId,
            #[serde(skip_serializing_if = "Option::is_none")]
            turn_id: Option<&'a TurnId>,
            timestamp: Timestamp,
            payload: &'a EventPayload,
            #[serde(skip_serializing_if = "Option::is_none")]
            input_token_anchor: Option<&'a ContextTokenAnchor>,
        }
        let input_token_anchor = match &self.payload {
            EventPayload::Durable(DurableEventPayload::SessionForked {
                input_token_anchor,
                ..
            }) => input_token_anchor.as_ref(),
            _ => None,
        };
        EventRef {
            seq: self.seq,
            id: &self.id,
            session_id: &self.session_id,
            turn_id: self.turn_id.as_ref(),
            timestamp: self.timestamp,
            payload: &self.payload,
            input_token_anchor,
        }
        .serialize(serializer)
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(untagged)]
pub enum EventPayload {
    Durable(DurableEventPayload),
    Live(LiveEventPayload),
}

impl EventPayload {
    pub fn as_durable(&self) -> Option<&DurableEventPayload> {
        match self {
            Self::Durable(payload) => Some(payload),
            Self::Live(_) => None,
        }
    }

    pub fn as_live(&self) -> Option<&LiveEventPayload> {
        match self {
            Self::Durable(_) => None,
            Self::Live(payload) => Some(payload),
        }
    }

    /// 返回 custom event 数据，统一 Durable/Live 两个变体的访问。
    pub fn custom_event(&self) -> Option<&CustomEventData> {
        match self {
            Self::Durable(DurableEventPayload::CustomEvent(event))
            | Self::Live(LiveEventPayload::CustomEvent(event)) => Some(event),
            _ => None,
        }
    }
}

impl<'de> Deserialize<'de> for Event {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct WireEvent {
            seq: Option<u64>,
            id: EventId,
            session_id: SessionId,
            turn_id: Option<TurnId>,
            timestamp: Timestamp,
            payload: serde_json::Value,
            #[serde(default)]
            input_token_anchor: Option<ContextTokenAnchor>,
        }

        let event = WireEvent::deserialize(deserializer)?;
        let mut payload = if event.seq.is_some() {
            serde_json::from_value(event.payload)
                .map(EventPayload::Durable)
                .map_err(D::Error::custom)?
        } else {
            serde_json::from_value(event.payload)
                .map(EventPayload::Live)
                .map_err(D::Error::custom)?
        };

        match &mut payload {
            EventPayload::Durable(DurableEventPayload::SessionForked {
                input_token_anchor,
                ..
            }) => {
                *input_token_anchor = event.input_token_anchor;
            },
            _ if event.input_token_anchor.is_some() => {
                return Err(D::Error::custom(
                    "input_token_anchor requires a session_forked event",
                ));
            },
            _ => {},
        }

        Ok(Self {
            seq: event.seq,
            id: event.id,
            session_id: event.session_id,
            turn_id: event.turn_id,
            timestamp: event.timestamp,
            payload,
        })
    }
}

impl From<StoredEvent> for Event {
    fn from(stored: StoredEvent) -> Self {
        let StoredEvent { seq, event } = stored;
        Self {
            seq: Some(seq),
            id: event.id,
            session_id: event.session_id,
            turn_id: event.turn_id,
            timestamp: event.timestamp,
            payload: EventPayload::Durable(event.payload),
        }
    }
}

impl From<&StoredEvent> for Event {
    fn from(stored: &StoredEvent) -> Self {
        Self {
            seq: Some(stored.seq),
            id: stored.id.clone(),
            session_id: stored.session_id.clone(),
            turn_id: stored.turn_id.clone(),
            timestamp: stored.timestamp,
            payload: EventPayload::Durable(stored.payload.clone()),
        }
    }
}

impl From<LiveEvent> for Event {
    fn from(event: LiveEvent) -> Self {
        Self {
            seq: None,
            id: event.id,
            session_id: event.session_id,
            turn_id: event.turn_id,
            timestamp: event.timestamp,
            payload: EventPayload::Live(event.payload),
        }
    }
}
