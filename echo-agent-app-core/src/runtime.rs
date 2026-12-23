//! Agent runtime bootstrap and application-service composition shared by every
//! EKO interaction surface.
//!
//! This module consolidates the common agent initialization logic that was
//! previously duplicated in `main.rs` (TUI/CLI/channel) and `desktop.rs` (GUI).
//!
//! # Usage
//!
//! ```rust,ignore
//! use echo_agent_app_core::runtime::AgentRuntime;
//!
//! let mcp_config_path = echo_agent_app_core::mcp_config_runtime::resolve_mcp_config_path(
//!     None,
//!     &app_config,
//! );
//! let runtime = AgentRuntime::bootstrap(&app_config, params, mcp_config_path).await?;
//! ```

use std::path::PathBuf;
use std::sync::Arc;

use futures::FutureExt;

use crate::agent_handle::AgentHandle;
use crate::config::EkoConfig;
use crate::evolution::ReviewIntegration;
use crate::hitl::HitlDispatcher;
use crate::infra::{self, AgentCreateParams};
use crate::state::AppState;
use echo_agent::evolution::ReviewConfig;
use echo_agent::intent::{
    KeywordClassifier, LlmIntentClassifier, SkillDescription, TriggerSupervisor,
};

/// Why the application lifecycle owner was asked to settle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApplicationLifecycleReason {
    Shutdown,
    BootstrapRollback,
}

impl std::fmt::Display for ApplicationLifecycleReason {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Shutdown => formatter.write_str("shutdown"),
            Self::BootstrapRollback => formatter.write_str("bootstrap rollback"),
        }
    }
}

/// One failed owner in an otherwise best-effort lifecycle drain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApplicationLifecycleFailure {
    pub owner: String,
    pub error: String,
}

/// Typed aggregate returned by every EKO root (GUI, TUI, CLI/JSONL, channel).
/// A primary surface/bootstrap error is kept separate from teardown failures so
/// launchers never mistake a failed application for a successful cleanup.
#[derive(Clone)]
pub struct ApplicationLifecycleReceipt {
    pub reason: ApplicationLifecycleReason,
    pub primary_error: Option<String>,
    pub failures: Vec<ApplicationLifecycleFailure>,
    // Rust ownership only; public diagnostic fields and wire shapes are unchanged.
    pub(crate) continuation: Option<Arc<ApplicationLifecycleRetention>>,
    // Set only by the original owner's final publication. Absence of a
    // continuation alone cannot prove that physical settlement happened.
    physically_final: bool,
}

impl std::fmt::Debug for ApplicationLifecycleReceipt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApplicationLifecycleReceipt")
            .field("reason", &self.reason)
            .field("primary_error", &self.primary_error)
            .field("failures", &self.failures)
            .finish()
    }
}
impl PartialEq for ApplicationLifecycleReceipt {
    fn eq(&self, other: &Self) -> bool {
        self.reason == other.reason
            && self.primary_error == other.primary_error
            && self.failures == other.failures
    }
}
impl Eq for ApplicationLifecycleReceipt {}

impl ApplicationLifecycleReceipt {
    pub(crate) fn new(
        reason: ApplicationLifecycleReason,
        primary_error: Option<anyhow::Error>,
    ) -> Self {
        Self {
            reason,
            primary_error: primary_error.map(|error| error.to_string()),
            failures: Vec::new(),
            continuation: None,
            physically_final: false,
        }
    }

    pub(crate) fn record(&mut self, owner: impl Into<String>, error: impl std::fmt::Display) {
        self.failures.push(ApplicationLifecycleFailure {
            owner: owner.into(),
            error: error.to_string(),
        });
    }

    pub fn is_clean(&self) -> bool {
        self.continuation.is_none() && self.primary_error.is_none() && self.failures.is_empty()
    }

    /// Keep the EKO host runtime alive until the same original owner publishes
    /// physical finality. This does not retry cleanup or manufacture progress;
    /// bounded `ApplicationLifecycleSettlement::wait` remains unchanged.
    pub async fn wait_final(mut self) -> Self {
        if self.physically_final {
            return self;
        }
        let Some(retention) = self.continuation.as_ref() else {
            self.record_retained(
                "application lifecycle",
                "physical final receipt unavailable; original continuation is missing",
            );
            return self;
        };
        let publications = retention.publications.subscribe();
        self.wait_final_publications(publications).await
    }

    async fn wait_final_publications(
        mut self,
        mut publications: tokio::sync::watch::Receiver<Option<LifecyclePublication>>,
    ) -> Self {
        loop {
            let publication = publications.borrow().clone();
            if let Some(publication) = publication
                && publication.final_receipt
            {
                let mut final_receipt = publication.receipt;
                // The desktop can attach its launch/exit error to an earlier
                // observation. A later physical receipt must not erase it.
                if self.primary_error.is_some() {
                    final_receipt.primary_error = self.primary_error.take();
                }
                for failure in self.failures {
                    final_receipt.record_retained(failure.owner, failure.error);
                }
                final_receipt.continuation = None;
                final_receipt.physically_final = true;
                return final_receipt;
            }
            if publications.changed().await.is_err() {
                self.record_retained(
                    "application lifecycle",
                    "final observation closed without physical settlement evidence",
                );
                return self;
            }
        }
    }

    pub(crate) fn record_retained(
        &mut self,
        owner: impl Into<String>,
        error: impl std::fmt::Display,
    ) {
        let failure = ApplicationLifecycleFailure {
            owner: owner.into(),
            error: error.to_string(),
        };
        // Re-observing the same retained owner does not append the same
        // diagnostic forever. Original normal-phase failure ordering is kept.
        if !self.failures.contains(&failure) {
            self.failures.push(failure);
        }
    }

    pub fn into_result(self) -> Result<(), ApplicationLifecycleError> {
        if self.is_clean() {
            Ok(())
        } else {
            Err(ApplicationLifecycleError { receipt: self })
        }
    }

    pub fn into_error(self) -> ApplicationLifecycleError {
        ApplicationLifecycleError { receipt: self }
    }
}

pub(crate) fn record_analysis_cleanup_outcomes(
    receipt: &mut ApplicationLifecycleReceipt,
    outcomes: Vec<crate::product_data_io::AnalysisCancelReceipt>,
) {
    for outcome in outcomes {
        match outcome {
            crate::product_data_io::AnalysisCancelReceipt::Joined { .. } => {}
            crate::product_data_io::AnalysisCancelReceipt::CleanupTimedOut {
                receipt: run,
                timeout_seconds,
            } => receipt.record(
                format!("analysis run {}", run.owner_id),
                format!("cleanup timed out after {timeout_seconds} seconds"),
            ),
            crate::product_data_io::AnalysisCancelReceipt::CleanupFailed {
                receipt: run,
                error,
            } => receipt.record(format!("analysis run {}", run.owner_id), error),
        }
    }
}

impl std::fmt::Display for ApplicationLifecycleReceipt {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "application {}", self.reason)?;
        if let Some(error) = self.primary_error.as_deref() {
            write!(formatter, " failed: {error}")?;
        }
        for failure in &self.failures {
            write!(formatter, "; {}: {}", failure.owner, failure.error)?;
        }
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{receipt}")]
pub struct ApplicationLifecycleError {
    pub receipt: ApplicationLifecycleReceipt,
}

pub(crate) struct ApplicationBackgroundTask {
    pub(crate) name: String,
    pub(crate) handle: tokio::task::JoinHandle<()>,
}

pub(crate) type ApplicationLifecycleBegin = Box<dyn FnOnce() -> Result<(), String> + Send>;
pub(crate) type ApplicationLifecycleJoin =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), String>> + Send + 'static>>;

pub(crate) struct ApplicationExternalOwner {
    pub(crate) name: String,
    pub(crate) begin: Option<ApplicationLifecycleBegin>,
    pub(crate) join: ApplicationLifecycleJoin,
    pub(crate) join_panicked: bool,
}

#[derive(Clone)]
struct LifecyclePublication {
    receipt: ApplicationLifecycleReceipt,
    final_receipt: bool,
}

#[derive(Default)]
struct LifecycleContinuationState {
    owner: Option<(ApplicationLifecycleOwner, ApplicationLifecycleReceipt)>,
    polling: bool,
    revision: u64,
}

