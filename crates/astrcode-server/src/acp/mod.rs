//! ACP (Agent Client Protocol) v1 server adapter.
//!
//! Bridges the ACP JSON-RPC protocol (over stdio or HTTP WebSocket) to astrcode's
//! session command service and event bus. This module is purely a DTO-mapping
//! boundary — no session-runtime types leak through.

mod events;
mod prompt;
mod session;

use std::sync::Arc;

use agent_client_protocol::{
    Agent, ByteStreams, Client, ConnectTo, Error,
    schema::ProtocolVersion,
    v1::{
        ConnectionTo, Dispatch, Responder,
        schema::{
            AgentCapabilities, AgentNotification, CancelNotification, CloseSessionRequest,
            CloseSessionResponse, DeleteSessionRequest, DeleteSessionResponse, Implementation,
            InitializeRequest, InitializeResponse, ListSessionsRequest, ListSessionsResponse,
            LoadSessionRequest, LoadSessionResponse, NewSessionRequest, NewSessionResponse,
            PromptCapabilities, PromptRequest, PromptResponse, ResumeSessionRequest,
            ResumeSessionResponse, SessionCapabilities, SessionCloseCapabilities,
            SessionDeleteCapabilities, SessionListCapabilities, SessionNotification,
            SessionResumeCapabilities, SetSessionConfigOptionRequest,
            SetSessionConfigOptionResponse, SetSessionModeRequest, SetSessionModeResponse,
        },
    },
};
use astrcode_core::types::SessionId;
use astrcode_runtime::HandlerError;
use parking_lot::RwLock;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use self::events::ClientUpdateCapabilities;
use crate::{bootstrap::RuntimeApp, http::ConversationTimelineReader};

