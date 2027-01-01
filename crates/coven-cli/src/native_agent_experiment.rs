//! Internal daemon experiment composing `coven-agents` with daemon-owned
//! SQLite conversation persistence and a separate file-backed durable
//! invocation journal (`OpenCoven/coven#2312`).
//!
//! This is strictly an internal owner-local experiment, never a public
//! inference API. It activates only when `<COVEN_HOME>/test-fixtures/native-agent-experiment/`
//! carries an owner-private activation sentinel and matching capability token,
//! and executes only deterministic fixtures with zero live providers or network
//! I/O.

use std::fs::{self, OpenOptions};
use std::future::Future;
use std::io::{self, Write};
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex, OnceLock,
};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::Thread;

use anyhow::Result;
use async_trait::async_trait;
use coven_agents::{
    Agent, AgentRef, BoxError, CancellationToken, DurableInvocation, DurableInvocationError,
    DurableInvocationRunner, FileInvocationJournal, InvocationCapacity, InvocationContext,
    InvocationDisposition, InvocationId, InvocationJournal, InvocationRecord, InvocationRequest,
    InvocationSource, InvocationState, Model, ModelAction, ModelRequest, ModelResponse,
    RunControls, RunError, RunOptions, Runner, Tool, ToolCall, ToolDefinition,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::api::{api_error, json_response, ApiResponse};
use crate::native_agent_store::{
    inspect_conversation, validate_non_empty_field, ConversationBinding, NativeAgentStoreError,
    SqliteConversationSessionStore,
};

const FIXTURE_ROOT_DIRECTORY: &str = "test-fixtures";
const FIXTURE_DIRECTORY_NAME: &str = "native-agent-experiment";
const ACTIVATION_FILE: &str = "enabled";
const ACTIVATION_SENTINEL: &str = "native_agent_experiment_v1";
const CAPABILITY_FILE: &str = "capability";
const EFFECT_LEDGER_FILE: &str = "tool-effects.jsonl";
const INVOCATION_JOURNAL_DIR: &str = "native-agent-invocations";
const RECORD_EFFECT_TOOL_NAME: &str = "record_effect";
const INVOCATION_CAPACITY_LIMIT: usize = 32;

fn daemon_process_instance_id() -> &'static str {
    static PROCESS_INSTANCE_ID: OnceLock<String> = OnceLock::new();
    PROCESS_INSTANCE_ID
        .get_or_init(|| format!("coven-daemon-{}-{}", std::process::id(), Uuid::new_v4()))
}

fn shared_invocation_capacity() -> Arc<InvocationCapacity> {
    static CAPACITY: OnceLock<Arc<InvocationCapacity>> = OnceLock::new();
    Arc::clone(CAPACITY.get_or_init(|| {
        Arc::new(InvocationCapacity::new(
            NonZeroUsize::new(INVOCATION_CAPACITY_LIMIT).expect("nonzero invocation capacity"),
        ))
    }))
}

struct ThreadWaker(Thread);

impl Wake for ThreadWaker {
    fn wake(self: Arc<Self>) {
        self.0.unpark();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.0.unpark();
    }
}

