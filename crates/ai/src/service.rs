//! Application-owned, GPUI-independent account/model service.
//!
//! All App Server calls happen on this worker. The UI receives sanitized
//! snapshots and can close/recreate its view without owning the runtime.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use hane_network::{NetworkContext, NetworkError};
use serde_json::{Value, json};

use crate::account::{
    AccountState, CancelStatus, account_read_params, completed_login_matches, parse_account_read,
    parse_cancel_status, parse_chatgpt_login_start,
};
use crate::connect::{
    ConnectError, ExpectedCredentialState, SaveOutcome, build_runtime_config_for_active_connection,
    delete_custom_credential_detailed, recover_at_startup, update_custom_credential_detailed,
};
use crate::connection_preparation::{
    ConnectionPreparation, Facts, ModelsFact, PreparationFailure, PreparationStage,
    PreparationStatus, PreparationTrigger, ProbeOutcome, StageContext, Step,
};
use crate::credential_journal::CredentialJournal;
use crate::owner_lock::{OwnerLock, OwnerLockGuard};
use crate::paths::AiPaths;
use crate::probe::{ProbeDiagnostic, ProbeErrorCode, ProbeResult, ProbeStatus, execute_probe};
use crate::provider::ShellEnvironmentPolicyFormat;
use crate::rpc::RejectAllServerRequests;
use crate::runtime::{
    AiRuntime, NetworkRevisionGuard, RuntimeConfig, RuntimeError, RuntimeEvent, RuntimeEventKind,
    RuntimeState,
};
use crate::runtime_distribution;
use crate::runtime_distribution::{
    EXPLICIT_OVERRIDE_ENV_VAR, RuntimeDistributionErrorCode, classify_handshake_failure,
    classify_spawn_error, resolve_runtime_binary,
};
use crate::runtime_install::{
    CurlArchiveDownloader, RuntimeInstallErrorCode, RuntimeInstallState, TarArchiveExtractor,
    install_runtime, install_spec_for_current_target, map_distribution_error, map_io_error,
};
use crate::secrets::{CredentialRef, CredentialStore};
use crate::settings::{ActiveConnection, AiSettings, AiSettingsStore, SaveError};
use crate::text_transform::{
    self, DocumentContext, PromptSource, TextTransformOutcome, validate_request_for_source,
};