/// Private resource projection of the original application-generation owner.
/// Child registries hold Weak links only; no cached publication owns this root.
pub(crate) struct ApplicationLifecycleRetention {
    state: std::sync::Mutex<LifecycleContinuationState>,
    publications: tokio::sync::watch::Sender<Option<LifecyclePublication>>,
    driver_resources:
        std::sync::Mutex<Vec<Arc<crate::tasks::task_runtime::store::RunDriverResources>>>,
    claimed: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    before_no_runtime_publication: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl ApplicationLifecycleRetention {
    #[cfg(test)]
    pub(crate) fn resource_scope_for_test() -> Arc<Self> {
        Self::new()
    }

    fn new() -> Arc<Self> {
        Arc::new(Self {
            state: std::sync::Mutex::new(LifecycleContinuationState::default()),
            publications: tokio::sync::watch::channel(None).0,
            driver_resources: std::sync::Mutex::new(Vec::new()),
            claimed: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            before_no_runtime_publication: std::sync::Mutex::new(None),
        })
    }

    pub(crate) fn retain_driver(
        &self,
        resources: Arc<crate::tasks::task_runtime::store::RunDriverResources>,
    ) {
        let mut owned = self
            .driver_resources
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        owned.retain(|current| !current.is_released());
        owned.push(resources);
    }

    pub(crate) fn release_driver(
        self: &Arc<Self>,
        resources: &Arc<crate::tasks::task_runtime::store::RunDriverResources>,
    ) {
        self.driver_resources
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|current| !Arc::ptr_eq(current, resources));
        self.note_progress();
    }

    pub(crate) fn note_progress(self: &Arc<Self>) {
        {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            state.revision = state.revision.saturating_add(1);
        }
        self.kick();
    }

    fn kick(self: &Arc<Self>) {
        let (owner, receipt, revision) = {
            let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
            if state.polling {
                return;
            }
            let Some((owner, receipt)) = state.owner.take() else {
                return;
            };
            state.polling = true;
            (owner, receipt, state.revision)
        };
        let runtime = match tokio::runtime::Handle::try_current() {
            Ok(runtime) => runtime,
            Err(error) => {
                let mut observation = receipt.clone();
                observation.record(
                    "application lifecycle",
                    format!("settlement requires a Tokio runtime: {error}"),
                );
                let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                state.owner = Some((owner, receipt));
                drop(state);
                #[cfg(test)]
                {
                    let hook = self
                        .before_no_runtime_publication
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .take();
                    if let Some(hook) = hook {
                        hook();
                    }
                }
                self.publications.send_replace(Some(LifecyclePublication {
                    receipt: observation,
                    final_receipt: false,
                }));
                // Publication is inside the same single-flight claim even
                // when this caller has no Tokio runtime.
                let retry = {
                    let mut state = self.state.lock().unwrap_or_else(|error| error.into_inner());
                    state.polling = false;
                    state.revision != revision
                };
                if retry {
                    self.kick();
                }
                return;
            }
        };
        let root = self.clone();
        let poll: futures::future::BoxFuture<'static, ()> = Box::pin(async move {
            // Borrow the original Owner across cleanup. Unwinding a foreign
            // future must not consume/drop all the other retained resources.
            let mut owner = owner;
            let mut fallback = receipt.clone();
            let (retained, mut receipt) =
                match std::panic::AssertUnwindSafe(owner.join_owned(receipt))
                    .catch_unwind()
                    .await
                {
                    Ok(result) => result,
                    Err(_) => {
                        owner.cleanup_panicked = true;
                        fallback.record_retained(
                            "application lifecycle",
                            "original cleanup panicked; ownership remains unknown and retained",
                        );
                        (true, fallback)
                    }
                };
            receipt.continuation = None;
            let final_receipt = !retained;
            receipt.physically_final = final_receipt;
            {
                let mut state = root.state.lock().unwrap_or_else(|error| error.into_inner());
                if retained {
                    state.owner = Some((owner, receipt.clone()));
                }
                // Keep the single-flight claim until publication. Otherwise a
                // new progress callback could publish final, then be overwritten
                // by this older retained observation.
            }
            root.publications.send_replace(Some(LifecyclePublication {
                receipt,
                final_receipt,
            }));
            let retry = {
                let mut state = root.state.lock().unwrap_or_else(|error| error.into_inner());
                state.polling = false;
                !final_receipt && state.revision != revision
            };
            // One AgentRuntime is one application generation. Keep its owner
            // admission sealed; repeated observers use this same publication,
            // never a new generation on a channel still held by old observers.
            if retry {
                root.kick();
            }
        });
        runtime.spawn(poll);
    }
}

#[derive(Clone)]
pub struct ApplicationLifecycleSettlement {
    result: tokio::sync::watch::Receiver<Option<LifecyclePublication>>,
    fallback: ApplicationLifecycleReceipt,
    retention: Arc<ApplicationLifecycleRetention>,
}

impl ApplicationLifecycleSettlement {
    pub async fn wait(mut self) -> ApplicationLifecycleReceipt {
        if self.result.borrow().is_some() {
            self.retention.note_progress();
        } else {
            self.retention.kick();
        }
        loop {
            if let Some(publication) = self.result.borrow().clone() {
                let mut receipt = publication.receipt;
                if !publication.final_receipt {
                    receipt.continuation = Some(self.retention.clone());
                }
                return receipt;
            }
            if self.result.changed().await.is_err() {
                let mut fallback = self.fallback;
                fallback.record(
                    "application lifecycle",
                    "settlement owner ended before publishing its receipt",
                );
                fallback.continuation = Some(self.retention);
                return fallback;
            }
        }
    }
}

/// One-shot EKO process lifecycle owner.
///
/// The owner is deliberately application-side: it composes existing subsystem
/// shutdown APIs but does not replace their internal authority. Shutdown has a
/// strict two-phase boundary: first close admission/broadcast cancellation,
/// then await every accepted owner and aggregate all failures.
pub struct ApplicationLifecycleOwner {
    retention: std::sync::Weak<ApplicationLifecycleRetention>,
    // Present only before start_join transfers the strong root to the real
    // producer/Settlement; always None while this Owner is stored in root.
    initial_retention: Option<Arc<ApplicationLifecycleRetention>>,
    pub(crate) normal_drained: bool,
    pub(crate) begin_receipt: Option<ApplicationLifecycleReceipt>,
    pub(crate) primary_closed: bool,
    pub(crate) cleanup_panicked: bool,
    pub(crate) root_cancel: tokio_util::sync::CancellationToken,
    pub(crate) app_state: Option<Arc<AppState>>,
    pub(crate) primary_agent: Option<AgentHandle>,
    pub(crate) pool: Option<Arc<crate::agent_pool::AgentPool>>,
    pub(crate) task_runtime_store: Option<Arc<crate::tasks::task_runtime::TaskRuntimeStore>>,
    pub(crate) command_cell_runtime:
        Option<Arc<crate::tasks::task_runtime::command_cells::CommandCellRuntimeService>>,
    pub(crate) review_integration: Option<Arc<ReviewIntegration>>,
    pub(crate) plugin_runtime: Option<Arc<crate::plugin_runtime::PluginRuntimeService>>,
    pub(crate) config_watcher: Option<Arc<crate::config_watcher::ConfigWatcherHandle>>,
    pub(crate) mcp_config_runtime: Option<Arc<crate::mcp_config_runtime::McpConfigRuntime>>,
    pub(crate) product_data_io: Option<crate::product_data_io::ProductDataIoService>,
    pub(crate) subagent_projection:
        Option<Arc<crate::subagent_event_projection::SubagentEnvelopeProjectionService>>,
    pub(crate) background_tasks: Vec<ApplicationBackgroundTask>,
    pub(crate) external_owners: Vec<ApplicationExternalOwner>,
    #[cfg(feature = "channels")]
    pub(crate) channel_runtime: Option<Arc<crate::channel_runtime::ChannelRuntime>>,
    #[cfg(test)]
    pub(crate) specialist_teardown_started: Option<tokio::sync::oneshot::Sender<()>>,
    pub(crate) shutdown_begun: bool,
    armed: bool,
    // The original lifecycle owner retains admission while any accepted work
    // remains unknown, including caller cancellation and bootstrap rollback.
    business_authorities: Vec<crate::state::business_authority::BusinessRuntimeAuthority>,
}

impl ApplicationLifecycleOwner {
    pub fn new(root_cancel: tokio_util::sync::CancellationToken) -> Self {
        let retention = ApplicationLifecycleRetention::new();
        retention
            .claimed
            .store(true, std::sync::atomic::Ordering::Release);
        Self::with_retention(root_cancel, retention)
    }

