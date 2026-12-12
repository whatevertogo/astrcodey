use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::Duration,
};

use astrcode_core::types::{SessionId, TurnId};
use astrcode_session::{TurnError, TurnHandle, TurnShutdownHandle};
use parking_lot::Mutex;
use tokio::sync::{Notify, mpsc, oneshot, watch};

use super::{ChildCleanup, ChildCompletion, ChildOutcome, ChildSessionCompletionConfig};
use crate::task_utils::OwnedTaskAdmission;

const AGENT_NOTIFICATION_OUTPUT_MAX_BYTES: usize = 16 * 1024;
const MAX_COMPLETION_RETRY_ATTEMPTS: u32 = 16;
const COMPLETION_RETRY_INITIAL_MS: u64 = 50;
const COMPLETION_RETRY_MAX_EXPONENT: u32 = 8;

pub(super) struct CompletionRetrySlot {
    guard: Arc<ChildSessionCompletionGuard>,
}

impl Drop for CompletionRetrySlot {
    fn drop(&mut self) {
        self.guard.retry_scheduled.store(false, Ordering::Release);
    }
}

pub(super) enum CompletionRetrySchedule {
    Scheduled {
        delay: Duration,
        attempt: u32,
        slot: CompletionRetrySlot,
    },
    AlreadyScheduled,
    Exhausted {
        attempts: u32,
    },
}

/// 只等待 `TurnHandle` 并记录 outcome；不写父 session 事件。
pub(super) struct ChildSessionCompletionGuard {
    config: ChildSessionCompletionConfig,
    completion_tx: watch::Sender<Option<ChildCompletion>>,
    completion_rx: watch::Receiver<Option<ChildCompletion>>,
    shutdown_handle: TurnShutdownHandle,
    child_settled: AtomicBool,
    force_recycle: AtomicBool,
    retry_attempt: AtomicU32,
    retry_scheduled: AtomicBool,
    terminal_tx: Mutex<Option<oneshot::Sender<Result<(), String>>>>,
}

fn try_set_completion(tx: &watch::Sender<Option<ChildCompletion>>, completion: ChildCompletion) {
    let _ = tx.send_if_modified(|current| {
        if current.is_none() {
            *current = Some(completion);
            true
        } else {
            false
        }
    });
}

impl ChildSessionCompletionGuard {
    pub(super) fn new(
        handle: &TurnHandle,
        config: ChildSessionCompletionConfig,
        terminal_tx: Option<oneshot::Sender<Result<(), String>>>,
    ) -> Self {
        let (completion_tx, completion_rx) = watch::channel(None);
        let shutdown_handle = handle.shutdown_handle();

        Self {
            config,
            completion_tx,
            completion_rx,
            shutdown_handle,
            child_settled: AtomicBool::new(false),
            force_recycle: AtomicBool::new(false),
            retry_attempt: AtomicU32::new(0),
            retry_scheduled: AtomicBool::new(false),
            terminal_tx: Mutex::new(terminal_tx),
        }
    }

    pub(super) fn start(
        &self,
        admission: OwnedTaskAdmission,
        handle: TurnHandle,
        completed_tx: mpsc::UnboundedSender<SessionId>,
        state_changed: Arc<Notify>,
    ) {
        let completion_tx = self.completion_tx.clone();
        let shutdown_handle = self.shutdown_handle.clone();
        let parent_session_id = self.config.parent_session_id.clone();

        admission.spawn_named("child_session_completion_guard", async move {
            let result = handle.wait().await;
            let completion = match result {
                Some(result) => {
                    let outcome = match result.output {
                        Ok(output) => ChildOutcome::Completed {
                            output: output.text,
                            user_message_id: output
                                .user_message_id
                                .map(|id| id.as_str().to_owned()),
                            assistant_message_id: output
                                .assistant_message_id
                                .map(|id| id.as_str().to_owned()),
                        },
                        Err(TurnError::Aborted) => ChildOutcome::Aborted,
                        Err(error) => ChildOutcome::Failed {
                            error: error.to_string(),
                        },
                    };
                    ChildCompletion {
                        outcome,
                        finalization: Some(result.finalization),
                    }
                },
                None => ChildCompletion {
                    outcome: ChildOutcome::Aborted,
                    finalization: shutdown_handle.finalization(),
                },
            };
            try_set_completion(&completion_tx, completion);
            let _ = completed_tx.send(parent_session_id);
            state_changed.notify_waiters();
        });
    }