/// Minimal single-thread executor for driving executor-agnostic `coven-agents`
/// futures synchronously inside a daemon request handler without pulling an
/// async runtime into production CLI builds.
fn block_on<F: Future>(future: F) -> F::Output {
    let waker = Waker::from(Arc::new(ThreadWaker(std::thread::current())));
    let mut context = Context::from_waker(&waker);
    let mut future = pin!(future);
    loop {
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => return output,
            Poll::Pending => std::thread::park(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum FixtureScenario {
    ToolCallThenRespond {
        call_id: String,
        tool_name: String,
        tool_arguments: Value,
        final_response: String,
    },
    DirectRespond {
        final_response: String,
    },
    CancelBeforeTool {
        call_id: String,
        tool_name: String,
        tool_arguments: Value,
    },
    CancelDuringToolUnknown {
        call_id: String,
        tool_name: String,
        tool_arguments: Value,
    },
    CancelBeforeSettlementWrite {
        call_id: String,
        tool_name: String,
        tool_arguments: Value,
    },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct TurnRequest {
    pub(crate) capability: String,
    pub(crate) conversation_id: String,
    pub(crate) familiar_id: String,
    pub(crate) project_id: String,
    pub(crate) runtime_id: String,
    pub(crate) run_id: String,
    pub(crate) invocation_id: String,
    pub(crate) expected_revision: u64,
    pub(crate) input: String,
    pub(crate) scenario: FixtureScenario,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct InspectConversationRequest {
    pub(crate) capability: String,
    pub(crate) conversation_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct InspectInvocationRequest {
    pub(crate) capability: String,
    pub(crate) invocation_id: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct EffectLedgerEntry {
    call_id: String,
    conversation_id: String,
    invocation_id: String,
    arguments: Value,
}

enum ActivationFailure {
    Inactive,
    InvalidCapability,
    Misconfigured(String),
}

fn fixture_root(coven_home: &Path) -> PathBuf {
    coven_home.join(FIXTURE_ROOT_DIRECTORY)
}

fn fixture_directory(coven_home: &Path) -> PathBuf {
    fixture_root(coven_home).join(FIXTURE_DIRECTORY_NAME)
}

fn effect_ledger_path(coven_home: &Path) -> PathBuf {
    fixture_directory(coven_home).join(EFFECT_LEDGER_FILE)
}

fn invocation_journal_path(coven_home: &Path) -> PathBuf {
    coven_home.join(INVOCATION_JOURNAL_DIR)
}

fn read_marker(path: &Path, label: &str) -> std::result::Result<String, ActivationFailure> {
    crate::mobile_memory::config::validate_private_file(path)
        .map_err(|error| ActivationFailure::Misconfigured(format!("{label}: {error:#}")))?;
    let raw = fs::read_to_string(path)
        .map_err(|error| ActivationFailure::Misconfigured(format!("reading {label}: {error}")))?;
    let value = raw.trim_end_matches(['\r', '\n']);
    if value.is_empty() || value.chars().any(char::is_control) {
        return Err(ActivationFailure::Misconfigured(format!(
            "native-agent experiment {label} is invalid"
        )));
    }
    Ok(value.to_owned())
}

fn authorize_experiment(
    coven_home: &Path,
    provided_capability: &str,
) -> std::result::Result<(), ActivationFailure> {
    let directory = fixture_directory(coven_home);
    let activation = directory.join(ACTIVATION_FILE);
    match fs::symlink_metadata(&activation) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(ActivationFailure::Inactive);
        }
        Err(error) => {
            return Err(ActivationFailure::Misconfigured(format!(
                "reading activation marker: {error}"
            )));
        }
    }
    crate::mobile_memory::config::validate_private_directory(&fixture_root(coven_home))
        .map_err(|error| ActivationFailure::Misconfigured(format!("{error:#}")))?;
    crate::mobile_memory::config::validate_private_directory(&directory)
        .map_err(|error| ActivationFailure::Misconfigured(format!("{error:#}")))?;
    let sentinel = read_marker(&activation, "activation")?;
    if sentinel != ACTIVATION_SENTINEL {
        return Err(ActivationFailure::Misconfigured(
            "native-agent experiment activation marker is invalid".to_owned(),
        ));
    }
    let expected = read_marker(&directory.join(CAPABILITY_FILE), "capability")?;
    if expected != provided_capability {
        return Err(ActivationFailure::InvalidCapability);
    }
    Ok(())
}

fn activation_failure_response(failure: ActivationFailure) -> Result<ApiResponse> {
    match failure {
        ActivationFailure::Inactive => api_error(
            404,
            "experiment_inactive",
            "Internal native-agent experiment is not active for this COVEN_HOME.",
            None,
        ),
        ActivationFailure::InvalidCapability => api_error(
            403,
            "invalid_capability",
            "Internal native-agent experiment capability was rejected.",
            None,
        ),
        ActivationFailure::Misconfigured(detail) => {
            api_error(400, "experiment_misconfigured", &detail, None)
        }
    }
}

fn read_tool_effect_count(coven_home: &Path) -> usize {
    match fs::read_to_string(effect_ledger_path(coven_home)) {
        Ok(contents) => contents
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count(),
        Err(_) => 0,
    }
}

fn open_invocation_journal(coven_home: &Path) -> Result<FileInvocationJournal, io::Error> {
    let dir = invocation_journal_path(coven_home);
    if !dir.exists() {
        fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        }
    }
    FileInvocationJournal::new(dir)
}

fn state_label(state: &InvocationState) -> &'static str {
    match state {
        InvocationState::Reserved {} => "reserved",
        InvocationState::Running {} => "running",
        InvocationState::Completed { .. } => "completed",
        InvocationState::Rejected { .. } => "rejected",
        InvocationState::Failed { .. } => "failed",
        InvocationState::Cancelled { .. } => "cancelled",
        InvocationState::TerminationUnknown { .. } => "termination_unknown",
        InvocationState::RecoveryRequired { .. } => "recovery_required",
        _ => "unknown",
    }
}

fn disposition_label(disposition: InvocationDisposition) -> &'static str {
    match disposition {
        InvocationDisposition::ProvenNotAdopted => "proven_not_adopted",
        InvocationDisposition::Running => "running",
        InvocationDisposition::Settled => "settled",
        InvocationDisposition::RecoveryRequired => "recovery_required",
        _ => "unknown",
    }
}

struct FixtureModel {
    scenario: FixtureScenario,
    cancellation: CancellationToken,
    calls: AtomicUsize,
    captured: Arc<Mutex<Vec<ModelRequest>>>,
}

impl FixtureModel {
    fn new(
        scenario: FixtureScenario,
        cancellation: CancellationToken,
        captured: Arc<Mutex<Vec<ModelRequest>>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            scenario,
            cancellation,
            calls: AtomicUsize::new(0),
            captured,
        })
    }
}