    fn with_retention(
        root_cancel: tokio_util::sync::CancellationToken,
        retention: Arc<ApplicationLifecycleRetention>,
    ) -> Self {
        Self {
            business_authorities: Vec::new(),
            retention: Arc::downgrade(&retention),
            initial_retention: Some(retention),
            normal_drained: false,
            begin_receipt: None,
            primary_closed: false,
            cleanup_panicked: false,
            root_cancel,
            app_state: None,
            primary_agent: None,
            pool: None,
            task_runtime_store: None,
            command_cell_runtime: None,
            review_integration: None,
            plugin_runtime: None,
            config_watcher: None,
            mcp_config_runtime: None,
            product_data_io: None,
            subagent_projection: None,
            background_tasks: Vec::new(),
            external_owners: Vec::new(),
            #[cfg(feature = "channels")]
            channel_runtime: None,
            #[cfg(test)]
            specialist_teardown_started: None,
            shutdown_begun: false,
            armed: true,
        }
    }

    fn bind_app_state_components(&self, state: &AppState) {
        if let Some(root) = self.retention.upgrade() {
            state.workspace.runtimes.bind_lifecycle_retention(&root);
            state
                .session
                .foreground_turns
                .bind_lifecycle_retention(&root);
            state.session.analysis_runs.bind_lifecycle_retention(&root);
        }
    }

    pub fn bind_app_state(&mut self, state: Arc<AppState>) {
        self.bind_app_state_components(&state);
        self.app_state = Some(state);
    }

    #[cfg(feature = "channels")]
    pub fn bind_channel_runtime(&mut self, channels: Arc<crate::channel_runtime::ChannelRuntime>) {
        if let Some(root) = self.retention.upgrade() {
            channels.bind_lifecycle_retention(&root);
        }
        let admission = channels.clone();
        // Phase one only. Physical settlement stays in the original explicit
        // slot below; generic external Err must not discard this channel owner.
        self.track_external_owner(
            "IM channel admission",
            move || admission.begin_shutdown(),
            async { Ok(()) },
        );
        self.channel_runtime = Some(channels);
    }

    fn bind_business_authorities(
        &mut self,
        authorities: &[crate::state::business_authority::BusinessRuntimeAuthority],
    ) {
        self.business_authorities
            .extend(authorities.iter().cloned());
    }

    pub fn bind_primary_agent(&mut self, agent: AgentHandle) {
        self.primary_agent = Some(agent);
    }

    pub fn bind_pool(&mut self, pool: Arc<crate::agent_pool::AgentPool>) {
        if let Some(root) = self.retention.upgrade() {
            pool.bind_lifecycle_retention(&root);
        }
        self.pool = Some(pool);
    }

    pub fn bind_task_runtime(&mut self, store: Arc<crate::tasks::task_runtime::TaskRuntimeStore>) {
        if let Some(root) = self.retention.upgrade() {
            store.bind_lifecycle_retention(&root);
        }
        self.task_runtime_store = Some(store);
    }

    pub fn bind_command_cell_runtime(
        &mut self,
        runtime: Arc<crate::tasks::task_runtime::command_cells::CommandCellRuntimeService>,
    ) {
        self.command_cell_runtime = Some(runtime);
    }

    pub fn bind_review_integration(&mut self, integration: Arc<ReviewIntegration>) {
        self.review_integration = Some(integration);
    }

    pub fn bind_plugin_runtime(
        &mut self,
        runtime: Arc<crate::plugin_runtime::PluginRuntimeService>,
    ) {
        self.plugin_runtime = Some(runtime);
    }

    pub fn bind_config_watcher(
        &mut self,
        watcher: Arc<crate::config_watcher::ConfigWatcherHandle>,
    ) {
        self.config_watcher = Some(watcher);
    }

    pub fn bind_mcp_config_runtime(
        &mut self,
        runtime: Arc<crate::mcp_config_runtime::McpConfigRuntime>,
    ) {
        self.mcp_config_runtime = Some(runtime);
    }

    pub fn bind_product_data_io(
        &mut self,
        product_data_io: crate::product_data_io::ProductDataIoService,
    ) {
        if let Some(root) = self.retention.upgrade() {
            product_data_io.bind_lifecycle_retention(&root);
        }
        self.product_data_io = Some(product_data_io);
    }

    pub fn bind_subagent_projection(
        &mut self,
        service: Arc<crate::subagent_event_projection::SubagentEnvelopeProjectionService>,
    ) {
        self.subagent_projection = Some(service);
    }

    #[cfg(test)]
    fn install_specialist_teardown_probe(&mut self, started: tokio::sync::oneshot::Sender<()>) {
        self.specialist_teardown_started = Some(started);
    }

    pub fn track_background_task(
        &mut self,
        name: impl Into<String>,
        handle: tokio::task::JoinHandle<()>,
    ) {
        self.background_tasks.push(ApplicationBackgroundTask {
            name: name.into(),
            handle,
        });
    }

    /// Register a surface-specific owner without moving its policy into
    /// app-core. The synchronous callback participates in phase-one admission
    /// close; its join future participates in the typed phase-two receipt.
    pub fn track_external_owner<Begin, Join>(
        &mut self,
        name: impl Into<String>,
        begin: Begin,
        join: Join,
    ) where
        Begin: FnOnce() -> Result<(), String> + Send + 'static,
        Join: std::future::Future<Output = Result<(), String>> + Send + 'static,
    {
        self.external_owners.push(ApplicationExternalOwner {
            name: name.into(),
            begin: Some(Box::new(begin)),
            join: Box::pin(join),
            join_panicked: false,
        });
    }

    /// Disarm a bootstrap rollback owner after all fallible construction has
    /// committed. Normal process shutdown is owned by a fresh root-bound owner.
    pub fn disarm(mut self) {
        self.armed = false;
    }

    /// Synchronously close every application-level admission path and broadcast
    /// cancellation. No task is awaited in this phase.
    ///
    /// 06d：顺序与主体在 `state::shutdown`；这里一行委派，签名/语义不变。
    pub fn begin_shutdown(
        &mut self,
        reason: ApplicationLifecycleReason,
        primary_error: Option<anyhow::Error>,
    ) -> ApplicationLifecycleReceipt {
        crate::state::shutdown::begin_application_shutdown(self, reason, primary_error)
    }

    /// Start the state-owned settlement task. The task owns every resource and
    /// publishes through a shared receiver, so dropping one caller's wait future
    /// cannot abandon shutdown or its typed receipt.
    pub fn start_join(
        mut self,
        mut receipt: ApplicationLifecycleReceipt,
    ) -> ApplicationLifecycleSettlement {
        self.armed = false;
        let retention = self
            .initial_retention
            .take()
            .or_else(|| self.retention.upgrade())
            .unwrap_or_else(ApplicationLifecycleRetention::new);
        self.retention = Arc::downgrade(&retention);
        receipt.continuation = None;
        let fallback = receipt.clone();
        let result = retention.publications.subscribe();
        retention.publications.send_replace(None);
        {
            let mut state = retention
                .state
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            state.owner = Some((self, receipt));
        }
        retention.kick();
        ApplicationLifecycleSettlement {
            result,
            fallback,
            retention,
        }
    }

    /// Await all work accepted before [`Self::begin_shutdown`]. Earlier failures
    /// never suppress later joins; all of them are appended to one typed receipt.
    pub async fn join(self, receipt: ApplicationLifecycleReceipt) -> ApplicationLifecycleReceipt {
        self.start_join(receipt).wait().await
    }

    /// 06d：阶段二顺序与主体在 `state::shutdown`；签名/语义不变。
    async fn join_owned(
        &mut self,
        receipt: ApplicationLifecycleReceipt,
    ) -> (bool, ApplicationLifecycleReceipt) {
        crate::state::shutdown::join_application_lifecycle(self, receipt).await
    }

    pub async fn settle(
        mut self,
        reason: ApplicationLifecycleReason,
        primary_error: Option<anyhow::Error>,
    ) -> ApplicationLifecycleReceipt {
        let receipt = self.begin_shutdown(reason, primary_error);
        self.join(receipt).await
    }
}

impl Drop for ApplicationLifecycleOwner {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // Armed owners still hold their initial root. A cancelled bootstrap or
        // owning surface future must hand the ORIGINAL value into real cleanup,
        // not abort tasks and then mistake Drop for physical completion.
        let root = self
            .initial_retention
            .clone()
            .or_else(|| self.retention.upgrade());
        let Some(root) = root else {
            self.root_cancel.cancel();
            return;
        };
        let mut empty = Self::with_retention(self.root_cancel.clone(), root);
        empty.armed = false;
        let mut original = std::mem::replace(self, empty);
        original.armed = false;
        let receipt = if original.shutdown_begun {
            original.begin_receipt.take().unwrap_or_else(|| {
                ApplicationLifecycleReceipt::new(ApplicationLifecycleReason::Shutdown, None)
            })
        } else {
            original.begin_shutdown(ApplicationLifecycleReason::Shutdown, None)
        };
        let _settlement = original.start_join(receipt);
    }
}