    pub(super) async fn completion(&self) -> ChildCompletion {
        let current = self.completion_rx.borrow().clone();
        if let Some(completion) = current {
            return completion;
        }
        let mut receiver = self.completion_rx.clone();

        match receiver.wait_for(Option::is_some).await {
            Ok(completion) => completion.clone().unwrap_or(ChildCompletion {
                outcome: ChildOutcome::Aborted,
                finalization: self.shutdown_handle.finalization(),
            }),
            Err(_) => ChildCompletion {
                outcome: ChildOutcome::Aborted,
                finalization: self.shutdown_handle.finalization(),
            },
        }
    }

    pub(super) async fn outcome(&self) -> ChildOutcome {
        self.completion().await.outcome
    }

    pub(super) fn is_complete(&self) -> bool {
        self.completion_rx.borrow().is_some()
    }

    pub(super) fn request_shutdown(&self) {
        self.shutdown_handle.request_shutdown();
    }

    pub(super) fn child_is_settled(&self) -> bool {
        self.child_settled.load(Ordering::Acquire)
    }

    pub(super) fn mark_child_settled(&self) {
        self.child_settled.store(true, Ordering::Release);
    }

    pub(super) fn force_recycle_on_completion(&self) {
        self.force_recycle.store(true, Ordering::Release);
    }

    pub(super) fn begin_completion_retry(self: &Arc<Self>) -> CompletionRetrySchedule {
        if self
            .retry_scheduled
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return CompletionRetrySchedule::AlreadyScheduled;
        }
        let attempt = self.retry_attempt.fetch_add(1, Ordering::AcqRel);
        if attempt >= MAX_COMPLETION_RETRY_ATTEMPTS {
            self.retry_scheduled.store(false, Ordering::Release);
            return CompletionRetrySchedule::Exhausted { attempts: attempt };
        }
        let delay_ms = COMPLETION_RETRY_INITIAL_MS
            .saturating_mul(1_u64 << attempt.min(COMPLETION_RETRY_MAX_EXPONENT));
        CompletionRetrySchedule::Scheduled {
            delay: Duration::from_millis(delay_ms),
            attempt: attempt + 1,
            slot: CompletionRetrySlot {
                guard: Arc::clone(self),
            },
        }
    }

    pub(super) fn finish_terminal(&self, result: Result<(), String>) {
        if let Some(tx) = self.terminal_tx.lock().take() {
            let _ = tx.send(result);
        }
    }

    #[cfg(any(test, feature = "testing"))]
    pub(super) fn has_terminal_waiter(&self) -> bool {
        self.terminal_tx.lock().is_some()
    }

    pub(super) fn force_timeout(&self) {
        self.shutdown_handle.force_kill();
        try_set_completion(
            &self.completion_tx,
            ChildCompletion {
                outcome: ChildOutcome::TimedOut,
                finalization: self.shutdown_handle.finalization(),
            },
        );
    }

    pub(super) fn child_session_id(&self) -> &SessionId {
        &self.config.child_session_id
    }

    pub(super) fn parent_session_id(&self) -> &SessionId {
        &self.config.parent_session_id
    }

    pub(super) fn turn_id(&self) -> &TurnId {
        &self.config.turn_id
    }

    pub(super) fn cleanup_policy(&self) -> ChildCleanup {
        if self.force_recycle.load(Ordering::Acquire) {
            ChildCleanup::Recycle
        } else {
            self.config.cleanup
        }
    }

    pub(super) fn notify_text(&self) -> Option<&str> {
        self.config.notify_on_complete.as_deref()
    }

    pub(super) fn tool_call_id(&self) -> Option<&str> {
        self.config.tool_call_id.as_deref()
    }

    fn summary_hint(&self) -> Option<&str> {
        self.config
            .notify_on_complete
            .as_deref()
            .filter(|summary| !summary.trim().is_empty())
    }
}

