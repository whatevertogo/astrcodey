use serde_json::json;

use crate::{
    extension::ExtensionHttpDispatchRequest,
    host::{
        HostConfigureSessionModelRequest, HostConfigureSessionToolsRequest, HostError,
        HostNetworkRequest, HostOperation, HostProcessReadRequest, HostProcessRequest,
        HostProcessStartRequest, HostProcessTargetRequest, HostSandboxSetPolicyRequest,
        HostSandboxUpdateGlobalConfigRequest, HostSessionInputRequest, HostSessionStateReadRequest,
        HostSessionStateWriteRequest, HostToolResultReadRequest, HostWorkspaceApplyPatchRequest,
        HostWorkspaceEditRequest, HostWorkspaceGlobRequest, HostWorkspaceGrepMode,
        HostWorkspaceGrepRequest, HostWorkspaceListRequest, HostWorkspaceReadRequest,
        HostWorkspaceWriteRequest,
    },
    llm::LlmMessage,
    wire::session::{
        HostCreateRootSessionRequest, HostCreateSessionRequest, HostForkRootSessionRequest,
        HostRecycleSessionRequest, HostRootSubmitTurnRequest, HostSessionEventsPageRequest,
        HostSessionTargetRequest, HostSubmitTurnRequest,
    },
};

mod tests {
    use std::{
        collections::HashSet,
        future::Future,
        sync::{Arc, Mutex},
    };

    use async_trait::async_trait;
    use serde_json::Value;

    use super::*;
    use crate::{
        extension::ExtensionHttpMethod,
        host::internal,
        wire::{WireErrorCode, session::SessionToolSelectionDto},
    };

    struct RecordingInvoker {
        operations: Mutex<Vec<HostOperation>>,
    }

    struct StaticResponseInvoker(Value);

    #[async_trait]
    impl internal::HostInvoker for RecordingInvoker {
        async fn invoke(
            &self,
            operation: HostOperation,
            _input: Value,
        ) -> Result<Value, HostError> {
            self.operations.lock().unwrap().push(operation);
            Err(HostError::new(
                WireErrorCode::BackendUnavailable,
                "test backend unavailable",
            ))
        }

