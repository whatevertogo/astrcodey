//! Session-owned process handles.

use std::{
    collections::{HashMap, VecDeque},
    sync::Arc,
    time::Duration,
};

use astrcode_core::sandbox::SandboxPolicy;
use astrcode_extension_sdk::{
    host::{
        HOST_PROCESS_MAX_WAIT_MS, HostProcessHandleOutput, HostProcessInputAction,
        HostProcessInputRequest, HostProcessLifetime, HostProcessListOutput, HostProcessReadOutput,
        HostProcessReadRequest, HostProcessStartRequest, HostProcessState, HostProcessStatusOutput,
        HostProcessTargetRequest,
    },
    wire::{ErrorPayload, WireErrorCode},
};
use parking_lot::Mutex;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    sync::{Mutex as AsyncMutex, Notify, OwnedSemaphorePermit, Semaphore},
};
use tokio_util::sync::CancellationToken;

use super::{
    ExtensionInstanceId,
    process::{resolve_cwd, spawn_for_sandbox, take_pipe, validated_timeout},
};
use crate::process_supervision::{ChildInput, ChildOutput, SupervisedChild};

const MAX_SESSION_PROCESSES: usize = 8;
const MAX_SESSION_PROCESS_HANDLES: usize = 64;
const MAX_BUFFER_BYTES: usize = 1024 * 1024;
const HEAD_BUFFER_BYTES: usize = 256 * 1024;
const TAIL_BUFFER_BYTES: usize = MAX_BUFFER_BYTES - HEAD_BUFFER_BYTES;
const TERMINATION_GRACE: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
enum ProcessTermination {
    Exited,
    TimedOut,
    Killed,
    Cancelled,
}

pub(super) fn into_utf8_lossy(bytes: Vec<u8>) -> String {
    match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(error) => String::from_utf8_lossy(error.as_bytes()).into_owned(),
    }
}

#[derive(Default)]
struct IncrementalOutput {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    dropped_bytes: usize,
}

impl IncrementalOutput {
    fn append(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        if self.tail.is_empty() && self.dropped_bytes == 0 && self.head.len() < HEAD_BUFFER_BYTES {
            let head_room = HEAD_BUFFER_BYTES - self.head.len();
            let head_take = head_room.min(chunk.len());
            self.head.extend_from_slice(&chunk[..head_take]);
            let rest = &chunk[head_take..];
            if rest.is_empty() {
                return;
            }
            self.append_tail(rest);
        } else {
            self.append_tail(chunk);
        }
    }

    fn append_tail(&mut self, chunk: &[u8]) {
        if chunk.len() >= TAIL_BUFFER_BYTES {
            let excess = chunk.len() - TAIL_BUFFER_BYTES;
            self.dropped_bytes = self
                .dropped_bytes
                .saturating_add(self.tail.len())
                .saturating_add(excess);
            self.tail.clear();
            self.tail.extend(&chunk[excess..]);
            return;
        }
        let total = self.tail.len().saturating_add(chunk.len());
        if total > TAIL_BUFFER_BYTES {
            let overflow = total - TAIL_BUFFER_BYTES;
            self.tail.drain(..overflow);
            self.dropped_bytes = self.dropped_bytes.saturating_add(overflow);
        }
        self.tail.extend(chunk);
    }

    fn take(&mut self, retain_incomplete_utf8: bool) -> (String, usize) {
        let mut head = std::mem::take(&mut self.head);
        let mut tail = std::mem::take(&mut self.tail);
        let dropped = std::mem::take(&mut self.dropped_bytes);

        if retain_incomplete_utf8 {
            if !tail.is_empty() {
                let tail_slice = tail.make_contiguous();
                if let Some(start) = incomplete_utf8_start(tail_slice) {
                    self.head.extend_from_slice(&tail_slice[start..]);
                    tail.truncate(start);
                }
            } else if let Some(start) = incomplete_utf8_start(&head) {
                self.head = head.split_off(start);
            }
        }

        if dropped == 0 {
            let (first, second) = tail.as_slices();
            head.reserve(first.len() + second.len());
            head.extend_from_slice(first);
            head.extend_from_slice(second);
            return (into_utf8_lossy(head), 0);
        }

        let tail_slice = tail.make_contiguous();
        let head_clean_len = incomplete_utf8_start(&head).unwrap_or(head.len());
        let tail_start = leading_utf8_continuation_bytes(tail_slice);
        let head_text = String::from_utf8_lossy(&head[..head_clean_len]);
        let tail_text = String::from_utf8_lossy(&tail_slice[tail_start..]);
        let total_dropped = dropped
            .saturating_add(head.len() - head_clean_len)
            .saturating_add(tail_start);
        (
            format!(
                "{head_text}\n... [truncated {total_dropped} bytes from middle] ...\n{tail_text}"
            ),
            total_dropped,
        )
    }

    fn is_empty(&self) -> bool {
        self.dropped_bytes == 0
            && self.tail.is_empty()
            && (self.head.is_empty() || incomplete_utf8_start(&self.head) == Some(0))
    }
}

fn leading_utf8_continuation_bytes(bytes: &[u8]) -> usize {
    bytes
        .iter()
        .take(3)
        .take_while(|byte| (**byte & 0b1100_0000) == 0b1000_0000)
        .count()
}

fn incomplete_utf8_start(bytes: &[u8]) -> Option<usize> {
    (bytes.len().saturating_sub(3)..bytes.len()).find(|start| {
        std::str::from_utf8(&bytes[*start..])
            .is_err_and(|error| error.valid_up_to() == 0 && error.error_len().is_none())
    })
}

#[derive(Default)]
struct ProcessOutputState {
    stdout: IncrementalOutput,
    stderr: IncrementalOutput,
    combined: IncrementalOutput,
    running: bool,
    status: Option<i32>,
    termination: Option<ProcessTermination>,
    finished_at: Option<std::time::Instant>,
}