pub(super) async fn build_background_agent_notification(
    guard: &ChildSessionCompletionGuard,
) -> String {
    let outcome = guard.outcome().await;
    let (status, error, output_body, output_truncated) = match &outcome {
        ChildOutcome::Completed { output, .. } => {
            let (body, truncated) = truncate_notification_output(output);
            ("completed", None, body, truncated)
        },
        ChildOutcome::Failed { error } => ("failed", Some(error.as_str()), String::new(), false),
        ChildOutcome::Aborted => ("aborted", Some("aborted"), String::new(), false),
        ChildOutcome::TimedOut => ("timed_out", Some("timed out"), String::new(), false),
    };
    format_background_agent_notification(
        guard.child_session_id().as_str(),
        guard.tool_call_id(),
        status,
        error,
        guard.summary_hint(),
        &output_body,
        output_truncated,
    )
}

fn format_background_agent_notification(
    child_session_id: &str,
    tool_call_id: Option<&str>,
    status: &str,
    error: Option<&str>,
    summary_hint: Option<&str>,
    output_body: &str,
    output_truncated: bool,
) -> String {
    let tool_call_line = tool_call_id
        .map(|id| {
            let id = escape_notification_text(id);
            format!("\n<tool-call-id>{id}</tool-call-id>")
        })
        .unwrap_or_default();
    let error_line = error
        .map(|error| {
            let error = escape_notification_text(error);
            format!("\n<error>{error}</error>")
        })
        .unwrap_or_default();
    let output_truncated_line = if output_truncated {
        format!(
            "\n<output-truncated>Showing last {AGENT_NOTIFICATION_OUTPUT_MAX_BYTES} bytes; child \
             session transcript may contain more.</output-truncated>"
        )
    } else {
        String::new()
    };
    let output_section = if output_body.trim().is_empty() {
        String::new()
    } else {
        format!(
            "\n<output>{cdata}</output>{output_truncated_line}",
            cdata = wrap_agent_output_cdata(output_body),
        )
    };
    let summary = summary_hint
        .filter(|summary| !summary.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("Background agent task {status}"));
    let child_session_id = escape_notification_text(child_session_id);
    let summary = escape_notification_text(&summary);
    format!(
        concat!(
            "<background-agent-notification>",
            "\n<child-session-id>{child_session_id}</child-session-id>{tool_call_line}",
            "\n<status>{status}</status>{error_line}{output_section}",
            "\n<summary>{summary}</summary>",
            "\n</background-agent-notification>",
        ),
        child_session_id = child_session_id,
        tool_call_line = tool_call_line,
        status = status,
        error_line = error_line,
        output_section = output_section,
        summary = summary,
    )
}

fn truncate_notification_output(text: &str) -> (String, bool) {
    if text.len() <= AGENT_NOTIFICATION_OUTPUT_MAX_BYTES {
        return (text.to_owned(), false);
    }
    let mut start = text.len() - AGENT_NOTIFICATION_OUTPUT_MAX_BYTES;
    while start < text.len() && !text.is_char_boundary(start) {
        start += 1;
    }
    (text[start..].to_owned(), true)
}

fn wrap_agent_output_cdata(text: &str) -> String {
    if !text.contains("]]>") {
        return format!("<![CDATA[\n{text}\n]]>");
    }
    let escaped = text.replace("]]>", "]]]]><![CDATA[>");
    format!("<![CDATA[\n{escaped}\n]]>")
}

