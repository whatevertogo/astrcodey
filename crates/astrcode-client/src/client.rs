//! 类型化的 RPC 客户端，用于与 astrcode 服务端通信。
//!
//! 封装了 JSON-RPC 命令的发送与响应解析，提供会话管理、提示词提交、
//! 事件流订阅等高层 API。

use std::sync::Arc;

use astrcode_core::event::{DurableEventPayload, EventPayload};
use astrcode_protocol::{commands::*, events::*};
use tokio::sync::broadcast;

use crate::{error::ClientError, stream::ConversationStream, transport::ClientTransport};

/// 类型化的 astrcode JSON-RPC 客户端。
///
/// 通过泛型传输层 `T` 与服务端通信，支持 stdio 等多种传输方式。
pub struct AstrcodeClient<T: ClientTransport> {
    /// 底层传输层实例，使用 `Arc` 共享所有权以支持事件订阅。
    transport: Arc<T>,
}

impl<T: ClientTransport> AstrcodeClient<T> {
    /// 创建新的客户端实例。
    ///
    /// - `transport`: 底层传输层实现（如 `StdioClientTransport`）。
    pub fn new(transport: T) -> Self {
        Self {
            transport: Arc::new(transport),
        }
    }

    /// 返回底层传输层的共享引用（例如用于进程内传输显式停机）。
    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// 发送命令并循环等待匹配的响应通知。
    ///
    /// 跳过无关的广播事件（如异步 Agent 子会话事件等），
    /// 直到收到 predicate 匹配的通知或事件流断开。
    async fn wait_for<F>(
        &self,
        cmd: &ClientCommand,
        predicate: F,
    ) -> Result<ClientNotification, ClientError>
    where
        F: Fn(&ClientNotification) -> bool,
    {
        let mut rx = self.transport.subscribe().await?;
        self.transport.send(cmd).await?;
        loop {
            match rx.recv().await {
                Ok(notification) => {
                    if predicate(&notification) {
                        return Ok(notification);
                    }
                },
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    return Err(ClientError::StreamLagged { skipped });
                },
                Err(broadcast::error::RecvError::Closed) => {
                    return Err(ClientError::StreamDisconnected);
                },
            }
        }
    }

    async fn wait_for_root_session_started(
        &self,
        cmd: &ClientCommand,
    ) -> Result<String, ClientError> {
        let notification = self
            .wait_for(cmd, |n| {
                matches!(
                    n,
                    ClientNotification::Event(event)
                        if matches!(
                            &event.payload,
                            EventPayload::Durable(DurableEventPayload::SessionStarted(started))
                                if started.parent.is_none()
                        )
                ) || matches!(n, ClientNotification::Error { .. })
            })
            .await?;
        match notification {
            ClientNotification::Event(event) => match event.payload {
                EventPayload::Durable(DurableEventPayload::SessionStarted(started))
                    if started.parent.is_none() =>
                {
                    Ok(event.session_id.into_string())
                },
                _ => Err(ClientError::UnexpectedResponse),
            },
            ClientNotification::Error { message, .. } => Err(ClientError::Server(message)),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// 创建新的会话。
    ///
    /// - `working_dir`: 会话的工作目录路径。
    /// - 返回新创建的会话 ID。
    pub async fn create_session(&self, working_dir: &str) -> Result<String, ClientError> {
        let cmd = ClientCommand::CreateSession {
            working_dir: working_dir.into(),
        };
        self.wait_for_root_session_started(&cmd).await
    }

    /// 向当前活跃会话提交提示词。
    ///
    /// - `text`: 用户输入的提示词文本。
    pub async fn submit_prompt(
        &self,
        text: &str,
        attachments: Vec<astrcode_core::message_attachment::MessageAttachment>,
    ) -> Result<(), ClientError> {
        let cmd = ClientCommand::SubmitPrompt {
            text: text.into(),
            attachments,
        };
        self.transport.send(&cmd).await?;
        Ok(())
    }

    /// 列出所有会话。
    ///
    /// 返回会话列表，每项包含会话 ID 等摘要信息。
    pub async fn list_sessions(&self) -> Result<Vec<SessionListItemDto>, ClientError> {
        let cmd = ClientCommand::ListSessions;
        let notification = self
            .wait_for(&cmd, |n| {
                matches!(n, ClientNotification::SessionList { .. })
                    || matches!(n, ClientNotification::Error { .. })
            })
            .await?;
        match notification {
            ClientNotification::SessionList { sessions } => Ok(sessions),
            ClientNotification::Error { message, .. } => Err(ClientError::Server(message)),
            _ => Err(ClientError::UnexpectedResponse),
        }
    }

    /// 分叉（Fork）一个已有会话。
    ///
    /// - `session_id`: 要分叉的源会话 ID。
    /// - `at_cursor`: 可选的光标位置，指定从哪个历史节点分叉。
    /// - 返回新会话的 ID。
    pub async fn fork_session(
        &self,
        session_id: &str,
        at_cursor: Option<&str>,
    ) -> Result<String, ClientError> {
        let cmd = ClientCommand::ForkSession {
            session_id: session_id.into(),
            at_cursor: at_cursor.map(String::from),
        };
        self.wait_for_root_session_started(&cmd).await
    }

    /// 订阅服务端的事件流。
    ///
    /// **应在发送命令之前调用**，以确保不会遗漏任何事件。
    /// 返回一个 `ConversationStream`，可通过异步迭代接收事件。
    pub async fn subscribe_events(&self) -> Result<ConversationStream, ClientError> {
        let rx = self.transport.subscribe().await?;
        Ok(ConversationStream::new(rx))
    }

    /// 发送命令但不等待响应（需配合 `subscribe_events` 使用）。
    pub async fn send_command(&self, cmd: &ClientCommand) -> Result<(), ClientError> {
        self.transport.send(cmd).await?;
        Ok(())
    }

    /// 发送命令并获取原始服务端事件响应。
    pub async fn send_raw(&self, cmd: &ClientCommand) -> Result<ClientNotification, ClientError> {
        Ok(self.transport.execute(cmd).await?)
    }

    /// 中止当前轮次（abort）。
    pub async fn abort(&self) -> Result<(), ClientError> {
        let cmd = ClientCommand::Abort;
        self.transport.send(&cmd).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::TransportError;

    /// A transport that records sent commands and allows injecting responses.
    struct StubTransport {
        sent: std::sync::Mutex<Vec<ClientCommand>>,
        responses: std::sync::Mutex<Vec<ClientNotification>>,
        response_capacity: usize,
    }

    impl StubTransport {
        fn new(responses: Vec<ClientNotification>) -> Self {
            Self {
                sent: std::sync::Mutex::new(Vec::new()),
                responses: std::sync::Mutex::new(responses),
                response_capacity: 16,
            }
        }

        fn lagging(responses: Vec<ClientNotification>) -> Self {
            Self {
                sent: std::sync::Mutex::new(Vec::new()),
                responses: std::sync::Mutex::new(responses),
                response_capacity: 1,
            }
        }
    }

    #[async_trait::async_trait]
    impl ClientTransport for StubTransport {
        async fn send(&self, command: &ClientCommand) -> Result<(), TransportError> {
            self.sent.lock().expect("sent lock").push(command.clone());
            Ok(())
        }

        async fn subscribe(
            &self,
        ) -> Result<broadcast::Receiver<ClientNotification>, TransportError> {
            let (tx, rx) = broadcast::channel::<ClientNotification>(self.response_capacity);
            let responses = std::mem::take(&mut *self.responses.lock().expect("responses lock"));
            for notification in responses {
                let _ = tx.send(notification);
            }
            Ok(rx)
        }
    }

    #[tokio::test]
    async fn create_session_extracts_session_id() {
        use astrcode_core::{
            event::{
                DurableEvent, DurableEventPayload, PersistedSystemPrompt, SessionStarted,
                StoredEvent, SystemPromptSource,
            },
            tool::SessionToolSelection,
        };

        let session_id = astrcode_core::types::SessionId::new("test-session");
        let event = StoredEvent::new(
            0,
            DurableEvent::session(
                session_id.clone(),
                DurableEventPayload::SessionStarted(SessionStarted {
                    working_dir: "/tmp".into(),
                    model_id: "model-1".into(),
                    parent: None,
                    source_extension: None,
                    tool_selection: SessionToolSelection::default(),
                    initial_system_prompt: PersistedSystemPrompt {
                        text: "system".into(),
                        fingerprint: "fingerprint".into(),
                        extra_system_prompt: None,
                        source: SystemPromptSource::Native,
                    },
                }),
            ),
        );
        let transport = StubTransport::new(vec![ClientNotification::Event(event.into())]);
        let client = AstrcodeClient::new(transport);

        let id = client.create_session("/tmp").await.unwrap();
        assert_eq!(id, "test-session");
    }

    #[tokio::test]
    async fn create_session_returns_server_error() {
        let transport = StubTransport::new(vec![ClientNotification::Error {
            code: -32603,
            message: "internal error".into(),
        }]);
        let client = AstrcodeClient::new(transport);

        let err = client.create_session("/tmp").await.unwrap_err();
        assert!(matches!(err, ClientError::Server(msg) if msg.contains("internal error")));
    }

    #[tokio::test]
    async fn wait_for_returns_lag_instead_of_waiting_for_a_lost_response() {
        let transport = StubTransport::lagging(vec![
            ClientNotification::ExtensionRegistryChanged,
            ClientNotification::ExtensionRegistryChanged,
        ]);
        let client = AstrcodeClient::new(transport);

        let error = client.list_sessions().await.unwrap_err();
        assert!(matches!(error, ClientError::StreamLagged { skipped: 1 }));
    }

    #[tokio::test]
    async fn submit_prompt_sends_command() {
        let transport = StubTransport::new(vec![]);
        let client = AstrcodeClient::new(transport);

        client.submit_prompt("hello", vec![]).await.unwrap();

        let sent = client.transport.sent.lock().expect("sent lock");
        assert_eq!(sent.len(), 1);
        assert!(matches!(&sent[0], ClientCommand::SubmitPrompt { text, .. } if text == "hello"));
    }

    #[tokio::test]
    async fn abort_sends_abort_command() {
        let transport = StubTransport::new(vec![]);
        let client = AstrcodeClient::new(transport);

        client.abort().await.unwrap();

        let sent = client.transport.sent.lock().expect("sent lock");
        assert_eq!(sent.len(), 1);
        assert!(matches!(&sent[0], ClientCommand::Abort));
    }

    #[tokio::test]
    async fn create_and_fork_session_ignore_child_session_started_events() {
        use astrcode_core::{
            event::{
                DurableEvent, DurableEventPayload, ParentSessionRef, PersistedSystemPrompt,
                SessionStarted, StoredEvent, SystemPromptSource,
            },
            tool::SessionToolSelection,
            types::SessionId,
        };

        let make_started = |id: &str, parent: Option<ParentSessionRef>| {
            ClientNotification::Event(
                StoredEvent::new(
                    0,
                    DurableEvent::session(
                        SessionId::new(id),
                        DurableEventPayload::SessionStarted(SessionStarted {
                            working_dir: "/tmp".into(),
                            model_id: "model-1".into(),
                            parent,
                            source_extension: None,
                            tool_selection: SessionToolSelection::default(),
                            initial_system_prompt: PersistedSystemPrompt {
                                text: "system".into(),
                                fingerprint: "fp".into(),
                                extra_system_prompt: None,
                                source: SystemPromptSource::Native,
                            },
                        }),
                    ),
                )
                .into(),
            )
        };

        let child_event = make_started(
            "child-session",
            Some(ParentSessionRef {
                session_id: SessionId::new("other-root"),
            }),
        );
        let root_event = make_started("root-session", None);

        let create_transport = StubTransport::new(vec![child_event.clone(), root_event]);
        let create_client = AstrcodeClient::new(create_transport);
        let created_id = create_client.create_session("/tmp").await.unwrap();
        assert_eq!(created_id, "root-session");

        let fork_transport =
            StubTransport::new(vec![child_event, make_started("forked-session", None)]);
        let fork_client = AstrcodeClient::new(fork_transport);
        let forked_id = fork_client
            .fork_session("root-session", None)
            .await
            .unwrap();
        assert_eq!(forked_id, "forked-session");
    }
}