#[async_trait]
impl Model<()> for FixtureModel {
    async fn generate(
        &self,
        request: ModelRequest,
        _context: &(),
    ) -> std::result::Result<ModelResponse, BoxError> {
        self.captured
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(request);
        let turn_index = self.calls.fetch_add(1, Ordering::SeqCst);
        match &self.scenario {
            FixtureScenario::ToolCallThenRespond {
                call_id,
                tool_name,
                tool_arguments,
                final_response,
            } => {
                if turn_index == 0 {
                    Ok(ModelResponse::actions(vec![ModelAction::ToolCall(
                        ToolCall::new(call_id.clone(), tool_name.clone(), tool_arguments.clone()),
                    )]))
                } else {
                    Ok(ModelResponse::final_output(final_response.clone()))
                }
            }
            FixtureScenario::DirectRespond { final_response } => {
                Ok(ModelResponse::final_output(final_response.clone()))
            }
            FixtureScenario::CancelBeforeTool {
                call_id,
                tool_name,
                tool_arguments,
            }
            | FixtureScenario::CancelBeforeSettlementWrite {
                call_id,
                tool_name,
                tool_arguments,
            } => {
                self.cancellation.cancel();
                Ok(ModelResponse::actions(vec![ModelAction::ToolCall(
                    ToolCall::new(call_id.clone(), tool_name.clone(), tool_arguments.clone()),
                )]))
            }
            FixtureScenario::CancelDuringToolUnknown {
                call_id,
                tool_name,
                tool_arguments,
            } => Ok(ModelResponse::actions(vec![ModelAction::ToolCall(
                ToolCall::new(call_id.clone(), tool_name.clone(), tool_arguments.clone()),
            )])),
        }
    }
}

struct EffectTool {
    ledger_path: PathBuf,
    conversation_id: String,
    invocation_id: String,
    call_id_hint: Option<String>,
    fail_with_unknown_cancellation: Option<CancellationToken>,
}

#[async_trait]
impl Tool<()> for EffectTool {
    fn definition(&self) -> ToolDefinition {
        ToolDefinition::new(
            RECORD_EFFECT_TOOL_NAME,
            "Records one durable deterministic fixture effect.",
            json!({ "type": "object" }),
        )
    }

    async fn execute(
        &self,
        arguments: Value,
        _context: &(),
    ) -> std::result::Result<Value, BoxError> {
        let entry = EffectLedgerEntry {
            call_id: self
                .call_id_hint
                .clone()
                .unwrap_or_else(|| "unknown-call".to_owned()),
            conversation_id: self.conversation_id.clone(),
            invocation_id: self.invocation_id.clone(),
            arguments: arguments.clone(),
        };
        let encoded = serde_json::to_string(&entry)?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.ledger_path)?;
        writeln!(file, "{encoded}")?;
        file.sync_all()?;

        if let Some(token) = &self.fail_with_unknown_cancellation {
            token.cancel();
            return Err(Box::new(io::Error::other(
                "fixture tool interrupted after recording effect without proving not_started",
            )) as BoxError);
        }

        let effect_sequence = fs::read_to_string(&self.ledger_path)?
            .lines()
            .filter(|line| !line.trim().is_empty())
            .count();
        Ok(json!({
            "recorded": true,
            "callId": entry.call_id,
            "effectSequence": effect_sequence,
            "arguments": arguments,
        }))
    }
}

/// Deterministic fault-injection wrapper around `FileInvocationJournal` used
/// solely by `FixtureScenario::CancelBeforeSettlementWrite` to leave a
/// durable `Running` record when settlement is interrupted before commit.
struct FailSettlementJournal {
    inner: FileInvocationJournal,
}

#[async_trait]
impl InvocationJournal for FailSettlementJournal {
    async fn load(
        &self,
        invocation: InvocationId,
    ) -> std::result::Result<Option<InvocationRecord>, BoxError> {
        self.inner.load(invocation).await
    }

    async fn list(&self) -> std::result::Result<Vec<InvocationRecord>, BoxError> {
        self.inner.list().await
    }

    async fn compare_and_set(
        &self,
        invocation: InvocationId,
        expected: Option<&InvocationRecord>,
        next: &InvocationRecord,
    ) -> std::result::Result<bool, BoxError> {
        let is_settlement = !matches!(
            next.state,
            InvocationState::Reserved {} | InvocationState::Running {}
        );
        if is_settlement {
            return Err(Box::new(io::Error::other(
                "fixture interrupted invocation settlement write before commit",
            )) as BoxError);
        }
        self.inner.compare_and_set(invocation, expected, next).await
    }
}