fn escape_notification_text(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completion_is_first_write_wins() {
        let (tx, rx) = watch::channel(None);
        try_set_completion(
            &tx,
            ChildCompletion {
                outcome: ChildOutcome::Completed {
                    output: "first".into(),
                    user_message_id: None,
                    assistant_message_id: None,
                },
                finalization: None,
            },
        );
        try_set_completion(
            &tx,
            ChildCompletion {
                outcome: ChildOutcome::Failed {
                    error: "second".into(),
                },
                finalization: None,
            },
        );
        assert_eq!(
            rx.borrow()
                .as_ref()
                .map(|completion| completion.outcome.clone()),
            Some(ChildOutcome::Completed {
                output: "first".into(),
                user_message_id: None,
                assistant_message_id: None,
            })
        );
    }

    #[test]
    fn background_agent_notification_includes_structured_output() {
        let message = format_background_agent_notification(
            "child-<1>&",
            Some("call-<9>"),
            "completed",
            None,
            Some("explore <task> & report"),
            "findings here",
            false,
        );
        assert!(message.contains("<child-session-id>child-&lt;1&gt;&amp;</child-session-id>"));
        assert!(message.contains("<tool-call-id>call-&lt;9&gt;</tool-call-id>"));
        assert!(message.contains("<status>completed</status>"));
        assert!(message.contains("findings here"));
        assert!(message.contains("\n<summary>explore &lt;task&gt; &amp; report</summary>"));
    }

    #[test]
    fn truncate_notification_output_respects_utf8_char_boundary() {
        // AGENT_NOTIFICATION_OUTPUT_MAX_BYTES = 16384 (16384 % 3 == 1); prefixing "a" makes
        // (text.len() - MAX) land on a continuation byte of a 3-byte Chinese character.
        let text = format!("a{}", "中".repeat(AGENT_NOTIFICATION_OUTPUT_MAX_BYTES));
        let (output, truncated) = truncate_notification_output(&text);
        assert!(truncated);
        assert!(output.len() <= AGENT_NOTIFICATION_OUTPUT_MAX_BYTES);
        assert!(!output.contains('\u{FFFD}'));
        assert!(text.ends_with(&output));
    }

    #[tokio::test]
    async fn completion_retry_is_single_flight_backs_off_and_terminates_at_cap() {
        let handle = tokio::spawn(async { tokio::time::sleep(Duration::from_secs(60)).await })
            .abort_handle();
        let (completion_tx, completion_rx) = watch::channel(None);
        let guard = Arc::new(ChildSessionCompletionGuard {
            config: ChildSessionCompletionConfig {
                child_session_id: SessionId::from("child-1"),
                parent_session_id: SessionId::from("parent-1"),
                turn_id: TurnId::from("turn-1"),
                cleanup: ChildCleanup::Keep,
                notify_on_complete: None,
                tool_call_id: None,
            },
            completion_tx,
            completion_rx,
            shutdown_handle: TurnShutdownHandle::new(
                tokio_util::sync::CancellationToken::new(),
                handle,
            ),
            child_settled: AtomicBool::new(false),
            force_recycle: AtomicBool::new(false),
            retry_attempt: AtomicU32::new(0),
            retry_scheduled: AtomicBool::new(false),
            terminal_tx: Mutex::new(None),
        });

        let CompletionRetrySchedule::Scheduled {
            delay: first_delay,
            attempt: first_attempt,
            slot: first_slot,
        } = guard.begin_completion_retry()
        else {
            panic!("first retry must be scheduled");
        };
        assert_eq!(first_attempt, 1);
        assert_eq!(
            first_delay,
            Duration::from_millis(COMPLETION_RETRY_INITIAL_MS)
        );
        assert!(matches!(
            guard.begin_completion_retry(),
            CompletionRetrySchedule::AlreadyScheduled
        ));
        drop(first_slot);

        let mut last_delay = first_delay;
        for expected_attempt in 2..=MAX_COMPLETION_RETRY_ATTEMPTS {
            let CompletionRetrySchedule::Scheduled {
                delay,
                attempt,
                slot,
            } = guard.begin_completion_retry()
            else {
                panic!("attempt {expected_attempt} must be scheduled");
            };
            assert_eq!(attempt, expected_attempt);
            assert!(delay >= last_delay);
            last_delay = delay;
            drop(slot);
        }

        assert!(matches!(
            guard.begin_completion_retry(),
            CompletionRetrySchedule::Exhausted {
                attempts: MAX_COMPLETION_RETRY_ATTEMPTS
            }
        ));
        guard.shutdown_handle.force_kill();
    }
}