struct ProcessController {
    stdin: Arc<AsyncMutex<Option<ChildInput>>>,
    cancel: CancellationToken,
}

enum ProcessLifetimeOwner {
    Call(CancellationToken),
    Session,
}

struct ProcessEntry {
    id: String,
    session_id: String,
    extension_instance_id: ExtensionInstanceId,
    sandbox_fingerprint: Option<u64>,
    output: Mutex<ProcessOutputState>,
    output_changed: Notify,
    requested_termination: Mutex<Option<ProcessTermination>>,
    lifetime_owner: Mutex<ProcessLifetimeOwner>,
    controller: ProcessController,
    handle_permit: Mutex<Option<OwnedSemaphorePermit>>,
}

impl ProcessEntry {
    fn status(&self) -> HostProcessStatusOutput {
        let output = self.output.lock();
        HostProcessStatusOutput {
            id: self.id.clone(),
            state: process_state(&output),
        }
    }

    fn has_unread_output_or_stopped(&self) -> bool {
        let output = self.output.lock();
        !output.running
            || !output.stdout.is_empty()
            || !output.stderr.is_empty()
            || !output.combined.is_empty()
    }

    fn take_output(&self) -> HostProcessReadOutput {
        let mut output = self.output.lock();
        let retain_incomplete_utf8 = output.running;
        let (stdout, stdout_dropped) = output.stdout.take(retain_incomplete_utf8);
        let (stderr, stderr_dropped) = output.stderr.take(retain_incomplete_utf8);
        let (combined, combined_dropped) = output.combined.take(retain_incomplete_utf8);
        HostProcessReadOutput {
            id: self.id.clone(),
            stdout,
            stderr,
            combined,
            dropped_bytes: stdout_dropped
                .saturating_add(stderr_dropped)
                .max(combined_dropped),
            state: process_state(&output),
        }
    }

    fn append_stdout(&self, chunk: &[u8]) {
        let mut output = self.output.lock();
        output.stdout.append(chunk);
        output.combined.append(chunk);
        drop(output);
        self.output_changed.notify_waiters();
    }

    fn append_stderr(&self, chunk: &[u8]) {
        let mut output = self.output.lock();
        output.stderr.append(chunk);
        output.combined.append(chunk);
        drop(output);
        self.output_changed.notify_waiters();
    }

    fn finish(&self, status: Option<i32>, termination: ProcessTermination) {
        let mut output = self.output.lock();
        if !output.running && output.termination.is_some() {
            return;
        }
        output.running = false;
        if status.is_some() || output.status.is_none() {
            output.status = status;
        }
        output.termination = Some(termination);
        output.finished_at = Some(std::time::Instant::now());
        drop(output);
        self.output_changed.notify_waiters();
    }

    fn release_handle_permit(&self) {
        let _ = self.handle_permit.lock().take();
    }

    fn cancel(&self, termination: ProcessTermination) {
        self.request_termination(termination);
        self.controller.cancel.cancel();
    }

    fn request_termination(&self, termination: ProcessTermination) {
        self.requested_termination.lock().get_or_insert(termination);
    }

    fn is_owned_by(&self, session_id: &str, extension_instance_id: ExtensionInstanceId) -> bool {
        self.session_id == session_id && self.extension_instance_id == extension_instance_id
    }

    fn is_call_owned(&self) -> bool {
        matches!(*self.lifetime_owner.lock(), ProcessLifetimeOwner::Call(_))
    }

    fn promote(&self) -> Result<(), ErrorPayload> {
        let mut owner = self.lifetime_owner.lock();
        match &*owner {
            ProcessLifetimeOwner::Session => Ok(()),
            ProcessLifetimeOwner::Call(cancellation) if cancellation.is_cancelled() => {
                Err(ErrorPayload::new(
                    WireErrorCode::Cancelled,
                    "process invocation was cancelled before it could be promoted",
                ))
            },
            ProcessLifetimeOwner::Call(_) => {
                *owner = ProcessLifetimeOwner::Session;
                Ok(())
            },
        }
    }
}

fn process_state(output: &ProcessOutputState) -> HostProcessState {
    match output.termination {
        None => HostProcessState::Running {},
        Some(ProcessTermination::Exited) => HostProcessState::Exited {
            status: output.status,
        },
        Some(ProcessTermination::TimedOut) => HostProcessState::TimedOut {
            status: output.status,
        },
        Some(ProcessTermination::Killed) => HostProcessState::Killed {
            status: output.status,
        },
        Some(ProcessTermination::Cancelled) => HostProcessState::Cancelled {
            status: output.status,
        },
    }
}

struct InFlightStart {
    session_id: String,
    extension_instance_id: ExtensionInstanceId,
    cancelled: bool,
}

#[derive(Default)]
struct ProcessRegistry {
    entries: HashMap<String, Arc<ProcessEntry>>,
    in_flight: HashMap<u64, InFlightStart>,
    next_start_id: u64,
}

struct InFlightStartGuard<'a> {
    registry: &'a Mutex<ProcessRegistry>,
    start_id: u64,
    active: bool,
}

impl<'a> InFlightStartGuard<'a> {
    fn register(
        registry: &'a Mutex<ProcessRegistry>,
        session_id: &str,
        extension_instance_id: ExtensionInstanceId,
    ) -> Self {
        let mut guard = registry.lock();
        let start_id = guard.next_start_id;
        guard.next_start_id = guard.next_start_id.wrapping_add(1);
        guard.in_flight.insert(
            start_id,
            InFlightStart {
                session_id: session_id.to_owned(),
                extension_instance_id,
                cancelled: false,
            },
        );
        Self {
            registry,
            start_id,
            active: true,
        }
    }