fn store_error_response(
    error: &NativeAgentStoreError,
    invocation_record: Option<&InvocationRecord>,
    coven_home: &Path,
    captured: &[ModelRequest],
) -> Result<ApiResponse> {
    let status = match error {
        NativeAgentStoreError::InvalidInput { .. } => 400,
        NativeAgentStoreError::StaleRevision { .. }
        | NativeAgentStoreError::BindingMismatch { .. } => 409,
        NativeAgentStoreError::UnsupportedSchemaVersion { .. }
        | NativeAgentStoreError::MalformedRunItem { .. }
        | NativeAgentStoreError::SequenceIntegrity { .. } => 422,
        NativeAgentStoreError::Database { .. } => 500,
    };
    let mut details = json!({
        "disposition": invocation_record.map(|record| state_label(&record.state)).unwrap_or("rejected"),
        "invocation": invocation_record,
        "capturedModelRequests": captured,
        "toolEffectCount": read_tool_effect_count(coven_home),
        "daemonProcessInstanceId": daemon_process_instance_id(),
    });
    if let Some(map) = details.as_object_mut() {
        match error {
            NativeAgentStoreError::StaleRevision {
                conversation_id,
                expected,
                actual,
            } => {
                map.insert("conversationId".to_owned(), json!(conversation_id));
                map.insert("expectedRevision".to_owned(), json!(expected));
                map.insert("actualRevision".to_owned(), json!(actual));
            }
            NativeAgentStoreError::BindingMismatch {
                conversation_id,
                field,
                expected,
                actual,
            } => {
                map.insert("conversationId".to_owned(), json!(conversation_id));
                map.insert("field".to_owned(), json!(field));
                map.insert("expected".to_owned(), json!(expected));
                map.insert("actual".to_owned(), json!(actual));
            }
            NativeAgentStoreError::UnsupportedSchemaVersion {
                conversation_id,
                found,
                supported,
            } => {
                map.insert("conversationId".to_owned(), json!(conversation_id));
                map.insert("foundSchemaVersion".to_owned(), json!(found));
                map.insert("supportedSchemaVersion".to_owned(), json!(supported));
            }
            NativeAgentStoreError::MalformedRunItem {
                conversation_id,
                seq,
                detail,
            } => {
                map.insert("conversationId".to_owned(), json!(conversation_id));
                map.insert("seq".to_owned(), json!(seq));
                map.insert("detail".to_owned(), json!(detail));
            }
            NativeAgentStoreError::SequenceIntegrity {
                conversation_id,
                expected_seq,
                actual_seq,
            } => {
                map.insert("conversationId".to_owned(), json!(conversation_id));
                map.insert("expectedSeq".to_owned(), json!(expected_seq));
                map.insert("actualSeq".to_owned(), json!(actual_seq));
            }
            NativeAgentStoreError::InvalidInput { field, reason } => {
                map.insert("field".to_owned(), json!(field));
                map.insert("reason".to_owned(), json!(reason));
            }
            NativeAgentStoreError::Database { operation, detail } => {
                map.insert("operation".to_owned(), json!(operation));
                map.insert("detail".to_owned(), json!(detail));
            }
        }
    }
    api_error(status, error.code(), &error.to_string(), Some(details))
}