/// Shared agent runtime context.
///
/// Created once at application startup and lives for the entire process lifetime.
pub struct AgentRuntime {
    lifecycle_retention: Arc<ApplicationLifecycleRetention>,
    pub agent_handle: AgentHandle,
    pub model_consumers: crate::infra::AgentModelConsumers,
    pub hitl_dispatcher: Arc<HitlDispatcher>,
    pub app_config: EkoConfig,
    /// Exact model generation selected for this process. This may differ from
    /// the durable default when startup used `--model`.
    pub active_runtime_model: Option<crate::model_config::ModelRuntimeConfig>,
    /// Non-persistent session view used when creating future pooled agents.
    /// A CLI/TUI `--model` selector updates this view without changing the
    /// durable application default consumed by configuration mutations.
    pub session_app_config: EkoConfig,
    pub keyword_classifier: KeywordClassifier,
    /// Shared `RuntimeStateStore` produced during bootstrap. Surfaced on the
    /// runtime so `init_pool` (and any future product paths) can inject the
    /// same instance into pooled agents — bypasses the previous `extract_from`
    /// path which only saw a `None` value because the primary agent never had
    /// a state store wired in.
    pub state_store: Option<Arc<dyn echo_agent::state::RuntimeStateStore>>,
    /// Memory review integration for staleness scoring, conflict detection,
    /// and garbage collection. Created in bootstrap when a `Store` is available.
    /// Used by `/memory-review` command and session-end review hooks.
    pub review_integration: Option<Arc<ReviewIntegration>>,
    /// Static EKO prompt-module budget report captured at agent build time.
    pub prompt_assembly: crate::project::prompt::PromptAssembly,
    /// Process-level shared plugin runtime used by every interaction surface.
    pub plugin_runtime: Arc<crate::plugin_runtime::PluginRuntimeService>,
    /// Canonical durable user MCP configuration shared with application state.
    pub mcp_config_runtime: Arc<crate::mcp_config_runtime::McpConfigRuntime>,
    pub extension_control: Arc<crate::extension_control::ExtensionControlService>,
    pub command_cell_runtime:
        Arc<crate::tasks::task_runtime::command_cells::CommandCellRuntimeService>,
    /// Single application-generation owner for blocking product-data work.
    pub product_data_io: crate::product_data_io::ProductDataIoService,
    /// Current linked project root used for repository `AGENTS.md` and
    /// project-local `.echo/skills/` discovery. This is separate from EKO's
    /// workspace data root.
    pub project_root: Option<std::path::PathBuf>,
    /// Bootstrap接纳时捕获的原执行身份；cwd和项目切换不重选该值。
    pub(crate) execution_scope: crate::workspace::WorkspaceExecutionScope,
    // Close normal stores before releasing the process producer owner.
    business_authorities: Vec<crate::state::business_authority::BusinessRuntimeAuthority>,
}

/// Canonical EKO application composition shared by every interaction surface.
///
/// This is deliberately application-side: it wires framework/runtime primitives
/// to EKO product policy, while each surface retains only its input/output and
/// bridge lifetime. The lifecycle owner is kept private so a surface cannot
/// accidentally bypass the shared shutdown order.
pub struct ApplicationServices {
    pub app_state: Arc<AppState>,
    #[cfg(feature = "channels")]
    pub channel_runtime: Arc<crate::channel_runtime::ChannelRuntime>,
    pub pool: Arc<crate::agent_pool::AgentPool>,
    pub subagent_projection:
        Arc<crate::subagent_event_projection::SubagentEnvelopeProjectionService>,
    lifecycle: Option<ApplicationLifecycleOwner>,
    lifecycle_retention: Arc<ApplicationLifecycleRetention>,
}

impl Drop for ApplicationServices {
    fn drop(&mut self) {
        // Owner::drop transfers its original fields/receipt into real cleanup.
        // This also covers an owning join/settle future dropped before poll.
        if let Some(owner) = self.lifecycle.take() {
            drop(owner);
        }
    }
}