    /// Atomically finishes the in-flight start and inserts `entry` unless a concurrent
    /// `cleanup_session`/`cleanup_extension` cancelled it while spawning.
    fn finish_and_insert(mut self, id: String, entry: Arc<ProcessEntry>) -> bool {
        self.active = false;
        let mut guard = self.registry.lock();
        let cancelled = guard
            .in_flight
            .remove(&self.start_id)
            .is_none_or(|state| state.cancelled);
        if cancelled {
            return false;
        }
        guard.entries.insert(id, entry);
        true
    }
}

impl Drop for InFlightStartGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            self.registry.lock().in_flight.remove(&self.start_id);
        }
    }
}

#[derive(Default)]
pub(super) struct ProcessHandleStore {
    entries: Mutex<ProcessRegistry>,
    session_process_permits: Mutex<HashMap<String, Arc<Semaphore>>>,
    session_handle_permits: Mutex<HashMap<String, Arc<Semaphore>>>,
}

impl ProcessHandleStore {
    pub(super) async fn start(
        &self,
        request: HostProcessStartRequest,
        working_dir: Option<&str>,
        sandbox: Option<&SandboxPolicy>,
        session_id: &str,
        extension_instance_id: ExtensionInstanceId,
        call_cancellation: Option<&CancellationToken>,
    ) -> Result<HostProcessHandleOutput, ErrorPayload> {
        let timeout = validate_start_request(&request)?;
        let lifetime_owner = match request.lifetime {
            HostProcessLifetime::Call => {
                ProcessLifetimeOwner::Call(call_cancellation.cloned().ok_or_else(|| {
                    ErrorPayload::new(
                        WireErrorCode::ContextUnavailable,
                        "call-owned process requires invocation cancellation",
                    )
                })?)
            },
            HostProcessLifetime::Session => ProcessLifetimeOwner::Session,
        };
        let in_flight =
            InFlightStartGuard::register(&self.entries, session_id, extension_instance_id);
        let working_dir = working_dir.map(str::to_owned);
        let relative_cwd = request.cwd.clone();
        let cwd = super::run_blocking_io(move || {
            resolve_cwd(working_dir.as_deref(), relative_cwd.as_deref())
        })
        .await?;
        if let Some(policy) = sandbox
            && let Err(denial) = policy.check_read(&cwd)
        {
            return Err(ErrorPayload::new(
                WireErrorCode::SandboxDenied,
                denial.format_llm_error(),
            ));
        }
        let handle_semaphore = self
            .session_handle_permits
            .lock()
            .entry(session_id.to_owned())
            .or_insert_with(|| Arc::new(Semaphore::new(MAX_SESSION_PROCESS_HANDLES)))
            .clone();
        let handle_permit = match handle_semaphore.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                self.evict_oldest_finished_handle(session_id);
                handle_semaphore
                    .try_acquire_owned()
                    .map_err(|_| process_handle_limit_error())?
            },
        };
        let process_permit = self
            .session_process_permits
            .lock()
            .entry(session_id.to_owned())
            .or_insert_with(|| Arc::new(Semaphore::new(MAX_SESSION_PROCESSES)))
            .clone()
            .try_acquire_owned()
            .map_err(|_| process_limit_error())?;
        let mut child =
            spawn_for_sandbox(&request.command, &request.args, &cwd, true, sandbox).await?;
        let stdin = take_pipe(child.take_stdin(), "stdin")?;
        let stdout = take_pipe(child.take_stdout(), "stdout")?;
        let stderr = take_pipe(child.take_stderr(), "stderr")?;
        let stdin = Arc::new(AsyncMutex::new(Some(stdin)));
        let cancel = CancellationToken::new();
        let id = format!("process-{}", uuid::Uuid::new_v4());
        let entry = Arc::new(ProcessEntry {
            id: id.clone(),
            session_id: session_id.to_owned(),
            extension_instance_id,
            sandbox_fingerprint: sandbox.map(SandboxPolicy::fingerprint),
            output: Mutex::new(ProcessOutputState {
                running: true,
                ..Default::default()
            }),
            output_changed: Notify::new(),
            requested_termination: Mutex::new(None),
            lifetime_owner: Mutex::new(lifetime_owner),
            controller: ProcessController {
                stdin: Arc::clone(&stdin),
                cancel: cancel.clone(),
            },
            handle_permit: Mutex::new(Some(handle_permit)),
        });
        if !in_flight.finish_and_insert(id.clone(), Arc::clone(&entry)) {
            entry.release_handle_permit();
            let _ = child.terminate(TERMINATION_GRACE).await;
            drop(process_permit);
            return Err(ErrorPayload::new(
                WireErrorCode::Cancelled,
                "process owner was cleaned up during startup",
            ));
        }

        let task_entry = Arc::clone(&entry);
        tokio::spawn(async move {
            let _permit = process_permit;
            run_pipe_process(task_entry, child, stdout, stderr, stdin, cancel, timeout).await;
        });
        Ok(HostProcessHandleOutput { id })
    }

    pub(super) async fn read(
        &self,
        request: HostProcessReadRequest,
        session_id: &str,
        extension_instance_id: ExtensionInstanceId,
        expected_sandbox_fingerprint: Option<u64>,
        cancellation: Option<&CancellationToken>,
    ) -> Result<HostProcessReadOutput, ErrorPayload> {
        let wait_ms = request.wait_ms.unwrap_or(0);
        if wait_ms > HOST_PROCESS_MAX_WAIT_MS {
            return Err(ErrorPayload::new(
                WireErrorCode::InvalidInput,
                format!("wait_ms must not exceed {HOST_PROCESS_MAX_WAIT_MS}"),
            ));
        }
        let entry = self.owned_entry(&request.id, session_id, extension_instance_id)?;
        ensure_sandbox_fingerprint_matches(&entry, expected_sandbox_fingerprint)?;
        if cancellation.is_some_and(CancellationToken::is_cancelled) {
            return Err(self.cancel_read(&request.id, &entry));
        }
        if wait_ms > 0 {
            let notified = entry.output_changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !entry.has_unread_output_or_stopped() {
                let wait = tokio::time::sleep(Duration::from_millis(wait_ms));
                tokio::pin!(wait);
                tokio::select! {
                    biased;
                    () = async {
                        match cancellation {
                            Some(token) => token.cancelled().await,
                            None => std::future::pending().await,
                        }
                    } => return Err(self.cancel_read(&request.id, &entry)),
                    () = &mut notified => {},
                    () = &mut wait => {},
                }
            }
        }
        let output = entry.take_output();
        if !output.state.is_running() {
            self.remove_entry_if_same(&request.id, &entry);
        }
        Ok(output)
    }

    fn cancel_read(&self, id: &str, entry: &Arc<ProcessEntry>) -> ErrorPayload {
        if entry.is_call_owned() {
            self.remove_entry_if_same(id, entry);
            entry.cancel(ProcessTermination::Cancelled);
        }
        ErrorPayload::new(WireErrorCode::Cancelled, "process read cancelled")
    }

    pub(super) async fn input(
        &self,
        request: HostProcessInputRequest,
        session_id: &str,
        extension_instance_id: ExtensionInstanceId,
        expected_sandbox_fingerprint: Option<u64>,
        cancellation: Option<&CancellationToken>,
    ) -> Result<(), ErrorPayload> {
        let entry = self.owned_entry(&request.id, session_id, extension_instance_id)?;
        ensure_sandbox_fingerprint_matches(&entry, expected_sandbox_fingerprint)?;
        let deadline = tokio::time::Instant::now() + super::HOST_INVOKE_TIMEOUT;
        let operation = async {
            match request.action {
                HostProcessInputAction::Write { input } => {
                    let mut stdin = entry.controller.stdin.lock().await;
                    let stdin = stdin
                        .as_mut()
                        .ok_or_else(|| process_not_running(&request.id))?;
                    stdin.write_all(input.as_bytes()).await.map_err(|error| {
                        ErrorPayload::new(WireErrorCode::StdinFailed, error.to_string())
                    })?;
                    stdin.flush().await.map_err(|error| {
                        ErrorPayload::new(WireErrorCode::StdinFailed, error.to_string())
                    })
                },
                HostProcessInputAction::Close => {
                    entry.controller.stdin.lock().await.take();
                    Ok(())
                },
            }
        };
        super::run_until_deadline(
            operation,
            deadline,
            cancellation,
            || ErrorPayload::new(WireErrorCode::Timeout, "process stdin write timed out"),
            || ErrorPayload::new(WireErrorCode::Cancelled, "process stdin write cancelled"),
        )
        .await
    }

    pub(super) fn status(
        &self,
        request: HostProcessTargetRequest,
        session_id: &str,
        extension_instance_id: ExtensionInstanceId,
    ) -> Result<HostProcessStatusOutput, ErrorPayload> {
        Ok(self
            .owned_entry(&request.id, session_id, extension_instance_id)?
            .status())
    }

    pub(super) fn promote(
        &self,
        request: HostProcessTargetRequest,
        session_id: &str,
        extension_instance_id: ExtensionInstanceId,
        expected_sandbox_fingerprint: Option<u64>,
    ) -> Result<(), ErrorPayload> {
        let entry = self.owned_entry(&request.id, session_id, extension_instance_id)?;
        ensure_sandbox_fingerprint_matches(&entry, expected_sandbox_fingerprint)?;
        if let Err(error) = entry.promote() {
            self.remove_entry_if_same(&request.id, &entry);
            entry.cancel(ProcessTermination::Cancelled);
            return Err(error);
        }
        Ok(())
    }

    pub(super) fn kill(
        &self,
        request: HostProcessTargetRequest,
        session_id: &str,
        extension_instance_id: ExtensionInstanceId,
    ) -> Result<(), ErrorPayload> {
        let entry = self.remove_owned_entry(&request.id, session_id, extension_instance_id)?;
        entry.cancel(ProcessTermination::Killed);
        Ok(())
    }

    pub(super) fn list(
        &self,
        session_id: &str,
        extension_instance_id: ExtensionInstanceId,
    ) -> HostProcessListOutput {
        let mut processes = self
            .entries
            .lock()
            .entries
            .values()
            .filter(|entry| entry.is_owned_by(session_id, extension_instance_id))
            .map(|entry| entry.status())
            .collect::<Vec<_>>();
        processes.sort_by(|left, right| left.id.cmp(&right.id));
        HostProcessListOutput { processes }
    }

    pub(super) fn cleanup_session(&self, session_id: &str) {
        let entries = {
            let mut registry = self.entries.lock();
            for pending in registry.in_flight.values_mut() {
                if pending.session_id == session_id {
                    pending.cancelled = true;
                }
            }
            registry
                .entries
                .extract_if(|_, entry| entry.session_id == session_id)
                .map(|(_, entry)| entry)
                .collect::<Vec<_>>()
        };
        self.session_process_permits.lock().remove(session_id);
        self.session_handle_permits.lock().remove(session_id);
        for entry in entries {
            entry.release_handle_permit();
            entry.cancel(ProcessTermination::Killed);
        }
    }

    pub(super) fn cleanup_extension(&self, extension_instance_id: ExtensionInstanceId) {
        let entries = {
            let mut registry = self.entries.lock();
            for pending in registry.in_flight.values_mut() {
                if pending.extension_instance_id == extension_instance_id {
                    pending.cancelled = true;
                }
            }
            registry
                .entries
                .extract_if(|_, entry| entry.extension_instance_id == extension_instance_id)
                .map(|(_, entry)| entry)
                .collect::<Vec<_>>()
        };
        for entry in entries {
            entry.release_handle_permit();
            entry.cancel(ProcessTermination::Killed);
        }
    }

    fn owned_entry(
        &self,
        id: &str,
        session_id: &str,
        extension_instance_id: ExtensionInstanceId,
    ) -> Result<Arc<ProcessEntry>, ErrorPayload> {
        self.entries
            .lock()
            .entries
            .get(id)
            .filter(|entry| entry.is_owned_by(session_id, extension_instance_id))
            .cloned()
            .ok_or_else(|| unknown_process(id))
    }

    fn remove_owned_entry(
        &self,
        id: &str,
        session_id: &str,
        extension_instance_id: ExtensionInstanceId,
    ) -> Result<Arc<ProcessEntry>, ErrorPayload> {
        let mut registry = self.entries.lock();
        let owned = registry
            .entries
            .get(id)
            .is_some_and(|entry| entry.is_owned_by(session_id, extension_instance_id));
        if !owned {
            return Err(unknown_process(id));
        }
        let removed = registry
            .entries
            .remove(id)
            .ok_or_else(|| unknown_process(id))?;
        drop(registry);
        removed.release_handle_permit();
        Ok(removed)
    }

    fn remove_entry_if_same(&self, id: &str, expected: &Arc<ProcessEntry>) {
        let removed = {
            let mut registry = self.entries.lock();
            if registry
                .entries
                .get(id)
                .is_some_and(|entry| Arc::ptr_eq(entry, expected))
            {
                registry.entries.remove(id)
            } else {
                None
            }
        };
        if let Some(entry) = removed {
            entry.release_handle_permit();
        }
    }

    fn evict_oldest_finished_handle(&self, session_id: &str) -> bool {
        let victim_id = {
            let registry = self.entries.lock();
            registry
                .entries
                .values()
                .filter(|entry| entry.session_id == session_id)
                .filter_map(|entry| {
                    let output = entry.output.lock();
                    (!output.running).then_some((output.finished_at, entry.id.clone()))
                })
                .min_by(|(a_time, a_id), (b_time, b_id)| a_time.cmp(b_time).then(a_id.cmp(b_id)))
                .map(|(_, id)| id)
        };
        let Some(victim_id) = victim_id else {
            return false;
        };
        let removed = self.entries.lock().entries.remove(&victim_id);
        if let Some(entry) = removed {
            // Release permit immediately so the next start does not race with task drop.
            entry.release_handle_permit();
            true
        } else {
            false
        }
    }
}