pub(crate) fn handle_turn_request(coven_home: &Path, body: Option<&str>) -> Result<ApiResponse> {
    let Some(body) = body.filter(|raw| !raw.trim().is_empty()) else {
        return api_error(
            400,
            "invalid_request",
            "Native-agent turn request body is required.",
            None,
        );
    };
    let request: TurnRequest = match serde_json::from_str(body) {
        Ok(request) => request,
        Err(error) => {
            return api_error(
                400,
                "invalid_request",
                &format!("invalid native-agent turn request: {error}"),
                None,
            );
        }
    };
    if let Err(failure) = authorize_experiment(coven_home, &request.capability) {
        return activation_failure_response(failure);
    }

    let binding = ConversationBinding {
        familiar_id: request.familiar_id.clone(),
        project_id: request.project_id.clone(),
        runtime_id: request.runtime_id.clone(),
    };
    if let Err(error) = validate_non_empty_field("conversation_id", &request.conversation_id)
        .and_then(|()| binding.validate())
        .and_then(|()| validate_non_empty_field("run_id", &request.run_id))
        .and_then(|()| validate_non_empty_field("input", &request.input))
    {
        return store_error_response(&error, None, coven_home, &[]);
    }

    let invocation_id: InvocationId = match request.invocation_id.parse() {
        Ok(id) => id,
        Err(error) => {
            return api_error(
                400,
                "invalid_request",
                &format!("invocationId must be a valid UUID: {error}"),
                Some(json!({ "field": "invocationId" })),
            );
        }
    };

    let revision_tag = binding.invocation_revision_tag(&request.run_id, request.expected_revision);
    let target_ref = match AgentRef::with_revision(&request.familiar_id, &revision_tag) {
        Ok(agent_ref) => agent_ref,
        Err(error) => {
            return api_error(
                400,
                "invalid_request",
                &format!("invalid familiarId agent reference: {error}"),
                Some(json!({ "field": "familiarId" })),
            );
        }
    };

    let file_journal = match open_invocation_journal(coven_home) {
        Ok(journal) => journal,
        Err(error) => {
            return api_error(
                500,
                "invocation_journal_failed",
                &format!("failed to open durable invocation journal: {error}"),
                None,
            );
        }
    };

    let fail_settlement = matches!(
        request.scenario,
        FixtureScenario::CancelBeforeSettlementWrite { .. }
    );
    let journal: Arc<dyn InvocationJournal> = if fail_settlement {
        Arc::new(FailSettlementJournal {
            inner: file_journal,
        })
    } else {
        Arc::new(file_journal)
    };

    let cancellation = CancellationToken::new();
    let captured_requests = Arc::new(Mutex::new(Vec::new()));
    let model = FixtureModel::new(
        request.scenario.clone(),
        cancellation.clone(),
        Arc::clone(&captured_requests),
    );
    let call_id_hint = match &request.scenario {
        FixtureScenario::ToolCallThenRespond { call_id, .. }
        | FixtureScenario::CancelBeforeTool { call_id, .. }
        | FixtureScenario::CancelDuringToolUnknown { call_id, .. }
        | FixtureScenario::CancelBeforeSettlementWrite { call_id, .. } => Some(call_id.clone()),
        FixtureScenario::DirectRespond { .. } => None,
    };
    let tool = Arc::new(EffectTool {
        ledger_path: effect_ledger_path(coven_home),
        conversation_id: request.conversation_id.clone(),
        invocation_id: invocation_id.to_string(),
        call_id_hint,
        fail_with_unknown_cancellation: matches!(
            request.scenario,
            FixtureScenario::CancelDuringToolUnknown { .. }
        )
        .then(|| cancellation.clone()),
    });

    let store_path = coven_home.join("coven.sqlite3");
    let session_store = Arc::new(SqliteConversationSessionStore::new(
        store_path,
        request.conversation_id.clone(),
        binding,
        request.expected_revision,
        request.run_id.clone(),
        invocation_id.to_string(),
    ));

    let agent = Agent::new(
        request.familiar_id.clone(),
        format!("Fixture {}", request.familiar_id),
        "Deterministic native-agent experiment fixture.",
        model,
    )
    .with_revision(
        revision_tag
            .parse()
            .expect("binding revision tag is always valid"),
    )
    .with_tool(tool);

    let runner = Arc::new(
        Runner::new([agent])
            .expect("single valid fixture agent always constructs")
            .with_session(session_store.clone()),
    );
    let durable = DurableInvocationRunner::new(
        runner,
        journal,
        daemon_process_instance_id(),
        shared_invocation_capacity(),
    );

    let invocation_request = InvocationRequest::new(
        InvocationContext::root(invocation_id),
        InvocationSource::Caller,
        target_ref,
    );
    let options = RunOptions {
        max_turns: 8,
        max_handoffs: 0,
        session_id: Some(request.conversation_id.clone()),
    };
    let controls = RunControls::new().with_cancellation(cancellation);

    let outcome = block_on(durable.run(invocation_request, request.input, &(), options, controls));
    let captured = captured_requests
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();

    match outcome {
        Ok(DurableInvocation::Replayed { record }) => json_response(
            200,
            &json!({
                "ok": true,
                "disposition": "replayed",
                "replayedState": state_label(&record.state),
                "invocation": record,
                "capturedModelRequests": captured,
                "toolEffectCount": read_tool_effect_count(coven_home),
                "daemonProcessInstanceId": daemon_process_instance_id(),
            }),
        ),
        Ok(DurableInvocation::Dispatched { record, outcome }) => match *outcome {
            Ok(run_result) => json_response(
                200,
                &json!({
                    "ok": true,
                    "disposition": "dispatched_completed",
                    "conversation": session_store.committed_metadata(),
                    "invocation": record,
                    "finalOutput": run_result.final_output,
                    "newItems": run_result.new_items,
                    "turns": run_result.turns,
                    "capturedModelRequests": captured,
                    "toolEffectCount": read_tool_effect_count(coven_home),
                    "daemonProcessInstanceId": daemon_process_instance_id(),
                }),
            ),
            Err(failure) => match &failure.error {
                RunError::SessionFailed { source, .. } => {
                    if let Some(store_error) = source.downcast_ref::<NativeAgentStoreError>() {
                        store_error_response(store_error, Some(&record), coven_home, &captured)
                    } else {
                        api_error(
                            500,
                            "conversation_store_failed",
                            &failure.error.to_string(),
                            Some(json!({
                                "disposition": state_label(&record.state),
                                "invocation": record,
                                "capturedModelRequests": captured,
                                "toolEffectCount": read_tool_effect_count(coven_home),
                                "daemonProcessInstanceId": daemon_process_instance_id(),
                            })),
                        )
                    }
                }
                RunError::DuplicateToolCallId { call_id, .. } => api_error(
                    409,
                    "duplicate_tool_call_id",
                    &failure.error.to_string(),
                    Some(json!({
                        "disposition": state_label(&record.state),
                        "callId": call_id,
                        "invocation": record,
                        "capturedModelRequests": captured,
                        "toolEffectCount": read_tool_effect_count(coven_home),
                        "daemonProcessInstanceId": daemon_process_instance_id(),
                    })),
                ),
                RunError::Cancelled { reason, .. } => api_error(
                    409,
                    "invocation_cancelled",
                    &failure.error.to_string(),
                    Some(json!({
                        "disposition": "cancelled",
                        "reason": reason,
                        "invocation": record,
                        "capturedModelRequests": captured,
                        "toolEffectCount": read_tool_effect_count(coven_home),
                        "daemonProcessInstanceId": daemon_process_instance_id(),
                    })),
                ),
                RunError::TerminationUnknown { call_id, .. }
                | RunError::RecoveryRequired { call_id, .. } => api_error(
                    409,
                    "recovery_required",
                    &failure.error.to_string(),
                    Some(json!({
                        "disposition": "recovery_required",
                        "callId": call_id,
                        "invocation": record,
                        "capturedModelRequests": captured,
                        "toolEffectCount": read_tool_effect_count(coven_home),
                        "daemonProcessInstanceId": daemon_process_instance_id(),
                    })),
                ),
                other => api_error(
                    409,
                    "invocation_failed",
                    &other.to_string(),
                    Some(json!({
                        "disposition": state_label(&record.state),
                        "invocation": record,
                        "capturedModelRequests": captured,
                        "toolEffectCount": read_tool_effect_count(coven_home),
                        "daemonProcessInstanceId": daemon_process_instance_id(),
                    })),
                ),
            },
        },
        Err(DurableInvocationError::Conflict {
            invocation,
            recorded,
            requested,
        }) => api_error(
            409,
            "invocation_conflict",
            "Invocation id is already recorded for a different request.",
            Some(json!({
                "disposition": "refused",
                "invocationId": invocation,
                "recordedDigest": recorded,
                "requestedDigest": requested,
                "capturedModelRequests": captured,
                "toolEffectCount": read_tool_effect_count(coven_home),
                "daemonProcessInstanceId": daemon_process_instance_id(),
            })),
        ),
        Err(DurableInvocationError::RecoveryRequired { record }) => api_error(
            409,
            "recovery_required",
            "Invocation has an unknown outcome and must be reconciled before anything runs.",
            Some(json!({
                "disposition": "recovery_required",
                "invocation": record,
                "capturedModelRequests": captured,
                "toolEffectCount": read_tool_effect_count(coven_home),
                "daemonProcessInstanceId": daemon_process_instance_id(),
            })),
        ),
        Err(DurableInvocationError::ActiveInFlight { invocation }) => api_error(
            409,
            "active_in_flight",
            "Invocation is already running in this daemon process.",
            Some(json!({
                "disposition": "running",
                "invocationId": invocation,
                "daemonProcessInstanceId": daemon_process_instance_id(),
            })),
        ),
        Err(DurableInvocationError::SettlementFailed {
            invocation,
            outcome,
            source,
        }) => {
            let run_cancelled = matches!(
                outcome.as_ref(),
                Err(failure) if matches!(failure.error, RunError::Cancelled { .. })
            );
            api_error(
                409,
                "settlement_failed",
                &format!("Invocation ran but settlement failed: {source}"),
                Some(json!({
                    "disposition": "settlement_failed",
                    "recoveryRequired": true,
                    "invocationId": invocation,
                    "runCancelled": run_cancelled,
                    "capturedModelRequests": captured,
                    "toolEffectCount": read_tool_effect_count(coven_home),
                    "daemonProcessInstanceId": daemon_process_instance_id(),
                })),
            )
        }
        Err(other) => api_error(
            500,
            "invocation_journal_failed",
            &other.to_string(),
            Some(json!({
                "capturedModelRequests": captured,
                "toolEffectCount": read_tool_effect_count(coven_home),
                "daemonProcessInstanceId": daemon_process_instance_id(),
            })),
        ),
    }
}