impl ApplicationServices {
    /// Compose one complete EKO application generation around an Agent runtime.
    ///
    /// `explicit_config` is the same user-selected config path used for loading.
    /// Resolving both the watcher source and immutable save target here prevents
    /// workspace changes from redirecting later configuration mutations.
    pub async fn compose(
        runtime: &AgentRuntime,
        explicit_config: Option<&str>,
        conversation_store: Option<Arc<dyn echo_agent::memory::ConversationStore>>,
        initial_pool_permission: echo_agent::tools::permission::PermissionMode,
    ) -> anyhow::Result<Self> {
        let root_cancel = tokio_util::sync::CancellationToken::new();
        let mut lifecycle = runtime.lifecycle_owner(root_cancel.clone())?;
        if runtime.execution_scope.workspace_id() != "global" {
            return Err(rollback_composition(
                lifecycle,
                anyhow::anyhow!(
                    "Echo application compose requires a global primary; workspace '{}' must execute through its registered workspace host",
                    runtime.execution_scope.workspace_id(),
                ),
            )
            .await);
        }
        let conversation_store = match conversation_store {
            Some(store) => Some(store),
            None => {
                runtime
                    .agent_handle
                    .read(|agent| agent.conversation_store().clone())
                    .await
            }
        };
        infra::inject_conversation_store(&runtime.agent_handle, &conversation_store);

        let webhook_emitter = Arc::new(crate::webhook::WebhookEmitter::from_config(
            &runtime.app_config,
        ));
        let config_path = crate::config_watcher::resolve_config_path(explicit_config);
        let config_save_path = crate::config_watcher::resolve_config_save_path(explicit_config);
        let config_workspace_root = runtime
            .agent_handle
            .read(|agent| agent.working_dir())
            .await
            .unwrap_or_else(|| PathBuf::from("."));
        let config_watcher = Arc::new(crate::config_watcher::spawn_config_watcher(
            config_path,
            runtime.agent_handle.clone(),
            config_workspace_root,
            Some(runtime.plugin_runtime.clone()),
            runtime.extension_control.clone(),
            Some(webhook_emitter.clone()),
            root_cancel.clone(),
        ));
        lifecycle.bind_config_watcher(config_watcher.clone());

        let mut state = match AppState::from_shared(
            runtime.agent_handle.clone(),
            Some(runtime.model_consumers.clone()),
            runtime.hitl_dispatcher.clone(),
            conversation_store,
            runtime.state_store.clone(),
            runtime.app_config.clone(),
            runtime.mcp_config_runtime.clone(),
            runtime.product_data_io.clone(),
        ) {
            Ok(state) => state,
            Err(error) => return Err(rollback_composition(lifecycle, error).await),
        };
        // 应用入口只消费bootstrap捕获的global根；项目目标与数据库保持各自原绑定。
        state.workspace.global_execution_root = runtime.execution_scope.root().to_path_buf();
        // Cold workspace boot recovery may admit an original driver before
        // compose returns. Its stores must inherit this same root first; the
        // final AppState Arc below only transfers strong ownership.
        lifecycle.bind_app_state_components(&state);
        if let Some(active_model) = runtime.active_runtime_model.as_ref() {
            state = state.with_active_model_id(active_model.id.clone());
        }
        state = state
            .with_config_path(config_save_path)
            .with_review_integration(runtime.review_integration.clone())
            .with_prompt_assembly(runtime.prompt_assembly.clone())
            .with_plugin_runtime(Some(runtime.plugin_runtime.clone()))
            .with_extension_control(runtime.extension_control.clone())
            .with_config_watcher(Some(config_watcher));
        state = match state.with_command_cell_runtime(runtime.command_cell_runtime.clone()) {
            Ok(state) => state,
            Err(error) => return Err(rollback_composition(lifecycle, error).await),
        };
        state.webhook.emitter = webhook_emitter;

        match state
            .conversations()
            .recover_committed_conversation_deletions()
            .await
        {
            Ok(receipts) if !receipts.is_empty() => tracing::info!(
                count = receipts.len(),
                "Recovered committed conversation deletion finalizers"
            ),
            Ok(_) => {}
            Err(error) => tracing::warn!(
                %error,
                "Some committed conversation deletion finalizers remain pending"
            ),
        }

        let task_runtime = match state.tasks.runtime.clone() {
            Some(store) => store,
            None => {
                return Err(rollback_composition(
                    lifecycle,
                    anyhow::anyhow!("application TaskRuntime store is unavailable"),
                )
                .await);
            }
        };
        lifecycle.bind_task_runtime(task_runtime.clone());
        crate::tasks::task_runtime::register_run_tools_on_agent(
            &runtime.agent_handle,
            task_runtime.clone(),
        )
        .await;

        // The shared observer preserves background/UI notifications. Execution
        // admission and durable results do not depend on this subscription.
        let subagent_projector = Arc::new(
            crate::subagent_event_projection::SubagentEnvelopeProjector::new(
                runtime.model_consumers.subagent_event_bus(),
                Some(task_runtime.clone()),
                state.workspace.runtimes.clone(),
                state.session.foreground_turns.clone(),
                state.storage.chat_events.clone(),
                state.storage.tool_executions.clone(),
            ),
        );
        let subagent_projection =
            crate::subagent_event_projection::SubagentEnvelopeProjectionService::start(
                subagent_projector,
            );
        lifecycle.bind_subagent_projection(subagent_projection.clone());

        let pool = match runtime
            .init_pool(
                crate::agent_pool::PoolConfig::default(),
                Some(task_runtime.clone()),
            )
            .await
        {
            Ok(pool) => pool,
            Err(error) => {
                lifecycle.bind_app_state(Arc::new(state));
                return Err(rollback_composition(lifecycle, error).await);
            }
        };
        lifecycle.bind_pool(pool.clone());
        // Apply the surface's initial pool policy before boot recovery can
        // resume a TaskRun. LH6 deliberately bypasses prompts; product surfaces
        // start in Default and may publish later user changes.
        pool.apply_permission_mode(initial_pool_permission).await;
        // This setter also installs the workspace-aware execution-target
        // resolver. Direct field assignment leaves headless TaskRuns unable to
        // resolve cold or switched workspace targets.
        state.set_pool(pool.clone());

        if let Err(error) = state.start_scheduler_and_task_service().await {
            lifecycle.bind_app_state(Arc::new(state));
            return Err(rollback_composition(lifecycle, anyhow::Error::new(error)).await);
        }
        if let Some(scheduler) = state.scheduler.runner.as_ref()
            && let Err(error) = runtime
                .plugin_runtime
                .bind_scheduler(scheduler.clone())
                .await
        {
            tracing::warn!(%error, "failed to bind plugin monitors to application scheduler");
        }

        let app_state = Arc::new(state);
        lifecycle.bind_app_state(app_state.clone());

        // 06d：先安装启动能力并发布弱引用，最后才 `cron_runtime.bind` 开门。
        // 早到的 cron 回调在 `CronRuntimeBinding::resolve` 里等待这个门；门后
        // 第一次真实调用必须已经能看到六项调度工具、十项控制工具以及
        // channel/weixin 的原始 owner，而不是靠随后的补装。
        if let Err(error) = app_state.register_scheduler_tools().await {
            return Err(rollback_composition(lifecycle, anyhow::anyhow!(error)).await);
        }
        // Publish the original channel binding before recovery awaits: an
        // admitted cron callback may already hold its workspace generation.
        #[cfg(feature = "channels")]
        let channel_runtime = {
            let channels = Arc::new(crate::channel_runtime::ChannelRuntime::new(&app_state));
            lifecycle.bind_channel_runtime(channels.clone());
            if let Err(error) = app_state
                .scheduler
                .weixin_notifications
                .bind(&app_state, &channels)
            {
                return Err(rollback_composition(lifecycle, anyhow::anyhow!(error)).await);
            }
            channels
        };
        let control_tools =
            crate::state::agent_control::install_agent_control_tools_for_app(&app_state).await;
        if !control_tools.is_installed() {
            return Err(rollback_composition(
                lifecycle,
                anyhow::anyhow!(
                    "agent control tools were not installed before opening the scheduler gate: {:?}",
                    control_tools.global
                ),
            )
            .await);
        }
        // 06d：能力安装与弱引用发布全部完成之后才开放 cron 门。
        if let Err(error) = app_state.scheduler.cron_runtime.bind(&app_state) {
            return Err(rollback_composition(lifecycle, anyhow::anyhow!(error)).await);
        }
        if let Err(error) = app_state
            .agent_delivery()
            .recover_pending_conversation_handoffs()
            .await
        {
            return Err(rollback_composition(lifecycle, anyhow::anyhow!(error)).await);
        }
        match app_state
            .extension_control
            .reconcile_enabled_skills_on_load(&app_state)
            .await
        {
            Ok(receipt)
                if receipt.status == crate::extension_control::SkillSettlementStatus::Settled =>
            {
                tracing::info!("Extension Skill runtimes settled during application startup");
            }
            Ok(receipt) => tracing::warn!(
                status = ?receipt.status,
                "Extension Skill runtime reconciliation is degraded after application startup"
            ),
            Err(error) => tracing::warn!(
                %error,
                "Extension Skill policy reconciliation remains pending"
            ),
        }
        if let Err(error) = app_state.agent_delivery().recover_agent_deliveries().await {
            tracing::warn!(%error, "failed to resume durable Agent deliveries during startup");
        }

        let health_task = infra::spawn_mcp_health_check(app_state.clone(), root_cancel.clone());
        lifecycle.track_background_task("MCP health check", health_task);
        if let Some(review_integration) = app_state.review_integration.clone() {
            let dreaming_task = infra::spawn_dreaming_task(review_integration, root_cancel);
            lifecycle.track_background_task("Dreaming", dreaming_task);
        }

        Ok(Self {
            app_state,
            #[cfg(feature = "channels")]
            channel_runtime,
            pool,
            subagent_projection,
            lifecycle: Some(lifecycle),
            lifecycle_retention: runtime.lifecycle_retention.clone(),
        })
    }

    /// Add a surface-only bridge to the canonical application settlement.
    pub fn track_external_owner<Begin, Join>(
        &mut self,
        name: impl Into<String>,
        begin: Begin,
        join: Join,
    ) -> anyhow::Result<()>
    where
        Begin: FnOnce() -> Result<(), String> + Send + 'static,
        Join: std::future::Future<Output = Result<(), String>> + Send + 'static,
    {
        let lifecycle = self
            .lifecycle
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("application lifecycle owner is unavailable"))?;
        lifecycle.track_external_owner(name, begin, join);
        Ok(())
    }

    pub fn begin_shutdown(
        &mut self,
        reason: ApplicationLifecycleReason,
        primary_error: Option<anyhow::Error>,
    ) -> anyhow::Result<ApplicationLifecycleReceipt> {
        let lifecycle = self
            .lifecycle
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("application lifecycle owner is unavailable"))?;
        Ok(lifecycle.begin_shutdown(reason, primary_error))
    }

    pub async fn join(
        mut self,
        mut receipt: ApplicationLifecycleReceipt,
    ) -> ApplicationLifecycleReceipt {
        let _original_root = self.lifecycle_retention.clone();
        match self.lifecycle.take() {
            Some(lifecycle) => lifecycle.join(receipt).await,
            None => {
                receipt.record("application lifecycle", "settlement owner is unavailable");
                receipt
            }
        }
    }

    pub async fn settle(
        mut self,
        reason: ApplicationLifecycleReason,
        primary_error: Option<anyhow::Error>,
    ) -> ApplicationLifecycleReceipt {
        let _original_root = self.lifecycle_retention.clone();
        match self.lifecycle.take() {
            Some(lifecycle) => lifecycle.settle(reason, primary_error).await,
            None => {
                let mut receipt = ApplicationLifecycleReceipt::new(reason, primary_error);
                receipt.record("application lifecycle", "settlement owner is unavailable");
                receipt
            }
        }
    }
}

async fn rollback_composition(
    lifecycle: ApplicationLifecycleOwner,
    error: anyhow::Error,
) -> anyhow::Error {
    let receipt = lifecycle
        .settle(ApplicationLifecycleReason::BootstrapRollback, Some(error))
        .await;
    anyhow::Error::new(receipt.into_error())
}