impl Drop for ProcessHandleStore {
    fn drop(&mut self) {
        let registry = self.entries.get_mut();
        for pending in registry.in_flight.values_mut() {
            pending.cancelled = true;
        }
        for (_, entry) in registry.entries.drain() {
            entry.release_handle_permit();
            entry.cancel(ProcessTermination::Killed);
        }
    }
}

async fn run_pipe_process(
    entry: Arc<ProcessEntry>,
    mut child: SupervisedChild,
    stdout: ChildOutput,
    stderr: ChildOutput,
    stdin: Arc<AsyncMutex<Option<ChildInput>>>,
    cancellation: CancellationToken,
    timeout: Option<Duration>,
) {
    let readers = async {
        tokio::join!(
            pump_output(stdout, Arc::clone(&entry), false),
            pump_output(stderr, Arc::clone(&entry), true),
        );
    };
    tokio::pin!(readers);
    let deadline = timeout.map(|timeout| tokio::time::Instant::now() + timeout);

    enum FirstCompletion {
        Child(Option<i32>),
        Readers,
        Terminate(ProcessTermination),
    }

    let first = tokio::select! {
        status = child.wait() => FirstCompletion::Child(status.ok().and_then(|status| status.code())),
        () = &mut readers => FirstCompletion::Readers,
        termination = requested_termination(Arc::clone(&entry), cancellation.clone(), deadline) => {
            FirstCompletion::Terminate(termination)
        },
    };
    let (status, termination) = match first {
        FirstCompletion::Child(status) => {
            tokio::select! {
                () = &mut readers => (status, ProcessTermination::Exited),
                termination = requested_termination(Arc::clone(&entry), cancellation, deadline) => {
                    let terminated = terminate_and_drain(&mut child, &mut readers).await;
                    (terminated.or(status), termination)
                },
            }
        },
        FirstCompletion::Readers => {
            tokio::select! {
                status = child.wait() => (
                    status.ok().and_then(|status| status.code()),
                    ProcessTermination::Exited,
                ),
                termination = requested_termination(Arc::clone(&entry), cancellation, deadline) => (
                    child.terminate(TERMINATION_GRACE).await.ok().and_then(|status| status.code()),
                    termination,
                ),
            }
        },
        FirstCompletion::Terminate(termination) => (
            terminate_and_drain(&mut child, &mut readers).await,
            termination,
        ),
    };
    stdin.lock().await.take();
    entry.finish(status, termination);
}