/// Serve a single ACP connection over any transport (stdio, WebSocket, or in-memory channel)
/// against an already-owned [`RuntimeApp`].
///
/// Unlike [`run_acp_server`], closing this connection does not shut down `server_app`,
/// allowing shared servers (such as HTTP/desktop sidecar) to accept multiple ACP clients
/// concurrently. If `server_app`'s shutdown token is cancelled, the connection exits cleanly.
pub(crate) async fn serve_acp_connection<T>(
    server_app: Arc<RuntimeApp>,
    timeline: Option<Arc<dyn ConversationTimelineReader>>,
    transport: T,
) -> agent_client_protocol::Result<()>
where
    T: ConnectTo<Agent>,
{
    server_app.initialize().await;
    let shutdown_token = server_app.runtime().shutdown_token().clone();
    let client_caps = Arc::new(RwLock::new(ClientUpdateCapabilities::default()));

    let connection = Agent
        .v1()
        .name("astrcode")
        .on_receive_request(
            {
                let client_caps = Arc::clone(&client_caps);
                async move |req: InitializeRequest,
                            responder: Responder<InitializeResponse>,
                            _cx: ConnectionTo<Client>| {
                    *client_caps.write() = ClientUpdateCapabilities::from_client_capabilities(
                        &req.client_capabilities,
                    );
                    responder.respond(
                        InitializeResponse::new(ProtocolVersion::V1)
                            .agent_capabilities(advertised_agent_capabilities())
                            .agent_info(Implementation::new("astrcode", env!("CARGO_PKG_VERSION"))),
                    )
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let server_app = Arc::clone(&server_app);
                async move |req: NewSessionRequest,
                            responder: Responder<NewSessionResponse>,
                            cx: ConnectionTo<Client>| {
                    session::handle_new_session(&server_app, req, responder, &cx).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let server_app = Arc::clone(&server_app);
                async move |req: ListSessionsRequest,
                            responder: Responder<ListSessionsResponse>,
                            _cx: ConnectionTo<Client>| {
                    respond_result(
                        responder,
                        session::handle_list_sessions(&server_app, req).await,
                    )
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let server_app = Arc::clone(&server_app);
                async move |req: LoadSessionRequest,
                            responder: Responder<LoadSessionResponse>,
                            cx: ConnectionTo<Client>| {
                    session::handle_load_session(&server_app, req, responder, &cx).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let server_app = Arc::clone(&server_app);
                async move |req: ResumeSessionRequest,
                            responder: Responder<ResumeSessionResponse>,
                            cx: ConnectionTo<Client>| {
                    session::handle_resume_session(&server_app, req, responder, &cx).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let server_app = Arc::clone(&server_app);
                async move |req: CloseSessionRequest,
                            responder: Responder<CloseSessionResponse>,
                            _cx: ConnectionTo<Client>| {
                    respond_result(
                        responder,
                        session::handle_close_session(&server_app, req).await,
                    )
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let server_app = Arc::clone(&server_app);
                let timeline = timeline.clone();
                async move |req: DeleteSessionRequest,
                            responder: Responder<DeleteSessionResponse>,
                            _cx: ConnectionTo<Client>| {
                    respond_result(
                        responder,
                        session::handle_delete_session(&server_app, timeline.as_deref(), req).await,
                    )
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let server_app = Arc::clone(&server_app);
                async move |req: SetSessionModeRequest,
                            responder: Responder<SetSessionModeResponse>,
                            cx: ConnectionTo<Client>| {
                    session::handle_set_mode(&server_app, req, responder, &cx).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let server_app = Arc::clone(&server_app);
                async move |req: SetSessionConfigOptionRequest,
                            responder: Responder<SetSessionConfigOptionResponse>,
                            cx: ConnectionTo<Client>| {
                    session::handle_set_config_option(&server_app, req, responder, &cx).await
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let server_app = Arc::clone(&server_app);
                let client_caps = Arc::clone(&client_caps);
                async move |req: PromptRequest,
                            responder: Responder<PromptResponse>,
                            cx: ConnectionTo<Client>| {
                    prompt::spawn_prompt(
                        Arc::clone(&server_app),
                        *client_caps.read(),
                        req,
                        responder,
                        cx,
                    )
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            {
                let server_app = Arc::clone(&server_app);
                async move |notif: CancelNotification, _cx: ConnectionTo<Client>| {
                    let sid = SessionId::from(notif.session_id.to_string());
                    let _ = server_app.session_commands().abort_session(&sid).await;
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_dispatch(
            async move |message: Dispatch, _cx: ConnectionTo<Client>| match message {
                Dispatch::Request(_, responder) => {
                    responder.respond_with_error(Error::method_not_found())
                },
                Dispatch::Notification(_) | Dispatch::Response(_, _) => Ok(()),
            },
            agent_client_protocol::on_receive_dispatch!(),
        )
        .connect_to(transport);

    tokio::select! {
        biased;
        () = shutdown_token.cancelled() => Ok(()),
        result = connection => result,
    }
}

/// Run the standalone ACP server, reading from stdin and writing to stdout.
///
/// This function blocks until the connection is closed or an unrecoverable
/// error occurs, then shuts down `server_app`.
pub async fn run_acp_server(server_app: Arc<RuntimeApp>) -> agent_client_protocol::Result<()> {
    let result = serve_acp_connection(
        Arc::clone(&server_app),
        None,
        ByteStreams::new(
            tokio::io::stdout().compat_write(),
            tokio::io::stdin().compat(),
        ),
    )
    .await;
    server_app.shutdown().await;
    result
}

fn advertised_agent_capabilities() -> AgentCapabilities {
    AgentCapabilities::new()
        .load_session(true)
        .prompt_capabilities(PromptCapabilities::new().image(true).embedded_context(true))
        .session_capabilities(
            SessionCapabilities::new()
                .list(SessionListCapabilities::new())
                .delete(SessionDeleteCapabilities::new())
                .resume(SessionResumeCapabilities::new())
                .close(SessionCloseCapabilities::new()),
        )
}

fn respond_result<T: agent_client_protocol::JsonRpcResponse>(
    responder: Responder<T>,
    result: Result<T, Error>,
) -> agent_client_protocol::Result<()> {
    match result {
        Ok(value) => responder.respond(value),
        Err(error) => responder.respond_with_error(error),
    }
}

pub(super) fn send_session_notification(
    cx: &ConnectionTo<Client>,
    notification: SessionNotification,
) {
    let _ = cx.send_notification(AgentNotification::SessionNotification(notification));
}

pub(super) fn handler_error_to_acp(error: HandlerError) -> Error {
    match error {
        HandlerError::TurnAlreadyRunning | HandlerError::CompactBlocked => {
            Error::new(40900, error.to_string())
        },
        HandlerError::NoActiveSession => Error::new(40400, error.to_string()),
        HandlerError::SessionNotFound(_) => Error::new(40401, error.to_string()),
        HandlerError::UnknownCommand(_) | HandlerError::InvalidRequest(_) => {
            Error::invalid_params().data(error.to_string())
        },
        HandlerError::NoActiveTurn
        | HandlerError::SessionManager(_)
        | HandlerError::Session(_)
        | HandlerError::Turn(_)
        | HandlerError::Llm(_)
        | HandlerError::Extension(_)
        | HandlerError::ConfigPublication(_)
        | HandlerError::ApprovalUnavailable(_)
        | HandlerError::SessionClose(_) => Error::internal_error().data(error.to_string()),
    }
}