impl AgentRuntime {
    /// Establish the process root owner immediately after bootstrap commits.
    /// Later construction binds TaskRuntime, AgentPool, AppState and surface
    /// owners progressively; any intermediate failure can therefore rollback
    /// every resource already accepted by the process.
    pub fn lifecycle_owner(
        &self,
        root_cancel: tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<ApplicationLifecycleOwner> {
        if self
            .lifecycle_retention
            .claimed
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_err()
        {
            let mut receipt = self
                .lifecycle_retention
                .publications
                .borrow()
                .as_ref()
                .map(|publication| publication.receipt.clone())
                .unwrap_or_else(|| {
                    ApplicationLifecycleReceipt::new(ApplicationLifecycleReason::Shutdown, None)
                });
            receipt.record("application generation", "lifecycle owner was already established; observe its original settlement instead of admitting another owner");
            receipt.continuation = Some(self.lifecycle_retention.clone());
            return Err(anyhow::Error::new(receipt.into_error()));
        }
        let mut owner = ApplicationLifecycleOwner::with_retention(
            root_cancel,
            self.lifecycle_retention.clone(),
        );
        owner.bind_business_authorities(&self.business_authorities);
        owner.bind_primary_agent(self.agent_handle.clone());
        owner.bind_plugin_runtime(self.plugin_runtime.clone());
        owner.bind_mcp_config_runtime(self.mcp_config_runtime.clone());
        owner.bind_product_data_io(self.product_data_io.clone());
        owner.bind_command_cell_runtime(self.command_cell_runtime.clone());
        if let Some(integration) = self.review_integration.as_ref() {
            owner.bind_review_integration(integration.clone());
        }
        Ok(owner)
    }

    /// Bootstrap the agent runtime.
    ///
    /// This is the single source of truth for agent initialization. Both TUI and
    /// GUI entry points call this method instead of duplicating the setup logic.
    ///
    /// # Steps performed
    /// 1. Create `ReactAgent` via `infra::create_agent`
    /// 2. Load MCP configuration
    /// 3. Configure auto-compression
    /// 4. Wrap in `AgentHandle`
    /// 5. Wire HITL dispatcher
    /// 6. Load user hooks
    /// 7. Create hook bridges (task + subagent lifecycle)
    /// 8. Initialize unified memory
    /// 9. Load plugins (skills / hooks / MCP)
    /// 11. Fire startup hook
    pub async fn bootstrap(
        app_config: &EkoConfig,
        mut params: AgentCreateParams,
        mcp_config_path: PathBuf,
    ) -> anyhow::Result<Self> {
        let execution_scope = match params.execution_scope.clone() {
            Some(scope) => scope,
            None => {
                crate::workspace::WorkspaceExecutionScope::global(std::env::current_dir().map_err(
                    |error| anyhow::anyhow!("capture startup execution scope cwd: {error}"),
                )?)
            }
        };
        params.execution_scope = Some(execution_scope.clone());
        // Acquire the global and exact review-root producer owners before any
        // Review/tool/chat recovery. Ordinary SQLite readers and backups keep
        // their shared lifetime lease and do not acquire this runtime lease.
        let global_database =
            crate::state::sqlite::open_global_database_in(crate::data_root::user_data_dir())?;
        let mut business_authorities = vec![
            crate::state::business_authority::BusinessRuntimeAuthority::acquire_for_startup(
                &global_database,
                &crate::state::business_schema::business_scope_id(&global_database),
            )?,
        ];
        let review_database =
            infra::agent_business_database(&params).map_err(anyhow::Error::msg)?;
        if !review_database.same_owner(&global_database) {
            business_authorities.push(
                crate::state::business_authority::BusinessRuntimeAuthority::acquire_for_startup(
                    &review_database,
                    &crate::state::business_schema::business_scope_id(&review_database),
                )?,
            );
        }
        let review_echo_agent_dir = review_database
            .path()
            .parent()
            .filter(|root| root.is_absolute())
            .map(std::path::Path::to_path_buf)
            .unwrap_or_else(crate::data_root::user_data_dir);
        let review_workspace = bootstrap_review_workspace(&review_echo_agent_dir)?;
        if params.conversation_store.is_none() {
            params.conversation_store = Some(crate::state::sqlite::conversation_store(
                review_database.clone(),
            )?);
        }
        drop(global_database);
        let project_root = crate::project::context::resolve_project_root(
            params.project.as_deref(),
            params.working_dir.as_deref(),
        );
        let product_data_io = params.product_data_io.clone().unwrap_or_default();
        params.product_data_io = Some(product_data_io.clone());
        // ── 0a. Runtime state store (must be ready before agent is built so that
        //       conversation_id + state_store land on the AgentConfig together;
        //       otherwise `save_runtime_checkpoint` silently no-ops). ──
        let state_store = match params.state_store.clone() {
            Some(store) => Some(store),
            None => Some(crate::state::sqlite::runtime_state_store(
                review_database.clone(),
            )?),
        };
        params.state_store = state_store.clone();

        // Default conversation_id for the *primary* agent. Both
        // `save_runtime_checkpoint` and `save_transcript_projection` early-return
        // when `conversation_id` is None. Use a fresh id per primary session to
        // avoid merging independent TUI/CLI runs into a shared "primary" row.
        if params.conversation_id.is_none() {
            params.conversation_id = Some(infra::default_primary_conversation_id());
        }

        // ── 0b. Resolve and parse the canonical MCP source before starting
        // background resources. A malformed existing file aborts bootstrap so
        // it cannot later be overwritten by an empty in-memory snapshot.
        let mcp_config_snapshot = crate::mcp_config_runtime::load_mcp_config_snapshot(
            &mcp_config_path,
        )
        .map_err(|error| {
            anyhow::anyhow!(
                "canonical MCP config {} cannot be loaded: {error}",
                mcp_config_path.display()
            )
        })?;
        let mcp_config_runtime = Arc::new(crate::mcp_config_runtime::McpConfigRuntime::new(
            mcp_config_path.clone(),
            mcp_config_snapshot.clone(),
        ));
        let extension_control =
            Arc::new(crate::extension_control::ExtensionControlService::default());

        let command_cell_runtime_injected = params.command_cell_runtime.is_some();
        let mut bootstrap_lifecycle =
            ApplicationLifecycleOwner::new(tokio_util::sync::CancellationToken::new());
        bootstrap_lifecycle.bind_business_authorities(&business_authorities);
        bootstrap_lifecycle.bind_product_data_io(product_data_io.clone());
        bootstrap_lifecycle.bind_mcp_config_runtime(mcp_config_runtime.clone());

        // ── 1. Create Agent ──
        let created = match infra::create_agent_with_diagnostics(&params, app_config).await {
            Ok(created) => created,
            Err(error) => {
                let receipt = bootstrap_lifecycle
                    .settle(
                        ApplicationLifecycleReason::BootstrapRollback,
                        Some(anyhow::anyhow!(error.to_string())),
                    )
                    .await;
                return Err(anyhow::Error::new(receipt.into_error()));
            }
        };
        let mut agent = created.agent;
        let prompt_assembly = created.prompt_assembly;
        let model_consumers = created.model_consumers;
        let active_runtime_model = created.runtime_model;
        let command_cell_runtime = created.command_cell_runtime;
        let session_app_config = match active_runtime_model.as_ref() {
            Some(runtime) => {
                match crate::model_config::session_config_for_runtime(app_config, runtime) {
                    Ok(config) => config,
                    Err(error) => {
                        bootstrap_lifecycle.bind_primary_agent(AgentHandle::new(agent));
                        if !command_cell_runtime_injected {
                            bootstrap_lifecycle
                                .bind_command_cell_runtime(command_cell_runtime.clone());
                        }
                        let receipt = bootstrap_lifecycle
                            .settle(
                                ApplicationLifecycleReason::BootstrapRollback,
                                Some(anyhow::Error::msg(error)),
                            )
                            .await;
                        return Err(anyhow::Error::new(receipt.into_error()));
                    }
                }
            }
            None => app_config.clone(),
        };

        // ── 2. Connect the same snapshot exposed to application state. ──
        tracing::info!(path = %mcp_config_path.display(), "Canonical MCP config selected");
        match agent.load_mcp_config(mcp_config_snapshot).await {
            Ok(clients) => tracing::info!(count = clients.len(), "MCP user servers connected"),
            Err(error) => tracing::warn!(%error, "MCP user config connection failed"),
        }

        // ── 3. Auto-compression ──
        if app_config.has_compressor() {
            app_config.apply_compressor(&agent).await;
            tracing::info!("Auto context compression configured");
        }

        let agent_handle = AgentHandle::new(agent);
        bootstrap_lifecycle.bind_primary_agent(agent_handle.clone());
        if !command_cell_runtime_injected {
            bootstrap_lifecycle.bind_command_cell_runtime(command_cell_runtime.clone());
        }
        if let Some(conversation_id) = params.conversation_id.as_deref() {
            command_cell_runtime.bind_agent(
                execution_scope.workspace_id(),
                conversation_id,
                &agent_handle,
            );
        }
        if let Err(error) =
            crate::skills_hub::load_project_skills(&agent_handle, project_root.as_deref()).await
        {
            tracing::warn!(%error, "Failed to load project-local skills");
        }

        // Shared ApplicationServices composition registers task tools once
        // AppState exposes the canonical TaskRuntimeStore. Pool initialization
        // receives the same store. This early primary-agent build has no store
        // yet; remaining legacy callers retain their existing post-hoc hook
        // while GUI, IM and cron converge on shared application composition.
        // Chat 可用 agent_tool 做单个临时子任务;Auto/Task 的委派统一进入正式 TaskRuntime。
        // ── 4. HITL dispatcher ──
        let hitl_dispatcher = {
            let dispatcher = Arc::new(HitlDispatcher::new());
            let permissions = agent_handle
                .write(|agent| {
                    agent.set_human_loop_provider(dispatcher.clone());
                    agent.build_permission_service();
                    agent.permission_service().cloned()
                })
                .await
                .ok_or_else(|| anyhow::anyhow!("primary permission service is unavailable"))
                .and_then(|service| {
                    model_consumers
                        .bind_default_subagent_permissions(service)
                        .map_err(anyhow::Error::from)
                });
            if let Err(error) = permissions {
                return Err(rollback_composition(bootstrap_lifecycle, error).await);
            }
            tracing::info!(
                "HITL dispatcher + PermissionService wired to agent; surfaces register transports"
            );
            dispatcher
        };
        // ── 6. User hooks ──
        // Single merged load: eko.yaml inline + ~/.echo/hooks.yaml +
        // .echo/hooks.yaml are merged into one HooksDefinition by
        // HookConfigLoader (P0-1), then registered once. The previous code
        // loaded inline and file sources separately, each calling
        // clear_user_hooks(), so the second load wiped the first — a silent
        // bug where eko.yaml inline hooks disappeared whenever any
        // hooks.yaml file existed.
        let hook_project_root = agent_handle.read(|agent| agent.working_dir()).await;
        if let Err(error) =
            infra::load_user_hooks(&agent_handle, app_config, hook_project_root.as_deref()).await
        {
            let receipt = bootstrap_lifecycle
                .settle(
                    ApplicationLifecycleReason::BootstrapRollback,
                    Some(anyhow::Error::msg(error)),
                )
                .await;
            return Err(anyhow::Error::new(receipt.into_error()));
        }

        // ── 8b. Review integration — create when Store is available so
        //       /memory-review and session-end hooks can access it. ──
        let review_store = agent_handle.read(|agent| agent.store().cloned()).await;
        let scope = crate::state::business_schema::business_scope_id(&review_database);
        let review_evolution =
            match crate::evolution::sqlite_ops::EvolutionStore::new(review_database, scope) {
                Ok(store) => Arc::new(store),
                Err(error) => return Err(rollback_composition(bootstrap_lifecycle, error).await),
            };
        let review_integration = review_store.map(|store| {
            let integration = match review_workspace.as_ref() {
                Some(workspace) => ReviewIntegration::new_scoped_with_project_root(
                    ReviewConfig::default(),
                    review_echo_agent_dir.clone(),
                    store,
                    workspace.id.to_string(),
                    workspace.opaque_product_data_generation(),
                    workspace.project_root.clone(),
                ),
                None => ReviewIntegration::new_with_project_root(
                    ReviewConfig::default(),
                    review_echo_agent_dir.clone(),
                    store,
                    project_root.clone(),
                ),
            };
            let integration = integration.with_evolution_store(review_evolution.clone());
            Arc::new(integration)
        });
        if review_integration.is_some() {
            tracing::info!("ReviewIntegration created for session");
        }
        if let Some(review_integration) = &review_integration {
            bootstrap_lifecycle.bind_review_integration(review_integration.clone());
            review_integration.bind_rule_projection_primary_for_project(
                agent_handle.clone(),
                project_root.clone(),
            );
            let projector = crate::turn_context::EkoContextProjector::new(
                crate::tasks::task_runtime::compact_context::task_runtime_projection_registry(),
                crate::turn_context::turn_prompt_context_registry(),
            )
            .with_command_cell_watches(command_cell_runtime.clone(), execution_scope.clone())
            .with_hot_memory_source(review_integration.hot_memory_projection_source());
            agent_handle
                .read(|agent| agent.set_pre_model_context_projector(Some(Arc::new(projector))))
                .await;
            if let Err(error) = review_integration.initialize_rule_promotions().await {
                let receipt = bootstrap_lifecycle
                    .settle(
                        ApplicationLifecycleReason::BootstrapRollback,
                        Some(error.into()),
                    )
                    .await;
                return Err(anyhow::Error::new(receipt.into_error()));
            }
            let evolution_observer = crate::evolution::evolution_hook_observer(&agent_handle).await;
            review_integration.set_evolution_observer(evolution_observer);
            let memory_generation = match review_integration.lease_generation() {
                Ok(generation) => generation,
                Err(error) => {
                    let receipt = bootstrap_lifecycle
                        .settle(
                            ApplicationLifecycleReason::BootstrapRollback,
                            Some(anyhow::anyhow!(
                                "Failed to reserve memory generation: {error}"
                            )),
                        )
                        .await;
                    return Err(anyhow::Error::new(receipt.into_error()));
                }
            };
            let layer_manager = match memory_generation.layer_manager() {
                Ok(layer_manager) => layer_manager,
                Err(error) => {
                    let receipt = bootstrap_lifecycle
                        .settle(
                            ApplicationLifecycleReason::BootstrapRollback,
                            Some(anyhow::anyhow!(
                                "Failed to initialize memory layer: {error}"
                            )),
                        )
                        .await;
                    return Err(anyhow::Error::new(receipt.into_error()));
                }
            };
            let recovered_reviews = match memory_generation.recover_background_reviews().await {
                Ok(receipts) => receipts,
                Err(error) => {
                    let receipt = bootstrap_lifecycle
                        .settle(
                            ApplicationLifecycleReason::BootstrapRollback,
                            Some(anyhow::anyhow!(
                                "Failed to recover Background Review: {error}"
                            )),
                        )
                        .await;
                    return Err(anyhow::Error::new(receipt.into_error()));
                }
            };
            for receipt in recovered_reviews {
                tracing::warn!(
                    operation_id = %receipt.operation_id,
                    run_id = %receipt.identity.run_id,
                    result = ?receipt.result,
                    "recovered unfinished Background Review"
                );
            }
            let trigger_sink = review_integration.clone();
            let skill_policy = review_integration.clone();
            let skill_authority = match memory_generation.skill_mutation_authority() {
                Ok(authority) => authority,
                Err(error) => {
                    let receipt = bootstrap_lifecycle
                        .settle(
                            ApplicationLifecycleReason::BootstrapRollback,
                            Some(anyhow::anyhow!(
                                "Failed to initialize Skill authority: {error}"
                            )),
                        )
                        .await;
                    return Err(anyhow::Error::new(receipt.into_error()));
                }
            };
            agent_handle
                .write_async(|a| {
                    Box::pin(async move {
                        a.install_memory_layer_manager(layer_manager)?;
                        a.set_memory_trigger_sink(Some(trigger_sink));
                        a.set_skill_load_policy(Some(skill_policy));
                        a.set_skill_mutation_authority(Some(skill_authority));
                        let _ = a.reconcile_skill_load_policy().await;
                        Ok::<(), echo_agent::error::ReactError>(())
                    })
                })
                .await
                .map_err(|error| anyhow::anyhow!("Failed to install memory layer: {error}"))?;
            let projection = memory_generation.settle_hot_memory_projection().await;
            if projection.status == crate::evolution::MemoryProjectionSettlementStatus::Degraded {
                let error = projection
                    .error
                    .unwrap_or_else(|| "initial hot-memory projection did not settle".to_string());
                let receipt = bootstrap_lifecycle
                    .settle(
                        ApplicationLifecycleReason::BootstrapRollback,
                        Some(anyhow::anyhow!(error)),
                    )
                    .await;
                return Err(anyhow::Error::new(receipt.into_error()));
            }
            tracing::info!("Layered memory, evidence sink, and skill policy installed");
        }

        let plugin_project_root = agent_handle
            .read(|agent| agent.working_dir())
            .await
            .unwrap_or_else(crate::data_root::user_data_dir);

        // ── 10. Plugins ──
        // Discovery, initial wiring, and later live mutations all go through
        // one runtime owner. This avoids bootstrap/reload double registration.
        // A failed initial generation hands back the cleanup obligations it could
        // not settle; the failed runtime is gone, so they are parked with the
        // process-level retry owner that the next bootstrap for this project
        // adopts and retries.
        let plugin_runtime = match crate::plugin_runtime::PluginRuntimeService::new_owned(
            agent_handle.clone(),
            plugin_project_root,
            mcp_config_runtime.ownership(),
        )
        .await
        {
            Ok(runtime) => runtime,
            Err(failure) => {
                let (error, cleanup_receipts) = failure.into_parts();
                // A failed initial plugin generation can leave cleanup
                // obligations behind — most importantly exact MCP name
                // ownership tokens. They must never be reduced to text: parking
                // them keeps a live owner that retries the exact obligations on
                // the next bootstrap instead of stranding names forever.
                for (index, description) in cleanup_receipts.describe().iter().enumerate() {
                    tracing::error!(
                        receipt = index.saturating_add(1),
                        total = cleanup_receipts.len(),
                        cleanup = %description,
                        "plugin runtime bootstrap parked an unsettled cleanup receipt"
                    );
                }
                let descriptions = cleanup_receipts.park();
                let error = if descriptions.is_empty() {
                    error
                } else {
                    error.context(format!(
                        "plugin runtime bootstrap retained {} cleanup receipt(s) in the process retry ledger: {}",
                        descriptions.len(),
                        descriptions.join("; ")
                    ))
                };
                let mut receipt = bootstrap_lifecycle
                    .settle(ApplicationLifecycleReason::BootstrapRollback, Some(error))
                    .await;
                for (index, description) in descriptions.iter().enumerate() {
                    receipt.record(
                        format!(
                            "plugin cleanup receipt {}/{}",
                            index.saturating_add(1),
                            descriptions.len()
                        ),
                        description,
                    );
                }
                return Err(anyhow::Error::new(receipt.into_error()));
            }
        };
        bootstrap_lifecycle.bind_plugin_runtime(plugin_runtime.clone());

        // ── 11. File-backed research library ──
        // Product consumers use the same original global scope as their
        // invocation receipts; execution cwd and project selection stay separate.
        let auto_ingest_identity =
            crate::workspace::WorkspaceIoIdentity::global(execution_scope.root().to_path_buf());
        let research_workspace_identity = auto_ingest_identity.clone();
        let research_product_data_io = product_data_io.clone();
        agent_handle
            .write(move |agent| {
                crate::research_connectors::install_auto_ingest_tools(
                    agent,
                    auto_ingest_identity,
                    research_product_data_io.clone(),
                );
                agent.add_tool(Box::new(crate::research_tool::ResearchLibraryTool::new(
                    research_product_data_io,
                    research_workspace_identity,
                )));
            })
            .await;

        // ── 12. Startup hook ──
        infra::fire_startup_hook(&agent_handle).await;

        // Intent routing is a projection of the live skill catalog. Dynamic
        // plugin publications reuse this exact builder for primary and pool.
        let keyword_classifier = agent_handle.write(configure_intent_router).await;

        let lifecycle_retention = bootstrap_lifecycle
            .retention
            .upgrade()
            .unwrap_or_else(ApplicationLifecycleRetention::new);
        lifecycle_retention
            .claimed
            .store(false, std::sync::atomic::Ordering::Release);
        bootstrap_lifecycle.disarm();

        Ok(Self {
            business_authorities,
            lifecycle_retention,
            agent_handle,
            model_consumers,
            hitl_dispatcher,
            app_config: app_config.clone(),
            active_runtime_model,
            session_app_config,
            keyword_classifier,
            state_store,
            review_integration,
            prompt_assembly,
            plugin_runtime,
            mcp_config_runtime,
            extension_control,
            command_cell_runtime,
            product_data_io,
            project_root,
            execution_scope,
        })
    }

    /// Initialize an `AgentPool` from this runtime for multi-conversation
    /// parallel execution.
    ///
    /// Extracts shared resources from the primary agent and creates a pool
    /// that can spin up isolated agent instances on demand.
    pub async fn init_pool(
        &self,
        config: crate::agent_pool::PoolConfig,
        task_runtime_store: Option<Arc<crate::tasks::task_runtime::TaskRuntimeStore>>,
    ) -> anyhow::Result<Arc<crate::agent_pool::AgentPool>> {
        crate::agent_pool::AgentPool::from_runtime(self, config, task_runtime_store).await
    }
}

pub(crate) fn bootstrap_review_workspace(
    echo_agent_dir: &std::path::Path,
) -> anyhow::Result<Option<crate::workspace::Workspace>> {
    let manifest = echo_agent_dir.join("workspace.json");
    let data = match std::fs::read_to_string(&manifest) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(anyhow::anyhow!(
                "Failed to read Background Review workspace identity at {}: {error}",
                manifest.display()
            ));
        }
    };
    let mut workspace: crate::workspace::Workspace =
        serde_json::from_str(&data).map_err(|error| {
            anyhow::anyhow!(
                "Invalid Background Review workspace identity at {}: {error}",
                manifest.display()
            )
        })?;
    let root = echo_agent_dir
        .parent()
        .ok_or_else(|| anyhow::anyhow!("Background Review data root has no workspace parent"))?
        .canonicalize()?;
    if workspace.root.canonicalize()? != root {
        anyhow::bail!(
            "Background Review workspace manifest {} belongs to a different root",
            manifest.display()
        );
    }
    workspace.root = root;
    workspace.refresh_product_data_generation();
    Ok(Some(workspace))
}