pub(crate) fn handle_inspect_conversation(
    coven_home: &Path,
    body: Option<&str>,
) -> Result<ApiResponse> {
    let Some(body) = body.filter(|raw| !raw.trim().is_empty()) else {
        return api_error(
            400,
            "invalid_request",
            "Conversation inspection request body is required.",
            None,
        );
    };
    let request: InspectConversationRequest = match serde_json::from_str(body) {
        Ok(request) => request,
        Err(error) => {
            return api_error(
                400,
                "invalid_request",
                &format!("invalid conversation inspection request: {error}"),
                None,
            );
        }
    };
    if let Err(failure) = authorize_experiment(coven_home, &request.capability) {
        return activation_failure_response(failure);
    }

    let conn = crate::store::open_store(&coven_home.join("coven.sqlite3"))?;
    match inspect_conversation(&conn, &request.conversation_id) {
        Ok(Some((metadata, items))) => json_response(
            200,
            &json!({
                "ok": true,
                "found": true,
                "conversation": metadata,
                "items": items,
                "toolEffectCount": read_tool_effect_count(coven_home),
                "daemonProcessInstanceId": daemon_process_instance_id(),
            }),
        ),
        Ok(None) => json_response(
            200,
            &json!({
                "ok": true,
                "found": false,
                "conversation": null,
                "items": [],
                "toolEffectCount": read_tool_effect_count(coven_home),
                "daemonProcessInstanceId": daemon_process_instance_id(),
            }),
        ),
        Err(error) => store_error_response(&error, None, coven_home, &[]),
    }
}