const COMMAND_CAPACITY: usize = 16;
const SUBSCRIBER_NOTIFICATION_CAPACITY: usize = 1;
const RPC_TIMEOUT: Duration = Duration::from_secs(20);
const LOGIN_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const EVENT_POLL: Duration = Duration::from_millis(40);
const MAX_EARLY_LOGIN_EVENTS: usize = 64;
const MAX_EARLY_LOGIN_BYTES: usize = 256 * 1024;
static RUNTIME_PUBLISH_SEQUENCE: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OperationId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServiceBusyReason {
    Saving,
    Recovering,
    Login,
    Account,
    Models,
    Probe,
    /// One selection AI text transform turn (Issue #449). Mutually exclusive
    /// with every other AI operation via the same admission gate Probe uses.
    TextTransform,
    /// One first-use runtime download/install attempt
    /// (`AiCommand::InstallRuntime`). Cancelable, like `Login`/`Probe`/
    /// `TextTransform`.
    InstallingRuntime,
    /// One automatic connection preparation stage (account/model read).
    /// Cancelable between stages; its probe and model-save stages report
    /// `Probe` and `Saving` instead.
    Preparing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OwnershipState {
    Unknown,
    Owned,
    OwnedElsewhere,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoginState {
    Idle,
    Starting,
    AwaitingBrowser,
    Reconciling,
    Canceling,
    Finished,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelListState {
    NotLoaded,
    Loading,
    Loaded(Vec<crate::models::ChatGptModel>),
    Failed(crate::models::ModelListError),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SafeOperationResult {
    Succeeded,
    Failed(&'static str),
    Canceled,
    TimedOut,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PersistenceState {
    Clean,
    NotCommitted,
    Saved,
    CleanupPending,
    DurabilityUnconfirmed,
    RecoveryRequired,
}

#[derive(Debug, Clone)]
pub struct AiSnapshot {
    pub state_version: u64,
    pub ownership: OwnershipState,
    pub settings: AiSettings,
    pub runtime_state: RuntimeState,
    pub runtime_generation: u64,
    pub configured_settings_generation: u64,
    pub account: AccountState,
    pub account_refresh_failed: bool,
    pub login: LoginState,
    pub model_list: ModelListState,
    pub auth_epoch: u64,
    pub busy: Option<(OperationId, ServiceBusyReason)>,
    pub last_result: Option<(OperationId, SafeOperationResult)>,
    pub recovery_required: bool,
    pub persistence: PersistenceState,
    pub probe_status: ProbeStatus,
    pub probe_result: Option<ProbeResult>,
    /// Stage, stable code and safe cause of the latest failed Probe, for the
    /// local diagnostics (Issue #553). Cleared when a new Probe starts.
    pub probe_diagnostic: Option<ProbeDiagnostic>,
    /// Runtime-wide isolation after a child process's exit could not be
    /// confirmed, regardless of which AI operation (Probe or text
    /// transform) observed it. Decoupled from `probe_status` so a
    /// text-transform-triggered isolation never mutates the fixed Probe's
    /// own `probe_status`/`probe_result`.
    pub runtime_isolated: bool,
    /// The most recent runtime binary resolution or spawn/`initialize`
    /// handshake failure (see `crate::runtime_distribution`), distinct from
    /// every other `RuntimeError`. Cleared as soon as the runtime next
    /// reaches `RuntimeState::Ready`. `None` means resolution/startup has
    /// not (yet, or currently) failed in a way this module classifies.
    pub runtime_distribution_error: Option<RuntimeDistributionErrorCode>,
    /// First-use download/install pipeline status (`crate::runtime_install`).
    /// Resolved from `AiPaths::runtime_install_dir` once at service startup,
    /// independent of `runtime_distribution_error`: this is the primary
    /// signal the AI settings screen's install section shows, while
    /// `runtime_distribution_error` remains a lower-level diagnostic only
    /// ever surfaced once an actual AI operation attempts to use the
    /// runtime.
    pub runtime_install: RuntimeInstallState,
    /// Progress of the automatic ChatGPT connection preparation. It is owned
    /// by the service, so closing the settings screen does not end it.
    pub preparation: PreparationStatus,
    /// OperationId of the connection preparation that owns the busy gate, kept
    /// from admission through every stage (Recovering / Preparing / Saving /
    /// Probe) until the gate is released. `busy`'s OperationId equal to this
    /// marker means a connection preparation is in progress. A standalone
    /// Probe, text transform or other operation never sets it.
    pub preparation_operation: Option<OperationId>,
}

impl Default for AiSnapshot {
    fn default() -> Self {
        Self {
            state_version: 0,
            ownership: OwnershipState::Unknown,
            settings: AiSettings::default(),
            runtime_state: RuntimeState::Stopped,
            runtime_generation: 0,
            configured_settings_generation: 0,
            account: AccountState::Unknown,
            account_refresh_failed: false,
            login: LoginState::Idle,
            model_list: ModelListState::NotLoaded,
            auth_epoch: 0,
            busy: None,
            last_result: None,
            recovery_required: false,
            persistence: PersistenceState::Clean,
            probe_status: ProbeStatus::NotRun,
            probe_result: None,
            probe_diagnostic: None,
            runtime_isolated: false,
            runtime_distribution_error: None,
            runtime_install: RuntimeInstallState::NotInstalled,
            preparation: PreparationStatus::Idle,
            preparation_operation: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdmissionError {
    Busy,
    QueueFull,
    Unavailable,
    WrongOperation,
    /// The request was rejected before being queued at all: it never
    /// changed `busy`/ownership state and never reached the worker thread.
    InvalidInput,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AiCommand {
    OpenSettings,
    RefreshAccount {
        refresh_token: bool,
    },
    StartLogin,
    Logout,
    RefreshModels,
    Restart,
    Probe,
    /// Explicitly retries stopping a runtime isolated after an unconfirmed
    /// Probe cancellation/timeout. Other AI operations remain unavailable
    /// until this operation confirms the child is gone.
    RetryProbeStop,
    /// Starts (or retries, after a prior failure) the first-use runtime
    /// download/install pipeline (`crate::runtime_install`). Only ever
    /// downloads anything because the user explicitly chose "install" in
    /// the AI settings screen; never run automatically.
    InstallRuntime,
    /// `OpenSettings` for the screen's open trigger: the same ownership and
    /// recovery handling, then the automatic preparation of the active
    /// ChatGPT connection (account, model, probe). The screen sends this when
    /// it opens; it is never sent by rendering. A running preparation is
    /// joined, not restarted.
    PrepareConnection,
    /// Retries a stopped preparation from its failed stage. Lifts the
    /// suppression of a failed probe for the same connection condition.
    RetryPreparation,
}

#[derive(Clone)]
pub struct AiServiceHandle {
    command_tx: SyncSender<QueuedCommand>,
    cancel_tx: SyncSender<OperationId>,
    shared: Arc<SharedServiceState>,
}

struct SharedServiceState {
    snapshot: Mutex<AiSnapshot>,
    busy: Mutex<Option<(OperationId, ServiceBusyReason)>>,
    /// A settings-open trigger received while another non-preparation
    /// operation owns the busy gate. The worker consumes this once the gate is
    /// released, so the trigger is not lost at admission.
    deferred_open_settings: AtomicBool,
    next_operation_id: AtomicU64,
    subscribers: Mutex<Vec<SyncSender<()>>>,
    available: Mutex<bool>,
}

struct QueuedCommand {
    id: OperationId,
    command: WorkerCommand,
}

enum WorkerCommand {
    Action(AiCommand),
    SaveSettings {
        expected_revision: u64,
        settings: AiSettings,
    },
    UpdateCustomCredential {
        expected_revision: u64,
        old_credential_ref: Option<CredentialRef>,
        settings_without_credential: AiSettings,
        secret: String,
    },
    DeleteCustomCredential {
        expected_revision: u64,
        old_credential_ref: CredentialRef,
        settings_without_credential: AiSettings,
    },
    /// One selection AI text transform turn. `reply_tx` is this specific
    /// request's own dedicated channel: the result is delivered there only,
    /// never through `AiSnapshot` (section 5.1).
    TextTransform {
        source: PromptSource,
        instruction: String,
        selected_text: String,
        document_context: Option<DocumentContext>,
        reply_tx: SyncSender<TextTransformOutcome>,
    },
}

pub struct AiService {
    handle: AiServiceHandle,
    shutdown_tx: mpsc::Sender<()>,
    worker: Option<JoinHandle<()>>,
    network: Arc<Mutex<NetworkSnapshot>>,
}

/// One network snapshot and its revision. A saved network setting advances
/// the revision; every operation the worker starts afterwards uses the new
/// snapshot, while an operation already running keeps the snapshot it began
/// with.
#[derive(Clone, Default)]
struct NetworkSnapshot {
    revision: u64,
    context: NetworkContext,
    /// The latest saved revision, shared by every clone of this snapshot. The
    /// worker's copy keeps `revision` fixed for the command it is running,
    /// while this still follows `apply_network`, so an operation can tell that
    /// a newer setting was saved after it began.
    latest: Arc<AtomicU64>,
    /// Held while `latest` advances and while an operation's final revision
    /// check and result publication run, so a save cannot land between them.
    publish_gate: Arc<Mutex<()>>,
}

impl NetworkSnapshot {
    /// The guard for an operation started under this snapshot.
    fn revision_guard(&self) -> NetworkRevisionGuard {
        NetworkRevisionGuard::new(
            self.revision,
            self.latest.clone(),
            self.publish_gate.clone(),
        )
    }
}

impl AiServiceHandle {
    /// Whether both handles are bound to the same running service. Operation
    /// ids are numbered per service, so they are only comparable within one.
    pub fn is_same_service(&self, other: &AiServiceHandle) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }

    pub fn snapshot(&self) -> AiSnapshot {
        self.shared.snapshot.lock().unwrap().clone()
    }

    /// Subscribes to state-change notifications. Notifications are wake-up
    /// signals only; call `snapshot()` after receiving one to get current state.
    pub fn subscribe(&self) -> Receiver<()> {
        let (tx, rx) = mpsc::sync_channel(SUBSCRIBER_NOTIFICATION_CAPACITY);
        let mut subscribers = self.shared.subscribers.lock().unwrap();
        let _ = tx.try_send(());
        subscribers.push(tx);
        rx
    }

    pub fn try_submit(&self, command: AiCommand) -> Result<OperationId, AdmissionError> {
        let snapshot = self.shared.snapshot.lock().unwrap();
        let isolated = snapshot.runtime_isolated;
        let owned_elsewhere = snapshot.ownership == OwnershipState::OwnedElsewhere;
        drop(snapshot);
        let open_settings = matches!(
            command,
            AiCommand::OpenSettings | AiCommand::PrepareConnection
        );
        if owned_elsewhere && !open_settings {
            return Err(AdmissionError::Unavailable);
        }
        // `OpenSettings` is the existing recovery entry point users already
        // reach (the settings view's own recover action) while isolated, in
        // addition to the explicit `RetryProbeStop`. Every other command
        // stays rejected at admission so it never touches busy/ownership
        // state against a runtime whose prior child exit is unconfirmed.
        if isolated && command != AiCommand::RetryProbeStop && !open_settings {
            return Err(AdmissionError::Unavailable);
        }
        if !isolated && command == AiCommand::RetryProbeStop {
            return Err(AdmissionError::WrongOperation);
        }
        let reason = match command {
            AiCommand::OpenSettings | AiCommand::PrepareConnection => {
                ServiceBusyReason::Recovering
            }
            AiCommand::RetryPreparation => ServiceBusyReason::Preparing,
            AiCommand::RefreshAccount { .. } | AiCommand::Logout => ServiceBusyReason::Account,
            AiCommand::StartLogin => ServiceBusyReason::Login,
            AiCommand::RefreshModels => ServiceBusyReason::Models,
            AiCommand::Restart => ServiceBusyReason::Recovering,
            AiCommand::Probe => ServiceBusyReason::Probe,
            AiCommand::RetryProbeStop => ServiceBusyReason::Recovering,
            AiCommand::InstallRuntime => ServiceBusyReason::InstallingRuntime,
        };
        self.enqueue(WorkerCommand::Action(command), reason)
    }

    pub fn try_save_settings(
        &self,
        expected_revision: u64,
        settings: AiSettings,
    ) -> Result<OperationId, AdmissionError> {
        self.enqueue(
            WorkerCommand::SaveSettings {
                expected_revision,
                settings,
            },
            ServiceBusyReason::Saving,
        )
    }

    pub fn try_update_custom_credential(
        &self,
        expected_revision: u64,
        old_credential_ref: Option<CredentialRef>,
        settings_without_credential: AiSettings,
        secret: String,
    ) -> Result<OperationId, AdmissionError> {
        self.enqueue(
            WorkerCommand::UpdateCustomCredential {
                expected_revision,
                old_credential_ref,
                settings_without_credential,
                secret,
            },
            ServiceBusyReason::Saving,
        )
    }

    pub fn try_delete_custom_credential(
        &self,
        expected_revision: u64,
        old_credential_ref: CredentialRef,
        settings_without_credential: AiSettings,
    ) -> Result<OperationId, AdmissionError> {
        self.enqueue(
            WorkerCommand::DeleteCustomCredential {
                expected_revision,
                old_credential_ref,
                settings_without_credential,
            },
            ServiceBusyReason::Saving,
        )
    }

    /// Admits one selection AI text transform request. Validates
    /// `instruction`/`selected_text` against
    /// `crate::text_transform::validate_request`, then checks runtime-wide
    /// isolation (`AiSnapshot::runtime_isolated`), *before* touching
    /// `busy`/ownership state at all, so an invalid or isolated request
    /// never blocks a later, valid one. On success, the result (and only
    /// the result — never a document, never this request's own
    /// instruction/selection text) is delivered exactly once on the
    /// returned `Receiver`, not through `snapshot()`.
    pub fn try_submit_text_transform(
        &self,
        instruction: String,
        selected_text: String,
    ) -> Result<(OperationId, Receiver<TextTransformOutcome>), AdmissionError> {
        self.try_submit_text_transform_for_source(
            PromptSource::FreeText,
            instruction,
            selected_text,
            None,
        )
    }

    /// [`Self::try_submit_text_transform`] for a saved prompt that may be a
    /// template (Issue #594). `document_context` must be `Some` exactly when
    /// `instruction` uses `{{document_context}}`; an invalid template or a
    /// mismatch is rejected here, before anything is queued.
    pub fn try_submit_text_transform_with_context(
        &self,
        instruction: String,
        selected_text: String,
        document_context: Option<DocumentContext>,
    ) -> Result<(OperationId, Receiver<TextTransformOutcome>), AdmissionError> {
        self.try_submit_text_transform_for_source(
            PromptSource::SavedPrompt,
            instruction,
            selected_text,
            document_context,
        )
    }

    /// Admission with an explicit [`PromptSource`]: a free-text instruction is
    /// never parsed as a template, a saved prompt is.
    pub fn try_submit_text_transform_for_source(
        &self,
        source: PromptSource,
        instruction: String,
        selected_text: String,
        document_context: Option<DocumentContext>,
    ) -> Result<(OperationId, Receiver<TextTransformOutcome>), AdmissionError> {
        validate_request_for_source(
            source,
            &instruction,
            &selected_text,
            document_context.as_ref(),
        )
        .map_err(|_| AdmissionError::InvalidInput)?;
        if self.shared.snapshot.lock().unwrap().runtime_isolated {
            return Err(AdmissionError::Unavailable);
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let id = self.enqueue(
            WorkerCommand::TextTransform {
                source,
                instruction,
                selected_text,
                document_context,
                reply_tx,
            },
            ServiceBusyReason::TextTransform,
        )?;
        Ok((id, reply_rx))
    }

    /// Entry point for the selection AI popup to request the connection
    /// preparation (account, model, fixed probe). Same operation as
    /// `AiCommand::PrepareConnection`, but when another operation holds the
    /// busy gate it only returns `Busy`: it never leaves a deferred
    /// preparation behind (`deferred_open_settings`), which is reserved for the
    /// settings screen's own trigger. While a preparation is running (including
    /// right after admission), the request joins it without another admission.
    /// Compare `AiSnapshot::busy` with `AiSnapshot::preparation_operation` to
    /// show the progress.
    pub fn try_prepare_connection_from_selection(&self) -> Result<OperationId, AdmissionError> {
        // Same admission as `PrepareConnection`: the recovery of an isolated
        // runtime and the ownership checks are part of the command itself.
        self.enqueue_with(
            WorkerCommand::Action(AiCommand::PrepareConnection),
            ServiceBusyReason::Recovering,
            false,
        )
    }

    fn enqueue(
        &self,
        command: WorkerCommand,
        reason: ServiceBusyReason,
    ) -> Result<OperationId, AdmissionError> {
        self.enqueue_with(command, reason, true)
    }

    /// `defer_when_busy` is true only for the settings screen's trigger: a
    /// losing open-settings request is then remembered for after the gate is
    /// released. A request that arrives while a connection preparation owns
    /// the gate always joins it instead, whatever its origin.
    fn enqueue_with(
        &self,
        command: WorkerCommand,
        reason: ServiceBusyReason,
        defer_when_busy: bool,
    ) -> Result<OperationId, AdmissionError> {
        if !*self.shared.available.lock().unwrap() {
            return Err(AdmissionError::Unavailable);
        }
        let is_open_settings = matches!(
            &command,
            WorkerCommand::Action(AiCommand::OpenSettings | AiCommand::PrepareConnection)
        );
        if self.shared.snapshot.lock().unwrap().ownership == OwnershipState::OwnedElsewhere
            && !is_open_settings
        {
            return Err(AdmissionError::Unavailable);
        }
        let is_preparation = matches!(
            &command,
            WorkerCommand::Action(AiCommand::PrepareConnection | AiCommand::RetryPreparation)
        );
        let mut busy = self.shared.busy.lock().unwrap();
        if busy.is_some() {
            if is_open_settings && defer_when_busy {
                let (preparation_running, marked) = {
                    let snapshot = self.shared.snapshot.lock().unwrap();
                    (
                        matches!(snapshot.preparation, PreparationStatus::Running(_)),
                        snapshot.preparation_operation.is_some(),
                    )
                };
                // A running preparation (marked from admission, so including
                // its Recovering stage) is joined, never deferred behind.
                let preparation_busy = matches!(*busy, Some((_, ServiceBusyReason::Preparing)))
                    || preparation_running
                    || marked;
                if !preparation_busy {
                    self.shared
                        .deferred_open_settings
                        .store(true, Ordering::Release);
                }
            }
            return Err(AdmissionError::Busy);
        }
        let id = OperationId(
            self.shared
                .next_operation_id
                .fetch_add(1, Ordering::Relaxed),
        );
        *busy = Some((id, reason));
        mutate(&self.shared, |snapshot| {
            snapshot.busy = Some((id, reason));
            snapshot.preparation_operation = is_preparation.then_some(id);
        });
        drop(busy);
        match self.command_tx.try_send(QueuedCommand { id, command }) {
            Ok(()) => Ok(id),
            Err(TrySendError::Full(_)) => {
                *self.shared.busy.lock().unwrap() = None;
                mutate(&self.shared, |snapshot| {
                    snapshot.busy = None;
                    snapshot.preparation_operation = None;
                });
                Err(AdmissionError::QueueFull)
            }
            Err(TrySendError::Disconnected(_)) => {
                *self.shared.busy.lock().unwrap() = None;
                mutate(&self.shared, |snapshot| {
                    snapshot.busy = None;
                    snapshot.preparation_operation = None;
                });
                Err(AdmissionError::Unavailable)
            }
        }
    }

    /// Cancellation has its own bounded channel and bypasses the ordinary
    /// operation admission gate.
    pub fn cancel(&self, target: OperationId) -> Result<(), AdmissionError> {
        let busy = *self.shared.busy.lock().unwrap();
        let cancellable = matches!(
            busy,
            Some((
                id,
                ServiceBusyReason::Login
                    | ServiceBusyReason::Probe
                    | ServiceBusyReason::TextTransform
                    | ServiceBusyReason::InstallingRuntime
                    | ServiceBusyReason::Preparing
            )) if id == target
        );
        // The preparation's own model save is atomic and never interrupted, but
        // a cancel requested meanwhile is kept and checked at the next safe
        // point, so no later stage starts. Ordinary saves stay non-cancelable.
        let saving_preparation = matches!(
            busy,
            Some((id, ServiceBusyReason::Saving)) if id == target
        ) && matches!(
            self.shared.snapshot.lock().unwrap().preparation,
            PreparationStatus::Running(PreparationStage::SavingModel)
        );
        if !cancellable && !saving_preparation {
            return Err(AdmissionError::WrongOperation);
        }
        self.cancel_tx
            .try_send(target)
            .map_err(|error| match error {
                TrySendError::Full(_) => AdmissionError::QueueFull,
                TrySendError::Disconnected(_) => AdmissionError::Unavailable,
            })
    }
}

pub trait BrowserOpener: Send + Sync + 'static {
    fn open(&self, url: &str) -> Result<(), BrowserOpenError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrowserOpenError;

impl std::fmt::Display for BrowserOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The sign-in page could not be opened in the browser.")
    }
}

impl std::error::Error for BrowserOpenError {}

#[derive(Debug, Default)]
pub struct SystemBrowserOpener;

impl BrowserOpener for SystemBrowserOpener {
    fn open(&self, url: &str) -> Result<(), BrowserOpenError> {
        #[cfg(target_os = "macos")]
        let mut command = {
            let mut command = Command::new("open");
            command.arg(url);
            command
        };
        #[cfg(target_os = "windows")]
        let mut command = {
            let mut command = Command::new("rundll32.exe");
            command.args(["url.dll,FileProtocolHandler", url]);
            command
        };
        #[cfg(all(unix, not(target_os = "macos")))]
        let mut command = {
            let mut command = Command::new("xdg-open");
            command.arg(url);
            command
        };
        command.spawn().map(|_| ()).map_err(|_| BrowserOpenError)
    }
}

pub struct AiServiceConfig {
    pub app_data_root: PathBuf,
    pub binary_path: PathBuf,
    /// Set by the caller (see `crates/app/src/main.rs::start_ai_service`)
    /// when resolving an explicit Codex App Server override already
    /// failed (see
    /// `crate::runtime_distribution::resolve_runtime_binary`), e.g. a
    /// missing override or an unsupported target. When `Some`, `binary_path`
    /// is a meaningless placeholder: every runtime start is short-circuited
    /// before it is ever used, and this code is surfaced directly as
    /// `AiSnapshot::runtime_distribution_error`.
    pub binary_resolution_error: Option<RuntimeDistributionErrorCode>,
    pub credential_store: Arc<dyn CredentialStore>,
    pub browser_opener: Arc<dyn BrowserOpener>,
    pub shell_env_format: ShellEnvironmentPolicyFormat,
}

impl AiService {
    /// Starts the service with no proxy environment (direct connections).
    /// The application entry point uses [`AiService::spawn_with_network`].
    pub fn spawn(config: AiServiceConfig) -> std::io::Result<AiService> {
        Self::spawn_with_network(config, NetworkContext::default())
    }

    /// Starts the service with the network snapshot (settings, proxy
    /// environment captured once at startup, credential store) that the
    /// explicit runtime download uses for every request and redirect hop.
    pub fn spawn_with_network(
        config: AiServiceConfig,
        network: NetworkContext,
    ) -> std::io::Result<AiService> {
        let (command_tx, command_rx) = mpsc::sync_channel(COMMAND_CAPACITY);
        let (cancel_tx, cancel_rx) = mpsc::sync_channel(4);
        let (shutdown_tx, shutdown_rx) = mpsc::channel();
        let shared = Arc::new(SharedServiceState {
            snapshot: Mutex::new(AiSnapshot::default()),
            busy: Mutex::new(None),
            deferred_open_settings: AtomicBool::new(false),
            next_operation_id: AtomicU64::new(1),
            subscribers: Mutex::new(Vec::new()),
            available: Mutex::new(true),
        });
        let handle = AiServiceHandle {
            command_tx,
            cancel_tx,
            shared: shared.clone(),
        };
        let network = Arc::new(Mutex::new(NetworkSnapshot {
            revision: 0,
            context: network,
            latest: Arc::new(AtomicU64::new(0)),
            publish_gate: Arc::default(),
        }));
        let worker_network = network.clone();
        let worker = thread::Builder::new()
            .name("hane-ai-service".to_string())
            .spawn(move || {
                service_worker(
                    config,
                    worker_network,
                    command_rx,
                    cancel_rx,
                    shutdown_rx,
                    shared,
                )
            })?;
        Ok(AiService {
            handle,
            shutdown_tx,
            worker: Some(worker),
            network,
        })
    }

    /// Records a saved network setting and returns its new revision. Only
    /// operations that start afterwards use it; this never starts a login,
    /// runtime download or text transform by itself. The next operation that
    /// needs the runtime stops the old child, confirms it is gone, and starts
    /// a new one with the new snapshot.
    pub fn apply_network(&self, context: NetworkContext) -> u64 {
        let mut snapshot = self.network.lock().unwrap();
        snapshot.revision = snapshot.revision.saturating_add(1);
        snapshot.context = context;
        {
            let _gate = snapshot
                .publish_gate
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            snapshot.latest.store(snapshot.revision, Ordering::SeqCst);
        }
        snapshot.revision
    }

    pub fn handle(&self) -> AiServiceHandle {
        self.handle.clone()
    }
}

impl Drop for AiService {
    fn drop(&mut self) {
        *self.handle.shared.available.lock().unwrap() = false;
        let _ = self.shutdown_tx.send(());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct LoginAttempt {
    id: OperationId,
    login_id: String,
    runtime_generation: u64,
    settings_generation: u64,
    deadline: Instant,
}

struct WorkerState {
    runtime: Option<AiRuntime>,
    runtime_events: Option<Receiver<RuntimeEvent>>,
    owner_guard: Option<OwnerLockGuard>,
    attempt: Option<LoginAttempt>,
    early_login_events: VecDeque<(u64, Option<Value>, usize)>,
    early_login_bytes: usize,
    deferred_runtime_events: VecDeque<RuntimeEvent>,
    /// The runtime binary resolved from `AiPaths::runtime_install_dir`
    /// (`None` if no install has ever completed, or a prior one was
    /// subsequently found to be corrupted -- see `runtime_binary_error`),
    /// refreshed once at worker startup and again right after a successful
    /// `AiCommand::InstallRuntime`. Takes priority over `config.binary_path`
    /// (which exists only so tests can point directly at a fixture
    /// `fake_app_server` binary, bypassing this install flow entirely).
    runtime_binary: Option<PathBuf>,
    /// Set at worker startup only when `AiPaths::runtime_install_dir`
    /// resolution fails for a reason *other* than "nothing installed yet"
    /// (e.g. a corrupted or tampered prior install); surfaced the same way
    /// `AiServiceConfig::binary_resolution_error` already is.
    runtime_binary_error: Option<RuntimeDistributionErrorCode>,
    /// The network snapshot of the command being handled, taken once when
    /// the worker dequeued it.
    network: NetworkSnapshot,
    /// Decision state of the automatic connection preparation. Only this
    /// worker touches it, so triggers from a closed or reopened screen join
    /// the same preparation.
    prep: ConnectionPreparation,
}

fn service_worker(
    config: AiServiceConfig,
    network_cell: Arc<Mutex<NetworkSnapshot>>,
    command_rx: Receiver<QueuedCommand>,
    cancel_rx: Receiver<OperationId>,
    shutdown_rx: Receiver<()>,
    shared: Arc<SharedServiceState>,
) {
    let paths = AiPaths::new(&config.app_data_root);
    let settings_store = AiSettingsStore::new(
        paths.settings_path(),
        paths.settings_lock_path(),
        paths.runtime_owner_lock_path(),
    );
    let journal = CredentialJournal::new(paths.credential_journal_path());
    let mut state = WorkerState {
        runtime: None,
        runtime_events: None,
        owner_guard: None,
        attempt: None,
        early_login_events: VecDeque::new(),
        early_login_bytes: 0,
        deferred_runtime_events: VecDeque::new(),
        runtime_binary: None,
        runtime_binary_error: None,
        network: network_cell.lock().unwrap().clone(),
        prep: ConnectionPreparation::default(),
    };
    resolve_runtime_binary_at_startup(&paths, &mut state, &shared);
    let mut settings = AiSettings::default();
    let mut shutdown = false;

    while !shutdown {
        if shutdown_rx.try_recv().is_ok() {
            break;
        }
        drain_runtime_events(
            &config,
            &paths,
            &settings_store,
            &settings,
            &shared,
            &mut state,
        );
        if let Ok(cancel_id) = cancel_rx.try_recv() {
            handle_cancel(
                cancel_id,
                &config,
                &paths,
                &settings_store,
                &settings,
                &shared,
                &mut state,
                SafeOperationResult::Canceled,
            );
        }
        if let Some(attempt) = state.attempt.as_ref()
            && Instant::now() >= attempt.deadline
        {
            let id = attempt.id;
            handle_timeout(
                id,
                &config,
                &paths,
                &settings_store,
                &settings,
                &shared,
                &mut state,
            );
        }

        match command_rx.recv_timeout(EVENT_POLL) {
            Ok(queued) => {
                // One consistent snapshot for the whole command.
                state.network = network_cell.lock().unwrap().clone();
                let network = state.network.context.clone();
                handle_command(
                    queued,
                    &config,
                    &network,
                    &paths,
                    &settings_store,
                    &journal,
                    &shared,
                    &mut state,
                    &mut settings,
                    &cancel_rx,
                    &shutdown_rx,
                    &mut shutdown,
                );
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => shutdown = true,
        }
        // A trigger that arrived while another operation held the gate (a
        // login that just completed, an applied save) runs as soon as the
        // gate is free. At most one is kept pending.
        if !shutdown
            && state.attempt.is_none()
            && shared.busy.lock().unwrap().is_none()
            && shared
                .deferred_open_settings
                .swap(false, Ordering::AcqRel)
        {
            state.prep.request(PreparationTrigger::OpenSettings);
        }
        if !shutdown && state.attempt.is_none() && state.prep.has_pending() {
            state.network = network_cell.lock().unwrap().clone();
            run_preparation(
                None,
                &config,
                &paths,
                &settings_store,
                &shared,
                &mut state,
                &mut settings,
                &cancel_rx,
                &shutdown_rx,
                &mut shutdown,
            );
        }
    }

    if let Some(runtime) = state.runtime.take() {
        let _ = runtime.stop();
    }
    *shared.available.lock().unwrap() = false;
}

#[allow(clippy::too_many_arguments)] // The bounded worker owns these references for one command dispatch.
fn handle_command(
    queued: QueuedCommand,
    config: &AiServiceConfig,
    network: &NetworkContext,
    paths: &AiPaths,
    settings_store: &AiSettingsStore,
    journal: &CredentialJournal,
    shared: &Arc<SharedServiceState>,
    state: &mut WorkerState,
    settings: &mut AiSettings,
    cancel_rx: &Receiver<OperationId>,
    shutdown_rx: &Receiver<()>,
    shutdown: &mut bool,
) {
    if state.attempt.is_some()
        && !matches!(
            &queued.command,
            WorkerCommand::Action(AiCommand::StartLogin)
        )
    {
        finish(
            shared,
            queued.id,
            SafeOperationResult::Failed("login_in_progress"),
            LoginState::AwaitingBrowser,
        );
        return;
    }
    match queued.command {
        WorkerCommand::Action(
            command @ (AiCommand::OpenSettings | AiCommand::PrepareConnection),
        ) => {
            if command == AiCommand::PrepareConnection {
                shared
                    .deferred_open_settings
                    .store(false, Ordering::Release);
            }
            publish_busy(shared, queued.id, ServiceBusyReason::Recovering);
            // `OpenSettings` is the existing recovery entry point users
            // already reach (the settings view's own recover action), so it
            // must be able to confirm an isolated runtime's stop itself
            // instead of only failing on `restart_blocked` below.
            let was_isolated = shared.snapshot.lock().unwrap().runtime_isolated;
            if was_isolated && !attempt_isolation_recovery(state, paths, shared) {
                mutate(shared, |snapshot| {
                    snapshot.ownership = OwnershipState::Unavailable
                });
                finish(
                    shared,
                    queued.id,
                    SafeOperationResult::Failed("recovery_failed"),
                    LoginState::Idle,
                );
                return;
            }
            match open_settings(
                paths,
                settings_store,
                journal,
                config.credential_store.clone(),
                state,
            ) {
                Ok((current, recovery_pending)) => {
                    *settings = current.clone();
                    mutate(shared, |snapshot| {
                        snapshot.settings = current;
                        snapshot.ownership = OwnershipState::Owned;
                        let durability_unconfirmed =
                            snapshot.persistence == PersistenceState::DurabilityUnconfirmed;
                        snapshot.recovery_required = recovery_pending || durability_unconfirmed;
                        snapshot.persistence = if recovery_pending {
                            PersistenceState::RecoveryRequired
                        } else if durability_unconfirmed {
                            PersistenceState::DurabilityUnconfirmed
                        } else {
                            PersistenceState::Clean
                        };
                    });
                    if command == AiCommand::PrepareConnection {
                        // The recovery above is part of this preparation: a
                        // re-display that arrived meanwhile joins it instead
                        // of staying behind as a separate pending request.
                        shared
                            .deferred_open_settings
                            .store(false, Ordering::Release);
                    }
                    if command == AiCommand::PrepareConnection
                        && state.prep.request(PreparationTrigger::OpenSettings)
                            != crate::connection_preparation::Admission::Ignored
                    {
                        // The preparation continues this operation: the gate
                        // stays held, so no other operation slips in between.
                        run_preparation(
                            Some(queued.id),
                            config,
                            paths,
                            settings_store,
                            shared,
                            state,
                            settings,
                            cancel_rx,
                            shutdown_rx,
                            shutdown,
                        );
                    } else {
                        finish(
                            shared,
                            queued.id,
                            SafeOperationResult::Succeeded,
                            LoginState::Idle,
                        );
                    }
                }
                Err(OwnerOpenError::Elsewhere) => {
                    mutate(shared, |snapshot| {
                        snapshot.ownership = OwnershipState::OwnedElsewhere
                    });
                    finish(
                        shared,
                        queued.id,
                        SafeOperationResult::Failed("owned_elsewhere"),
                        LoginState::Idle,
                    );
                }
                Err(OwnerOpenError::Failed) => {
                    mutate(shared, |snapshot| {
                        snapshot.ownership = OwnershipState::Unavailable
                    });
                    finish(
                        shared,
                        queued.id,
                        SafeOperationResult::Failed("recovery_failed"),
                        LoginState::Idle,
                    );
                }
            }
        }
        WorkerCommand::Action(AiCommand::RefreshAccount { refresh_token }) => {
            if !settings_actions_allowed(shared) {
                finish(
                    shared,
                    queued.id,
                    SafeOperationResult::Failed("recovery_required"),
                    LoginState::Idle,
                );
                return;
            }
            if !chatgpt_active(settings) {
                finish(
                    shared,
                    queued.id,
                    SafeOperationResult::Failed("chatgpt_not_active"),
                    LoginState::Idle,
                );
                return;
            }
            publish_busy(shared, queued.id, ServiceBusyReason::Account);
            let result = ensure_runtime(config, paths, settings, shared, state)
                .and_then(|runtime| call_account_read(runtime, refresh_token));
            match result {
                Ok(account) => {
                    mutate(shared, |snapshot| {
                        if snapshot.account != account {
                            snapshot.auth_epoch += 1;
                            snapshot.model_list = ModelListState::NotLoaded;
                        }
                        snapshot.account = account;
                        snapshot.account_refresh_failed = false;
                    });
                    finish(
                        shared,
                        queued.id,
                        SafeOperationResult::Succeeded,
                        LoginState::Idle,
                    );
                }
                Err(_) => {
                    mutate(shared, |snapshot| snapshot.account_refresh_failed = true);
                    finish(
                        shared,
                        queued.id,
                        SafeOperationResult::Failed("account_unknown"),
                        LoginState::Idle,
                    );
                }
            }
        }
        WorkerCommand::Action(AiCommand::StartLogin) => {
            start_login(queued.id, config, paths, settings, shared, state)
        }
        WorkerCommand::Action(AiCommand::Logout) => {
            if !settings_actions_allowed(shared) {
                finish(
                    shared,
                    queued.id,
                    SafeOperationResult::Failed("recovery_required"),
                    LoginState::Idle,
                );
                return;
            }
            if !chatgpt_active(settings) {
                finish(
                    shared,
                    queued.id,
                    SafeOperationResult::Failed("chatgpt_not_active"),
                    LoginState::Idle,
                );
                return;
            }
            publish_busy(shared, queued.id, ServiceBusyReason::Account);
            let result =
                ensure_runtime(config, paths, settings, shared, state).and_then(|runtime| {
                    runtime
                        .call("account/logout", None, RPC_TIMEOUT)
                        .map_err(|_| ())?;
                    call_account_read(runtime, false)
                });
            match result {
                Ok(account) => {
                    let signed_out = matches!(account, AccountState::SignedOut);
                    mutate(shared, |snapshot| {
                        snapshot.account = account;
                        snapshot.auth_epoch += 1;
                        snapshot.account_refresh_failed = false;
                        snapshot.model_list = ModelListState::NotLoaded;
                    });
                    finish(
                        shared,
                        queued.id,
                        if signed_out {
                            SafeOperationResult::Succeeded
                        } else {
                            SafeOperationResult::Failed("account_unknown")
                        },
                        LoginState::Idle,
                    );
                }
                Err(_) => finish(
                    shared,
                    queued.id,
                    SafeOperationResult::Failed("logout_failed"),
                    LoginState::Idle,
                ),
            }
        }
        WorkerCommand::Action(AiCommand::RefreshModels) => {
            if !settings_actions_allowed(shared) {
                finish(
                    shared,
                    queued.id,
                    SafeOperationResult::Failed("recovery_required"),
                    LoginState::Idle,
                );
                return;
            }
            if !chatgpt_active(settings) {
                finish(
                    shared,
                    queued.id,
                    SafeOperationResult::Failed("chatgpt_not_active"),
                    LoginState::Idle,
                );
                return;
            }
            publish_busy(shared, queued.id, ServiceBusyReason::Models);
            mutate(shared, |snapshot| {
                snapshot.model_list = ModelListState::Loading
            });
            let result = match ensure_runtime(config, paths, settings, shared, state) {
                Ok(runtime) => crate::models::fetch_chatgpt_models(|method, params| {
                    runtime
                        .call(method, Some(params), RPC_TIMEOUT)
                        .map_err(|_| ())
                }),
                Err(()) => Err(crate::models::ModelListError::Rpc),
            };
            match result {
                Ok(models) => {
                    mutate(shared, |snapshot| {
                        snapshot.model_list = ModelListState::Loaded(models)
                    });
                    finish(
                        shared,
                        queued.id,
                        SafeOperationResult::Succeeded,
                        LoginState::Idle,
                    );
                }
                Err(crate::models::ModelListError::Rpc) => {
                    mutate(shared, |snapshot| {
                        snapshot.model_list =
                            ModelListState::Failed(crate::models::ModelListError::Rpc)
                    });
                    finish(
                        shared,
                        queued.id,
                        SafeOperationResult::Failed("model_unavailable"),
                        LoginState::Idle,
                    );
                }
                Err(error) => {
                    mutate(shared, |snapshot| {
                        snapshot.model_list = ModelListState::Failed(error)
                    });
                    finish(
                        shared,
                        queued.id,
                        SafeOperationResult::Failed("model_unavailable"),
                        LoginState::Idle,
                    );
                }
            }
        }
        WorkerCommand::Action(AiCommand::Probe) => {
            run_probe_command(
                queued.id,
                config,
                paths,
                settings_store,
                shared,
                state,
                settings,
                cancel_rx,
                shutdown_rx,
                shutdown,
            );
        }
        WorkerCommand::Action(AiCommand::Restart) => {
            if !settings_actions_allowed(shared) {
                finish(
                    shared,
                    queued.id,
                    SafeOperationResult::Failed("recovery_required"),
                    LoginState::Idle,
                );
                return;
            }
            publish_busy(shared, queued.id, ServiceBusyReason::Recovering);
            let result = ensure_runtime(config, paths, settings, shared, state)
                .and_then(|runtime| runtime.restart().map_err(|_| ()))
                .map(|_| ());
            if let Some(runtime) = state.runtime.as_ref() {
                sync_runtime_snapshot(shared, runtime);
            }
            finish(
                shared,
                queued.id,
                if result.is_ok() {
                    SafeOperationResult::Succeeded
                } else {
                    SafeOperationResult::Failed("runtime_unavailable")
                },
                LoginState::Idle,
            );
            if result.is_ok() && chatgpt_active(settings) {
                // A successful apply retry resumes the preparation (ignored
                // unless the settings screen has been opened).
                state.prep.request(PreparationTrigger::Applied);
            }
        }
        WorkerCommand::Action(AiCommand::RetryPreparation) => {
            if !settings_actions_allowed(shared) {
                finish(
                    shared,
                    queued.id,
                    SafeOperationResult::Failed("recovery_required"),
                    LoginState::Idle,
                );
                return;
            }
            if !chatgpt_active(settings) {
                finish(
                    shared,
                    queued.id,
                    SafeOperationResult::Failed("chatgpt_not_active"),
                    LoginState::Idle,
                );
                return;
            }
            state.prep.request(PreparationTrigger::Retry);
            run_preparation(
                Some(queued.id),
                config,
                paths,
                settings_store,
                shared,
                state,
                settings,
                cancel_rx,
                shutdown_rx,
                shutdown,
            );
        }
        WorkerCommand::Action(AiCommand::RetryProbeStop) => {
            retry_probe_stop(queued.id, paths, shared, state);
        }
        WorkerCommand::Action(AiCommand::InstallRuntime) => {
            run_install_runtime_command(
                queued.id,
                network,
                paths,
                shared,
                state,
                cancel_rx,
                shutdown_rx,
                shutdown,
            );
        }
        WorkerCommand::SaveSettings {
            expected_revision,
            settings: proposed,
        } => {
            save_settings_command(
                queued.id,
                expected_revision,
                proposed,
                paths,
                settings_store,
                journal,
                config,
                shared,
                state,
                settings,
            );
        }
        WorkerCommand::UpdateCustomCredential {
            expected_revision,
            old_credential_ref,
            settings_without_credential,
            secret,
        } => {
            update_custom_credential_command(
                queued.id,
                expected_revision,
                old_credential_ref,
                settings_without_credential,
                secret,
                paths,
                config,
                shared,
                state,
                settings,
            );
        }
        WorkerCommand::DeleteCustomCredential {
            expected_revision,
            old_credential_ref,
            settings_without_credential,
        } => {
            delete_custom_credential_command(
                queued.id,
                expected_revision,
                old_credential_ref,
                settings_without_credential,
                paths,
                config,
                shared,
                state,
                settings,
            );
        }
        WorkerCommand::TextTransform {
            source,
            instruction,
            selected_text,
            document_context,
            reply_tx,
        } => {
            run_text_transform_command(
                queued.id,
                source,
                instruction,
                selected_text,
                document_context,
                reply_tx,
                config,
                paths,
                settings_store,
                shared,
                state,
                settings,
                cancel_rx,
                shutdown_rx,
                shutdown,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)] // Probe owns the runtime/settings locks for this full logical operation.
fn run_probe_command(
    id: OperationId,
    config: &AiServiceConfig,
    paths: &AiPaths,
    settings_store: &AiSettingsStore,
    shared: &Arc<SharedServiceState>,
    state: &mut WorkerState,
    settings: &AiSettings,
    cancel_rx: &Receiver<OperationId>,
    shutdown_rx: &Receiver<()>,
    shutdown: &mut bool,
) {
    let result = run_probe_operation(
        id,
        config,
        paths,
        settings_store,
        shared,
        state,
        settings,
        cancel_rx,
        shutdown_rx,
        shutdown,
    );
    finish(shared, id, result, LoginState::Idle);
}

/// The probe itself, without ending the operation, so the automatic
/// preparation can run it as its last stage under its own operation. Keeps the
/// busy gate held until the caller finishes.
#[allow(clippy::too_many_arguments)] // Probe owns the runtime/settings locks for this full logical operation.
fn run_probe_operation(
    id: OperationId,
    config: &AiServiceConfig,
    paths: &AiPaths,
    settings_store: &AiSettingsStore,
    shared: &Arc<SharedServiceState>,
    state: &mut WorkerState,
    settings: &AiSettings,
    cancel_rx: &Receiver<OperationId>,
    shutdown_rx: &Receiver<()>,
    shutdown: &mut bool,
) -> SafeOperationResult {
    let snapshot = shared.snapshot.lock().unwrap().clone();
    let model = match probe_model_checked(settings, &snapshot, config.credential_store.as_ref()) {
        Ok(model) => model,
        Err((code, cause)) => {
            mutate(shared, |snapshot| {
                snapshot.probe_status = ProbeStatus::Failed(code);
                snapshot.probe_result = None;
                snapshot.probe_diagnostic =
                    Some(probe_diagnostic(id, "validate_settings", code, cause.to_owned()));
            });
            return SafeOperationResult::Failed(code.stable_code());
        }
    };
    publish_busy(shared, id, ServiceBusyReason::Probe);
    mutate(shared, |snapshot| {
        snapshot.probe_status = ProbeStatus::Running;
        snapshot.probe_result = None;
        snapshot.probe_diagnostic = None;
    });

    if let Err(ensure_error) = ensure_runtime_classified(config, paths, settings, shared, state) {
        let owner_elsewhere =
            shared.snapshot.lock().unwrap().ownership == OwnershipState::OwnedElsewhere;
        let distribution_error = shared.snapshot.lock().unwrap().runtime_distribution_error;
        let network_failure = match ensure_error {
            EnsureRuntimeError::NetworkPlan(failure) => Some(failure),
            EnsureRuntimeError::Runtime => None,
        };
        let code = if owner_elsewhere {
            ProbeErrorCode::OwnedElsewhere
        } else {
            match network_failure {
                Some(NetworkPlanFailure::InvalidConfiguration) => {
                    ProbeErrorCode::InvalidConfiguration
                }
                Some(NetworkPlanFailure::CredentialUnavailable) => {
                    ProbeErrorCode::CredentialUnavailable
                }
                None => ProbeErrorCode::RuntimeUnavailable,
            }
        };
        let status = ProbeStatus::Failed(code);
        let cause = if owner_elsewhere {
            "runtime_owned_by_another_process".to_owned()
        } else if let Some(failure) = network_failure {
            failure.cause().to_owned()
        } else if let Some(error) = distribution_error {
            format!("runtime_distribution_error={error:?}")
        } else {
            "runtime_start_failed".to_owned()
        };
        mutate(shared, |snapshot| {
            snapshot.probe_status = status;
            snapshot.probe_result = None;
            snapshot.probe_diagnostic = Some(probe_diagnostic(id, "runtime_start", code, cause));
            if owner_elsewhere {
                snapshot.ownership = OwnershipState::OwnedElsewhere;
            }
        });
        return SafeOperationResult::Failed(code.stable_code());
    }
    let runtime = state
        .runtime
        .as_ref()
        .expect("ensure_runtime returned Ready runtime");
    let Some(events_rx) = state.runtime_events.as_ref() else {
        mutate(shared, |snapshot| {
            snapshot.probe_status = ProbeStatus::Failed(ProbeErrorCode::RuntimeUnavailable);
            snapshot.probe_result = None;
            snapshot.probe_diagnostic = Some(probe_diagnostic(
                id,
                "runtime_start",
                ProbeErrorCode::RuntimeUnavailable,
                "runtime_event_channel_missing".to_owned(),
            ));
        });
        return SafeOperationResult::Failed(ProbeErrorCode::RuntimeUnavailable.stable_code());
    };
    let workspace = match paths.create_probe_workspace() {
        Ok(workspace) => workspace,
        Err(error) => {
            let cause = format!("workspace_create_failed io_kind={:?}", error.kind());
            mutate(shared, |snapshot| {
                snapshot.probe_status = ProbeStatus::Failed(ProbeErrorCode::RuntimeUnavailable);
                snapshot.probe_result = None;
                snapshot.probe_diagnostic = Some(probe_diagnostic(
                    id,
                    "workspace",
                    ProbeErrorCode::RuntimeUnavailable,
                    cause,
                ));
            });
            return SafeOperationResult::Failed(ProbeErrorCode::RuntimeUnavailable.stable_code());
        }
    };

    let mut shutdown_seen = false;
    let execution = execute_probe(
        settings_store,
        runtime,
        events_rx,
        cancel_rx,
        shutdown_rx,
        &mut shutdown_seen,
        id,
        settings.active_connection,
        model,
        &workspace,
        settings.settings_generation,
        snapshot.auth_epoch,
        &state.network.revision_guard(),
    );
    // The process may still be running after an isolation result. Keep its
    // working directory in that case until a later confirmed stop.
    if !execution.isolated {
        let _ = std::fs::remove_dir_all(&workspace);
    }
    *shutdown |= shutdown_seen;
    state
        .deferred_runtime_events
        .extend(execution.deferred_events);
    if execution.isolated {
        mutate(shared, |snapshot| {
            snapshot.probe_status = ProbeStatus::Isolated;
            snapshot.probe_result = None;
            snapshot.probe_diagnostic = execution.diagnostic;
            snapshot.ownership = OwnershipState::Unavailable;
            snapshot.runtime_isolated = true;
        });
        sync_runtime_snapshot(shared, runtime);
        return SafeOperationResult::Failed(ProbeErrorCode::Isolated.stable_code());
    }
    let owns_runtime_lock = runtime
        .with_owner_lock(|owner| owner.is_some())
        .unwrap_or(false);
    sync_runtime_snapshot(shared, runtime);
    publish_probe_execution(
        shared,
        id,
        &state.network.revision_guard(),
        execution.status,
        execution.result,
        execution.diagnostic,
        owns_runtime_lock,
    )
}

/// Takes the busy gate for a service-started operation, or `None` when another
/// operation holds it. Same ordering as `AiServiceHandle::enqueue`.
fn claim_busy(shared: &Arc<SharedServiceState>, reason: ServiceBusyReason) -> Option<OperationId> {
    let mut busy = shared.busy.lock().unwrap();
    if busy.is_some() {
        return None;
    }
    let id = OperationId(shared.next_operation_id.fetch_add(1, Ordering::Relaxed));
    *busy = Some((id, reason));
    mutate(shared, |snapshot| {
        snapshot.busy = Some((id, reason));
        snapshot.preparation_operation = (reason == ServiceBusyReason::Preparing).then_some(id);
    });
    drop(busy);
    Some(id)
}

/// Ends a service-started operation without recording a `last_result`, so it
/// cannot overwrite the result of the user's own operation (a save a screen is
/// still waiting on).
fn release_busy(shared: &Arc<SharedServiceState>) {
    let mut busy = shared.busy.lock().unwrap();
    *busy = None;
    mutate(shared, |snapshot| {
        snapshot.busy = None;
        snapshot.preparation_operation = None;
    });
    drop(busy);
}

fn preparation_ready(snapshot: &AiSnapshot) -> bool {
    snapshot.ownership == OwnershipState::Owned
        && !snapshot.recovery_required
        && !snapshot.runtime_isolated
        && matches!(
            snapshot.persistence,
            PersistenceState::Clean | PersistenceState::NotCommitted | PersistenceState::Saved
        )
}

fn stage_context(state: &WorkerState, settings: &AiSettings) -> StageContext {
    StageContext {
        connection: settings.active_connection,
        settings_generation: settings.settings_generation,
        runtime_generation: state
            .runtime
            .as_ref()
            .map_or(0, |runtime| runtime.snapshot().generation),
        network_revision: state.network.latest.load(Ordering::Acquire),
    }
}

fn preparation_canceled(cancel_rx: &Receiver<OperationId>, id: OperationId) -> bool {
    let mut canceled = false;
    while let Ok(target) = cancel_rx.try_recv() {
        canceled |= target == id;
    }
    canceled
}

fn set_preparation_stage(
    shared: &Arc<SharedServiceState>,
    id: OperationId,
    stage: PreparationStage,
    reason: ServiceBusyReason,
) {
    publish_busy(shared, id, reason);
    // From here a re-display joins the running preparation (admission no
    // longer defers it), so anything deferred in the gap is already covered.
    shared
        .deferred_open_settings
        .store(false, Ordering::Release);
    mutate(shared, |snapshot| {
        snapshot.preparation = PreparationStatus::Running(stage)
    });
}

/// Runs the pending connection preparation (Issue #724) as one service-owned
/// operation. `reuse_id` continues the operation of the command that started
/// it (`PrepareConnection`, `RetryPreparation`); otherwise the busy gate is
/// claimed, and the run waits (stays pending) while another operation holds it.
/// Stages share the worker's existing paths: no command is re-submitted, so a
/// duplicate trigger can only join the pending run.
#[allow(clippy::too_many_arguments)] // The bounded worker owns these references for one preparation.
fn run_preparation(
    reuse_id: Option<OperationId>,
    config: &AiServiceConfig,
    paths: &AiPaths,
    settings_store: &AiSettingsStore,
    shared: &Arc<SharedServiceState>,
    state: &mut WorkerState,
    settings: &mut AiSettings,
    cancel_rx: &Receiver<OperationId>,
    shutdown_rx: &Receiver<()>,
    shutdown: &mut bool,
) {
    let id = match reuse_id {
        Some(id) => id,
        None => match claim_busy(shared, ServiceBusyReason::Preparing) {
            Some(id) => id,
            None => return,
        },
    };
    let (result, status) = if state.prep.begin().is_some() {
        drive_preparation(
            id,
            config,
            paths,
            settings_store,
            shared,
            state,
            settings,
            cancel_rx,
            shutdown_rx,
            shutdown,
        )
    } else {
        (SafeOperationResult::Succeeded, PreparationStatus::Idle)
    };
    state.prep.finish_run();
    mutate(shared, |snapshot| snapshot.preparation = status);
    if reuse_id.is_some() {
        finish(shared, id, result, LoginState::Idle);
    } else {
        release_busy(shared);
    }
}

/// Steps the decision machine until it stops. Each stage result is adopted
/// only while the configuration it started under is unchanged. A cancel or
/// shutdown request ends the run before the next stage; a setting that was
/// already saved is never rolled back.
#[allow(clippy::too_many_arguments)] // The bounded worker owns these references for one preparation.
fn drive_preparation(
    id: OperationId,
    config: &AiServiceConfig,
    paths: &AiPaths,
    settings_store: &AiSettingsStore,
    shared: &Arc<SharedServiceState>,
    state: &mut WorkerState,
    settings: &mut AiSettings,
    cancel_rx: &Receiver<OperationId>,
    shutdown_rx: &Receiver<()>,
    shutdown: &mut bool,
) -> (SafeOperationResult, PreparationStatus) {
    let stale = (
        SafeOperationResult::Failed(ProbeErrorCode::StaleGeneration.stable_code()),
        PreparationStatus::Idle,
    );
    loop {
        if *shutdown || shutdown_rx.try_recv().is_ok() {
            *shutdown = true;
            return (SafeOperationResult::Canceled, PreparationStatus::Idle);
        }
        if preparation_canceled(cancel_rx, id) {
            return (SafeOperationResult::Canceled, PreparationStatus::Canceled);
        }
        let snapshot = shared.snapshot.lock().unwrap().clone();
        let context = stage_context(state, settings);
        let step = {
            let facts = Facts {
                context,
                auth_epoch: snapshot.auth_epoch,
                ready: preparation_ready(&snapshot),
                signed_in: matches!(snapshot.account, AccountState::SignedIn { .. }),
                account_read_failed: snapshot.account_refresh_failed,
                models: match &snapshot.model_list {
                    ModelListState::Loaded(models) => ModelsFact::Loaded(models),
                    ModelListState::Failed(_) => ModelsFact::Failed,
                    ModelListState::NotLoaded | ModelListState::Loading => ModelsFact::NotLoaded,
                },
                saved_model: settings.chatgpt.model_id.as_deref(),
            };
            state.prep.next_step(&facts, Instant::now())
        };
        match step {
            Step::Skip => return (SafeOperationResult::Succeeded, PreparationStatus::Idle),
            Step::Ready => return (SafeOperationResult::Succeeded, PreparationStatus::Ready),
            Step::Stop(failure) => {
                return (
                    SafeOperationResult::Failed(failure.stable_code()),
                    PreparationStatus::Stopped(failure),
                );
            }
            Step::ReadAccount => {
                set_preparation_stage(
                    shared,
                    id,
                    PreparationStage::ReadingAccount,
                    ServiceBusyReason::Preparing,
                );
                let result = ensure_runtime(config, paths, settings, shared, state)
                    .and_then(|runtime| call_account_read(runtime, false));
                if let Some(runtime) = state.runtime.as_ref() {
                    sync_runtime_snapshot(shared, runtime);
                }
                // Freshness is checked before anything is published, so a
                // result read under an older configuration never lands.
                let after = stage_context(state, settings);
                if !after.same_configuration(&context) {
                    return stale;
                }
                match result {
                    Ok(account) => mutate(shared, |snapshot| {
                        if snapshot.account != account {
                            snapshot.auth_epoch += 1;
                            snapshot.model_list = ModelListState::NotLoaded;
                        }
                        snapshot.account = account;
                        snapshot.account_refresh_failed = false;
                    }),
                    Err(()) => mutate(shared, |snapshot| snapshot.account_refresh_failed = true),
                }
                state.prep.record_account_read(after);
            }
            Step::ReadModels => {
                set_preparation_stage(
                    shared,
                    id,
                    PreparationStage::ReadingModels,
                    ServiceBusyReason::Preparing,
                );
                mutate(shared, |snapshot| {
                    snapshot.model_list = ModelListState::Loading
                });
                let result = match ensure_runtime(config, paths, settings, shared, state) {
                    Ok(runtime) => crate::models::fetch_chatgpt_models(|method, params| {
                        runtime
                            .call(method, Some(params), RPC_TIMEOUT)
                            .map_err(|_| ())
                    }),
                    Err(()) => Err(crate::models::ModelListError::Rpc),
                };
                if let Some(runtime) = state.runtime.as_ref() {
                    sync_runtime_snapshot(shared, runtime);
                }
                let after = stage_context(state, settings);
                if !after.same_configuration(&context) {
                    // The result of the older configuration is dropped; the
                    // list must not stay Loaded (or Loading) for the UI.
                    mutate(shared, |snapshot| {
                        snapshot.model_list = ModelListState::NotLoaded
                    });
                    return stale;
                }
                mutate(shared, |snapshot| {
                    snapshot.model_list = match result {
                        Ok(models) => ModelListState::Loaded(models),
                        Err(error) => ModelListState::Failed(error),
                    }
                });
                state.prep.record_models_read(after);
            }
            Step::SaveModel(model) => {
                set_preparation_stage(
                    shared,
                    id,
                    PreparationStage::SavingModel,
                    ServiceBusyReason::Saving,
                );
                let mut proposed = settings.clone();
                proposed.chatgpt.model_id = Some(model);
                let expected_revision = settings.revision;
                match auto_save_settings(
                    expected_revision,
                    proposed,
                    paths,
                    settings_store,
                    config,
                    shared,
                    state,
                    settings,
                ) {
                    Ok(()) => state.prep.record_model_saved(),
                    Err(code) => {
                        return (
                            SafeOperationResult::Failed(code),
                            PreparationStatus::Stopped(PreparationFailure::ModelSaveFailed),
                        );
                    }
                }
            }
            Step::Probe(key) => {
                set_preparation_stage(
                    shared,
                    id,
                    PreparationStage::Probing,
                    ServiceBusyReason::Preparing,
                );
                let result = run_probe_operation(
                    id,
                    config,
                    paths,
                    settings_store,
                    shared,
                    state,
                    settings,
                    cancel_rx,
                    shutdown_rx,
                    shutdown,
                );
                let probe_status = shared.snapshot.lock().unwrap().probe_status.clone();
                let outcome = if probe_status == ProbeStatus::Succeeded {
                    ProbeOutcome::Succeeded
                } else {
                    ProbeOutcome::Failed
                };
                state.prep.record_probe(key, outcome, Instant::now());
                let status = match probe_status {
                    ProbeStatus::Succeeded => PreparationStatus::Ready,
                    ProbeStatus::Canceled => PreparationStatus::Canceled,
                    _ => PreparationStatus::Stopped(PreparationFailure::ProbeFailed),
                };
                return (result, status);
            }
        }
    }
}

/// Persists a model chosen by the preparation through the ordinary save path
/// (`expected_revision`, ownership, journal check, durability handling, runtime
/// apply), without ending the operation. A revision conflict re-reads the
/// latest settings and stops; it never overwrites a newer setting. Saving
/// itself runs no inference; the probe is a separate stage.
#[allow(clippy::too_many_arguments)] // One serialized worker operation spans persistence and runtime application.
fn auto_save_settings(
    expected_revision: u64,
    proposed: AiSettings,
    paths: &AiPaths,
    settings_store: &AiSettingsStore,
    config: &AiServiceConfig,
    shared: &Arc<SharedServiceState>,
    state: &mut WorkerState,
    settings: &mut AiSettings,
) -> Result<(), &'static str> {
    if !settings_save_allowed(shared) {
        return Err("recovery_required");
    }
    let settings_path = settings_store.path().to_path_buf();
    let settings_lock_path = settings_store.settings_lock().path().to_path_buf();
    let owner_lock_path = settings_store.owner_lock_path().to_path_buf();
    let owned_paths = paths.clone();
    let save = with_state_owner(state, move |owner| {
        let store = AiSettingsStore::new(settings_path, settings_lock_path, owner_lock_path);
        let journal = CredentialJournal::new(owned_paths.credential_journal_path());
        store.save(owner, expected_revision, proposed, || journal.is_empty())
    });
    match save {
        Ok(Ok(saved)) => apply_persisted_save(saved, false, paths, config, shared, state, settings),
        Ok(Err(error)) => Err(apply_plain_save_error(
            error,
            paths,
            settings_store,
            shared,
            state,
            settings,
        )),
        Err(()) => {
            mutate(shared, |snapshot| {
                snapshot.persistence = PersistenceState::NotCommitted
            });
            Err("owner_unavailable")
        }
    }
}

/// Publishes the probe's final status/result. The last network revision check
/// and the snapshot update run under one gate with `apply_network`, so a
/// success is never published once a newer revision was saved: it becomes a
/// stale failure with no result instead.
fn publish_probe_execution(
    shared: &Arc<SharedServiceState>,
    id: OperationId,
    network: &NetworkRevisionGuard,
    status: ProbeStatus,
    result: Option<ProbeResult>,
    diagnostic: Option<ProbeDiagnostic>,
    owns_runtime_lock: bool,
) -> SafeOperationResult {
    network.publish_if_current(|current| {
        let (status, result, diagnostic) = if !current && status == ProbeStatus::Succeeded {
            (
                ProbeStatus::Failed(ProbeErrorCode::StaleGeneration),
                None,
                Some(probe_diagnostic(
                    id,
                    "turn",
                    ProbeErrorCode::StaleGeneration,
                    "network_revision_changed".to_owned(),
                )),
            )
        } else {
            (status, result, diagnostic)
        };
        let operation_result = match &status {
            ProbeStatus::Succeeded => SafeOperationResult::Succeeded,
            ProbeStatus::Canceled => SafeOperationResult::Canceled,
            ProbeStatus::TimedOut => SafeOperationResult::TimedOut,
            ProbeStatus::Failed(code) => SafeOperationResult::Failed(code.stable_code()),
            ProbeStatus::Stale => {
                SafeOperationResult::Failed(ProbeErrorCode::StaleGeneration.stable_code())
            }
            ProbeStatus::Isolated => {
                SafeOperationResult::Failed(ProbeErrorCode::Isolated.stable_code())
            }
            ProbeStatus::NotRun | ProbeStatus::Running => {
                SafeOperationResult::Failed(ProbeErrorCode::ProtocolMismatch.stable_code())
            }
        };
        mutate(shared, |snapshot| {
            snapshot.probe_status = status;
            snapshot.probe_result = result;
            snapshot.probe_diagnostic = diagnostic;
            snapshot.ownership = if owns_runtime_lock {
                OwnershipState::Owned
            } else {
                OwnershipState::Unknown
            };
        });
        operation_result
    })
}

/// Delivers the text transform outcome under the same gate as
/// [`publish_probe_execution`]: a success body is replaced by a stale failure
/// when a newer network revision was saved first.
fn publish_text_transform_outcome(
    reply_tx: &SyncSender<TextTransformOutcome>,
    network: &NetworkRevisionGuard,
    outcome: TextTransformOutcome,
) -> SafeOperationResult {
    network.publish_if_current(|current| {
        let outcome = match outcome {
            TextTransformOutcome::Succeeded { .. } if !current => TextTransformOutcome::Failed(
                text_transform::TextTransformErrorCode::StaleGeneration,
            ),
            other => other,
        };
        let operation_result = match &outcome {
            TextTransformOutcome::Succeeded { .. } => SafeOperationResult::Succeeded,
            TextTransformOutcome::Canceled => SafeOperationResult::Canceled,
            TextTransformOutcome::TimedOut => SafeOperationResult::TimedOut,
            TextTransformOutcome::Failed(code) => SafeOperationResult::Failed(code.stable_code()),
        };
        let _ = reply_tx.try_send(outcome);
        operation_result
    })
}

/// Runs one selection AI text transform turn. Mirrors `run_probe_command`'s
/// ownership/runtime/workspace handling, but delivers its outcome on
/// `reply_tx` (this request's own channel) instead of `AiSnapshot`, and
/// never touches `snapshot.probe_status`/`snapshot.probe_result`, which
/// remain exclusively the fixed Probe's own fields.
#[allow(clippy::too_many_arguments)]
fn run_text_transform_command(
    id: OperationId,
    source: PromptSource,
    instruction: String,
    selected_text: String,
    document_context: Option<DocumentContext>,
    reply_tx: SyncSender<TextTransformOutcome>,
    config: &AiServiceConfig,
    paths: &AiPaths,
    settings_store: &AiSettingsStore,
    shared: &Arc<SharedServiceState>,
    state: &mut WorkerState,
    settings: &AiSettings,
    cancel_rx: &Receiver<OperationId>,
    shutdown_rx: &Receiver<()>,
    shutdown: &mut bool,
) {
    let snapshot = shared.snapshot.lock().unwrap().clone();
    let model = match probe_model(settings, &snapshot, config.credential_store.as_ref()) {
        Ok(model) => model,
        Err(code) => {
            let mapped = map_probe_error_code_for_text_transform(code);
            let _ = reply_tx.try_send(TextTransformOutcome::Failed(mapped));
            finish(
                shared,
                id,
                SafeOperationResult::Failed(mapped.stable_code()),
                LoginState::Idle,
            );
            return;
        }
    };
    publish_busy(shared, id, ServiceBusyReason::TextTransform);

    if let Err(ensure_error) = ensure_runtime_classified(config, paths, settings, shared, state) {
        let owner_elsewhere =
            shared.snapshot.lock().unwrap().ownership == OwnershipState::OwnedElsewhere;
        let code = if owner_elsewhere {
            text_transform::TextTransformErrorCode::OwnedElsewhere
        } else {
            match ensure_error {
                EnsureRuntimeError::NetworkPlan(NetworkPlanFailure::InvalidConfiguration) => {
                    text_transform::TextTransformErrorCode::InvalidConfiguration
                }
                EnsureRuntimeError::NetworkPlan(NetworkPlanFailure::CredentialUnavailable) => {
                    text_transform::TextTransformErrorCode::CredentialUnavailable
                }
                EnsureRuntimeError::Runtime => {
                    text_transform::TextTransformErrorCode::RuntimeUnavailable
                }
            }
        };
        let _ = reply_tx.try_send(TextTransformOutcome::Failed(code));
        finish(
            shared,
            id,
            SafeOperationResult::Failed(code.stable_code()),
            LoginState::Idle,
        );
        return;
    }
    let runtime = state
        .runtime
        .as_ref()
        .expect("ensure_runtime returned Ready runtime");
    let Some(events_rx) = state.runtime_events.as_ref() else {
        let code = text_transform::TextTransformErrorCode::RuntimeUnavailable;
        let _ = reply_tx.try_send(TextTransformOutcome::Failed(code));
        finish(
            shared,
            id,
            SafeOperationResult::Failed(code.stable_code()),
            LoginState::Idle,
        );
        return;
    };
    let workspace = match paths.create_text_transform_workspace() {
        Ok(workspace) => workspace,
        Err(_) => {
            let code = text_transform::TextTransformErrorCode::RuntimeUnavailable;
            let _ = reply_tx.try_send(TextTransformOutcome::Failed(code));
            finish(
                shared,
                id,
                SafeOperationResult::Failed(code.stable_code()),
                LoginState::Idle,
            );
            return;
        }
    };

    let mut shutdown_seen = false;
    let execution = text_transform::execute_text_transform(
        settings_store,
        runtime,
        events_rx,
        cancel_rx,
        shutdown_rx,
        &mut shutdown_seen,
        id,
        settings.active_connection,
        &model,
        source,
        &instruction,
        &selected_text,
        document_context.as_ref(),
        &workspace,
        settings.settings_generation,
        &state.network.revision_guard(),
    );
    // Mirrors `run_probe_command`: an isolated child's working directory
    // must survive until a later confirmed stop.
    if !execution.isolated {
        let _ = std::fs::remove_dir_all(&workspace);
    }
    *shutdown |= shutdown_seen;
    state
        .deferred_runtime_events
        .extend(execution.deferred_events);
    if execution.isolated {
        // Never touches `probe_status`/`probe_result` (see this function's
        // doc comment): only the runtime-wide isolation flag records that
        // this child's exit is unconfirmed.
        mutate(shared, |snapshot| {
            snapshot.ownership = OwnershipState::Unavailable;
            snapshot.runtime_isolated = true;
        });
        sync_runtime_snapshot(shared, runtime);
        let _ = reply_tx.try_send(TextTransformOutcome::Failed(
            text_transform::TextTransformErrorCode::Isolated,
        ));
        finish(
            shared,
            id,
            SafeOperationResult::Failed(
                text_transform::TextTransformErrorCode::Isolated.stable_code(),
            ),
            LoginState::Idle,
        );
        return;
    }
    let owns_runtime_lock = runtime
        .with_owner_lock(|owner| owner.is_some())
        .unwrap_or(false);
    sync_runtime_snapshot(shared, runtime);
    mutate(shared, |snapshot| {
        snapshot.ownership = if owns_runtime_lock {
            OwnershipState::Owned
        } else {
            OwnershipState::Unknown
        };
    });
    let operation_result = publish_text_transform_outcome(
        &reply_tx,
        &state.network.revision_guard(),
        execution.outcome,
    );
    finish(shared, id, operation_result, LoginState::Idle);
}

fn map_probe_error_code_for_text_transform(
    code: ProbeErrorCode,
) -> text_transform::TextTransformErrorCode {
    use text_transform::TextTransformErrorCode as T;
    match code {
        ProbeErrorCode::InvalidConfiguration => T::InvalidConfiguration,
        ProbeErrorCode::AccountUnavailable => T::AccountUnavailable,
        ProbeErrorCode::ModelUnavailable => T::ModelUnavailable,
        ProbeErrorCode::CredentialUnavailable => T::CredentialUnavailable,
        ProbeErrorCode::OwnedElsewhere => T::OwnedElsewhere,
        ProbeErrorCode::Busy => T::Busy,
        ProbeErrorCode::RuntimeUnavailable => T::RuntimeUnavailable,
        ProbeErrorCode::StaleGeneration => T::StaleGeneration,
        ProbeErrorCode::Unauthorized => T::Unauthorized,
        ProbeErrorCode::Forbidden => T::Forbidden,
        ProbeErrorCode::RateLimited => T::RateLimited,
        ProbeErrorCode::Network => T::Network,
        ProbeErrorCode::TimedOut => T::TimedOut,
        ProbeErrorCode::ProtocolMismatch => T::ProtocolMismatch,
        ProbeErrorCode::NotificationOverflow => T::NotificationOverflow,
        ProbeErrorCode::SafetyProfileUnsupported => T::SafetyProfileUnsupported,
        ProbeErrorCode::ProviderFailed => T::ProviderFailed,
        ProbeErrorCode::Canceled => T::Canceled,
        ProbeErrorCode::Isolated => T::Isolated,
        ProbeErrorCode::ContextLengthExceeded => T::ContextLengthExceeded,
    }
}

fn probe_model(
    settings: &AiSettings,
    snapshot: &AiSnapshot,
    credential_store: &dyn CredentialStore,
) -> Result<String, ProbeErrorCode> {
    probe_model_checked(settings, snapshot, credential_store).map_err(|(code, _)| code)
}

fn probe_diagnostic(
    id: OperationId,
    stage: &'static str,
    code: ProbeErrorCode,
    cause: String,
) -> ProbeDiagnostic {
    ProbeDiagnostic {
        operation_id: id,
        stage,
        code: code.stable_code(),
        cause,
    }
}

/// [`probe_model`] that also names which check rejected the settings. The
/// cause is a fixed word; it never carries a model id, URL or credential.
fn probe_model_checked(
    settings: &AiSettings,
    snapshot: &AiSnapshot,
    credential_store: &dyn CredentialStore,
) -> Result<String, (ProbeErrorCode, &'static str)> {
    if snapshot.ownership != OwnershipState::Owned {
        return Err(if snapshot.ownership == OwnershipState::OwnedElsewhere {
            (ProbeErrorCode::OwnedElsewhere, "runtime_owned_by_another_process")
        } else {
            (ProbeErrorCode::RuntimeUnavailable, "settings_not_owned")
        });
    }
    if snapshot.recovery_required
        || matches!(
            snapshot.persistence,
            PersistenceState::CleanupPending
                | PersistenceState::DurabilityUnconfirmed
                | PersistenceState::RecoveryRequired
        )
    {
        return Err((ProbeErrorCode::InvalidConfiguration, "settings_recovery_required"));
    }
    match settings.active_connection {
        ActiveConnection::ChatGpt => {
            if !matches!(snapshot.account, AccountState::SignedIn { .. })
                || snapshot.account_refresh_failed
            {
                return Err((ProbeErrorCode::AccountUnavailable, "chatgpt_not_signed_in"));
            }
            let model = settings
                .chatgpt
                .model_id
                .as_deref()
                .filter(|model| !model.trim().is_empty())
                .ok_or((ProbeErrorCode::ModelUnavailable, "chatgpt_model_not_selected"))?;
            if !matches!(
                &snapshot.model_list,
                ModelListState::Loaded(models)
                    if crate::models::saved_model_is_available(Some(model), models) == Some(true)
            ) {
                return Err((ProbeErrorCode::ModelUnavailable, "chatgpt_model_not_in_list"));
            }
            Ok(model.to_owned())
        }
        ActiveConnection::Custom => {
            let custom = settings
                .custom
                .as_ref()
                .ok_or((ProbeErrorCode::InvalidConfiguration, "custom_connection_missing"))?;
            let credential_ref = custom.credential_ref.as_ref().ok_or((
                ProbeErrorCode::CredentialUnavailable,
                "custom_credential_not_configured",
            ))?;
            match credential_store.get(credential_ref) {
                Ok(Some(_secret)) => Ok(custom.model_id.clone()),
                Ok(None) => Err((
                    ProbeErrorCode::CredentialUnavailable,
                    "custom_credential_not_found",
                )),
                Err(_) => Err((
                    ProbeErrorCode::CredentialUnavailable,
                    "custom_credential_store_error",
                )),
            }
        }
    }
}

fn retry_probe_stop(
    id: OperationId,
    paths: &AiPaths,
    shared: &Arc<SharedServiceState>,
    state: &mut WorkerState,
) {
    publish_busy(shared, id, ServiceBusyReason::Recovering);
    if attempt_isolation_recovery(state, paths, shared) {
        finish(shared, id, SafeOperationResult::Succeeded, LoginState::Idle);
    } else {
        finish(
            shared,
            id,
            SafeOperationResult::Failed(ProbeErrorCode::Isolated.stable_code()),
            LoginState::Idle,
        );
    }
}

/// Confirms that a runtime left isolated by an unconfirmed child exit
/// (`AiSnapshot::runtime_isolated`, set by either the fixed Probe or a
/// selection AI text transform turn) has actually stopped, and only then
/// reacquires ownership and cleans up whichever operation's retained
/// workspace (probe or text-transform) was left behind. If the stop still
/// cannot be confirmed, isolation and the retained workspace are preserved
/// so a later retry can observe the same unconfirmed child again.
///
/// Only resets `probe_status`/`probe_result` when isolation was itself
/// recorded through `probe_status == Isolated`: a text-transform-triggered
/// isolation must never overwrite an unrelated prior Probe result.
fn attempt_isolation_recovery(
    state: &mut WorkerState,
    paths: &AiPaths,
    shared: &Arc<SharedServiceState>,
) -> bool {
    let confirmed = state.runtime.as_ref().is_some_and(|runtime| {
        runtime.stop().is_ok_and(|status| {
            status.state == RuntimeState::Stopped
                || (status.state == RuntimeState::Failed && !status.restart_blocked)
        })
    });
    if let Some(runtime) = state.runtime.as_ref() {
        sync_runtime_snapshot(shared, runtime);
    }
    if !confirmed {
        mutate(shared, |snapshot| {
            snapshot.runtime_isolated = true;
        });
        return false;
    }
    let was_probe_isolated = shared.snapshot.lock().unwrap().probe_status == ProbeStatus::Isolated;
    mutate(shared, |snapshot| {
        snapshot.runtime_isolated = false;
        if was_probe_isolated {
            snapshot.probe_status = ProbeStatus::NotRun;
            snapshot.probe_result = None;
        }
    });
    reacquire_owner_lock_after_runtime_stop(state, paths, shared);
    if shared.snapshot.lock().unwrap().ownership == OwnershipState::Owned {
        let _ = paths.cleanup_probe_workspaces();
        let _ = paths.cleanup_text_transform_workspaces();
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn run_install_runtime_command(
    id: OperationId,
    network: &NetworkContext,
    paths: &AiPaths,
    shared: &Arc<SharedServiceState>,
    state: &mut WorkerState,
    cancel_rx: &Receiver<OperationId>,
    shutdown_rx: &Receiver<()>,
    shutdown: &mut bool,
) {
    let Some(spec) = install_spec_for_current_target() else {
        finish_install_runtime_error(
            id,
            RuntimeInstallErrorCode::UnsupportedTarget,
            shared,
        );
        return;
    };

    // The first-use path is serialized with the same runtime-owner lock used
    // by settings and runtime lifecycle operations. An active coordinator
    // already owns that lock through another handle; don't try to open a
    // second independent lock while it is running.
    if state.runtime.is_some() {
        finish(
            shared,
            id,
            SafeOperationResult::Failed("runtime_in_use"),
            LoginState::Idle,
        );
        return;
    }
    if state.owner_guard.is_none() {
        match OwnerLock::new(paths.runtime_owner_lock_path()).try_acquire() {
            Ok(Some(owner)) => {
                state.owner_guard = Some(owner);
                mutate(shared, |snapshot| snapshot.ownership = OwnershipState::Owned);
            }
            Ok(None) => {
                mutate(shared, |snapshot| {
                    snapshot.ownership = OwnershipState::OwnedElsewhere
                });
                finish(
                    shared,
                    id,
                    SafeOperationResult::Failed("runtime_owned_elsewhere"),
                    LoginState::Idle,
                );
                return;
            }
            Err(_) => {
                mutate(shared, |snapshot| {
                    snapshot.ownership = OwnershipState::Unavailable
                });
                finish(
                    shared,
                    id,
                    SafeOperationResult::Failed("runtime_owner_unavailable"),
                    LoginState::Idle,
                );
                return;
            }
        }
    }

    let staging_dir = match paths.create_runtime_install_staging() {
        Ok(path) => path,
        Err(error) => {
            finish_install_runtime_error(
                id,
                map_io_error(&error, RuntimeInstallErrorCode::StagingFailed),
                shared,
            );
            return;
        }
    };
    let shutdown_requested = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let shutdown_requested_for_check = shutdown_requested.clone();
    let is_canceled = || {
        if cancel_rx.try_recv().is_ok() {
            return true;
        }
        if shutdown_rx.try_recv().is_ok() {
            shutdown_requested_for_check.store(true, Ordering::Release);
            return true;
        }
        false
    };
    let downloader = CurlArchiveDownloader::new(network.clone());
    let extractor = TarArchiveExtractor;
    let install_result = install_runtime(
        &spec,
        &staging_dir,
        &downloader,
        &extractor,
        &is_canceled,
        |install_state| mutate(shared, |snapshot| snapshot.runtime_install = install_state),
    );
    if shutdown_requested.load(Ordering::Acquire) {
        *shutdown = true;
    }

    let payload_dir = match install_result {
        Ok(payload_dir) => payload_dir,
        Err(code) => {
            let _ = std::fs::remove_dir_all(&staging_dir);
            finish_install_runtime_error(id, code, shared);
            return;
        }
    };

    // Validate the generated manifest with the same resolver that all later
    // AI operations use before making the candidate visible in app-data.
    if let Err(code) = resolve_runtime_binary(None, &payload_dir) {
        let _ = std::fs::remove_dir_all(&staging_dir);
        finish_install_runtime_error(
            id,
            map_distribution_error(code, RuntimeInstallErrorCode::ExtractionFailed),
            shared,
        );
        return;
    }
    if let Err(code) = publish_runtime_install(paths, &payload_dir) {
        let _ = std::fs::remove_dir_all(&staging_dir);
        finish_install_runtime_error(id, code, shared);
        return;
    }
    let _ = std::fs::remove_dir_all(&staging_dir);

    let install_dir = paths.runtime_install_dir();
    let explicit_override = std::env::var_os(EXPLICIT_OVERRIDE_ENV_VAR);
    match resolve_runtime_binary(explicit_override.as_deref(), &install_dir) {
        Ok(resolved) => {
            state.runtime_binary = Some(resolved.binary_path);
            state.runtime_binary_error = None;
            mutate(shared, |snapshot| {
                snapshot.runtime_install = RuntimeInstallState::Installed;
                snapshot.runtime_distribution_error = None;
            });
            finish(shared, id, SafeOperationResult::Succeeded, LoginState::Idle);
        }
        Err(code) => {
            state.runtime_binary = None;
            state.runtime_binary_error = Some(code);
            mutate(shared, |snapshot| {
                snapshot.runtime_install = RuntimeInstallState::Installed;
                snapshot.runtime_distribution_error = Some(code);
            });
            finish(
                shared,
                id,
                SafeOperationResult::Failed("runtime_unavailable"),
                LoginState::Idle,
            );
        }
    }
}

fn finish_install_runtime_error(
    id: OperationId,
    code: RuntimeInstallErrorCode,
    shared: &Arc<SharedServiceState>,
) {
    mutate(shared, |snapshot| snapshot.runtime_install = RuntimeInstallState::Failed(code));
    finish(
        shared,
        id,
        SafeOperationResult::Failed(code.stable_code()),
        LoginState::Idle,
    );
}

fn publish_runtime_install(
    paths: &AiPaths,
    payload_dir: &std::path::Path,
) -> Result<(), RuntimeInstallErrorCode> {
    let install_dir = paths.runtime_install_dir();
    let Some(parent) = install_dir.parent() else {
        return Err(RuntimeInstallErrorCode::StagingFailed);
    };
    std::fs::create_dir_all(parent)
        .map_err(|error| map_io_error(&error, RuntimeInstallErrorCode::StagingFailed))?;
    let payload_not_symlink = runtime_distribution::check_not_symlink(payload_dir).map_err(
        |error| map_distribution_error(error, RuntimeInstallErrorCode::StagingFailed),
    )?;
    if !payload_not_symlink {
        return Err(RuntimeInstallErrorCode::StagingFailed);
    }
    let payload_metadata = std::fs::metadata(payload_dir)
        .map_err(|error| map_io_error(&error, RuntimeInstallErrorCode::StagingFailed))?;
    if !payload_metadata.is_dir() {
        return Err(RuntimeInstallErrorCode::StagingFailed);
    }

    let final_exists = runtime_distribution::check_not_symlink(&install_dir).map_err(|error| {
        map_distribution_error(error, RuntimeInstallErrorCode::StagingFailed)
    })?;
    if final_exists
        && !std::fs::metadata(&install_dir)
            .map_err(|error| map_io_error(&error, RuntimeInstallErrorCode::StagingFailed))?
            .is_dir()
    {
        return Err(RuntimeInstallErrorCode::StagingFailed);
    }
    let backup = if final_exists {
        let sequence = RUNTIME_PUBLISH_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        Some(parent.join(format!(
            ".runtime-previous-{}-{sequence}",
            std::process::id()
        )))
    } else {
        None
    };
    if let Some(backup) = &backup {
        std::fs::rename(&install_dir, backup)
            .map_err(|error| map_io_error(&error, RuntimeInstallErrorCode::StagingFailed))?;
    }

    match std::fs::rename(payload_dir, &install_dir) {
        Ok(()) => {
            if let Some(backup) = backup {
                let _ = std::fs::remove_dir_all(backup);
            }
            Ok(())
        }
        Err(error) => {
            if let Some(backup) = backup {
                let _ = std::fs::rename(backup, &install_dir);
            }
            Err(map_io_error(&error, RuntimeInstallErrorCode::StagingFailed))
        }
    }
}

#[allow(clippy::too_many_arguments)] // One serialized worker operation spans persistence and runtime application.
fn save_settings_command(
    id: OperationId,
    expected_revision: u64,
    proposed: AiSettings,
    paths: &AiPaths,
    settings_store: &AiSettingsStore,
    _journal: &CredentialJournal,
    config: &AiServiceConfig,
    shared: &Arc<SharedServiceState>,
    state: &mut WorkerState,
    settings: &mut AiSettings,
) {
    if !settings_save_allowed(shared) {
        finish(
            shared,
            id,
            SafeOperationResult::Failed("recovery_required"),
            LoginState::Idle,
        );
        return;
    }
    publish_busy(shared, id, ServiceBusyReason::Saving);
    let settings_path = settings_store.path().to_path_buf();
    let settings_lock_path = settings_store.settings_lock().path().to_path_buf();
    let owner_lock_path = settings_store.owner_lock_path().to_path_buf();
    let owned_paths = paths.clone();
    let save = with_state_owner(state, move |owner| {
        let store = AiSettingsStore::new(settings_path, settings_lock_path, owner_lock_path);
        let journal = CredentialJournal::new(owned_paths.credential_journal_path());
        store.save(owner, expected_revision, proposed, || journal.is_empty())
    });
    match save {
        Ok(Ok(saved)) => {
            finish_persisted_save(id, saved, false, paths, config, shared, state, settings)
        }
        Ok(Err(error)) => {
            handle_plain_save_error(id, error, paths, settings_store, shared, state, settings)
        }
        Err(()) => {
            mutate(shared, |snapshot| {
                snapshot.persistence = PersistenceState::NotCommitted
            });
            finish(
                shared,
                id,
                SafeOperationResult::Failed("owner_unavailable"),
                LoginState::Idle,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)] // Keeps the credential transaction and its recovery context explicit.
fn update_custom_credential_command(
    id: OperationId,
    expected_revision: u64,
    old_credential_ref: Option<CredentialRef>,
    settings_without_credential: AiSettings,
    secret: String,
    paths: &AiPaths,
    config: &AiServiceConfig,
    shared: &Arc<SharedServiceState>,
    state: &mut WorkerState,
    settings: &mut AiSettings,
) {
    if !settings_actions_allowed(shared) {
        finish(
            shared,
            id,
            SafeOperationResult::Failed("recovery_required"),
            LoginState::Idle,
        );
        return;
    }
    publish_busy(shared, id, ServiceBusyReason::Saving);
    let paths_owned = paths.clone();
    let credential_store = config.credential_store.clone();
    let save = with_state_owner(state, move |owner| {
        let store = AiSettingsStore::new(
            paths_owned.settings_path(),
            paths_owned.settings_lock_path(),
            paths_owned.runtime_owner_lock_path(),
        );
        let journal = CredentialJournal::new(paths_owned.credential_journal_path());
        update_custom_credential_detailed(
            &store,
            owner,
            &journal,
            credential_store.as_ref(),
            ExpectedCredentialState {
                revision: expected_revision,
                credential_ref: old_credential_ref,
            },
            &secret,
            move |credential_ref| {
                let mut proposed = settings_without_credential;
                if let Some(custom) = proposed.custom.as_mut() {
                    custom.credential_ref = Some(credential_ref.clone());
                }
                proposed
            },
        )
    });
    match save {
        Ok(outcome) => {
            handle_credential_save_outcome(id, outcome, paths, config, shared, state, settings)
        }
        Err(()) => {
            mutate(shared, |snapshot| {
                snapshot.persistence = PersistenceState::NotCommitted
            });
            finish(
                shared,
                id,
                SafeOperationResult::Failed("owner_unavailable"),
                LoginState::Idle,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)] // Keeps the credential transaction and its recovery context explicit.
fn delete_custom_credential_command(
    id: OperationId,
    expected_revision: u64,
    old_credential_ref: CredentialRef,
    settings_without_credential: AiSettings,
    paths: &AiPaths,
    config: &AiServiceConfig,
    shared: &Arc<SharedServiceState>,
    state: &mut WorkerState,
    settings: &mut AiSettings,
) {
    if !settings_actions_allowed(shared) {
        finish(
            shared,
            id,
            SafeOperationResult::Failed("recovery_required"),
            LoginState::Idle,
        );
        return;
    }
    publish_busy(shared, id, ServiceBusyReason::Saving);
    let paths_owned = paths.clone();
    let credential_store = config.credential_store.clone();
    let save = with_state_owner(state, move |owner| {
        let store = AiSettingsStore::new(
            paths_owned.settings_path(),
            paths_owned.settings_lock_path(),
            paths_owned.runtime_owner_lock_path(),
        );
        let journal = CredentialJournal::new(paths_owned.credential_journal_path());
        delete_custom_credential_detailed(
            &store,
            owner,
            &journal,
            credential_store.as_ref(),
            expected_revision,
            old_credential_ref,
            settings_without_credential,
        )
    });
    match save {
        Ok(outcome) => {
            handle_credential_save_outcome(id, outcome, paths, config, shared, state, settings)
        }
        Err(()) => {
            mutate(shared, |snapshot| {
                snapshot.persistence = PersistenceState::NotCommitted
            });
            finish(
                shared,
                id,
                SafeOperationResult::Failed("owner_unavailable"),
                LoginState::Idle,
            );
        }
    }
}

fn with_state_owner<R: Send + 'static>(
    state: &WorkerState,
    operation: impl FnOnce(&OwnerLockGuard) -> R + Send + 'static,
) -> Result<R, ()> {
    if let Some(owner) = state.owner_guard.as_ref() {
        return Ok(operation(owner));
    }
    let runtime = state.runtime.as_ref().ok_or(())?;
    runtime
        .with_owner_lock(move |owner| owner.map(operation))
        .map_err(|_| ())?
        .ok_or(())
}

fn handle_plain_save_error(
    id: OperationId,
    error: SaveError,
    paths: &AiPaths,
    settings_store: &AiSettingsStore,
    shared: &Arc<SharedServiceState>,
    state: &mut WorkerState,
    settings: &mut AiSettings,
) {
    let code = apply_plain_save_error(error, paths, settings_store, shared, state, settings);
    finish(
        shared,
        id,
        SafeOperationResult::Failed(code),
        LoginState::Idle,
    );
}

/// Records a failed plain save and returns its stable code. Ending the
/// operation is the caller's job, so the automatic model save can stop its
/// preparation with the same state handling as a user's save.
fn apply_plain_save_error(
    error: SaveError,
    paths: &AiPaths,
    settings_store: &AiSettingsStore,
    shared: &Arc<SharedServiceState>,
    state: &mut WorkerState,
    settings: &mut AiSettings,
) -> &'static str {
    match error {
        SaveError::RevisionConflict { current } => {
            *settings = *current;
            let current = settings.clone();
            mutate(shared, |snapshot| {
                snapshot.settings = current;
                snapshot.persistence = PersistenceState::NotCommitted;
            });
            "revision_conflict"
        }
        SaveError::PendingCredentialJournal => {
            let current = settings_store.load().ok();
            if let Some(current) = current {
                *settings = current.clone();
                mutate(shared, |snapshot| snapshot.settings = current);
            }
            mutate(shared, |snapshot| {
                snapshot.recovery_required = true;
                snapshot.persistence = PersistenceState::RecoveryRequired;
            });
            "recovery_required"
        }
        SaveError::PersistedDurabilityUnconfirmed(_) => {
            if let Ok(current) = settings_store.load() {
                *settings = current.clone();
                mutate(shared, |snapshot| snapshot.settings = current);
            }
            stop_runtime_for_recovery(state, paths, shared);
            mutate(shared, |snapshot| {
                snapshot.recovery_required = true;
                snapshot.persistence = PersistenceState::DurabilityUnconfirmed;
            });
            "durability_unconfirmed"
        }
        SaveError::CredentialRefMutationRequiresJournal => {
            mutate(shared, |snapshot| {
                snapshot.persistence = PersistenceState::NotCommitted
            });
            "credential_transaction_required"
        }
        SaveError::Busy => {
            mutate(shared, |snapshot| {
                snapshot.persistence = PersistenceState::NotCommitted
            });
            "busy"
        }
        _ => {
            let _ = paths;
            mutate(shared, |snapshot| {
                snapshot.persistence = PersistenceState::NotCommitted
            });
            "save_failed"
        }
    }
}

fn handle_credential_save_outcome(
    id: OperationId,
    outcome: SaveOutcome,
    paths: &AiPaths,
    config: &AiServiceConfig,
    shared: &Arc<SharedServiceState>,
    state: &mut WorkerState,
    settings: &mut AiSettings,
) {
    match outcome {
        SaveOutcome::NotCommitted(error) => {
            if let ConnectError::Save(SaveError::RevisionConflict { current }) = &error {
                *settings = (**current).clone();
                let current = settings.clone();
                mutate(shared, |snapshot| snapshot.settings = current);
            }
            let code = match error {
                ConnectError::Save(SaveError::RevisionConflict { .. }) => "revision_conflict",
                ConnectError::Save(SaveError::PendingCredentialJournal) => "recovery_required",
                ConnectError::SettingsBusy | ConnectError::Save(SaveError::Busy) => "busy",
                ConnectError::CredentialStore(_) | ConnectError::CredentialNotFound => {
                    "credential_unavailable"
                }
                ConnectError::Provider(_) => "validation_failed",
                _ => "save_failed",
            };
            mutate(shared, |snapshot| {
                snapshot.persistence = if code == "recovery_required" {
                    snapshot.recovery_required = true;
                    PersistenceState::RecoveryRequired
                } else {
                    PersistenceState::NotCommitted
                };
            });
            finish(
                shared,
                id,
                SafeOperationResult::Failed(code),
                LoginState::Idle,
            );
        }
        SaveOutcome::Committed {
            settings: saved,
            cleanup_pending,
        } => finish_persisted_save(
            id,
            saved,
            cleanup_pending,
            paths,
            config,
            shared,
            state,
            settings,
        ),
        SaveOutcome::DurabilityUnconfirmed { observed, .. } => {
            if let Some(current) = observed {
                *settings = current.clone();
                mutate(shared, |snapshot| snapshot.settings = current);
            }
            stop_runtime_for_recovery(state, paths, shared);
            mutate(shared, |snapshot| {
                snapshot.recovery_required = true;
                snapshot.persistence = PersistenceState::DurabilityUnconfirmed;
            });
            finish(
                shared,
                id,
                SafeOperationResult::Failed("durability_unconfirmed"),
                LoginState::Idle,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)] // Commit state, runtime application, and recovery state share one worker operation.
fn finish_persisted_save(
    id: OperationId,
    saved: AiSettings,
    cleanup_pending: bool,
    paths: &AiPaths,
    config: &AiServiceConfig,
    shared: &Arc<SharedServiceState>,
    state: &mut WorkerState,
    settings: &mut AiSettings,
) {
    let result =
        apply_persisted_save(saved, cleanup_pending, paths, config, shared, state, settings);
    finish(
        shared,
        id,
        match result {
            Ok(()) => SafeOperationResult::Succeeded,
            Err(code) => SafeOperationResult::Failed(code),
        },
        LoginState::Idle,
    );
    if result.is_ok() && chatgpt_active(settings) {
        // A saved and applied change re-checks the ChatGPT connection. Ignored
        // unless the settings screen has been opened.
        state.prep.request(PreparationTrigger::Applied);
    }
}

/// Publishes a committed save and applies it to the running runtime, without
/// ending the operation. `Err` carries the stable code of the failed apply.
fn apply_persisted_save(
    saved: AiSettings,
    cleanup_pending: bool,
    paths: &AiPaths,
    config: &AiServiceConfig,
    shared: &Arc<SharedServiceState>,
    state: &mut WorkerState,
    settings: &mut AiSettings,
) -> Result<(), &'static str> {
    let previous = settings.clone();
    let runtime_affecting = previous.settings_generation != saved.settings_generation;
    let connection_changed = previous.active_connection != saved.active_connection;
    *settings = saved.clone();
    mutate(shared, |snapshot| {
        snapshot.settings = saved.clone();
        snapshot.recovery_required = cleanup_pending;
        snapshot.persistence = if cleanup_pending {
            PersistenceState::CleanupPending
        } else {
            PersistenceState::Saved
        };
        if connection_changed {
            snapshot.account = AccountState::Unknown;
            snapshot.account_refresh_failed = false;
            snapshot.model_list = ModelListState::NotLoaded;
            snapshot.auth_epoch = snapshot.auth_epoch.saturating_add(1);
        }
    });

    if cleanup_pending {
        stop_runtime_for_recovery(state, paths, shared);
        return Err("cleanup_pending");
    }

    let mut apply_failed = false;
    let mut stop_after_apply_failure = false;
    if runtime_affecting
        && let Some(runtime) = state.runtime.as_ref()
        && runtime.snapshot().state == RuntimeState::Ready
    {
        let new_config = match resolve_active_binary_path(config, state) {
            Ok(binary_path) => build_runtime_config_for_active_connection(
                &saved,
                config.credential_store.as_ref(),
                paths,
                binary_path,
                paths.runtime_owner_lock_path(),
                config.shell_env_format,
            )
            .map_err(|_| ())
            .and_then(|mut configured| {
                attach_network_plan(&mut configured.config, &state.network)
                    .map(|()| configured)
                    .map_err(|_| ())
            }),
            Err(_) => Err(()),
        };
        match new_config {
            Ok(configured) => {
                if runtime
                    .reconfigure_with_network_revision(
                        configured.config,
                        configured.settings_generation,
                        state.network.revision,
                    )
                    .is_err()
                {
                    apply_failed = true;
                }
            }
            Err(_) => {
                apply_failed = true;
                stop_after_apply_failure = true;
            }
        }
    }
    if stop_after_apply_failure {
        stop_runtime_for_recovery(state, paths, shared);
    }
    if let Some(runtime) = state.runtime.as_ref() {
        sync_runtime_snapshot(shared, runtime);
    }
    if apply_failed {
        Err("apply_failed")
    } else {
        Ok(())
    }
}

/// Sets the child's proxy plan from the command's network snapshot. Fails
/// explicitly when the plan cannot be built (invalid environment, missing or
/// unreadable credential); the caller must then not start the child.
fn attach_network_plan(
    config: &mut RuntimeConfig,
    network: &NetworkSnapshot,
) -> Result<(), NetworkPlanFailure> {
    let plan = network
        .context
        .child_proxy_plan()
        .map_err(|error| NetworkPlanFailure::from_network_error(&error))?;
    config.network = Some(plan);
    Ok(())
}

/// Why the child's proxy plan could not be built. Carries no detail from the
/// underlying error (proxy URL, userinfo, credential ID, backend text), so it
/// is safe to surface as a diagnostic cause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NetworkPlanFailure {
    InvalidConfiguration,
    CredentialUnavailable,
}

impl NetworkPlanFailure {
    fn from_network_error(error: &NetworkError) -> Self {
        match error {
            NetworkError::Credential(_) => Self::CredentialUnavailable,
            _ => Self::InvalidConfiguration,
        }
    }

    fn cause(self) -> &'static str {
        match self {
            Self::InvalidConfiguration => "network_plan_invalid_configuration",
            Self::CredentialUnavailable => "network_plan_credential_unavailable",
        }
    }
}

/// Failure of [`ensure_runtime_classified`]: either the proxy plan could not
/// be built (the child is not started), or the runtime itself is unavailable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EnsureRuntimeError {
    NetworkPlan(NetworkPlanFailure),
    Runtime,
}

impl From<()> for EnsureRuntimeError {
    fn from(_: ()) -> Self {
        Self::Runtime
    }
}

impl From<NetworkPlanFailure> for EnsureRuntimeError {
    fn from(failure: NetworkPlanFailure) -> Self {
        Self::NetworkPlan(failure)
    }
}

fn stop_runtime_for_recovery(
    state: &mut WorkerState,
    paths: &AiPaths,
    shared: &Arc<SharedServiceState>,
) {
    if let Some(runtime) = state.runtime.as_ref() {
        if runtime.stop().is_err() {
            sync_runtime_snapshot(shared, runtime);
            return;
        }
        sync_runtime_snapshot(shared, runtime);
    } else {
        return;
    }

    reacquire_owner_lock_after_runtime_stop(state, paths, shared);
}

fn reacquire_owner_lock_after_runtime_stop(
    state: &mut WorkerState,
    paths: &AiPaths,
    shared: &Arc<SharedServiceState>,
) {
    if state.owner_guard.is_some() {
        mutate(shared, |snapshot| {
            snapshot.ownership = OwnershipState::Owned
        });
        return;
    }

    match OwnerLock::new(paths.runtime_owner_lock_path()).try_acquire() {
        Ok(Some(owner)) => {
            state.owner_guard = Some(owner);
            mutate(shared, |snapshot| {
                snapshot.ownership = OwnershipState::Owned
            });
        }
        Ok(None) => {
            mutate(shared, |snapshot| {
                snapshot.ownership = OwnershipState::OwnedElsewhere
            });
        }
        Err(_) => {
            mutate(shared, |snapshot| {
                snapshot.ownership = OwnershipState::Unavailable
            });
        }
    }
}

fn sync_runtime_snapshot(shared: &Arc<SharedServiceState>, runtime: &AiRuntime) {
    let status = runtime.snapshot();
    let configured = runtime.configured_settings_generation();
    mutate(shared, |snapshot| {
        snapshot.runtime_state = status.state;
        snapshot.runtime_generation = status.generation;
        snapshot.configured_settings_generation = configured;
        if status.state == RuntimeState::Ready {
            snapshot.runtime_distribution_error = None;
        }
    });
}

enum OwnerOpenError {
    Elsewhere,
    Failed,
}

fn open_settings(
    paths: &AiPaths,
    settings_store: &AiSettingsStore,
    journal: &CredentialJournal,
    credential_store: Arc<dyn CredentialStore>,
    state: &mut WorkerState,
) -> Result<(AiSettings, bool), OwnerOpenError> {
    let runtime_owns = if let Some(runtime) = state.runtime.as_ref() {
        if runtime.snapshot().restart_blocked {
            return Err(OwnerOpenError::Failed);
        }
        runtime
            .with_owner_lock(|owner| owner.is_some())
            .map_err(|_| OwnerOpenError::Failed)?
    } else {
        false
    };
    if state.owner_guard.is_none() && !runtime_owns {
        let lock = OwnerLock::new(paths.runtime_owner_lock_path());
        state.owner_guard = Some(
            lock.try_acquire()
                .map_err(|_| OwnerOpenError::Failed)?
                .ok_or(OwnerOpenError::Elsewhere)?,
        );
    }
    if !runtime_owns && state.owner_guard.is_some() {
        paths
            .cleanup_probe_workspaces()
            .map_err(|_| OwnerOpenError::Failed)?;
        paths
            .cleanup_text_transform_workspaces()
            .map_err(|_| OwnerOpenError::Failed)?;
    }
    if let Some(owner) = state.owner_guard.as_ref() {
        let recovery =
            recover_at_startup(settings_store, owner, journal, credential_store.as_ref())
                .map_err(|_| OwnerOpenError::Failed)?;
        let reloaded = settings_store.load().map_err(|_| OwnerOpenError::Failed)?;
        let pending = recovery.left_for_diagnosis > 0
            || recovery.deletion_failed > 0
            || recovery.pending_settings_swap > 0
            || !journal.is_empty().map_err(|_| OwnerOpenError::Failed)?;
        Ok((reloaded, pending))
    } else {
        let runtime = state.runtime.as_ref().ok_or(OwnerOpenError::Failed)?;
        if !runtime_owns {
            return Err(OwnerOpenError::Failed);
        }
        let settings_path = settings_store.path().to_path_buf();
        let settings_lock_path = settings_store.settings_lock().path().to_path_buf();
        let owner_lock_path = settings_store.owner_lock_path().to_path_buf();
        let paths = paths.clone();
        runtime
            .with_owner_lock(move |owner| {
                let Some(owner) = owner else {
                    return Err(OwnerOpenError::Failed);
                };
                let scoped_store =
                    AiSettingsStore::new(settings_path, settings_lock_path, owner_lock_path);
                let scoped_journal = CredentialJournal::new(paths.credential_journal_path());
                let recovery = recover_at_startup(
                    &scoped_store,
                    owner,
                    &scoped_journal,
                    credential_store.as_ref(),
                )
                .map_err(|_| OwnerOpenError::Failed)?;
                let current = scoped_store.load().map_err(|_| OwnerOpenError::Failed)?;
                let pending = recovery.left_for_diagnosis > 0
                    || recovery.deletion_failed > 0
                    || recovery.pending_settings_swap > 0
                    || !scoped_journal
                        .is_empty()
                        .map_err(|_| OwnerOpenError::Failed)?;
                Ok((current, pending))
            })
            .map_err(|_| OwnerOpenError::Failed)?
    }
}

fn classify_runtime_start_error(error: &RuntimeError) -> Option<RuntimeDistributionErrorCode> {
    match error {
        RuntimeError::Spawn(io_error) => Some(classify_spawn_error(io_error)),
        RuntimeError::Handshake(_) => Some(classify_handshake_failure()),
        _ => None,
    }
}

/// Resolves, once at worker startup, whether a previously installed and
/// still-valid runtime binary already exists under
/// `AiPaths::runtime_install_dir`, populating `state.runtime_binary`/
/// `state.runtime_binary_error` and the snapshot's `runtime_install` the
/// same way a fresh `AiCommand::InstallRuntime` success/failure would.
/// `Missing` (nothing has ever been installed, the ordinary first-run case)
/// is reported as `RuntimeInstallState::NotInstalled`, not as a
/// `runtime_distribution_error`: that diagnostic is reserved for a
/// resolution failure an install actually completed, then later turned out
/// to have broken (see the module docs on `AiSnapshot::runtime_install`).
fn resolve_runtime_binary_at_startup(
    paths: &AiPaths,
    state: &mut WorkerState,
    shared: &Arc<SharedServiceState>,
) {
    let explicit_override = std::env::var_os(EXPLICIT_OVERRIDE_ENV_VAR);
    let install_dir = paths.runtime_install_dir();
    let install_state = match resolve_runtime_binary(explicit_override.as_deref(), &install_dir) {
        Ok(resolved) => {
            state.runtime_binary = Some(resolved.binary_path);
            RuntimeInstallState::Installed
        }
        Err(RuntimeDistributionErrorCode::Missing) => RuntimeInstallState::NotInstalled,
        Err(code) => {
            state.runtime_binary_error = Some(code);
            RuntimeInstallState::Failed(map_distribution_code_to_install_code(
                code,
                runtime_distribution::current_target(),
            ))
        }
    };
    mutate(shared, |snapshot| snapshot.runtime_install = install_state);
}

/// `detected_target` is the host target `current_target()` reports. A
/// resolution `UnsupportedTarget` on a host with no detected target is a
/// genuinely unsupported host (non-retryable). With a detected target it means
/// the stored `manifest.target` differs from the host, which a reinstall
/// repairs, so it maps to the retryable `VerificationFailed`.
///
/// A startup `IntegrityMismatch` is a check of an already-installed runtime,
/// not of an archive downloaded now, so it also maps to `VerificationFailed`
/// (the archive-SHA `RuntimeInstallErrorCode::IntegrityMismatch` stays
/// reserved for the download path). The detailed distribution code is kept in
/// `runtime_binary_error` / `runtime_distribution_error`.
fn map_distribution_code_to_install_code(
    code: RuntimeDistributionErrorCode,
    detected_target: Option<&str>,
) -> RuntimeInstallErrorCode {
    match code {
        RuntimeDistributionErrorCode::UnsupportedTarget => {
            if detected_target.is_some() {
                RuntimeInstallErrorCode::VerificationFailed
            } else {
                RuntimeInstallErrorCode::UnsupportedTarget
            }
        }
        RuntimeDistributionErrorCode::AccessDenied => RuntimeInstallErrorCode::PermissionDenied,
        RuntimeDistributionErrorCode::Missing
        | RuntimeDistributionErrorCode::IntegrityMismatch
        | RuntimeDistributionErrorCode::ExplicitPathNotAbsolute
        | RuntimeDistributionErrorCode::InvalidExecutable
        | RuntimeDistributionErrorCode::InitializeFailed => {
            RuntimeInstallErrorCode::VerificationFailed
        }
    }
}

/// Resolves which binary path an AI operation should spawn: an
/// already-installed runtime from this session (`state.runtime_binary`,
/// refreshed at startup and after a successful `AiCommand::InstallRuntime`),
/// the test-only `config.binary_path` override (always a meaningless empty
/// placeholder in production -- see `crates/app/src/main.rs::start_ai_service`),
/// or an error: `Some(code)` for a resolution failure worth surfacing as
/// `AiSnapshot::runtime_distribution_error`, `None` when nothing is
/// installed yet and there is no test override either (the ordinary,
/// non-alarming "not installed" case the AI settings screen's install
/// section already explains).
fn resolve_active_binary_path(
    config: &AiServiceConfig,
    state: &WorkerState,
) -> Result<PathBuf, Option<RuntimeDistributionErrorCode>> {
    if let Some(code) = state.runtime_binary_error.or(config.binary_resolution_error) {
        return Err(Some(code));
    }
    if let Some(path) = &state.runtime_binary {
        return Ok(path.clone());
    }
    if !config.binary_path.as_os_str().is_empty() {
        return Ok(config.binary_path.clone());
    }
    Err(None)
}

fn ensure_runtime<'a>(
    config: &AiServiceConfig,
    paths: &AiPaths,
    settings: &AiSettings,
    shared: &Arc<SharedServiceState>,
    state: &'a mut WorkerState,
) -> Result<&'a AiRuntime, ()> {
    ensure_runtime_classified(config, paths, settings, shared, state).map_err(|_| ())
}

/// Same gate as [`ensure_runtime`], but keeps a proxy-plan failure distinct
/// from runtime resolution/start failures so callers can report it.
fn ensure_runtime_classified<'a>(
    config: &AiServiceConfig,
    paths: &AiPaths,
    settings: &AiSettings,
    shared: &Arc<SharedServiceState>,
    state: &'a mut WorkerState,
) -> Result<&'a AiRuntime, EnsureRuntimeError> {
    // Every AI operation goes through this one gate, so this alone surfaces
    // the resolution diagnostic (or "nothing installed yet") for all of
    // them, and never reaches a spawn attempt with a meaningless binary
    // path.
    let binary_path = match resolve_active_binary_path(config, state) {
        Ok(path) => path,
        Err(Some(code)) => {
            mutate(shared, |snapshot| {
                snapshot.runtime_distribution_error = Some(code);
            });
            return Err(EnsureRuntimeError::Runtime);
        }
        Err(None) => {
            return Err(EnsureRuntimeError::Runtime);
        }
    };
    let network_revision = state.network.revision;
    let needs_config = state.runtime.as_ref().is_none_or(|runtime| {
        runtime.configured_settings_generation() != settings.settings_generation
            || runtime.configured_network_revision() != network_revision
    });
    if needs_config {
        let configured = build_runtime_config_for_active_connection(
            settings,
            config.credential_store.as_ref(),
            paths,
            binary_path.clone(),
            paths.runtime_owner_lock_path(),
            config.shell_env_format,
        );
        let mut configured = match configured {
            Ok(configured) => configured,
            Err(_) => return Err(EnsureRuntimeError::Runtime),
        };
        // A proxy or credential failure is an explicit error here: the child
        // is never started unauthenticated or directly instead.
        attach_network_plan(&mut configured.config, &state.network)?;
        if let Some(runtime) = state.runtime.as_ref() {
            let status = runtime.snapshot();
            if status.restart_blocked {
                return Err(EnsureRuntimeError::Runtime);
            }
            if state.owner_guard.is_some()
                && matches!(status.state, RuntimeState::Stopped | RuntimeState::Failed)
            {
                // `OpenSettings` may have reacquired the owner lock after a
                // prior stop or confirmed runtime failure. Keep that same
                // guard across replacement of the stale coordinator and hand
                // it to the new runtime at start. `restart_blocked` above
                // excludes failures whose child exit is still unconfirmed.
                let old_runtime = state.runtime.take();
                drop(old_runtime);
                let (event_tx, event_rx) = mpsc::sync_channel(128);
                let runtime = AiRuntime::spawn_with_configured_generations(
                    configured.config,
                    configured.settings_generation,
                    network_revision,
                    Arc::new(RejectAllServerRequests),
                    event_tx,
                );
                state.runtime_events = Some(event_rx);
                let owner = state.owner_guard.take().ok_or(())?;
                if let Err(error) = runtime.start_with_owner_lock(owner) {
                    if let Some(code) = classify_runtime_start_error(&error) {
                        mutate(shared, |snapshot| {
                            snapshot.runtime_distribution_error = Some(code)
                        });
                    }
                    mutate(shared, |snapshot| {
                        snapshot.ownership = OwnershipState::Unknown
                    });
                    return Err(EnsureRuntimeError::Runtime);
                }
                state.runtime = Some(runtime);
            } else {
                runtime
                    .reconfigure_with_network_revision(
                        configured.config,
                        configured.settings_generation,
                        network_revision,
                    )
                    .map_err(|_| ())?;
            }
        } else {
            let (event_tx, event_rx) = mpsc::sync_channel(128);
            let runtime = AiRuntime::spawn_with_configured_generations(
                configured.config,
                configured.settings_generation,
                network_revision,
                Arc::new(RejectAllServerRequests),
                event_tx,
            );
            state.runtime_events = Some(event_rx);
            state.runtime = Some(runtime);
        }
    }
    let runtime = state.runtime.as_ref().ok_or(())?;
    if runtime.snapshot().state != RuntimeState::Ready {
        let result = if let Some(owner) = state.owner_guard.take() {
            runtime.start_with_owner_lock(owner)
        } else {
            runtime.start()
        };
        if let Err(error) = &result {
            if let Some(code) = classify_runtime_start_error(error) {
                mutate(shared, |snapshot| {
                    snapshot.runtime_distribution_error = Some(code)
                });
            }
            mutate(shared, |snapshot| {
                snapshot.ownership = OwnershipState::Unknown
            });
            return Err(EnsureRuntimeError::Runtime);
        }
    }
    mutate(shared, |snapshot| {
        snapshot.runtime_distribution_error = None;
    });
    state
        .runtime
        .as_ref()
        .ok_or(EnsureRuntimeError::Runtime)
}

fn chatgpt_active(settings: &AiSettings) -> bool {
    settings.active_connection == ActiveConnection::ChatGpt
}

fn settings_actions_allowed(shared: &Arc<SharedServiceState>) -> bool {
    let snapshot = shared.snapshot.lock().unwrap();
    snapshot.ownership == OwnershipState::Owned && !snapshot.recovery_required
}

fn settings_save_allowed(shared: &Arc<SharedServiceState>) -> bool {
    let snapshot = shared.snapshot.lock().unwrap();
    snapshot.ownership == OwnershipState::Owned
        && (!snapshot.recovery_required
            || snapshot.persistence == PersistenceState::DurabilityUnconfirmed)
}

fn call_account_read(runtime: &AiRuntime, refresh_token: bool) -> Result<AccountState, ()> {
    let response = runtime
        .call(
            "account/read",
            Some(account_read_params(refresh_token)),
            RPC_TIMEOUT,
        )
        .map_err(|_| ())?;
    parse_account_read(&response).map_err(|_| ())
}

fn start_login(
    id: OperationId,
    config: &AiServiceConfig,
    paths: &AiPaths,
    settings: &AiSettings,
    shared: &Arc<SharedServiceState>,
    state: &mut WorkerState,
) {
    if !settings_actions_allowed(shared) {
        finish(
            shared,
            id,
            SafeOperationResult::Failed("recovery_required"),
            LoginState::Idle,
        );
        return;
    }
    if !chatgpt_active(settings) {
        finish(
            shared,
            id,
            SafeOperationResult::Failed("chatgpt_not_active"),
            LoginState::Idle,
        );
        return;
    }
    publish_busy(shared, id, ServiceBusyReason::Login);
    mutate(shared, |snapshot| snapshot.login = LoginState::Starting);
    let runtime = match ensure_runtime(config, paths, settings, shared, state) {
        Ok(runtime) => runtime,
        Err(()) => {
            finish(
                shared,
                id,
                SafeOperationResult::Failed("runtime_unavailable"),
                LoginState::Idle,
            );
            return;
        }
    };
    let account = match call_account_read(runtime, false) {
        Ok(account) => account,
        Err(()) => {
            mutate(shared, |snapshot| snapshot.account_refresh_failed = true);
            finish(
                shared,
                id,
                SafeOperationResult::Failed("account_unknown"),
                LoginState::Idle,
            );
            return;
        }
    };
    match account {
        AccountState::SignedOut => {}
        AccountState::SignedIn { .. } => {
            mutate(shared, |snapshot| {
                if snapshot.account != account {
                    snapshot.auth_epoch += 1;
                }
                snapshot.account = account;
                snapshot.account_refresh_failed = false;
            });
            if chatgpt_active(settings) {
                let context = stage_context(state, settings);
                // This early-return path only reconciles account/read. Do not
                // mark the model catalog as read; preparation must fetch it.
                state.prep.record_login_reconciliation(context, false);
                state.prep.request(PreparationTrigger::LoginCompleted);
            }
            finish(
                shared,
                id,
                SafeOperationResult::Succeeded,
                LoginState::Finished,
            );
            return;
        }
        AccountState::Unknown | AccountState::ApiKey => {
            mutate(shared, |snapshot| {
                snapshot.account = account;
                snapshot.account_refresh_failed = false;
            });
            finish(
                shared,
                id,
                SafeOperationResult::Failed("account_unknown"),
                LoginState::Idle,
            );
            return;
        }
    }
    let result = state.runtime.as_ref().ok_or(()).and_then(|runtime| {
        runtime
            .call(
                "account/login/start",
                Some(json!({"type":"chatgpt"})),
                RPC_TIMEOUT,
            )
            .map_err(|_| ())
    });
    let start = match result.and_then(|value| parse_chatgpt_login_start(&value).map_err(|_| ())) {
        Ok(start) => start,
        Err(()) => {
            finish(
                shared,
                id,
                SafeOperationResult::Failed("login_failed"),
                LoginState::Idle,
            );
            return;
        }
    };
    let runtime = match state.runtime.as_ref() {
        Some(runtime) => runtime,
        None => {
            finish(
                shared,
                id,
                SafeOperationResult::Failed("runtime_unavailable"),
                LoginState::Idle,
            );
            return;
        }
    };
    let status = runtime.snapshot();
    let attempt = LoginAttempt {
        id,
        login_id: start.login_id.clone(),
        runtime_generation: status.generation,
        settings_generation: settings.settings_generation,
        deadline: Instant::now() + LOGIN_TIMEOUT,
    };

    // Notifications may be read before the response that reveals loginId.
    // Keep only this short, bounded period and reconcile after the ID is
    // known; no notification is treated as success without account/read.
    drain_early_login_events(state);
    state.attempt = Some(attempt);
    mutate(shared, |snapshot| {
        snapshot.login = LoginState::AwaitingBrowser
    });
    if config
        .browser_opener
        .open(start.authorization_url.as_str())
        .is_err()
    {
        state.attempt.as_mut().unwrap().deadline = Instant::now();
        handle_cancel(
            id,
            config,
            paths,
            &dummy_settings_store(paths),
            settings,
            shared,
            state,
            SafeOperationResult::Failed("browser_unavailable"),
        );
        return;
    }
    reconcile_early_login_events(config, paths, settings, shared, state);
}

fn dummy_settings_store(paths: &AiPaths) -> AiSettingsStore {
    AiSettingsStore::new(
        paths.settings_path(),
        paths.settings_lock_path(),
        paths.runtime_owner_lock_path(),
    )
}

fn drain_early_login_events(state: &mut WorkerState) {
    let Some(events) = state.runtime_events.as_ref() else {
        return;
    };
    loop {
        match events.try_recv() {
            Ok(RuntimeEvent {
                generation,
                kind: RuntimeEventKind::Notification { method, params },
            }) if method == "account/login/completed" => {
                let size = method.len()
                    + params
                        .as_ref()
                        .map_or(0, |value| serde_json::to_vec(value).map_or(0, |v| v.len()));
                if state.early_login_events.len() >= MAX_EARLY_LOGIN_EVENTS
                    || state.early_login_bytes.saturating_add(size) > MAX_EARLY_LOGIN_BYTES
                {
                    state.early_login_events.clear();
                    state.early_login_bytes = MAX_EARLY_LOGIN_BYTES + 1;
                    break;
                }
                state.early_login_bytes += size;
                state
                    .early_login_events
                    .push_back((generation, params, size));
            }
            Ok(_) => {}
            Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
        }
    }
}

fn reconcile_early_login_events(
    config: &AiServiceConfig,
    paths: &AiPaths,
    settings: &AiSettings,
    shared: &Arc<SharedServiceState>,
    state: &mut WorkerState,
) {
    if state.early_login_bytes > MAX_EARLY_LOGIN_BYTES {
        let attempt_id = state.attempt.as_ref().map(|attempt| attempt.id);
        reset_early_login_buffer(state);
        if let Some(attempt_id) = attempt_id {
            handle_cancel(
                attempt_id,
                config,
                paths,
                &dummy_settings_store(paths),
                settings,
                shared,
                state,
                SafeOperationResult::Failed("notification_overflow"),
            );
        }
        return;
    }
    while let Some((generation, params, size)) = state.early_login_events.pop_front() {
        state.early_login_bytes = state.early_login_bytes.saturating_sub(size);
        if let Some(attempt) = state.attempt.as_ref()
            && login_notification_matches_attempt(
                attempt,
                generation,
                settings.settings_generation,
                params.as_ref(),
            )
        {
            finish_login_reconciliation(attempt.id, settings, shared, state);
            break;
        }
    }
}

fn reset_early_login_buffer(state: &mut WorkerState) {
    state.early_login_events.clear();
    state.early_login_bytes = 0;
}

fn drain_runtime_events(
    _config: &AiServiceConfig,
    _paths: &AiPaths,
    _settings_store: &AiSettingsStore,
    settings: &AiSettings,
    shared: &Arc<SharedServiceState>,
    state: &mut WorkerState,
) {
    let mut ready = state.deferred_runtime_events.drain(..).collect::<Vec<_>>();
    if let Some(events) = state.runtime_events.as_ref() {
        while let Ok(event) = events.try_recv() {
            ready.push(event);
        }
    }
    let current_generation = state
        .runtime
        .as_ref()
        .map(|runtime| runtime.snapshot().generation);
    let mut account_updated = false;
    for event in ready {
        if Some(event.generation) != current_generation {
            continue;
        }
        if let RuntimeEventKind::Notification { method, params } = event.kind {
            if method == "account/updated" {
                account_updated = true;
            }
            let completed_attempt_id = state.attempt.as_ref().and_then(|attempt| {
                (method == "account/login/completed"
                    && login_notification_matches_attempt(
                        attempt,
                        event.generation,
                        settings.settings_generation,
                        params.as_ref(),
                    ))
                .then_some(attempt.id)
            });
            if let Some(id) = completed_attempt_id {
                finish_login_reconciliation(id, settings, shared, state);
            }
        }
    }
    if state.attempt.is_none()
        && account_updated
        && chatgpt_active(settings)
        && shared.busy.lock().unwrap().is_none()
        && let Some(runtime) = state.runtime.as_ref()
    {
        match call_account_read(runtime, false) {
            Ok(account) => mutate(shared, |snapshot| {
                if snapshot.account != account {
                    snapshot.auth_epoch += 1;
                }
                snapshot.account = account;
                snapshot.account_refresh_failed = false;
            }),
            Err(()) => mutate(shared, |snapshot| snapshot.account_refresh_failed = true),
        }
    }
    if let Some(runtime) = state.runtime.as_ref() {
        let status = runtime.snapshot();
        let configured = runtime.configured_settings_generation();
        let before = shared.snapshot.lock().unwrap().clone();
        if before.runtime_state != status.state
            || before.runtime_generation != status.generation
            || before.configured_settings_generation != configured
        {
            mutate(shared, |snapshot| {
                snapshot.runtime_state = status.state;
                snapshot.runtime_generation = status.generation;
                snapshot.configured_settings_generation = configured;
            });
        }
        if let Some(attempt) = state.attempt.as_ref()
            && (attempt.runtime_generation != status.generation
                || attempt.settings_generation != settings.settings_generation
                || status.state != RuntimeState::Ready)
        {
            let id = attempt.id;
            state.attempt = None;
            finish(
                shared,
                id,
                SafeOperationResult::Failed("stale_runtime"),
                LoginState::Finished,
            );
        }
    }
}

fn finish_login_reconciliation(
    id: OperationId,
    settings: &AiSettings,
    shared: &Arc<SharedServiceState>,
    state: &mut WorkerState,
) {
    let Some(runtime) = state.runtime.as_ref() else {
        return;
    };
    mutate(shared, |snapshot| snapshot.login = LoginState::Reconciling);
    // The revision of the runtime these reads go through, taken before the
    // RPCs: a network setting saved while the login was awaited must not let
    // an older catalog be carried as the current one.
    let fetched_revision = runtime.configured_network_revision();
    let account = call_account_read(runtime, false);
    match account {
        Ok(account) => {
            let signed_in = matches!(account, AccountState::SignedIn { .. });
            mutate(shared, |snapshot| {
                if snapshot.account != account {
                    snapshot.auth_epoch += 1;
                }
                snapshot.account = account;
                snapshot.account_refresh_failed = false;
                snapshot.model_list = ModelListState::NotLoaded;
            });
            if signed_in {
                mutate(shared, |snapshot| {
                    snapshot.model_list = ModelListState::Loading
                });
                let models = crate::models::fetch_chatgpt_models(|method, params| {
                    runtime
                        .call(method, Some(params), RPC_TIMEOUT)
                        .map_err(|_| ())
                });
                mutate(shared, |snapshot| {
                    snapshot.model_list = match models {
                        Ok(models) => ModelListState::Loaded(models),
                        Err(error) => ModelListState::Failed(error),
                    }
                });
            }
            state.attempt = None;
            if signed_in && chatgpt_active(settings) {
                // The account and the catalog were just read above; the
                // preparation this login triggers continues from them
                // instead of sending the same requests again.
                let context = StageContext {
                    connection: settings.active_connection,
                    settings_generation: settings.settings_generation,
                    runtime_generation: runtime.snapshot().generation,
                    network_revision: fetched_revision,
                };
                if fetched_revision == state.network.latest.load(Ordering::Acquire) {
                    state.prep.record_login_reconciliation(context, true);
                } else {
                    // Not current any more: the next preparation reads both
                    // again, and the stale catalog is not left selectable.
                    mutate(shared, |snapshot| {
                        snapshot.model_list = ModelListState::NotLoaded
                    });
                }
                state.prep.request(PreparationTrigger::LoginCompleted);
            }
            finish(
                shared,
                id,
                if signed_in {
                    SafeOperationResult::Succeeded
                } else {
                    SafeOperationResult::Failed("login_unconfirmed")
                },
                LoginState::Finished,
            );
        }
        Err(()) => {
            mutate(shared, |snapshot| snapshot.account_refresh_failed = true);
            state.attempt = None;
            finish(
                shared,
                id,
                SafeOperationResult::Failed("account_unknown"),
                LoginState::Finished,
            );
        }
    }
}

fn login_notification_matches_attempt(
    attempt: &LoginAttempt,
    runtime_generation: u64,
    settings_generation: u64,
    params: Option<&Value>,
) -> bool {
    attempt.runtime_generation == runtime_generation
        && attempt.settings_generation == settings_generation
        && completed_login_matches(params, &attempt.login_id).is_some()
}

fn cancel_terminal_result(
    cancel: &Result<CancelStatus, ()>,
    account: &Result<AccountState, ()>,
    result_if_signed_out: &SafeOperationResult,
) -> SafeOperationResult {
    match account {
        Ok(AccountState::SignedIn { .. }) => SafeOperationResult::Succeeded,
        Ok(AccountState::SignedOut) => {
            if matches!(cancel, Ok(CancelStatus::Canceled | CancelStatus::NotFound)) {
                result_if_signed_out.clone()
            } else {
                SafeOperationResult::Failed("login_unknown")
            }
        }
        Ok(AccountState::Unknown | AccountState::ApiKey) | Err(()) => {
            SafeOperationResult::Failed("account_unknown")
        }
    }
}

#[allow(clippy::too_many_arguments)] // Cancellation reconciliation is serialized with the login attempt and runtime.
fn handle_cancel(
    id: OperationId,
    _config: &AiServiceConfig,
    _paths: &AiPaths,
    _settings_store: &AiSettingsStore,
    _settings: &AiSettings,
    shared: &Arc<SharedServiceState>,
    state: &mut WorkerState,
    result_if_signed_out: SafeOperationResult,
) {
    let Some(attempt) = state.attempt.as_ref() else {
        return;
    };
    if attempt.id != id {
        return;
    }
    let login_id = attempt.login_id.clone();
    let Some(runtime) = state.runtime.as_ref() else {
        return;
    };
    mutate(shared, |snapshot| snapshot.login = LoginState::Canceling);
    let cancel = runtime
        .call(
            "account/login/cancel",
            Some(json!({"loginId": login_id})),
            RPC_TIMEOUT,
        )
        .map_err(|_| ())
        .and_then(|value| parse_cancel_status(&value).map_err(|_| ()));
    let account = call_account_read(runtime, false);
    let terminal_result = cancel_terminal_result(&cancel, &account, &result_if_signed_out);
    state.attempt = None;
    match account {
        Ok(account) if matches!(account, AccountState::SignedIn { .. }) => {
            mutate(shared, |snapshot| {
                snapshot.account = account;
                snapshot.auth_epoch += 1;
                snapshot.account_refresh_failed = false;
            });
            finish(
                shared,
                id,
                SafeOperationResult::Succeeded,
                LoginState::Finished,
            );
        }
        Ok(account) if matches!(account, AccountState::SignedOut) => {
            mutate(shared, |snapshot| {
                snapshot.account = account;
                snapshot.account_refresh_failed = false;
            });
            finish(shared, id, terminal_result, LoginState::Finished);
        }
        Ok(account) => {
            mutate(shared, |snapshot| {
                snapshot.account = account;
                snapshot.account_refresh_failed = true;
            });
            finish(
                shared,
                id,
                SafeOperationResult::Failed("account_unknown"),
                LoginState::Finished,
            );
        }
        Err(()) => {
            mutate(shared, |snapshot| snapshot.account_refresh_failed = true);
            finish(
                shared,
                id,
                SafeOperationResult::Failed("account_unknown"),
                LoginState::Finished,
            );
        }
    }
}

fn handle_timeout(
    id: OperationId,
    config: &AiServiceConfig,
    paths: &AiPaths,
    settings_store: &AiSettingsStore,
    settings: &AiSettings,
    shared: &Arc<SharedServiceState>,
    state: &mut WorkerState,
) {
    handle_cancel(
        id,
        config,
        paths,
        settings_store,
        settings,
        shared,
        state,
        SafeOperationResult::TimedOut,
    );
}

fn publish_busy(shared: &Arc<SharedServiceState>, id: OperationId, reason: ServiceBusyReason) {
    let mut busy = shared.busy.lock().unwrap();
    *busy = Some((id, reason));
    mutate(shared, |snapshot| snapshot.busy = Some((id, reason)));
}

fn finish(
    shared: &Arc<SharedServiceState>,
    id: OperationId,
    result: SafeOperationResult,
    login: LoginState,
) {
    let mut busy = shared.busy.lock().unwrap();
    *busy = None;
    mutate(shared, |snapshot| {
        snapshot.busy = None;
        snapshot.preparation_operation = None;
        snapshot.login = login;
        snapshot.last_result = Some((id, result));
    });
    drop(busy);
}

fn mutate(shared: &Arc<SharedServiceState>, apply: impl FnOnce(&mut AiSnapshot)) {
    {
        let mut snapshot = shared.snapshot.lock().unwrap();
        apply(&mut snapshot);
        if snapshot.probe_status == ProbeStatus::Succeeded
            && snapshot.probe_result.as_ref().is_some_and(|result| {
                result.settings_generation != snapshot.settings.settings_generation
                    || result.runtime_generation != snapshot.runtime_generation
                    || result.auth_epoch != snapshot.auth_epoch
                    || result.connection != snapshot.settings.active_connection
                    || current_model(&snapshot.settings) != Some(result.model.as_str())
            })
        {
            snapshot.probe_status = ProbeStatus::Stale;
        }
        snapshot.state_version = snapshot.state_version.saturating_add(1);
    }
    let mut subscribers = shared.subscribers.lock().unwrap();
    subscribers.retain(|subscriber| match subscriber.try_send(()) {
        Ok(()) | Err(TrySendError::Full(_)) => true,
        Err(TrySendError::Disconnected(_)) => false,
    });
}

fn current_model(settings: &AiSettings) -> Option<&str> {
    match settings.active_connection {
        ActiveConnection::ChatGpt => settings.chatgpt.model_id.as_deref(),
        ActiveConnection::Custom => settings
            .custom
            .as_ref()
            .map(|custom| custom.model_id.as_str()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::RuntimeConfig;

    #[test]
    fn startup_unsupported_target_without_detected_target_is_not_retryable() {
        let code = map_distribution_code_to_install_code(
            RuntimeDistributionErrorCode::UnsupportedTarget,
            None,
        );
        assert_eq!(code, RuntimeInstallErrorCode::UnsupportedTarget);
        assert!(!code.is_retryable());
    }

    #[test]
    fn startup_unsupported_target_with_detected_target_is_retryable() {
        let code = map_distribution_code_to_install_code(
            RuntimeDistributionErrorCode::UnsupportedTarget,
            Some("aarch64-apple-darwin"),
        );
        assert_eq!(code, RuntimeInstallErrorCode::VerificationFailed);
        assert!(code.is_retryable());
    }

    #[test]
    fn startup_integrity_mismatch_is_verification_failed_not_archive_mismatch() {
        for target in [None, Some("aarch64-apple-darwin")] {
            let code = map_distribution_code_to_install_code(
                RuntimeDistributionErrorCode::IntegrityMismatch,
                target,
            );
            assert_eq!(code, RuntimeInstallErrorCode::VerificationFailed);
            assert_ne!(code, RuntimeInstallErrorCode::IntegrityMismatch);
            assert!(code.is_retryable());
        }
    }

    #[test]
    fn startup_access_denied_maps_to_permission_denied() {
        let code = map_distribution_code_to_install_code(
            RuntimeDistributionErrorCode::AccessDenied,
            None,
        );
        assert_eq!(code, RuntimeInstallErrorCode::PermissionDenied);
    }

    struct MissingProxyCredential;

    impl hane_network::CredentialStore for MissingProxyCredential {
        fn load(
            &self,
            _: &hane_network::CredentialRef,
        ) -> Result<hane_network::BasicCredentials, hane_network::CredentialError> {
            Err(hane_network::CredentialError::NotFound)
        }
    }

    fn manual_basic_snapshot(revision: u64) -> NetworkSnapshot {
        use hane_network::{
            EnvPlatform, ManualProxy, NetworkSettings, ProxyAuth, ProxyEnvironment,
        };
        let manual = ManualProxy::new(
            "http://proxy.test:3128",
            "",
            ProxyAuth::Basic(hane_network::CredentialRef::new("proxy-1").unwrap()),
        )
        .unwrap();
        NetworkSnapshot {
            revision,
            context: NetworkContext::new(
                NetworkSettings::manual(manual),
                ProxyEnvironment::from_vars(EnvPlatform::MacOs, std::iter::empty::<(&str, &str)>()),
                Arc::new(MissingProxyCredential),
            ),
            latest: Arc::new(AtomicU64::new(revision)),
            publish_gate: Arc::default(),
        }
    }

    #[test]
    fn network_plan_failure_is_explicit_and_never_falls_back_to_direct() {
        let mut config = RuntimeConfig::new("unused-runtime-binary", "unused.lock");
        assert!(attach_network_plan(&mut config, &manual_basic_snapshot(1)).is_err());
        assert!(config.network.is_none());
    }

    #[test]
    fn network_plan_credential_failure_is_classified_without_secrets() {
        let mut config = RuntimeConfig::new("unused-runtime-binary", "unused.lock");
        let failure = attach_network_plan(&mut config, &manual_basic_snapshot(1)).unwrap_err();
        assert_eq!(failure, NetworkPlanFailure::CredentialUnavailable);
        assert!(config.network.is_none());
        let cause = failure.cause();
        assert_eq!(cause, "network_plan_credential_unavailable");
        for secret in ["proxy-1", "proxy.test", "3128"] {
            assert!(!cause.contains(secret));
        }
        assert_eq!(
            EnsureRuntimeError::from(failure),
            EnsureRuntimeError::NetworkPlan(NetworkPlanFailure::CredentialUnavailable)
        );
    }

    #[test]
    fn network_plan_failure_classification_separates_config_from_credential() {
        use hane_network::{CredentialError, UrlProblem};
        for error in [
            NetworkError::Credential(CredentialError::NotFound),
            NetworkError::Credential(CredentialError::Unavailable),
            NetworkError::Credential(CredentialError::Invalid),
        ] {
            assert_eq!(
                NetworkPlanFailure::from_network_error(&error),
                NetworkPlanFailure::CredentialUnavailable
            );
        }
        for error in [
            NetworkError::ManualNotConfigured,
            NetworkError::InvalidCredentialRef,
            NetworkError::UnsupportedSchema(99),
            NetworkError::InvalidProxyUrl {
                source: hane_network::ProxySource::Manual,
                problem: UrlProblem::UserinfoNotAllowed,
            },
        ] {
            let failure = NetworkPlanFailure::from_network_error(&error);
            assert_eq!(failure, NetworkPlanFailure::InvalidConfiguration);
            assert_eq!(failure.cause(), "network_plan_invalid_configuration");
        }
        assert_eq!(EnsureRuntimeError::from(()), EnsureRuntimeError::Runtime);
    }

    fn shared_for_publish() -> Arc<SharedServiceState> {
        // Match `probe_success_result()` so `mutate()` does not mark it Stale.
        let mut snapshot = AiSnapshot::default();
        snapshot.settings.active_connection = crate::settings::ActiveConnection::ChatGpt;
        snapshot.settings.chatgpt.model_id = Some("model".to_owned());
        Arc::new(SharedServiceState {
            snapshot: Mutex::new(snapshot),
            busy: Mutex::new(None),
            deferred_open_settings: AtomicBool::new(false),
            next_operation_id: AtomicU64::new(1),
            subscribers: Mutex::new(Vec::new()),
            available: Mutex::new(true),
        })
    }

    fn probe_success_result() -> ProbeResult {
        ProbeResult {
            text: "ok".to_owned(),
            connection: crate::settings::ActiveConnection::ChatGpt,
            model: "model".to_owned(),
            settings_generation: 0,
            runtime_generation: 0,
            auth_epoch: 0,
            profile_version: 1,
        }
    }

    /// The network revision is saved after the operation's terminal check but
    /// before publication: a save is only possible through the same gate, so
    /// the final check observes it and the success is not published.
    #[test]
    fn probe_success_is_not_published_when_a_newer_network_revision_is_saved_first() {
        let shared = shared_for_publish();
        let network = NetworkSnapshot::default();
        let guard = network.revision_guard();
        assert!(guard.is_current());
        // The terminal check has passed; now the setting is saved.
        {
            let _gate = network.publish_gate.lock().unwrap();
            network.latest.store(network.revision + 1, Ordering::SeqCst);
        }

        let result = publish_probe_execution(
            &shared,
            OperationId(1),
            &guard,
            ProbeStatus::Succeeded,
            Some(probe_success_result()),
            None,
            true,
        );

        assert_eq!(
            result,
            SafeOperationResult::Failed(ProbeErrorCode::StaleGeneration.stable_code())
        );
        let snapshot = shared.snapshot.lock().unwrap();
        assert_eq!(
            snapshot.probe_status,
            ProbeStatus::Failed(ProbeErrorCode::StaleGeneration)
        );
        assert!(snapshot.probe_result.is_none());
        assert_eq!(
            snapshot.probe_diagnostic.as_ref().map(|d| d.stage),
            Some("turn")
        );
    }

    #[test]
    fn probe_success_is_published_while_the_network_revision_is_current() {
        let shared = shared_for_publish();
        let guard = NetworkSnapshot::default().revision_guard();

        let result = publish_probe_execution(
            &shared,
            OperationId(1),
            &guard,
            ProbeStatus::Succeeded,
            Some(probe_success_result()),
            None,
            true,
        );

        assert_eq!(result, SafeOperationResult::Succeeded);
        let snapshot = shared.snapshot.lock().unwrap();
        assert_eq!(snapshot.probe_status, ProbeStatus::Succeeded);
        assert!(snapshot.probe_result.is_some());
    }

    #[test]
    fn text_transform_body_is_not_replied_when_a_newer_network_revision_is_saved_first() {
        let network = NetworkSnapshot::default();
        let guard = network.revision_guard();
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        {
            let _gate = network.publish_gate.lock().unwrap();
            network.latest.store(network.revision + 1, Ordering::SeqCst);
        }

        let result = publish_text_transform_outcome(
            &reply_tx,
            &guard,
            TextTransformOutcome::Succeeded {
                text: "body".to_owned(),
            },
        );

        assert_eq!(
            result,
            SafeOperationResult::Failed(
                text_transform::TextTransformErrorCode::StaleGeneration.stable_code()
            )
        );
        assert_eq!(
            reply_rx.try_recv().unwrap(),
            TextTransformOutcome::Failed(text_transform::TextTransformErrorCode::StaleGeneration)
        );
        assert!(reply_rx.try_recv().is_err());
    }

    #[test]
    fn text_transform_body_is_replied_while_the_network_revision_is_current() {
        let guard = NetworkSnapshot::default().revision_guard();
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);

        let result = publish_text_transform_outcome(
            &reply_tx,
            &guard,
            TextTransformOutcome::Succeeded {
                text: "body".to_owned(),
            },
        );

        assert_eq!(result, SafeOperationResult::Succeeded);
        assert_eq!(
            reply_rx.try_recv().unwrap(),
            TextTransformOutcome::Succeeded {
                text: "body".to_owned()
            }
        );
    }

    #[test]
    fn network_revision_save_waits_for_an_in_progress_publication() {
        let network = NetworkSnapshot::default();
        let guard = network.revision_guard();
        let latest = network.latest.clone();
        let gate = network.publish_gate.clone();
        // While the publication holds the gate, a save cannot advance `latest`.
        guard.publish_if_current(|current| {
            assert!(current);
            assert!(gate.try_lock().is_err());
            assert_eq!(latest.load(Ordering::SeqCst), network.revision);
        });
        assert!(gate.try_lock().is_ok());
    }

    #[test]
    fn network_plan_is_taken_from_the_commands_snapshot() {
        let mut config = RuntimeConfig::new("unused-runtime-binary", "unused.lock");
        attach_network_plan(&mut config, &NetworkSnapshot::default()).unwrap();
        assert!(config.network.is_some());
    }

    #[test]
    fn preparation_context_uses_the_latest_network_revision() {
        let state = WorkerState {
            runtime: None,
            runtime_events: None,
            owner_guard: None,
            attempt: None,
            early_login_events: VecDeque::new(),
            early_login_bytes: 0,
            deferred_runtime_events: VecDeque::new(),
            runtime_binary: None,
            runtime_binary_error: None,
            network: NetworkSnapshot::default(),
            prep: ConnectionPreparation::default(),
        };
        state.network.latest.store(3, Ordering::Release);

        let context = stage_context(&state, &AiSettings::default());

        assert_eq!(context.network_revision, 3);
    }

    #[test]
    fn not_committed_persistence_can_retry_preparation_but_recovery_cannot() {
        let mut snapshot = AiSnapshot {
            ownership: OwnershipState::Owned,
            persistence: PersistenceState::NotCommitted,
            ..Default::default()
        };
        assert!(preparation_ready(&snapshot));

        snapshot.recovery_required = true;
        assert!(!preparation_ready(&snapshot));
    }

    fn test_handle(snapshot: AiSnapshot) -> AiServiceHandle {
        let (command_tx, _command_rx) = mpsc::sync_channel(1);
        let (cancel_tx, _cancel_rx) = mpsc::sync_channel(1);
        AiServiceHandle {
            command_tx,
            cancel_tx,
            shared: Arc::new(SharedServiceState {
                snapshot: Mutex::new(snapshot),
                busy: Mutex::new(None),
                deferred_open_settings: AtomicBool::new(false),
                next_operation_id: AtomicU64::new(1),
                subscribers: Mutex::new(Vec::new()),
                available: Mutex::new(true),
            }),
        }
    }

    #[test]
    fn subscriber_notifications_coalesce_while_latest_snapshot_is_preserved() {
        let handle = test_handle(AiSnapshot::default());
        let updates = handle.subscribe();
        assert_eq!(updates.try_recv(), Ok(()));

        for _ in 0..SUBSCRIBER_NOTIFICATION_CAPACITY + 4 {
            mutate(&handle.shared, |_| {});
        }

        assert_eq!(
            handle.snapshot().state_version,
            (SUBSCRIBER_NOTIFICATION_CAPACITY + 4) as u64
        );
        assert_eq!(updates.try_recv(), Ok(()));
        assert!(matches!(updates.try_recv(), Err(TryRecvError::Empty)));
    }

    #[test]
    fn early_login_overflow_reset_clears_events_and_byte_count() {
        let mut state = WorkerState {
            runtime: None,
            runtime_events: None,
            owner_guard: None,
            attempt: None,
            early_login_events: VecDeque::from([(1, None, 17)]),
            early_login_bytes: MAX_EARLY_LOGIN_BYTES + 1,
            deferred_runtime_events: VecDeque::new(),
            runtime_binary: None,
            runtime_binary_error: None,
            network: NetworkSnapshot::default(),
            prep: ConnectionPreparation::default(),
        };

        reset_early_login_buffer(&mut state);

        assert!(state.early_login_events.is_empty());
        assert_eq!(state.early_login_bytes, 0);
    }

    #[test]
    fn service_admission_is_bounded_and_cancellation_uses_a_separate_gate() {
        let (command_tx, _command_rx) = mpsc::sync_channel(1);
        let (cancel_tx, _cancel_rx) = mpsc::sync_channel(1);
        let shared = Arc::new(SharedServiceState {
            snapshot: Mutex::new(AiSnapshot::default()),
            busy: Mutex::new(None),
            deferred_open_settings: AtomicBool::new(false),
            next_operation_id: AtomicU64::new(1),
            subscribers: Mutex::new(Vec::new()),
            available: Mutex::new(true),
        });
        let handle = AiServiceHandle {
            command_tx,
            cancel_tx,
            shared,
        };
        let id = handle.try_submit(AiCommand::OpenSettings).unwrap();
        assert_eq!(
            handle.try_submit(AiCommand::RefreshModels),
            Err(AdmissionError::Busy)
        );
        assert_eq!(handle.cancel(id), Err(AdmissionError::WrongOperation));
    }

    #[test]
    fn cancel_during_preparation_save_is_kept_and_stops_later_stages() {
        let (command_tx, _command_rx) = mpsc::sync_channel(1);
        let (cancel_tx, cancel_rx) = mpsc::sync_channel(4);
        let shared = Arc::new(SharedServiceState {
            snapshot: Mutex::new(AiSnapshot::default()),
            busy: Mutex::new(Some((OperationId(1), ServiceBusyReason::Saving))),
            deferred_open_settings: AtomicBool::new(false),
            next_operation_id: AtomicU64::new(2),
            subscribers: Mutex::new(Vec::new()),
            available: Mutex::new(true),
        });
        let handle = AiServiceHandle {
            command_tx,
            cancel_tx,
            shared: shared.clone(),
        };

        // An ordinary save (no preparation stage) is still not cancelable.
        assert_eq!(
            handle.cancel(OperationId(1)),
            Err(AdmissionError::WrongOperation)
        );

        shared.snapshot.lock().unwrap().preparation =
            PreparationStatus::Running(PreparationStage::SavingModel);
        assert_eq!(
            handle.cancel(OperationId(2)),
            Err(AdmissionError::WrongOperation),
            "another operation's id is rejected"
        );
        assert_eq!(handle.cancel(OperationId(1)), Ok(()));

        // The request survives the atomic save and is seen before any later
        // stage (read, apply, probe) starts.
        assert!(preparation_canceled(&cancel_rx, OperationId(1)));
    }

    #[test]
    fn busy_open_settings_is_held_as_one_deferred_preparation_trigger() {
        let (command_tx, _command_rx) = mpsc::sync_channel(1);
        let (cancel_tx, _cancel_rx) = mpsc::sync_channel(1);
        let shared = Arc::new(SharedServiceState {
            snapshot: Mutex::new(AiSnapshot::default()),
            busy: Mutex::new(Some((OperationId(1), ServiceBusyReason::Account))),
            deferred_open_settings: AtomicBool::new(false),
            next_operation_id: AtomicU64::new(2),
            subscribers: Mutex::new(Vec::new()),
            available: Mutex::new(true),
        });
        let handle = AiServiceHandle {
            command_tx,
            cancel_tx,
            shared: shared.clone(),
        };

        assert_eq!(
            handle.try_submit(AiCommand::PrepareConnection),
            Err(AdmissionError::Busy)
        );
        assert!(shared.deferred_open_settings.load(Ordering::Acquire));
    }

    #[test]
    fn preparation_stage_clears_a_re_display_deferred_during_recovery() {
        let shared = Arc::new(SharedServiceState {
            snapshot: Mutex::new(AiSnapshot::default()),
            busy: Mutex::new(Some((OperationId(1), ServiceBusyReason::Recovering))),
            deferred_open_settings: AtomicBool::new(false),
            next_operation_id: AtomicU64::new(2),
            subscribers: Mutex::new(Vec::new()),
            available: Mutex::new(true),
        });
        let (command_tx, _command_rx) = mpsc::sync_channel(1);
        let (cancel_tx, _cancel_rx) = mpsc::sync_channel(1);
        let handle = AiServiceHandle {
            command_tx,
            cancel_tx,
            shared: shared.clone(),
        };

        // OpenSettings arrives while PrepareConnection is still recovering.
        assert_eq!(
            handle.try_submit(AiCommand::OpenSettings),
            Err(AdmissionError::Busy)
        );
        assert!(shared.deferred_open_settings.load(Ordering::Acquire));

        set_preparation_stage(
            &shared,
            OperationId(1),
            PreparationStage::ReadingAccount,
            ServiceBusyReason::Preparing,
        );

        // It joined the preparation: nothing is left to restart it after a cancel.
        assert!(!shared.deferred_open_settings.load(Ordering::Acquire));
    }

    #[test]
    fn isolated_probe_runtime_admits_only_explicit_stop_recovery() {
        let (command_tx, _command_rx) = mpsc::sync_channel(2);
        let (cancel_tx, _cancel_rx) = mpsc::sync_channel(1);
        let snapshot = AiSnapshot {
            probe_status: ProbeStatus::Isolated,
            runtime_isolated: true,
            ..AiSnapshot::default()
        };
        let shared = Arc::new(SharedServiceState {
            snapshot: Mutex::new(snapshot),
            busy: Mutex::new(None),
            deferred_open_settings: AtomicBool::new(false),
            next_operation_id: AtomicU64::new(1),
            subscribers: Mutex::new(Vec::new()),
            available: Mutex::new(true),
        });
        let handle = AiServiceHandle {
            command_tx,
            cancel_tx,
            shared,
        };

        assert_eq!(
            handle.try_submit(AiCommand::Probe),
            Err(AdmissionError::Unavailable)
        );
        assert_eq!(
            handle.try_submit(AiCommand::Logout),
            Err(AdmissionError::Unavailable)
        );
        assert!(handle.try_submit(AiCommand::RetryProbeStop).is_ok());
    }

    #[test]
    fn isolated_runtime_admits_the_existing_open_settings_recovery_entry_point() {
        let (command_tx, _command_rx) = mpsc::sync_channel(2);
        let (cancel_tx, _cancel_rx) = mpsc::sync_channel(1);
        let snapshot = AiSnapshot {
            runtime_isolated: true,
            ownership: OwnershipState::Unavailable,
            ..AiSnapshot::default()
        };
        let shared = Arc::new(SharedServiceState {
            snapshot: Mutex::new(snapshot),
            busy: Mutex::new(None),
            deferred_open_settings: AtomicBool::new(false),
            next_operation_id: AtomicU64::new(1),
            subscribers: Mutex::new(Vec::new()),
            available: Mutex::new(true),
        });
        let handle = AiServiceHandle {
            command_tx,
            cancel_tx,
            shared,
        };

        assert!(handle.try_submit(AiCommand::OpenSettings).is_ok());
    }

    #[test]
    fn isolated_runtime_rejects_text_transform_without_touching_busy_state() {
        let (command_tx, _command_rx) = mpsc::sync_channel(2);
        let (cancel_tx, _cancel_rx) = mpsc::sync_channel(1);
        let snapshot = AiSnapshot {
            runtime_isolated: true,
            ownership: OwnershipState::Unavailable,
            ..AiSnapshot::default()
        };
        let shared = Arc::new(SharedServiceState {
            snapshot: Mutex::new(snapshot),
            busy: Mutex::new(None),
            deferred_open_settings: AtomicBool::new(false),
            next_operation_id: AtomicU64::new(1),
            subscribers: Mutex::new(Vec::new()),
            available: Mutex::new(true),
        });
        let handle = AiServiceHandle {
            command_tx,
            cancel_tx,
            shared,
        };

        assert!(matches!(
            handle.try_submit_text_transform("instruction".to_owned(), "text".to_owned()),
            Err(AdmissionError::Unavailable)
        ));
        assert!(handle.snapshot().busy.is_none());
    }

    #[test]
    fn runtime_resolution_diagnostic_preserves_owned_settings() {
        let data_root = next_isolation_test_root("runtime-resolution-ownership");
        let paths = AiPaths::new(&data_root);
        std::fs::create_dir_all(paths.root()).unwrap();
        let owner_guard = OwnerLock::new(paths.runtime_owner_lock_path())
            .try_acquire()
            .unwrap()
            .expect("the test must own the runtime lock");
        let shared = Arc::new(SharedServiceState {
            snapshot: Mutex::new(AiSnapshot {
                ownership: OwnershipState::Owned,
                ..AiSnapshot::default()
            }),
            busy: Mutex::new(None),
            deferred_open_settings: AtomicBool::new(false),
            next_operation_id: AtomicU64::new(1),
            subscribers: Mutex::new(Vec::new()),
            available: Mutex::new(true),
        });
        let mut state = WorkerState {
            runtime: None,
            runtime_events: None,
            owner_guard: Some(owner_guard),
            attempt: None,
            early_login_events: VecDeque::new(),
            early_login_bytes: 0,
            deferred_runtime_events: VecDeque::new(),
            runtime_binary: None,
            runtime_binary_error: None,
            network: NetworkSnapshot::default(),
            prep: ConnectionPreparation::default(),
        };
        let config = AiServiceConfig {
            app_data_root: data_root.clone(),
            binary_path: PathBuf::new(),
            binary_resolution_error: Some(RuntimeDistributionErrorCode::UnsupportedTarget),
            credential_store: Arc::new(crate::secrets::FakeCredentialStore::new()),
            browser_opener: Arc::new(SystemBrowserOpener),
            shell_env_format: ShellEnvironmentPolicyFormat::Filters,
        };

        assert!(ensure_runtime(
            &config,
            &paths,
            &AiSettings::default(),
            &shared,
            &mut state,
        )
        .is_err());

        let snapshot = shared.snapshot.lock().unwrap();
        assert_eq!(snapshot.ownership, OwnershipState::Owned);
        assert_eq!(
            snapshot.runtime_distribution_error,
            Some(RuntimeDistributionErrorCode::UnsupportedTarget)
        );
        assert!(state.owner_guard.is_some());
        drop(snapshot);
        assert!(settings_actions_allowed(&shared));

        drop(state);
        let _ = std::fs::remove_dir_all(data_root);
    }

    #[test]
    fn runtime_access_denied_maps_to_install_permission_without_changing_generic_failures() {
        assert_eq!(
            map_distribution_code_to_install_code(RuntimeDistributionErrorCode::AccessDenied, None),
            RuntimeInstallErrorCode::PermissionDenied
        );
        assert_eq!(
            map_distribution_code_to_install_code(
                RuntimeDistributionErrorCode::InvalidExecutable,
                None
            ),
            RuntimeInstallErrorCode::VerificationFailed
        );
    }

    #[test]
    fn missing_runtime_preserves_owned_settings_without_a_distribution_diagnostic() {
        let data_root = next_isolation_test_root("missing-runtime-ownership");
        let paths = AiPaths::new(&data_root);
        std::fs::create_dir_all(paths.root()).unwrap();
        let owner_guard = OwnerLock::new(paths.runtime_owner_lock_path())
            .try_acquire()
            .unwrap()
            .expect("the test must own the runtime lock");
        let shared = Arc::new(SharedServiceState {
            snapshot: Mutex::new(AiSnapshot {
                ownership: OwnershipState::Owned,
                ..AiSnapshot::default()
            }),
            busy: Mutex::new(None),
            deferred_open_settings: AtomicBool::new(false),
            next_operation_id: AtomicU64::new(1),
            subscribers: Mutex::new(Vec::new()),
            available: Mutex::new(true),
        });
        let mut state = WorkerState {
            runtime: None,
            runtime_events: None,
            owner_guard: Some(owner_guard),
            attempt: None,
            early_login_events: VecDeque::new(),
            early_login_bytes: 0,
            deferred_runtime_events: VecDeque::new(),
            runtime_binary: None,
            runtime_binary_error: None,
            network: NetworkSnapshot::default(),
            prep: ConnectionPreparation::default(),
        };
        let config = AiServiceConfig {
            app_data_root: data_root.clone(),
            binary_path: PathBuf::new(),
            binary_resolution_error: None,
            credential_store: Arc::new(crate::secrets::FakeCredentialStore::new()),
            browser_opener: Arc::new(SystemBrowserOpener),
            shell_env_format: ShellEnvironmentPolicyFormat::Filters,
        };

        assert!(ensure_runtime(
            &config,
            &paths,
            &AiSettings::default(),
            &shared,
            &mut state,
        )
        .is_err());

        let snapshot = shared.snapshot.lock().unwrap();
        assert_eq!(snapshot.ownership, OwnershipState::Owned);
        assert_eq!(snapshot.runtime_distribution_error, None);
        assert_eq!(snapshot.runtime_install, RuntimeInstallState::NotInstalled);
        assert!(state.owner_guard.is_some());

        drop(snapshot);
        assert!(settings_actions_allowed(&shared));

        let (command_tx, command_rx) = mpsc::sync_channel(1);
        let (cancel_tx, _cancel_rx) = mpsc::sync_channel(1);
        let handle = AiServiceHandle {
            command_tx,
            cancel_tx,
            shared: shared.clone(),
        };
        assert!(handle.try_submit(AiCommand::InstallRuntime).is_ok());
        assert!(matches!(
            command_rx.try_recv().unwrap().command,
            WorkerCommand::Action(AiCommand::InstallRuntime)
        ));

        drop(state);
        let _ = std::fs::remove_dir_all(data_root);
    }

    fn next_isolation_test_root(label: &str) -> PathBuf {
        static NEXT_TEST_ROOT: AtomicU64 = AtomicU64::new(0);
        std::env::temp_dir().join(format!(
            "hane-ai-{label}-{}-{}",
            std::process::id(),
            NEXT_TEST_ROOT.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[test]
    fn retry_probe_stop_reacquires_owner_lock_after_confirmed_stop() {
        let data_root = next_isolation_test_root("retry-probe-stop");
        let paths = AiPaths::new(&data_root);
        // Either operation may have left its own retained workspace behind;
        // a confirmed stop must clean up both.
        let probe_workspace = paths.create_probe_workspace().unwrap();
        let text_transform_workspace = paths.create_text_transform_workspace().unwrap();
        let (events_tx, _events_rx) = mpsc::sync_channel(1);
        let runtime = AiRuntime::spawn(
            RuntimeConfig::new("unused-runtime-binary", paths.runtime_owner_lock_path()),
            Arc::new(RejectAllServerRequests),
            events_tx,
        );
        let mut state = WorkerState {
            runtime: Some(runtime),
            runtime_events: None,
            owner_guard: None,
            attempt: None,
            early_login_events: VecDeque::new(),
            early_login_bytes: 0,
            deferred_runtime_events: VecDeque::new(),
            runtime_binary: None,
            runtime_binary_error: None,
            network: NetworkSnapshot::default(),
            prep: ConnectionPreparation::default(),
        };
        let shared = Arc::new(SharedServiceState {
            snapshot: Mutex::new(AiSnapshot {
                probe_status: ProbeStatus::Isolated,
                runtime_isolated: true,
                ..AiSnapshot::default()
            }),
            busy: Mutex::new(None),
            deferred_open_settings: AtomicBool::new(false),
            next_operation_id: AtomicU64::new(1),
            subscribers: Mutex::new(Vec::new()),
            available: Mutex::new(true),
        });

        retry_probe_stop(OperationId(1), &paths, &shared, &mut state);

        let snapshot = shared.snapshot.lock().unwrap();
        assert_eq!(snapshot.probe_status, ProbeStatus::NotRun);
        assert_eq!(snapshot.ownership, OwnershipState::Owned);
        assert!(!snapshot.runtime_isolated);
        assert_eq!(
            snapshot.last_result,
            Some((OperationId(1), SafeOperationResult::Succeeded))
        );
        assert_eq!(
            state.owner_guard.as_ref().map(OwnerLockGuard::path),
            Some(paths.runtime_owner_lock_path().as_path())
        );
        assert!(!probe_workspace.exists());
        assert!(!text_transform_workspace.exists());
        drop(snapshot);
        drop(state);
        let _ = std::fs::remove_dir_all(data_root);
    }

    #[test]
    fn confirmed_stop_recovery_never_overwrites_an_unrelated_prior_probe_result() {
        // Simulates isolation triggered by a text-transform turn: the
        // runtime is isolated, but `probe_status` holds an earlier,
        // unrelated successful Probe result that must survive recovery.
        let data_root = next_isolation_test_root("retry-text-transform-isolation");
        let paths = AiPaths::new(&data_root);
        let (events_tx, _events_rx) = mpsc::sync_channel(1);
        let runtime = AiRuntime::spawn(
            RuntimeConfig::new("unused-runtime-binary", paths.runtime_owner_lock_path()),
            Arc::new(RejectAllServerRequests),
            events_tx,
        );
        let mut state = WorkerState {
            runtime: Some(runtime),
            runtime_events: None,
            owner_guard: None,
            attempt: None,
            early_login_events: VecDeque::new(),
            early_login_bytes: 0,
            deferred_runtime_events: VecDeque::new(),
            runtime_binary: None,
            runtime_binary_error: None,
            network: NetworkSnapshot::default(),
            prep: ConnectionPreparation::default(),
        };
        let shared = Arc::new(SharedServiceState {
            snapshot: Mutex::new(AiSnapshot {
                probe_status: ProbeStatus::Succeeded,
                runtime_isolated: true,
                ..AiSnapshot::default()
            }),
            busy: Mutex::new(None),
            deferred_open_settings: AtomicBool::new(false),
            next_operation_id: AtomicU64::new(1),
            subscribers: Mutex::new(Vec::new()),
            available: Mutex::new(true),
        });

        let recovered = attempt_isolation_recovery(&mut state, &paths, &shared);

        assert!(recovered);
        let snapshot = shared.snapshot.lock().unwrap();
        assert_eq!(
            snapshot.probe_status,
            ProbeStatus::Succeeded,
            "a text-transform-triggered isolation must never touch an unrelated probe_status"
        );
        assert!(!snapshot.runtime_isolated);
        assert_eq!(snapshot.ownership, OwnershipState::Owned);
        drop(snapshot);
        drop(state);
        let _ = std::fs::remove_dir_all(data_root);
    }

    #[test]
    fn unconfirmed_stop_preserves_isolation_and_the_retained_workspace() {
        let data_root = next_isolation_test_root("retry-unconfirmed-stop");
        let paths = AiPaths::new(&data_root);
        let text_transform_workspace = paths.create_text_transform_workspace().unwrap();
        // No runtime instance at all: the worker cannot confirm any stop,
        // which must be treated the same as an unconfirmed child exit.
        let mut state = WorkerState {
            runtime: None,
            runtime_events: None,
            owner_guard: None,
            attempt: None,
            early_login_events: VecDeque::new(),
            early_login_bytes: 0,
            deferred_runtime_events: VecDeque::new(),
            runtime_binary: None,
            runtime_binary_error: None,
            network: NetworkSnapshot::default(),
            prep: ConnectionPreparation::default(),
        };
        let shared = Arc::new(SharedServiceState {
            snapshot: Mutex::new(AiSnapshot {
                runtime_isolated: true,
                ownership: OwnershipState::Unavailable,
                ..AiSnapshot::default()
            }),
            busy: Mutex::new(None),
            deferred_open_settings: AtomicBool::new(false),
            next_operation_id: AtomicU64::new(1),
            subscribers: Mutex::new(Vec::new()),
            available: Mutex::new(true),
        });

        let recovered = attempt_isolation_recovery(&mut state, &paths, &shared);

        assert!(!recovered);
        let snapshot = shared.snapshot.lock().unwrap();
        assert!(snapshot.runtime_isolated);
        assert_eq!(snapshot.ownership, OwnershipState::Unavailable);
        drop(snapshot);
        drop(state);
        assert!(
            text_transform_workspace.exists(),
            "an unconfirmed stop must not clean up the retained workspace"
        );
        let _ = std::fs::remove_dir_all(data_root);
    }

    #[test]
    fn login_notifications_require_matching_attempt_and_both_generations() {
        let attempt = LoginAttempt {
            id: OperationId(7),
            login_id: "login-7".to_string(),
            runtime_generation: 3,
            settings_generation: 11,
            deadline: Instant::now() + Duration::from_secs(5),
        };
        let matching = serde_json::json!({"loginId":"login-7", "success":true});
        assert!(login_notification_matches_attempt(
            &attempt,
            3,
            11,
            Some(&matching)
        ));
        assert!(!login_notification_matches_attempt(
            &attempt,
            4,
            11,
            Some(&matching)
        ));
        assert!(!login_notification_matches_attempt(
            &attempt,
            3,
            12,
            Some(&matching)
        ));
        assert!(!login_notification_matches_attempt(
            &attempt,
            3,
            11,
            Some(&serde_json::json!({"loginId":"older-login", "success":true}))
        ));
    }

    #[test]
    fn cancellation_result_reconciles_account_before_using_cancel_status() {
        let not_found = Ok(CancelStatus::NotFound);
        let signed_in = Ok(AccountState::SignedIn {
            email: None,
            plan_type: "plus".to_string(),
        });
        assert_eq!(
            cancel_terminal_result(&not_found, &signed_in, &SafeOperationResult::Canceled),
            SafeOperationResult::Succeeded,
            "account/read wins when login completes during cancel"
        );

        let signed_out = Ok(AccountState::SignedOut);
        assert_eq!(
            cancel_terminal_result(&not_found, &signed_out, &SafeOperationResult::Canceled),
            SafeOperationResult::Canceled
        );
        assert_eq!(
            cancel_terminal_result(&not_found, &signed_out, &SafeOperationResult::TimedOut),
            SafeOperationResult::TimedOut
        );
        assert_eq!(
            cancel_terminal_result(&Err(()), &signed_out, &SafeOperationResult::Canceled),
            SafeOperationResult::Failed("login_unknown")
        );
        assert_eq!(
            cancel_terminal_result(
                &not_found,
                &Ok(AccountState::Unknown),
                &SafeOperationResult::Canceled
            ),
            SafeOperationResult::Failed("account_unknown")
        );
    }
}