        async fn invoke_stream(
            &self,
            operation: HostOperation,
            _input: Value,
        ) -> Result<crate::model_stream::ModelStream, HostError> {
            self.operations.lock().unwrap().push(operation);
            Err(HostError::new(
                WireErrorCode::BackendUnavailable,
                "test backend unavailable",
            ))
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    #[async_trait]
    impl internal::HostInvoker for StaticResponseInvoker {
        async fn invoke(
            &self,
            _operation: HostOperation,
            _input: Value,
        ) -> Result<Value, HostError> {
            Ok(self.0.clone())
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    async fn expect_error_code<T>(
        future: impl Future<Output = Result<T, HostError>>,
        expected: WireErrorCode,
    ) {
        let result = future.await;
        let Err(error) = result else {
            panic!("mock invoker unexpectedly succeeded");
        };
        assert_eq!(error.code_enum(), Some(expected));
    }

    async fn expect_backend_error<T>(future: impl Future<Output = Result<T, HostError>>) {
        expect_error_code(future, WireErrorCode::BackendUnavailable).await;
    }

    fn expect_access_error<T>(result: Result<T, HostError>, expected: WireErrorCode) {
        let Err(error) = result else {
            panic!("host access unexpectedly succeeded");
        };
        assert_eq!(error.code_enum(), Some(expected));
    }

    #[tokio::test]
    async fn domain_clients_route_every_exposed_typed_operation() {
        let expected_operations = [
            HostOperation::LlmListModels,
            HostOperation::LlmChat,
            HostOperation::LlmChat,
            HostOperation::ProcessSpawn,
            HostOperation::ProcessStart,
            HostOperation::ProcessRead,
            HostOperation::ProcessInput,
            HostOperation::ProcessInput,
            HostOperation::ProcessStatus,
            HostOperation::ProcessPromote,
            HostOperation::ProcessKill,
            HostOperation::ProcessList,
            HostOperation::NetworkClient,
            HostOperation::ServiceInvoke,
            HostOperation::ExtensionHttpPublic,
            HostOperation::SessionRootCreate,
            HostOperation::SessionRootSubmitTurn,
            HostOperation::SessionRootState,
            HostOperation::SessionRootDispose,
            HostOperation::SessionRootFork,
            HostOperation::SessionRootConfigureModel,
            HostOperation::SessionControlInjectOrStart,
            HostOperation::SessionControlQueueOrStart,
            HostOperation::SessionControlDeferContext,
            HostOperation::SessionControlInterruptAndSubmit,
            HostOperation::SessionControlCancelTurn,
            HostOperation::SessionControlExecutionView,
            HostOperation::SessionControlState,
            HostOperation::SessionControlReactivate,
            HostOperation::SessionControlCreate,
            HostOperation::SessionControlSubmitTurn,
            HostOperation::SessionControlConfigureTools,
            HostOperation::SessionControlConfigureModel,
            HostOperation::SessionControlDispose,
            HostOperation::SessionHistoryList,
            HostOperation::SessionHistoryTranscript,
            HostOperation::SessionHistoryProviderMessages,
            HostOperation::SessionHistoryTokenUsage,
            HostOperation::SessionHistorySnapshot,
            HostOperation::SessionReadEvents,
            HostOperation::SessionStateRead,
            HostOperation::SessionStateWrite,
            HostOperation::StorageGet,
            HostOperation::StorageSet,
            HostOperation::StorageDelete,
            HostOperation::StorageList,
            HostOperation::WorkspaceApplyPatch,
            HostOperation::ToolResultRead,
            HostOperation::WorkspaceRead,
            HostOperation::WorkspaceWrite,
            HostOperation::WorkspaceEdit,
            HostOperation::WorkspaceList,
            HostOperation::WorkspaceGrep,
            HostOperation::WorkspaceGlob,
            HostOperation::SessionInspectList,
            HostOperation::SessionInspectSnapshot,
            HostOperation::SessionInspectReadModel,
            HostOperation::SessionInspectProviderMessages,
            HostOperation::SandboxStatus,
            HostOperation::SandboxSetPolicy,
            HostOperation::SandboxUpdateConfig,
        ];
        let covered = expected_operations.iter().copied().collect::<HashSet<_>>();
        let expected = crate::host::internal::HOST_OPERATION_SPECS
            .iter()
            .map(|spec| spec.operation)
            .collect::<HashSet<_>>();
        assert_eq!(covered, expected, "in-process client operation coverage");
        let invoker = Arc::new(RecordingInvoker {
            operations: Mutex::new(Vec::new()),
        });
        let scope = internal::HostScope::new(
            [
                crate::extension::ExtensionCapability::Model,
                crate::extension::ExtensionCapability::ProcessSpawn,
                crate::extension::ExtensionCapability::NetworkClient,
                crate::extension::ExtensionCapability::PublicHttpDispatch,
                crate::extension::ExtensionCapability::InputDelivery,
                crate::extension::ExtensionCapability::SessionControl,
                crate::extension::ExtensionCapability::SessionHistory,
                crate::extension::ExtensionCapability::WorkspaceRead,
                crate::extension::ExtensionCapability::WorkspaceWrite,
                crate::extension::ExtensionCapability::ToolResultRead,
                crate::extension::ExtensionCapability::SessionInspect,
                crate::extension::ExtensionCapability::SandboxControl,
            ],
            expected_operations.iter().copied(),
            true,
            true,
        );
        let host = internal::extension_host(invoker.clone(), scope);
        assert!(host.models().unwrap().available().unwrap());
        let target = || HostSessionTargetRequest {
            target_session_id: "child-1".into(),
        };
        let input = || HostSessionInputRequest {
            target_session_id: "child-1".into(),
            content: "continue".into(),
        };

        let messages = || vec![LlmMessage::user("hello")];
        expect_backend_error(host.models().unwrap().list_models()).await;
        expect_backend_error(host.models().unwrap().chat(messages())).await;
        expect_backend_error(host.models().unwrap().chat_collected_request(
            crate::host::llm_chat_request(messages()).with_max_output_tokens(512),
        ))
        .await;
        expect_backend_error(
            host.process()
                .unwrap()
                .spawn(HostProcessRequest::new("true")),
        )
        .await;
        expect_backend_error(
            host.process()
                .unwrap()
                .start(HostProcessStartRequest::new("true")),
        )
        .await;
        let process_target = || HostProcessTargetRequest {
            id: "process-1".into(),
        };
        expect_backend_error(host.process().unwrap().read(HostProcessReadRequest {
            id: "process-1".into(),
            wait_ms: None,
        }))
        .await;
        expect_backend_error(host.process().unwrap().write("process-1", "continue\n")).await;
        expect_backend_error(host.process().unwrap().close_stdin("process-1")).await;
        expect_backend_error(host.process().unwrap().status(process_target())).await;
        expect_backend_error(host.process().unwrap().promote(process_target())).await;
        expect_backend_error(host.process().unwrap().kill(process_target())).await;
        expect_backend_error(host.process().unwrap().list()).await;
        expect_backend_error(
            host.network()
                .unwrap()
                .send(HostNetworkRequest::get("https://example.com")),
        )
        .await;
        expect_backend_error(
            host.services()
                .unwrap()
                .invoke(&"test@1".parse().unwrap(), json!({})),
        )
        .await;
        expect_backend_error(host.extension_http().unwrap().dispatch_public(
            ExtensionHttpDispatchRequest::new(ExtensionHttpMethod::Get, "/health"),
        ))
        .await;
        expect_backend_error(
            host.session_control()
                .unwrap()
                .create_root(HostCreateRootSessionRequest::default()),
        )
        .await;
        expect_backend_error(
            host.session_control()
                .unwrap()
                .submit_root_turn(HostRootSubmitTurnRequest::new("root-1", "continue")),
        )
        .await;
        expect_backend_error(host.session_control().unwrap().root_state(
            HostSessionTargetRequest {
                target_session_id: "root-1".into(),
            },
        ))
        .await;
        expect_backend_error(host.session_control().unwrap().dispose_root(
            HostSessionTargetRequest {
                target_session_id: "root-1".into(),
            },
        ))
        .await;
        expect_backend_error(host.session_control().unwrap().fork_root(
            HostForkRootSessionRequest {
                source_session_id: "root-1".into(),
                at_cursor: None,
            },
        ))
        .await;
        expect_backend_error(host.session_control().unwrap().configure_root_model(
            HostConfigureSessionModelRequest::for_model("root-1", "deepseek", "deepseek-chat"),
        ))
        .await;
        expect_backend_error(host.session_control().unwrap().inject_or_start(input())).await;
        expect_backend_error(host.session_control().unwrap().queue_or_start(input())).await;
        expect_backend_error(host.session_control().unwrap().defer_context(input())).await;
        expect_backend_error(
            host.session_control()
                .unwrap()
                .interrupt_and_submit(input()),
        )
        .await;
        expect_backend_error(host.session_control().unwrap().cancel_turn(target())).await;
        expect_backend_error(host.session_control().unwrap().execution_view(target())).await;
        expect_backend_error(host.session_control().unwrap().state(target())).await;
        expect_backend_error(host.session_control().unwrap().reactivate(target())).await;
        expect_backend_error(
            host.session_control()
                .unwrap()
                .create_child(HostCreateSessionRequest::new("child")),
        )
        .await;
        expect_backend_error(
            host.session_control()
                .unwrap()
                .submit_turn(HostSubmitTurnRequest::background("child-1", "review")),
        )
        .await;
        expect_backend_error(host.session_control().unwrap().configure_tools(
            HostConfigureSessionToolsRequest {
                session_id: "child-1".into(),
                selection: SessionToolSelectionDto::no_tools(),
            },
        ))
        .await;
        expect_backend_error(
            host.session_control()
                .unwrap()
                .configure_model(HostConfigureSessionModelRequest::inherit_default("child-1")),
        )
        .await;
        expect_backend_error(
            host.session_control()
                .unwrap()
                .recycle(HostRecycleSessionRequest::new("child-1")),
        )
        .await;
        expect_backend_error(host.session_history().unwrap().list_summaries()).await;
        expect_backend_error(host.session_history().unwrap().transcript(target())).await;
        expect_backend_error(host.session_history().unwrap().provider_messages(target())).await;
        expect_backend_error(host.session_history().unwrap().token_usage(target())).await;
        expect_backend_error(host.session_history().unwrap().snapshot(target())).await;
        expect_backend_error(
            host.session_history()
                .unwrap()
                .events_page(HostSessionEventsPageRequest::new("child-1")),
        )
        .await;
        expect_backend_error(
            host.session_state()
                .unwrap()
                .read(HostSessionStateReadRequest { key: "goal".into() }),
        )
        .await;
        expect_backend_error(
            host.session_state()
                .unwrap()
                .write(HostSessionStateWriteRequest {
                    key: "goal".into(),
                    content: "active".into(),
                }),
        )
        .await;
        expect_backend_error(host.storage().unwrap().get("prefs")).await;
        expect_backend_error(host.storage().unwrap().set("prefs", json!({ "a": 1 }))).await;
        expect_backend_error(host.storage().unwrap().delete("prefs")).await;
        expect_backend_error(host.storage().unwrap().list(None)).await;
        expect_backend_error(host.workspace().unwrap().apply_patch(
            HostWorkspaceApplyPatchRequest {
                patch: "*** Begin Patch\n*** End Patch".into(),
            },
        ))
        .await;
        expect_backend_error(
            host.tool_results()
                .unwrap()
                .read(HostToolResultReadRequest {
                    artifact_id: "result.txt".into(),
                    byte_offset: 0,
                    max_bytes: 1_024,
                }),
        )
        .await;
        expect_backend_error(host.workspace().unwrap().read(HostWorkspaceReadRequest {
            path: "notes.txt".into(),
            max_bytes: None,
            line_offset: 0,
            line_limit: None,
        }))
        .await;
        expect_backend_error(host.workspace().unwrap().write(HostWorkspaceWriteRequest {
            path: "notes.txt".into(),
            content: "hello".into(),
            create_dirs: false,
        }))
        .await;
        expect_backend_error(host.workspace().unwrap().edit(HostWorkspaceEditRequest {
            path: "notes.txt".into(),
            old_text: Some("hello".into()),
            new_text: Some("hi".into()),
            replace_all: false,
            edits: Vec::new(),
        }))
        .await;
        expect_backend_error(host.workspace().unwrap().list(HostWorkspaceListRequest {
            path: ".".into(),
            depth: 1,
            limit: None,
        }))
        .await;
        expect_backend_error(host.workspace().unwrap().grep(HostWorkspaceGrepRequest {
            pattern: "hello".into(),
            path: None,
            offset: 0,
            max_matches: None,
            max_bytes: None,
            max_line_chars: None,
            recursive: true,
            multiline: false,
            path_filters: Vec::new(),
            before_context: 0,
            after_context: 0,
            mode: HostWorkspaceGrepMode::FilesWithMatches,
        }))
        .await;
        expect_backend_error(host.workspace().unwrap().glob(HostWorkspaceGlobRequest {
            pattern: "**/*.rs".into(),
            root: None,
            offset: 0,
            max_matches: None,
            respect_gitignore: true,
            include_hidden: true,
            include_directories: true,
        }))
        .await;
        expect_backend_error(host.session_inspect().unwrap().list()).await;
        expect_backend_error(host.session_inspect().unwrap().snapshot("session-1")).await;
        expect_backend_error(host.session_inspect().unwrap().read_model("session-1")).await;
        expect_backend_error(
            host.session_inspect()
                .unwrap()
                .provider_messages("session-1"),
        )
        .await;
        expect_backend_error(host.sandbox().unwrap().status()).await;
        expect_backend_error(
            host.sandbox()
                .unwrap()
                .set_policy(HostSandboxSetPolicyRequest::default()),
        )
        .await;
        expect_backend_error(
            host.sandbox()
                .unwrap()
                .update_config(HostSandboxUpdateGlobalConfigRequest::default()),
        )
        .await;

        assert_eq!(*invoker.operations.lock().unwrap(), expected_operations);
    }

    #[tokio::test]
    async fn unit_responses_require_a_strict_success_acknowledgement() {
        let request = || HostSessionStateWriteRequest {
            key: "goal".into(),
            content: "active".into(),
        };

        for (response, expected_code) in [
            (json!({ "ok": true }), None),
            (json!({ "ok": false }), Some("invalid_host_response")),
            (
                json!({ "ok": true, "extra": true }),
                Some("invalid_host_response"),
            ),
        ] {
            let host = internal::extension_host(
                Arc::new(StaticResponseInvoker(response)),
                internal::HostScope::new([], [HostOperation::SessionStateWrite], true, false),
            );
            let result = host.session_state().unwrap().write(request()).await;
            match expected_code {
                Some(code) => assert_eq!(result.unwrap_err().code, code),
                None => result.unwrap(),
            }
        }
    }

    #[tokio::test]
    async fn scoped_preflight_distinguishes_permission_backend_and_context_failures() {
        let invoker = Arc::new(RecordingInvoker {
            operations: Mutex::new(Vec::new()),
        });

        let host = internal::extension_host(
            invoker.clone(),
            internal::HostScope::new(
                [],
                [HostOperation::LlmChat, HostOperation::NetworkClient],
                true,
                true,
            ),
        );
        expect_access_error(host.network(), WireErrorCode::PermissionDenied);
        expect_access_error(host.models(), WireErrorCode::PermissionDenied);

        let host = internal::extension_host(
            invoker.clone(),
            internal::HostScope::new(
                [crate::extension::ExtensionCapability::NetworkClient],
                [],
                true,
                true,
            ),
        );
        expect_access_error(host.network(), WireErrorCode::BackendUnavailable);

        let host = internal::extension_host(
            invoker.clone(),
            internal::HostScope::new(
                [
                    crate::extension::ExtensionCapability::SessionControl,
                    crate::extension::ExtensionCapability::SessionHistory,
                    crate::extension::ExtensionCapability::WorkspaceWrite,
                    crate::extension::ExtensionCapability::ProcessSpawn,
                ],
                [
                    HostOperation::SessionControlState,
                    HostOperation::SessionHistorySnapshot,
                    HostOperation::WorkspaceWrite,
                ],
                false,
                false,
            ),
        );
        expect_access_error(host.session_control(), WireErrorCode::ContextUnavailable);
        expect_access_error(host.session_history(), WireErrorCode::ContextUnavailable);
        expect_access_error(host.session_state(), WireErrorCode::ContextUnavailable);
        expect_access_error(host.workspace(), WireErrorCode::ContextUnavailable);
        expect_access_error(host.process(), WireErrorCode::ContextUnavailable);

        let host = internal::extension_host(
            invoker.clone(),
            internal::HostScope::new(
                [crate::extension::ExtensionCapability::SessionControl],
                [],
                false,
                true,
            ),
        );
        expect_access_error(host.session_control(), WireErrorCode::ContextUnavailable);

        assert!(invoker.operations.lock().unwrap().is_empty());

        let host = internal::extension_host(
            invoker.clone(),
            internal::HostScope::new(
                [crate::extension::ExtensionCapability::InputDelivery],
                [HostOperation::SessionRootCreate],
                false,
                false,
            ),
        );
        // The root domain does not depend on session/workspace context, so it is available at
        // start scope.
        let session_control = host
            .session_control()
            .unwrap_or_else(|_| panic!("root session domain should be start-scoped"));
        expect_backend_error(session_control.create_root(HostCreateRootSessionRequest::default()))
            .await;
        assert_eq!(
            *invoker.operations.lock().unwrap(),
            [HostOperation::SessionRootCreate]
        );
        invoker.operations.lock().unwrap().clear();

        let host = internal::extension_host(
            invoker.clone(),
            internal::HostScope::new(
                [crate::extension::ExtensionCapability::InputDelivery],
                [HostOperation::SessionRootCreate],
                false,
                true,
            ),
        );
        let session_control = host
            .session_control()
            .unwrap_or_else(|_| panic!("root session domain should be start-scoped"));
        expect_backend_error(session_control.create_root(HostCreateRootSessionRequest::default()))
            .await;
        assert_eq!(
            *invoker.operations.lock().unwrap(),
            [HostOperation::SessionRootCreate]
        );
    }

    #[tokio::test]
    async fn list_models_works_without_model_capability_when_backend_is_available() {
        let invoker = Arc::new(RecordingInvoker {
            operations: Mutex::new(Vec::new()),
        });
        let host = internal::extension_host(
            invoker.clone(),
            internal::HostScope::new([], [HostOperation::LlmListModels], false, false),
        );
        expect_access_error(host.models(), WireErrorCode::PermissionDenied);
        expect_backend_error(host.list_models()).await;
        assert_eq!(
            *invoker.operations.lock().unwrap(),
            [HostOperation::LlmListModels]
        );

        invoker.operations.lock().unwrap().clear();
        let unavailable_host = internal::extension_host(
            invoker.clone(),
            internal::HostScope::new([], [], false, false),
        );
        expect_error_code(
            unavailable_host.list_models(),
            WireErrorCode::BackendUnavailable,
        )
        .await;
        assert!(invoker.operations.lock().unwrap().is_empty());
    }
}
