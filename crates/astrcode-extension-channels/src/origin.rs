//! Unified channel origin (UMO) and inbound/outbound message envelopes.

/// Supported messaging platforms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ChannelPlatform {
    Telegram,
    Qq,
    QqOfficial,
}

impl ChannelPlatform {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Telegram => "telegram",
            Self::Qq => "qq",
            Self::QqOfficial => "qq_official",
        }
    }
}

/// Conversation surface kind within a platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ChatKind {
    Direct,
    Group,
    GuildChannel,
    GuildDirect,
}

impl ChatKind {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Group => "group",
            Self::GuildChannel => "channel",
            Self::GuildDirect => "guild_dm",
        }
    }
}

/// Canonical conversation identity modeled after AstrBot's Unified Message Origin (UMO).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ChannelOrigin {
    pub(crate) platform: ChannelPlatform,
    pub(crate) instance_id: String,
    pub(crate) chat_kind: ChatKind,
    pub(crate) chat_id: String,
}

impl ChannelOrigin {
    pub(crate) fn new(
        platform: ChannelPlatform,
        instance_id: impl Into<String>,
        chat_kind: ChatKind,
        chat_id: impl Into<String>,
    ) -> Self {
        Self {
            platform,
            instance_id: instance_id.into(),
            chat_kind,
            chat_id: chat_id.into(),
        }
    }

    pub(crate) fn umo(&self) -> String {
        format!(
            "{}:{}:{}:{}",
            self.platform.as_str(),
            self.instance_id,
            self.chat_kind.as_str(),
            self.chat_id
        )
    }
}

/// Normalized inbound message emitted by any channel transport adapter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InboundEnvelope {
    pub(crate) origin: ChannelOrigin,
    pub(crate) account_scope: String,
    pub(crate) legacy_chat_key: Option<String>,
    pub(crate) sender_id: String,
    pub(crate) message_id: Option<String>,
    pub(crate) self_id: Option<String>,
    pub(crate) mentioned_bot: bool,
    pub(crate) text: String,
}

impl InboundEnvelope {
    pub(crate) fn reply_target(&self) -> ReplyTarget {
        ReplyTarget {
            origin: self.origin.clone(),
            reply_to_message_id: self.message_id.clone(),
            sender_id: (!self.sender_id.is_empty()).then(|| self.sender_id.clone()),
            self_id: self.self_id.clone(),
        }
    }
}

/// Target metadata needed by an outbound channel sink to deliver a reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReplyTarget {
    pub(crate) origin: ChannelOrigin,
    pub(crate) reply_to_message_id: Option<String>,
    pub(crate) sender_id: Option<String>,
    pub(crate) self_id: Option<String>,
}