/// Rebuild EKO intent routing from one agent's committed skill catalog.
pub(crate) fn configure_intent_router(
    agent: &mut echo_agent::agent::ReactAgent,
) -> KeywordClassifier {
    let descriptors = agent.skill_descriptors();
    let mut keyword_classifier = KeywordClassifier::new();
    let mut skill_descriptions = Vec::with_capacity(descriptors.len());
    for descriptor in &descriptors {
        let triggers = descriptor
            .triggers
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>();
        keyword_classifier.add_skill_keywords(&descriptor.name, &triggers);
        skill_descriptions.push(SkillDescription {
            name: descriptor.name.clone(),
            description: descriptor.description.clone(),
            example_triggers: descriptor.triggers.iter().take(3).cloned().collect(),
        });
    }
    let available_skill_names = skill_descriptions
        .iter()
        .map(|skill| skill.name.clone())
        .collect::<Vec<_>>();
    let llm_classifier = agent
        .llm_client()
        .cloned()
        .map(|llm| LlmIntentClassifier::new(llm, skill_descriptions));
    let has_llm = llm_classifier.is_some();
    let supervisor = TriggerSupervisor::new(
        keyword_classifier.clone(),
        llm_classifier,
        agent.hook_activation_cache(),
    );
    let router = echo_agent::intent::IntentRouter::new(
        Box::new(supervisor),
        echo_agent::intent::IntentRouterConfig {
            confidence_threshold: 0.7,
            enable_direct_answer: true,
            enable_skill_routing: true,
            classification_timeout_ms: 5_000,
        },
    )
    .with_available_skills(available_skill_names);
    agent.set_intent_router(router);
    tracing::info!(
        has_llm,
        skill_count = descriptors.len(),
        "IntentRouter replaced from committed skill catalog"
    );
    keyword_classifier
}