async fn terminate_and_drain(
    child: &mut SupervisedChild,
    readers: impl std::future::Future<Output = ()>,
) -> Option<i32> {
    let status = child
        .terminate(TERMINATION_GRACE)
        .await
        .ok()
        .and_then(|status| status.code());
    if tokio::time::timeout(TERMINATION_GRACE, readers)
        .await
        .is_err()
    {
        tracing::warn!("timed out draining process pipe readers after termination");
    }
    status
}

async fn requested_termination(
    entry: Arc<ProcessEntry>,
    cancellation: CancellationToken,
    deadline: Option<tokio::time::Instant>,
) -> ProcessTermination {
    tokio::select! {
        biased;
        () = cancellation.cancelled() => entry
            .requested_termination
            .lock()
            .unwrap_or(ProcessTermination::Killed),
        () = call_owner_cancelled(&entry) => ProcessTermination::Cancelled,
        () = async {
            match deadline {
                Some(deadline) => tokio::time::sleep_until(deadline).await,
                None => std::future::pending().await,
            }
        } => ProcessTermination::TimedOut,
    }
}

async fn call_owner_cancelled(entry: &ProcessEntry) {
    let cancellation = {
        let owner = entry.lifetime_owner.lock();
        match &*owner {
            ProcessLifetimeOwner::Call(cancellation) => Some(cancellation.clone()),
            ProcessLifetimeOwner::Session => None,
        }
    };
    let Some(cancellation) = cancellation else {
        return std::future::pending().await;
    };
    cancellation.cancelled().await;
    if !entry.is_call_owned() {
        std::future::pending().await
    }
}