pub(crate) fn handle_inspect_invocation(
    coven_home: &Path,
    body: Option<&str>,
) -> Result<ApiResponse> {
    let Some(body) = body.filter(|raw| !raw.trim().is_empty()) else {
        return api_error(
            400,
            "invalid_request",
            "Invocation inspection request body is required.",
            None,
        );
    };
    let request: InspectInvocationRequest = match serde_json::from_str(body) {
        Ok(request) => request,
        Err(error) => {
            return api_error(
                400,
                "invalid_request",
                &format!("invalid invocation inspection request: {error}"),
                None,
            );
        }
    };
    if let Err(failure) = authorize_experiment(coven_home, &request.capability) {
        return activation_failure_response(failure);
    }

    let invocation_id: InvocationId = match request.invocation_id.parse() {
        Ok(id) => id,
        Err(error) => {
            return api_error(
                400,
                "invalid_request",
                &format!("invocationId must be a valid UUID: {error}"),
                Some(json!({ "field": "invocationId" })),
            );
        }
    };

    let journal = match open_invocation_journal(coven_home) {
        Ok(journal) => Arc::new(journal),
        Err(error) => {
            return api_error(
                500,
                "invocation_journal_failed",
                &format!("failed to open durable invocation journal: {error}"),
                None,
            );
        }
    };

    let record = match block_on(journal.load(invocation_id)) {
        Ok(record) => record,
        Err(error) => {
            return api_error(
                500,
                "invocation_journal_failed",
                &format!("failed to read durable invocation record: {error}"),
                None,
            );
        }
    };

    let disposition = record.as_ref().map(|stored| {
        let probe_model = FixtureModel::new(
            FixtureScenario::DirectRespond {
                final_response: "unused".to_owned(),
            },
            CancellationToken::new(),
            Arc::new(Mutex::new(Vec::new())),
        );
        let probe_runner = Arc::new(
            Runner::new([Agent::new("probe", "Probe", "probe", probe_model)])
                .expect("probe runner constructs"),
        );
        let durable = DurableInvocationRunner::new(
            probe_runner,
            journal,
            daemon_process_instance_id(),
            shared_invocation_capacity(),
        );
        disposition_label(durable.disposition(stored))
    });

    json_response(
        200,
        &json!({
            "ok": true,
            "found": record.is_some(),
            "disposition": disposition,
            "state": record.as_ref().map(|stored| state_label(&stored.state)),
            "record": record,
            "toolEffectCount": read_tool_effect_count(coven_home),
            "daemonProcessInstanceId": daemon_process_instance_id(),
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn activate_fixture(home: &Path, capability: &str) -> Result<()> {
        let dir = fixture_directory(home);
        fs::create_dir_all(&dir)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let root = fixture_root(home);
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
        }
        fs::write(
            dir.join(ACTIVATION_FILE),
            format!("{ACTIVATION_SENTINEL}\n"),
        )?;
        fs::write(dir.join(CAPABILITY_FILE), format!("{capability}\n"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir.join(ACTIVATION_FILE), fs::Permissions::from_mode(0o600))?;
            fs::set_permissions(dir.join(CAPABILITY_FILE), fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    }

    #[test]
    fn inactive_home_and_wrong_capability_fail_closed() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let body = json!({
            "capability": "fixture-cap-001",
            "conversationId": "conv-1",
            "familiarId": "familiar-alpha",
            "projectId": "project-alpha",
            "runtimeId": "runtime-coven-agents",
            "runId": "run-1",
            "invocationId": Uuid::new_v4().to_string(),
            "expectedRevision": 0,
            "input": "hello",
            "scenario": { "kind": "direct_respond", "final_response": "hi" }
        })
        .to_string();

        let inactive = handle_turn_request(temp.path(), Some(&body))?;
        assert_eq!(inactive.status, 404);
        assert!(inactive.body.contains("experiment_inactive"));

        activate_fixture(temp.path(), "fixture-cap-expected")?;
        let wrong_cap = handle_turn_request(temp.path(), Some(&body))?;
        assert_eq!(wrong_cap.status, 403);
        assert!(wrong_cap.body.contains("invalid_capability"));
        Ok(())
    }

    #[test]
    fn fixture_turn_persists_structured_history_and_replays_completed_invocation() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let capability = "fixture-cap-002";
        activate_fixture(temp.path(), capability)?;

        let inv1 = Uuid::new_v4().to_string();
        let req1 = json!({
            "capability": capability,
            "conversationId": "conv-unit-1",
            "familiarId": "familiar-alpha",
            "projectId": "project-alpha",
            "runtimeId": "runtime-coven-agents",
            "runId": "run-1",
            "invocationId": inv1,
            "expectedRevision": 0,
            "input": "record step one",
            "scenario": {
                "kind": "tool_call_then_respond",
                "call_id": "call-1",
                "tool_name": "record_effect",
                "tool_arguments": { "step": 1 },
                "final_response": "step one complete"
            }
        })
        .to_string();

        let res1 = handle_turn_request(temp.path(), Some(&req1))?;
        assert_eq!(res1.status, 200, "{}", res1.body);
        let v1: Value = serde_json::from_str(&res1.body)?;
        assert_eq!(v1["disposition"], "dispatched_completed");
        assert_eq!(v1["conversation"]["revision"], 1);
        assert_eq!(v1["toolEffectCount"], 1);
        assert_eq!(v1["finalOutput"], "step one complete");

        // Exact replay must not repeat the tool effect or call the model.
        let replay = handle_turn_request(temp.path(), Some(&req1))?;
        assert_eq!(replay.status, 200, "{}", replay.body);
        let vr: Value = serde_json::from_str(&replay.body)?;
        assert_eq!(vr["disposition"], "replayed");
        assert_eq!(vr["replayedState"], "completed");
        assert_eq!(vr["toolEffectCount"], 1);
        assert_eq!(vr["capturedModelRequests"].as_array().unwrap().len(), 0);

        // Inspect conversation returns canonical 4-item turn 1 transcript.
        let inspect = handle_inspect_conversation(
            temp.path(),
            Some(&json!({ "capability": capability, "conversationId": "conv-unit-1" }).to_string()),
        )?;
        assert_eq!(inspect.status, 200, "{}", inspect.body);
        let vi: Value = serde_json::from_str(&inspect.body)?;
        assert_eq!(vi["found"], true);
        assert_eq!(vi["items"].as_array().unwrap().len(), 4);

        // Inspect invocation confirms separate durable journal settled as completed.
        let inv_inspect = handle_inspect_invocation(
            temp.path(),
            Some(&json!({ "capability": capability, "invocationId": inv1 }).to_string()),
        )?;
        assert_eq!(inv_inspect.status, 200, "{}", inv_inspect.body);
        let vj: Value = serde_json::from_str(&inv_inspect.body)?;
        assert_eq!(vj["found"], true);
        assert_eq!(vj["disposition"], "settled");
        assert_eq!(vj["state"], "completed");
        Ok(())
    }

    #[test]
    fn internal_routes_require_owner_local_ipc_and_preserve_health_contract() -> Result<()> {
        let temp = tempfile::tempdir()?;
        for route in [
            "/api/v1/internal/native-agent/turns",
            "/api/v1/internal/native-agent/conversations/inspect",
            "/api/v1/internal/native-agent/invocations/inspect",
        ] {
            let tcp = crate::api::handle_request_with_runtime_and_authority(
                "POST",
                route,
                temp.path(),
                None,
                Some("{}"),
                &crate::api::NoopSessionRuntime,
                crate::api::RequestAuthority::Tcp,
            )?;
            assert_eq!(tcp.status, 403, "{route}: {}", tcp.body);
            assert!(tcp.body.contains("transport_forbidden"));
        }

        let health = crate::api::handle_request("GET", "/api/v1/health", temp.path(), None)?;
        assert_eq!(health.status, 200);
        let parsed: Value = serde_json::from_str(&health.body)?;
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["apiVersion"], "coven.daemon.v1");
        assert!(parsed["capabilities"].get("nativeAgent").is_none());
        Ok(())
    }
}