#[cfg(test)]
pub(crate) fn persist_isolated_native_test_output(
    root: &std::path::Path,
    selector: &str,
    executable: &std::path::Path,
    output: &std::process::Output,
) -> anyhow::Result<()> {
    use sha2::Digest;
    use std::io::Read;
    let mut program = std::fs::File::open(executable)?;
    let mut digest = sha2::Sha256::new();
    let mut buffer = [0_u8; 16 * 1024];
    loop {
        let read = program.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        digest.update(
            buffer
                .get(..read)
                .ok_or_else(|| anyhow::anyhow!("invalid executable read length"))?,
        );
    }
    #[cfg(unix)]
    let signal = std::os::unix::process::ExitStatusExt::signal(&output.status);
    #[cfg(not(unix))]
    let signal: Option<i32> = None;
    std::fs::write(root.join("child.stdout"), &output.stdout)?;
    std::fs::write(root.join("child.stderr"), &output.stderr)?;
    std::fs::write(
        root.join("child.receipt.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "selector":selector,"executable":executable,"program_sha256":format!("{:x}",digest.finalize()),
            "data_root":root.join("user-data"),"exit_code":output.status.code(),"signal":signal,
            "status":output.status.to_string(),"success":output.status.success(),
            "stdout_bytes":output.stdout.len(),"stdout_sha256":format!("{:x}",sha2::Sha256::digest(&output.stdout)),
            "stderr_bytes":output.stderr.len(),"stderr_sha256":format!("{:x}",sha2::Sha256::digest(&output.stderr)),
        }))?,
    )?;
    eprintln!(
        "ISOLATED_NATIVE_CHILD_RECEIPT:{}",
        root.join("child.receipt.json").display()
    );
    Ok(())
}

#[cfg(test)]
mod tests;