async fn pump_output(mut stream: impl AsyncRead + Unpin, entry: Arc<ProcessEntry>, stderr: bool) {
    let mut buffer = [0_u8; 8192];
    loop {
        match stream.read(&mut buffer).await {
            Ok(0) => return,
            Ok(read) if stderr => entry.append_stderr(&buffer[..read]),
            Ok(read) => entry.append_stdout(&buffer[..read]),
            Err(error) => {
                tracing::warn!(process_id = %entry.id, %error, "process output read failed");
                return;
            },
        }
    }
}

fn validate_start_request(
    request: &HostProcessStartRequest,
) -> Result<Option<Duration>, ErrorPayload> {
    if request.command.trim().is_empty() {
        return Err(ErrorPayload::new(
            WireErrorCode::InvalidInput,
            "command must not be empty",
        ));
    }
    request
        .timeout_ms
        .map(|timeout| validated_timeout(Some(timeout)))
        .transpose()
}

fn ensure_sandbox_fingerprint_matches(
    entry: &ProcessEntry,
    expected: Option<u64>,
) -> Result<(), ErrorPayload> {
    if let (Some(actual), Some(expected)) = (entry.sandbox_fingerprint, expected)
        && actual != expected
    {
        return Err(ErrorPayload::new(
            WireErrorCode::SandboxDenied,
            format!(
                "[SANDBOX_DENIED] Process handle `{}` was started under a different sandbox \
                 policy; kill it and start a new process under the current policy.",
                entry.id
            ),
        ));
    }
    Ok(())
}

fn unknown_process(id: &str) -> ErrorPayload {
    ErrorPayload::new(
        WireErrorCode::InvalidInput,
        format!("unknown process handle: {id}"),
    )
}

fn process_not_running(id: &str) -> ErrorPayload {
    ErrorPayload::new(
        WireErrorCode::ProcessFailed,
        format!("process is no longer running: {id}"),
    )
}

fn process_limit_error() -> ErrorPayload {
    ErrorPayload::new(
        WireErrorCode::PeerBusy,
        format!("at most {MAX_SESSION_PROCESSES} session processes may run concurrently"),
    )
}

fn process_handle_limit_error() -> ErrorPayload {
    ErrorPayload::new(
        WireErrorCode::PeerBusy,
        format!(
            "at most {MAX_SESSION_PROCESS_HANDLES} process handles may be retained per session; \
             read completed output or close unused handles"
        ),
    )
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn incremental_output_retains_incomplete_utf8_until_the_next_read() {
        let mut output = IncrementalOutput::default();
        let character = "你".as_bytes();
        output.append(&character[..2]);

        assert_eq!(output.take(true), (String::new(), 0));
        assert!(output.is_empty());

        output.append(&character[2..]);
        assert_eq!(output.take(true), ("你".into(), 0));
    }

    #[test]
    fn incremental_output_preserves_head_and_tail_when_buffer_overflows() {
        let mut output = IncrementalOutput::default();
        output.append(b"FIRST-ERROR-LINE\n");
        output.append(&vec![b'x'; MAX_BUFFER_BYTES]);
        output.append(b"\nFINAL-SUMMARY-LINE");

        let (text, dropped) = output.take(false);
        assert!(dropped > 0);
        assert!(text.starts_with("FIRST-ERROR-LINE\n"));
        assert!(text.contains("bytes from middle"));
        assert!(text.ends_with("\nFINAL-SUMMARY-LINE"));
    }

    #[test]
    fn evict_oldest_finished_handle_reclaims_permit_without_touching_running_entries() {
        let store = ProcessHandleStore::default();
        let owner = ExtensionInstanceId::new();
        let sem = Arc::new(Semaphore::new(2));
        store
            .session_handle_permits
            .lock()
            .insert("session-lru".into(), Arc::clone(&sem));

        let make_entry = |id: &str, running: bool, finished_at: Option<std::time::Instant>| {
            let permit = sem.clone().try_acquire_owned().unwrap();
            Arc::new(ProcessEntry {
                id: id.into(),
                session_id: "session-lru".into(),
                extension_instance_id: owner,
                sandbox_fingerprint: None,
                output: Mutex::new(ProcessOutputState {
                    running,
                    finished_at,
                    termination: (!running).then_some(ProcessTermination::Exited),
                    ..Default::default()
                }),
                output_changed: Notify::new(),
                requested_termination: Mutex::new(None),
                lifetime_owner: Mutex::new(ProcessLifetimeOwner::Session),
                controller: ProcessController {
                    stdin: Arc::new(AsyncMutex::new(None)),
                    cancel: CancellationToken::new(),
                },
                handle_permit: Mutex::new(Some(permit)),
            })
        };

        let earlier = std::time::Instant::now();
        let older_done = make_entry("proc-1", false, Some(earlier));
        let still_running = make_entry("proc-2", true, None);
        store
            .entries
            .lock()
            .entries
            .insert("proc-1".into(), older_done);
        store
            .entries
            .lock()
            .entries
            .insert("proc-2".into(), still_running);
        assert_eq!(sem.available_permits(), 0);

        assert!(store.evict_oldest_finished_handle("session-lru"));
        assert_eq!(sem.available_permits(), 1);
        assert!(store.entries.lock().entries.contains_key("proc-2"));
        assert!(!store.entries.lock().entries.contains_key("proc-1"));
        assert!(!store.evict_oldest_finished_handle("session-lru"));
    }

    #[test]
    fn handle_deadlines_are_optional_but_explicit_values_are_validated() {
        let mut request = HostProcessStartRequest::new("command");
        assert_eq!(validate_start_request(&request).unwrap(), None);
        for (milliseconds, valid) in [(0, false), (1, true), (600_000, true), (600_001, false)] {
            request.timeout_ms = Some(milliseconds);
            let timeout = validate_start_request(&request);
            assert_eq!(timeout.is_ok(), valid);
            if valid {
                assert_eq!(timeout.unwrap(), Some(Duration::from_millis(milliseconds)));
            }
        }
    }

    #[tokio::test]
    async fn call_owned_process_requires_invocation_cancellation() {
        let store = ProcessHandleStore::default();
        let owner = ExtensionInstanceId::new();
        let mut request = HostProcessStartRequest::new("unused");
        request.lifetime = HostProcessLifetime::Call;
        let error = store
            .start(request, None, None, "session-a", owner, None)
            .await
            .expect_err("call-owned process requires cancellation ownership");
        assert_eq!(error.code_enum(), Some(WireErrorCode::ContextUnavailable));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelled_startup_releases_handles_before_zero_wait_read_or_promotion() {
        let workspace = tempdir().unwrap();
        let store = ProcessHandleStore::default();
        let owner = ExtensionInstanceId::new();
        for promote in [false, true] {
            let cancellation = CancellationToken::new();
            let mut request = HostProcessStartRequest::new("/bin/sh");
            request.args = vec!["-c".into(), "sleep 10".into()];
            request.lifetime = HostProcessLifetime::Call;
            let handle = store
                .start(
                    request,
                    workspace.path().to_str(),
                    None,
                    "session",
                    owner,
                    Some(&cancellation),
                )
                .await
                .unwrap();
            let entry = store.owned_entry(&handle.id, "session", owner).unwrap();
            cancellation.cancel();
            let error = if promote {
                store
                    .promote(
                        HostProcessTargetRequest { id: handle.id },
                        "session",
                        owner,
                        None,
                    )
                    .unwrap_err()
            } else {
                store
                    .read(
                        HostProcessReadRequest {
                            id: handle.id,
                            wait_ms: Some(0),
                        },
                        "session",
                        owner,
                        None,
                        Some(&cancellation),
                    )
                    .await
                    .unwrap_err()
            };
            assert_eq!(error.code_enum(), Some(WireErrorCode::Cancelled));
            assert!(store.list("session", owner).processes.is_empty());
            assert_eq!(
                store.session_handle_permits.lock()["session"].available_permits(),
                MAX_SESSION_PROCESS_HANDLES
            );
            drop(entry);
            let process_sem = Arc::clone(&store.session_process_permits.lock()["session"]);
            let all_permits = tokio::time::timeout(
                Duration::from_secs(4),
                process_sem.acquire_many_owned(MAX_SESSION_PROCESSES as u32),
            )
            .await
            .unwrap()
            .unwrap();
            drop(all_permits);
            assert_eq!(
                store.session_process_permits.lock()["session"].available_permits(),
                MAX_SESSION_PROCESSES
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn process_handles_are_incremental_and_owner_scoped() {
        let workspace = tempdir().expect("workspace");
        let store = ProcessHandleStore::default();
        let owner = ExtensionInstanceId::new();
        let replacement_owner = ExtensionInstanceId::new();
        let mut request = HostProcessStartRequest::new("/bin/sh");
        request.args = vec![
            "-c".into(),
            "printf first; sleep 0.05; printf second".into(),
        ];
        let started = store
            .start(
                request,
                workspace.path().to_str(),
                None,
                "session-a",
                owner,
                None,
            )
            .await
            .expect("start process");

        let denied = store
            .status(
                HostProcessTargetRequest {
                    id: started.id.clone(),
                },
                "session-b",
                owner,
            )
            .expect_err("another session must not see the handle");
        assert_eq!(denied.code_enum(), Some(WireErrorCode::InvalidInput));
        let denied = store
            .status(
                HostProcessTargetRequest {
                    id: started.id.clone(),
                },
                "session-a",
                replacement_owner,
            )
            .expect_err("a replacement generation must not see the old handle");
        assert_eq!(denied.code_enum(), Some(WireErrorCode::InvalidInput));

        let mut output = String::new();
        let mut running = true;
        let mut termination = None;
        for _ in 0..4 {
            let read = store
                .read(
                    HostProcessReadRequest {
                        id: started.id.clone(),
                        wait_ms: Some(1_000),
                    },
                    "session-a",
                    owner,
                    None,
                    None,
                )
                .await
                .expect("read process output");
            output.push_str(&read.combined);
            running = read.state.is_running();
            termination = Some(read.state);
            if !running {
                break;
            }
        }

        assert_eq!(output, "firstsecond");
        assert!(!running);
        assert_eq!(
            termination,
            Some(HostProcessState::Exited { status: Some(0) })
        );

        let call_cancellation = CancellationToken::new();
        let mut promoted_request = HostProcessStartRequest::new("/bin/sh");
        promoted_request.args = vec!["-c".into(), "sleep 0.05; printf survived".into()];
        promoted_request.lifetime = HostProcessLifetime::Call;
        let promoted = store
            .start(
                promoted_request,
                workspace.path().to_str(),
                None,
                "session-a",
                owner,
                Some(&call_cancellation),
            )
            .await
            .expect("start call-owned process");
        store
            .promote(
                HostProcessTargetRequest {
                    id: promoted.id.clone(),
                },
                "session-a",
                owner,
                None,
            )
            .expect("promote process");
        call_cancellation.cancel();

        let mut promoted_output = String::new();
        let mut promoted_running = true;
        for _ in 0..4 {
            let read = store
                .read(
                    HostProcessReadRequest {
                        id: promoted.id.clone(),
                        wait_ms: Some(1_000),
                    },
                    "session-a",
                    owner,
                    None,
                    None,
                )
                .await
                .expect("read promoted process");
            promoted_output.push_str(&read.combined);
            promoted_running = read.state.is_running();
            if !promoted_running {
                break;
            }
        }
        assert_eq!(promoted_output, "survived");
        assert!(!promoted_running);

        let mut stdin_request = HostProcessStartRequest::new("/bin/sh");
        stdin_request.args = vec!["-c".into(), "cat".into()];
        let stdin_process = store
            .start(
                stdin_request,
                workspace.path().to_str(),
                None,
                "session-a",
                owner,
                None,
            )
            .await
            .expect("start stdin process");
        store
            .input(
                HostProcessInputRequest::write(&stdin_process.id, "input through pipe"),
                "session-a",
                owner,
                None,
                None,
            )
            .await
            .expect("write stdin");
        store
            .input(
                HostProcessInputRequest::close(&stdin_process.id),
                "session-a",
                owner,
                None,
                None,
            )
            .await
            .expect("close stdin");
        let mut stdin_output = String::new();
        let mut stdin_running = true;
        for _ in 0..3 {
            let output = store
                .read(
                    HostProcessReadRequest {
                        id: stdin_process.id.clone(),
                        wait_ms: Some(1_000),
                    },
                    "session-a",
                    owner,
                    None,
                    None,
                )
                .await
                .expect("read stdin process");
            stdin_output.push_str(&output.combined);
            stdin_running = output.state.is_running();
            if !stdin_running {
                break;
            }
        }
        assert_eq!(stdin_output, "input through pipe");
        assert!(!stdin_running);

        let owner_cancellation = CancellationToken::new();
        let mut cancelled_request = HostProcessStartRequest::new("/bin/sh");
        cancelled_request.args = vec!["-c".into(), "sleep 5".into()];
        cancelled_request.lifetime = HostProcessLifetime::Call;
        let cancelled = store
            .start(
                cancelled_request,
                workspace.path().to_str(),
                None,
                "session-a",
                owner,
                Some(&owner_cancellation),
            )
            .await
            .expect("start cancellable process");
        let read_cancellation = CancellationToken::new();
        read_cancellation.cancel();
        let error = store
            .read(
                HostProcessReadRequest {
                    id: cancelled.id,
                    wait_ms: Some(1_000),
                },
                "session-a",
                owner,
                None,
                Some(&read_cancellation),
            )
            .await
            .expect_err("cancelled read must stop its call-owned process");
        assert_eq!(error.code_enum(), Some(WireErrorCode::Cancelled));
        assert!(
            store.list("session-a", owner).processes.is_empty(),
            "cancelled call-owned process must release its retained handle"
        );

        let mut old_generation_request = HostProcessStartRequest::new("/bin/sh");
        old_generation_request.args = vec!["-c".into(), "sleep 5".into()];
        let old_generation = store
            .start(
                old_generation_request,
                workspace.path().to_str(),
                None,
                "session-a",
                owner,
                None,
            )
            .await
            .expect("start old-generation process");
        let mut replacement_request = HostProcessStartRequest::new("/bin/sh");
        replacement_request.args = vec!["-c".into(), "sleep 5".into()];
        let replacement = store
            .start(
                replacement_request,
                workspace.path().to_str(),
                None,
                "session-a",
                replacement_owner,
                None,
            )
            .await
            .expect("start replacement-generation process");
        store.cleanup_extension(owner);
        assert!(store.list("session-a", owner).processes.is_empty());
        assert_eq!(
            store.list("session-a", replacement_owner).processes,
            [HostProcessStatusOutput {
                id: replacement.id,
                state: HostProcessState::Running {},
            }]
        );
        assert!(
            store
                .status(
                    HostProcessTargetRequest {
                        id: old_generation.id,
                    },
                    "session-a",
                    owner,
                )
                .is_err()
        );
        store.cleanup_extension(replacement_owner);

        let mut timeout_request = HostProcessStartRequest::new("/bin/sh");
        timeout_request.args = vec!["-c".into(), "sleep 1 & printf parent-exited".into()];
        timeout_request.timeout_ms = Some(10);
        let timed_out = store
            .start(
                timeout_request,
                workspace.path().to_str(),
                None,
                "session-a",
                owner,
                None,
            )
            .await
            .expect("start timed process");
        let first_timeout_output = store
            .read(
                HostProcessReadRequest {
                    id: timed_out.id.clone(),
                    wait_ms: Some(3_000),
                },
                "session-a",
                owner,
                None,
                None,
            )
            .await
            .expect("read direct child output");
        let mut combined = first_timeout_output.combined;
        let state = if first_timeout_output.state.is_running() {
            let timeout_output = store
                .read(
                    HostProcessReadRequest {
                        id: timed_out.id,
                        wait_ms: Some(3_000),
                    },
                    "session-a",
                    owner,
                    None,
                    None,
                )
                .await
                .expect("read timed process");
            combined.push_str(&timeout_output.combined);
            timeout_output.state
        } else {
            first_timeout_output.state
        };
        assert!(!state.is_running());
        assert!(matches!(state, HostProcessState::TimedOut { .. }));
        assert_eq!(combined, "parent-exited");
    }
}
