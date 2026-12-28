//! Persistent DDP 0.1 Provider client multiplexing concurrent dictation
//! sessions over one or two Broker connections (`"Wispr Flow"` and, when local
//! ASR is available, `"Wispr Flow Local"`). Nothing here queries desktop focus;
//! blocking SDK calls stay off the microphone and UI threads, and audio levels
//! are coalesced and throttled to <= 30 Hz.
use crate::protocol::Backend;
use dictation_api::{
    ended_codes, error_codes, status_states, DictationContext, Error as ApiClientError,
    LiveTranscript, Provider, ProviderEvent, ProviderStatus, SessionPhase, Transcript,
    VisualizationFrame, FEATURE_CONTEXT, FEATURE_END_INTENT, FEATURE_LIVE_TRANSCRIPT,
    FEATURE_VISUALIZATION, MAX_DIAGNOSTIC_MESSAGE_BYTES,
};
use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// Outcome of completing a dictation session with the Broker.
/// - `Applied`: acknowledged by the captured app (or no speech / processor-cancelled);
///   do not type.
/// - `Fallback(refined)`: uncaptured session (`applied: false`); ordinary OS typing or
///   clipboard fallback is allowed, using `refined` when a DDP `"processor"` stage
///   refined the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeliveryOutcome {
    Applied,
    Fallback(Option<Transcript>),
}

/// `Ok(DeliveryOutcome::Applied)`: acknowledged by the captured app (or no speech to deliver);
/// `Ok(DeliveryOutcome::Fallback(refined))`: uncaptured session, ordinary OS typing/clipboard
///   fallback allowed (using `refined` when present);
/// `Err(msg)`: fail-closed delivery error (never fall back to global typing).
pub type Delivery = Result<DeliveryOutcome, String>;

static NEXT_LOCAL_ID: AtomicU64 = AtomicU64::new(1);

/// Keep `Capturing` / `Processing` sessions well inside `STALL_TIMEOUT` (1 s).
const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(500);

/// Bound outbound `visualization` frames strictly below `MAX_VISUALIZATION_HZ` (30 Hz).
const MIN_VISUALIZATION_INTERVAL: Duration = Duration::from_millis(34);

/// Safety deadline for `Delivering` without post-processing (> `OFFER_TIMEOUT` 5 s + `DELIVERY_TIMEOUT` 10 s).
const DELIVERY_SAFETY_TIMEOUT: Duration = Duration::from_secs(18);

/// Safety deadline for `Delivering` when `post_process` is enabled (covers processor
/// stages plus `OFFER_TIMEOUT` + `DELIVERY_TIMEOUT`).
const POST_PROCESS_DELIVERY_SAFETY_TIMEOUT: Duration = Duration::from_secs(90);

/// Maximum DDP 0.1 `PositiveSafeInt` (`2^53 - 1`).
const MAX_LIVE_REVISION: u64 = 9_007_199_254_740_991;

const DEFAULT_RECONNECT_INITIAL: Duration = Duration::from_secs(1);
const DEFAULT_RECONNECT_MAX: Duration = Duration::from_secs(2);

const PROVIDER_NAME_WISPR: &str = "Wispr Flow";
const PROVIDER_NAME_LOCAL: &str = "Wispr Flow Local";

fn provider_features() -> Vec<String> {
    vec![
        FEATURE_VISUALIZATION.into(),
        FEATURE_LIVE_TRANSCRIPT.into(),
        FEATURE_END_INTENT.into(),
        FEATURE_CONTEXT.into(),
    ]
}

fn sanitize_diag(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            let b = c as u32;
            if b <= 0x1F || b == 0x7F {
                ' '
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return "error".into();
    }
    let mut s = trimmed.to_string();
    if s.len() > MAX_DIAGNOSTIC_MESSAGE_BYTES {
        let mut cut = MAX_DIAGNOSTIC_MESSAGE_BYTES;
        while cut > 0 && !s.is_char_boundary(cut) {
            cut -= 1;
        }
        s.truncate(cut);
    }
    s
}

/// Inbound Broker events delivered to the daemon's main loop.
pub enum BrokerEvent {
    Destination {
        id: u64,
        icon: Option<Arc<crate::icon::Icon>>,
    },
    StartSession(IncomingStart),
    EndRequested {
        id: u64,
        request_id: u64,
    },
    SessionEnded {
        id: u64,
        code: String,
        message: Option<String>,
    },
    SecurityRejected {
        id: u64,
        backend: Backend,
        message: Option<String>,
    },
}

#[derive(Default)]
struct LevelSlot {
    value: Mutex<Option<f64>>,
    notified: AtomicBool,
}

impl LevelSlot {
    fn set(&self, level: f64, local_id: u64, tx: &mpsc::Sender<WorkerMsg>) {
        *self.value.lock().unwrap() = Some(level);
        if !self.notified.swap(true, Ordering::AcqRel) {
            let _ = tx.send(WorkerMsg::LevelReady(local_id));
        }
    }

    fn take(&self) -> Option<f64> {
        self.notified.store(false, Ordering::Release);
        self.value.lock().unwrap().take()
    }
}

struct ManagerInner {
    tx: mpsc::Sender<WorkerMsg>,
}

impl Drop for ManagerInner {
    fn drop(&mut self) {
        let _ = self.tx.send(WorkerMsg::Shutdown);
    }
}

/// Handle to a pending Broker `start_session` awaiting `start_result`.
pub struct IncomingStart {
    pub id: u64,
    pub backend: Backend,
    pub captured: bool,
    pub reason: Option<String>,
    inner: Arc<ManagerInner>,
    level: Arc<LevelSlot>,
    icon: Arc<Mutex<Option<Arc<crate::icon::Icon>>>>,
    context: Arc<Mutex<Option<DictationContext>>>,
    live_enabled: Arc<AtomicBool>,
    resolved: bool,
}

impl fmt::Debug for IncomingStart {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IncomingStart")
            .field("id", &self.id)
            .field("backend", &self.backend)
            .field("captured", &self.captured)
            .field("reason", &self.reason)
            .finish()
    }
}

impl PartialEq for IncomingStart {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.backend == other.backend
            && self.captured == other.captured
            && self.reason == other.reason
    }
}

impl IncomingStart {
    /// Reply `start_result(accepted: true)` to the Broker and obtain the active
    /// `Session` handle. Only start microphone capture if this returns `Ok`.
    pub fn accept(mut self) -> Result<Session, String> {
        self.resolved = true;
        let (reply_tx, reply_rx) = mpsc::channel();
        self.inner
            .tx
            .send(WorkerMsg::StartResult {
                local_id: self.id,
                accepted: true,
                message: None,
                reply: Some(reply_tx),
            })
            .map_err(|_| "dictation broker worker stopped".to_string())?;
        reply_rx
            .recv()
            .unwrap_or_else(|_| Err("dictation broker worker stopped".into()))?;
        Ok(Session {
            id: self.id,
            inner: Arc::clone(&self.inner),
            level: Arc::clone(&self.level),
            icon: Arc::clone(&self.icon),
            context: Arc::clone(&self.context),
            live_enabled: Arc::clone(&self.live_enabled),
            finished: false,
        })
    }

    /// Reply `start_result(accepted: false, message)` to the Broker.
    pub fn reject(mut self, message: impl Into<String>) {
        self.resolved = true;
        let _ = self.inner.tx.send(WorkerMsg::StartResult {
            local_id: self.id,
            accepted: false,
            message: Some(message.into()),
            reply: None,
        });
    }
}

impl Drop for IncomingStart {
    fn drop(&mut self) {
        if !self.resolved {
            let _ = self.inner.tx.send(WorkerMsg::StartResult {
                local_id: self.id,
                accepted: false,
                message: Some("provider busy".into()),
                reply: None,
            });
        }
    }
}

/// Lightweight handle for emitting `ProviderStatus` and `LiveTranscript`
/// updates from background transcription threads without retaining ownership
/// of the `Session`.
#[derive(Clone)]
pub struct StatusHandle {
    local_id: u64,
    tx: mpsc::Sender<WorkerMsg>,
    live_enabled: Arc<AtomicBool>,
}

impl StatusHandle {
    pub fn status(&self, status: ProviderStatus) {
        let _ = self.tx.send(WorkerMsg::Status {
            local_id: self.local_id,
            status,
        });
    }

    pub fn processing_with(&self, code: &str) {
        self.status(ProviderStatus {
            phase: SessionPhase::Processing,
            state: status_states::OK.into(),
            code: Some(code.into()),
            retry_after_ms: None,
            message: None,
        });
    }

    pub fn wants_live_transcript(&self) -> bool {
        self.live_enabled.load(Ordering::Acquire)
    }

    pub fn live_transcript(&self, stable: String, tentative: String) {
        let _ = self.tx.send(WorkerMsg::LiveTranscript {
            local_id: self.local_id,
            stable,
            tentative,
        });
    }
}

impl crate::asr::Live for StatusHandle {
    fn wants_tentative(&self) -> bool {
        self.wants_live_transcript()
    }

    fn update(&self, stable: String, tentative: String) {
        self.live_transcript(stable, tentative);
    }
}

/// Persistent DDP 0.1 Provider client shared across all dictations.
#[derive(Clone)]
pub struct BrokerClient {
    inner: Arc<ManagerInner>,
}

impl BrokerClient {
    pub fn start(has_local: bool, on_event: impl Fn(BrokerEvent) + Send + 'static) -> Self {
        Self::start_with(
            None,
            has_local,
            DEFAULT_RECONNECT_INITIAL,
            DEFAULT_RECONNECT_MAX,
            on_event,
        )
    }

    fn start_with(
        endpoint: Option<PathBuf>,
        has_local: bool,
        backoff_initial: Duration,
        backoff_max: Duration,
        on_event: impl Fn(BrokerEvent) + Send + 'static,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let inner = Arc::new(ManagerInner { tx: tx.clone() });
        let weak_inner = Arc::downgrade(&inner);
        let worker_tx = tx;
        std::thread::Builder::new()
            .name("dictation-broker-worker".into())
            .spawn(move || {
                let mut worker = Worker::new(
                    endpoint,
                    has_local,
                    backoff_initial,
                    backoff_max,
                    worker_tx,
                    weak_inner,
                    Box::new(on_event),
                );
                worker.run(rx);
            })
            .expect("spawn dictation broker worker");
        Self { inner }
    }

    /// Initiate a new Provider-triggered dictation session (`begin`) on the
    /// Provider slot for `backend`. Never blocks the microphone or UI thread.
    pub fn begin(&self, backend: Backend) -> Session {
        let id = NEXT_LOCAL_ID.fetch_add(1, Ordering::Relaxed);
        let level = Arc::new(LevelSlot::default());
        let icon = Arc::new(Mutex::new(None));
        let context = Arc::new(Mutex::new(None));
        let live_enabled = Arc::new(AtomicBool::new(false));
        let _ = self.inner.tx.send(WorkerMsg::Begin {
            local_id: id,
            backend,
            level: Arc::clone(&level),
            icon: Arc::clone(&icon),
            context: Arc::clone(&context),
            live_enabled: Arc::clone(&live_enabled),
        });
        Session {
            id,
            inner: Arc::clone(&self.inner),
            level,
            icon,
            context,
            live_enabled,
            finished: false,
        }
    }

    /// Answer a Consumer `end_requested` via `resolve_end` and return the
    /// Broker's reply. Callers MUST stop capture on `accepted: true` only when
    /// this returns `Ok(())` (RFC §7.4).
    pub fn resolve_end(
        &self,
        id: u64,
        request_id: u64,
        accepted: bool,
        code: Option<&str>,
        message: Option<&str>,
    ) -> Result<(), String> {
        let (reply_tx, reply_rx) = mpsc::channel();
        self.inner
            .tx
            .send(WorkerMsg::ResolveEnd {
                local_id: id,
                request_id,
                accepted,
                code: code.map(String::from),
                message: message.map(String::from),
                reply: reply_tx,
            })
            .map_err(|_| "dictation broker worker stopped".to_string())?;
        reply_rx
            .recv()
            .unwrap_or_else(|_| Err("dictation broker worker stopped".into()))
    }
}

/// Handle to one dictation session managed by the persistent `BrokerClient`.
/// Dropping without calling `complete` or `cancel_with` cancels the session.
pub struct Session {
    pub id: u64,
    inner: Arc<ManagerInner>,
    level: Arc<LevelSlot>,
    icon: Arc<Mutex<Option<Arc<crate::icon::Icon>>>>,
    context: Arc<Mutex<Option<DictationContext>>>,
    live_enabled: Arc<AtomicBool>,
    finished: bool,
}

impl Session {
    pub fn level(&self, level: f64) {
        let normalized = crate::bar::normalize_level(level);
        self.level.set(normalized, self.id, &self.inner.tx);
    }

    pub fn icon(&self) -> Option<Arc<crate::icon::Icon>> {
        self.icon.lock().unwrap().clone()
    }

    #[allow(dead_code)]
    pub fn context(&self) -> Option<DictationContext> {
        self.context.lock().unwrap().clone()
    }

    pub fn status(&self, status: ProviderStatus) {
        let _ = self.inner.tx.send(WorkerMsg::Status {
            local_id: self.id,
            status,
        });
    }

    pub fn processing_with(&self, code: &str) {
        self.status(ProviderStatus {
            phase: SessionPhase::Processing,
            state: status_states::OK.into(),
            code: Some(code.into()),
            retry_after_ms: None,
            message: None,
        });
    }

    pub fn status_handle(&self) -> StatusHandle {
        StatusHandle {
            local_id: self.id,
            tx: self.inner.tx.clone(),
            live_enabled: Arc::clone(&self.live_enabled),
        }
    }

    #[cfg(test)]
    pub fn wants_live_transcript(&self) -> bool {
        self.live_enabled.load(Ordering::Acquire)
    }

    #[cfg(test)]
    pub fn live_transcript(&self, stable: impl Into<String>, tentative: impl Into<String>) {
        let _ = self.inner.tx.send(WorkerMsg::LiveTranscript {
            local_id: self.id,
            stable: stable.into(),
            tentative: tentative.into(),
        });
    }

    /// Cancel this session explicitly with an optional DDP `ended.code` and
    /// diagnostic message.
    pub fn cancel_with(mut self, code: Option<&str>, message: Option<String>) {
        self.finished = true;
        let _ = self.inner.tx.send(WorkerMsg::Cancel {
            local_id: self.id,
            code: code.map(String::from),
            message,
        });
    }

    /// Consumes the session and delivers the final transcript with Broker
    /// post-processing enabled (`post_process: true`).
    #[cfg(test)]
    pub fn complete(self, text: &str, submit: bool) -> Delivery {
        self.complete_with_post_process(text, submit, true)
    }

    /// Consumes the session and delivers the final transcript, explicitly
    /// signaling whether separate DDP `"processor"` stages should run.
    ///
    /// Per RFC §5.4.4:
    /// - Empty text with `submit == true` is valid and sent via `complete`.
    /// - Empty text with `submit == false` cancels with `code: "no_speech"`.
    pub fn complete_with_post_process(
        mut self,
        text: &str,
        submit: bool,
        post_process: bool,
    ) -> Delivery {
        self.finished = true;
        if text.trim().is_empty() && !submit {
            let _ = self.inner.tx.send(WorkerMsg::Cancel {
                local_id: self.id,
                code: Some(ended_codes::NO_SPEECH.into()),
                message: None,
            });
            return Ok(DeliveryOutcome::Applied);
        }
        let final_text = if text.trim().is_empty() {
            String::new()
        } else {
            text.to_string()
        };
        let (reply_tx, reply_rx) = mpsc::channel();
        self.inner
            .tx
            .send(WorkerMsg::Complete {
                local_id: self.id,
                transcript: Transcript {
                    text: final_text,
                    submit,
                    acked_edit_revision: None,
                },
                post_process,
                reply: reply_tx,
            })
            .map_err(|_| "dictation broker worker stopped".to_string())?;
        reply_rx
            .recv()
            .unwrap_or_else(|_| Err("dictation broker worker stopped".into()))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.inner.tx.send(WorkerMsg::Cancel {
                local_id: self.id,
                code: None,
                message: None,
            });
        }
    }
}

enum WorkerMsg {
    Begin {
        local_id: u64,
        backend: Backend,
        level: Arc<LevelSlot>,
        icon: Arc<Mutex<Option<Arc<crate::icon::Icon>>>>,
        context: Arc<Mutex<Option<DictationContext>>>,
        live_enabled: Arc<AtomicBool>,
    },
    StartResult {
        local_id: u64,
        accepted: bool,
        message: Option<String>,
        reply: Option<mpsc::Sender<Result<(), String>>>,
    },
    LevelReady(u64),
    LiveTranscript {
        local_id: u64,
        stable: String,
        tentative: String,
    },
    Status {
        local_id: u64,
        status: ProviderStatus,
    },
    ResolveEnd {
        local_id: u64,
        request_id: u64,
        accepted: bool,
        code: Option<String>,
        message: Option<String>,
        reply: mpsc::Sender<Result<(), String>>,
    },
    Complete {
        local_id: u64,
        transcript: Transcript,
        post_process: bool,
        reply: mpsc::Sender<Delivery>,
    },
    Cancel {
        local_id: u64,
        code: Option<String>,
        message: Option<String>,
    },
    Inbound {
        backend: Backend,
        conn_gen: u64,
        event: ProviderEvent,
    },
    TransportClosed {
        backend: Backend,
        conn_gen: u64,
        error: String,
    },
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ManagedPhase {
    Starting,
    Capturing,
    Processing,
    Delivering,
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RoutingState {
    Uncaptured,
    OfferPending,
    Captured,
}

struct ManagedSession {
    backend: Backend,
    broker_id: Option<String>,
    phase: ManagedPhase,
    routing: RoutingState,
    active_features: Vec<String>,
    level: Arc<LevelSlot>,
    icon: Arc<Mutex<Option<Arc<crate::icon::Icon>>>>,
    context: Arc<Mutex<Option<DictationContext>>>,
    live_enabled: Arc<AtomicBool>,
    live_revision: u64,
    latest_live: Option<(String, String)>,
    sent_live: Option<(String, String)>,
    last_activity: Instant,
    last_viz: Option<Instant>,
    pending_level: Option<f64>,
    delivery_reply: Option<mpsc::Sender<Delivery>>,
    delivery_deadline: Option<Instant>,
    failed_closed_error: Option<String>,
}

impl ManagedSession {
    fn has_feature(&self, feature: &str) -> bool {
        self.active_features.iter().any(|f| f == feature)
    }

    fn sync_live_enabled(&self) {
        let enabled = self.broker_id.is_some()
            && self.routing == RoutingState::Captured
            && self.has_feature(FEATURE_LIVE_TRANSCRIPT)
            && matches!(
                self.phase,
                ManagedPhase::Starting | ManagedPhase::Capturing | ManagedPhase::Processing
            );
        self.live_enabled.store(enabled, Ordering::Release);
    }

    fn needs_heartbeat(&self) -> bool {
        self.broker_id.is_some()
            && matches!(self.phase, ManagedPhase::Capturing | ManagedPhase::Processing)
    }
}

struct ProviderSlot {
    name: &'static str,
    provider: Option<Provider>,
    conn_gen: u64,
    backoff: Duration,
    reconnect_at: Option<Instant>,
    by_broker_id: HashMap<String, u64>,
}

impl ProviderSlot {
    fn new(name: &'static str, backoff_initial: Duration) -> Self {
        Self {
            name,
            provider: None,
            conn_gen: 0,
            backoff: backoff_initial,
            reconnect_at: None,
            by_broker_id: HashMap::new(),
        }
    }
}

struct Worker {
    endpoint: Option<PathBuf>,
    backoff_initial: Duration,
    backoff_max: Duration,
    wispr: ProviderSlot,
    local: Option<ProviderSlot>,
    tx: mpsc::Sender<WorkerMsg>,
    weak_inner: std::sync::Weak<ManagerInner>,
    on_event: Box<dyn Fn(BrokerEvent) + Send>,
    sessions: HashMap<u64, ManagedSession>,
}

impl Worker {
    fn new(
        endpoint: Option<PathBuf>,
        has_local: bool,
        backoff_initial: Duration,
        backoff_max: Duration,
        tx: mpsc::Sender<WorkerMsg>,
        weak_inner: std::sync::Weak<ManagerInner>,
        on_event: Box<dyn Fn(BrokerEvent) + Send>,
    ) -> Self {
        Self {
            endpoint,
            backoff_initial,
            backoff_max,
            wispr: ProviderSlot::new(PROVIDER_NAME_WISPR, backoff_initial),
            local: has_local.then(|| ProviderSlot::new(PROVIDER_NAME_LOCAL, backoff_initial)),
            tx,
            weak_inner,
            on_event,
            sessions: HashMap::new(),
        }
    }

    fn slot(&self, backend: Backend) -> Option<&ProviderSlot> {
        match backend {
            Backend::Wispr => Some(&self.wispr),
            Backend::Local => self.local.as_ref(),
        }
    }

    fn slot_mut(&mut self, backend: Backend) -> Option<&mut ProviderSlot> {
        match backend {
            Backend::Wispr => Some(&mut self.wispr),
            Backend::Local => self.local.as_mut(),
        }
    }

    fn provider_for(&self, backend: Backend) -> Option<Provider> {
        self.slot(backend).and_then(|s| s.provider.clone())
    }

    fn try_connect(&mut self, backend: Backend) -> bool {
        let Some(slot) = self.slot(backend) else {
            return false;
        };
        if slot.provider.is_some() {
            return true;
        }
        let provider_name = slot.name;
        let endpoint = self.endpoint.clone();
        match Provider::connect(provider_name, provider_features(), endpoint.as_deref()) {
            Ok(provider) => {
                let backoff_initial = self.backoff_initial;
                let pump_tx = self.tx.clone();
                let slot = self.slot_mut(backend).unwrap();
                slot.conn_gen = slot.conn_gen.wrapping_add(1);
                let conn_gen = slot.conn_gen;
                let pump_provider = provider.clone();
                let thread_name = match backend {
                    Backend::Wispr => "dictation-broker-events-wispr",
                    Backend::Local => "dictation-broker-events-local",
                };
                let _ = std::thread::Builder::new()
                    .name(thread_name.into())
                    .spawn(move || loop {
                        match pump_provider.next_event(Duration::from_secs(60)) {
                            Ok(Some(event)) => {
                                if pump_tx
                                    .send(WorkerMsg::Inbound {
                                        backend,
                                        conn_gen,
                                        event,
                                    })
                                    .is_err()
                                {
                                    break;
                                }
                            }
                            Ok(None) => {}
                            Err(err) => {
                                let _ = pump_tx.send(WorkerMsg::TransportClosed {
                                    backend,
                                    conn_gen,
                                    error: err.to_string(),
                                });
                                break;
                            }
                        }
                    });
                slot.provider = Some(provider);
                slot.backoff = backoff_initial;
                slot.reconnect_at = None;
                true
            }
            Err(_) => {
                let backoff_max = self.backoff_max;
                if let Some(slot) = self.slot_mut(backend) {
                    slot.reconnect_at = Some(Instant::now() + slot.backoff);
                    slot.backoff = (slot.backoff * 2).min(backoff_max);
                }
                false
            }
        }
    }

    fn handle_disconnect(&mut self, backend: Backend, reason: &str) {
        let backoff_initial = self.backoff_initial;
        let Some(slot) = self.slot_mut(backend) else {
            return;
        };
        if let Some(provider) = slot.provider.take() {
            let _ = provider.close();
        }
        // Advance conn_gen so any buffered events from the old pump are ignored.
        slot.conn_gen = slot.conn_gen.wrapping_add(1);
        slot.by_broker_id.clear();
        if slot.reconnect_at.is_none() {
            slot.backoff = backoff_initial;
            slot.reconnect_at = Some(Instant::now() + backoff_initial);
        }

        let err_msg = if reason.is_empty() {
            "dictation broker disconnected".to_string()
        } else {
            format!("dictation broker disconnected: {reason}")
        };
        let mut to_remove = Vec::new();
        for (&local_id, session) in &mut self.sessions {
            if session.backend != backend {
                continue;
            }
            if session.broker_id.take().is_none() {
                continue;
            }
            let was_starting = session.phase == ManagedPhase::Starting;
            session.phase = ManagedPhase::Done;
            session.pending_level = None;
            session.latest_live = None;
            session.delivery_deadline = None;
            session.sync_live_enabled();
            if was_starting {
                to_remove.push(local_id);
                continue;
            }
            if session.routing != RoutingState::Uncaptured {
                session.failed_closed_error = Some(err_msg.clone());
                if let Some(reply) = session.delivery_reply.take() {
                    let _ = reply.send(Err(err_msg.clone()));
                    to_remove.push(local_id);
                }
            } else if let Some(reply) = session.delivery_reply.take() {
                let _ = reply.send(Ok(DeliveryOutcome::Fallback(None)));
                to_remove.push(local_id);
            }
        }
        for local_id in to_remove {
            self.sessions.remove(&local_id);
        }
    }

    fn run(&mut self, rx: mpsc::Receiver<WorkerMsg>) {
        // Connect Local first when enabled so Broker default capture selection
        // prefers "Wispr Flow Local" when no min_security is specified.
        if self.local.is_some() {
            self.try_connect(Backend::Local);
        }
        self.try_connect(Backend::Wispr);

        loop {
            self.tick();
            let msg = match self.next_deadline() {
                Some(deadline) => {
                    let wait = deadline.saturating_duration_since(Instant::now());
                    match rx.recv_timeout(wait) {
                        Ok(msg) => Some(msg),
                        Err(mpsc::RecvTimeoutError::Timeout) => None,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
                None => match rx.recv() {
                    Ok(msg) => Some(msg),
                    Err(_) => break,
                },
            };

            if let Some(msg) = msg {
                if matches!(msg, WorkerMsg::Shutdown) {
                    break;
                }
                self.handle_msg(msg);
                // Drain any immediately queued messages before sleeping/ticking.
                while let Ok(next) = rx.try_recv() {
                    if matches!(next, WorkerMsg::Shutdown) {
                        self.shutdown();
                        return;
                    }
                    self.handle_msg(next);
                }
            }
        }
        self.shutdown();
    }

    fn shutdown(&mut self) {
        if let Some(provider) = self.wispr.provider.take() {
            let _ = provider.close();
        }
        self.wispr.by_broker_id.clear();
        if let Some(slot) = self.local.as_mut() {
            if let Some(provider) = slot.provider.take() {
                let _ = provider.close();
            }
            slot.by_broker_id.clear();
        }
        for (_, mut session) in self.sessions.drain() {
            session.live_enabled.store(false, Ordering::Release);
            if let Some(reply) = session.delivery_reply.take() {
                let _ = reply.send(Err("dictation broker worker stopped".into()));
            }
        }
    }

    fn next_deadline(&self) -> Option<Instant> {
        let mut earliest: Option<Instant> = None;
        let mut consider = |t: Instant| {
            earliest = Some(match earliest {
                Some(cur) => cur.min(t),
                None => t,
            });
        };

        if self.wispr.provider.is_none() {
            if let Some(at) = self.wispr.reconnect_at {
                consider(at);
            }
        }
        if let Some(slot) = self.local.as_ref() {
            if slot.provider.is_none() {
                if let Some(at) = slot.reconnect_at {
                    consider(at);
                }
            }
        }

        for session in self.sessions.values() {
            if session.needs_heartbeat() {
                consider(session.last_activity + HEARTBEAT_INTERVAL);
            }
            if session.broker_id.is_some()
                && session.phase == ManagedPhase::Capturing
                && session.has_feature(FEATURE_VISUALIZATION)
                && session.pending_level.is_some()
            {
                let due = match session.last_viz {
                    Some(last) => last + MIN_VISUALIZATION_INTERVAL,
                    None => Instant::now(),
                };
                consider(due);
            }
            if session.phase == ManagedPhase::Delivering {
                if let Some(deadline) = session.delivery_deadline {
                    consider(deadline);
                }
            }
        }
        earliest
    }

    fn tick(&mut self) {
        let now = Instant::now();

        if self
            .local
            .as_ref()
            .is_some_and(|s| s.provider.is_none() && s.reconnect_at.is_some_and(|at| now >= at))
        {
            self.try_connect(Backend::Local);
        }
        if self.wispr.provider.is_none() && self.wispr.reconnect_at.is_some_and(|at| now >= at) {
            self.try_connect(Backend::Wispr);
        }

        // Flush throttled visualization frames and per-session heartbeats.
        let local_ids: Vec<u64> = self.sessions.keys().copied().collect();
        for local_id in local_ids {
            self.tick_session(local_id, now);
        }

        // Check delivery safety timeouts.
        let mut timed_out = Vec::new();
        for (&local_id, session) in &self.sessions {
            if session.phase == ManagedPhase::Delivering
                && session.delivery_deadline.is_some_and(|d| now >= d)
            {
                timed_out.push(local_id);
            }
        }
        for local_id in timed_out {
            if let Some(mut session) = self.sessions.remove(&local_id) {
                if let Some(broker_id) = session.broker_id.take() {
                    if let Some(slot) = self.slot_mut(session.backend) {
                        slot.by_broker_id.remove(&broker_id);
                    }
                }
                if let Some(reply) = session.delivery_reply.take() {
                    let result = if session.routing == RoutingState::Uncaptured {
                        Ok(DeliveryOutcome::Fallback(None))
                    } else {
                        Err("dictation delivery acknowledgement timed out".into())
                    };
                    let _ = reply.send(result);
                }
            }
        }
    }

    fn tick_session(&mut self, local_id: u64, now: Instant) {
        let Some(backend) = self.sessions.get(&local_id).map(|s| s.backend) else {
            return;
        };
        let Some(provider) = self.provider_for(backend) else {
            return;
        };

        // 1. Throttled visualization during Capturing when active.
        let viz_to_send = {
            let Some(session) = self.sessions.get_mut(&local_id) else {
                return;
            };
            if session.phase == ManagedPhase::Capturing && session.broker_id.is_some() {
                if session.pending_level.is_none() && session.level.notified.load(Ordering::Acquire)
                {
                    session.pending_level = session.level.take();
                }
                if session.has_feature(FEATURE_VISUALIZATION) {
                    if let Some(level) = session.pending_level {
                        if session
                            .last_viz
                            .is_none_or(|t| now.saturating_duration_since(t) >= MIN_VISUALIZATION_INTERVAL)
                        {
                            session.pending_level = None;
                            session.last_viz = Some(now);
                            session.broker_id.clone().map(|sid| (sid, level))
                        } else {
                            None
                        }
                    } else {
                        None
                    }
                } else {
                    session.pending_level = None;
                    None
                }
            } else {
                session.pending_level = None;
                None
            }
        };

        if let Some((broker_id, level)) = viz_to_send {
            let res = provider.visualization(
                &broker_id,
                VisualizationFrame { level, bands: None },
            );
            match res {
                Ok(()) => {
                    if let Some(s) = self.sessions.get_mut(&local_id) {
                        s.last_activity = Instant::now();
                    }
                }
                Err(ApiClientError::Broker(err)) => {
                    self.handle_session_api_error(local_id, backend, &broker_id, &err);
                    return;
                }
                Err(err) => {
                    self.handle_disconnect(backend, &err.to_string());
                    return;
                }
            }
        }

        // 2. Per-session heartbeat every 500 ms during Capturing / Processing.
        let heartbeat_sid = {
            let Some(session) = self.sessions.get(&local_id) else {
                return;
            };
            if session.needs_heartbeat()
                && Instant::now().saturating_duration_since(session.last_activity)
                    >= HEARTBEAT_INTERVAL
            {
                session.broker_id.clone()
            } else {
                None
            }
        };

        if let Some(broker_id) = heartbeat_sid {
            match provider.heartbeat(&broker_id) {
                Ok(()) => {
                    if let Some(s) = self.sessions.get_mut(&local_id) {
                        s.last_activity = Instant::now();
                    }
                }
                Err(ApiClientError::Broker(err)) => {
                    self.handle_session_api_error(local_id, backend, &broker_id, &err);
                }
                Err(err) => {
                    self.handle_disconnect(backend, &err.to_string());
                }
            }
        }
    }

    fn handle_session_api_error(
        &mut self,
        local_id: u64,
        backend: Backend,
        broker_id: &str,
        err: &dictation_api::ApiError,
    ) {
        if err.code == error_codes::UNKNOWN_SESSION {
            if let Some(slot) = self.slot_mut(backend) {
                slot.by_broker_id.remove(broker_id);
            }
            if let Some(session) = self.sessions.get_mut(&local_id) {
                session.broker_id = None;
                session.phase = ManagedPhase::Done;
                session.pending_level = None;
                session.latest_live = None;
                session.sync_live_enabled();
                if session.routing != RoutingState::Uncaptured
                    && session.failed_closed_error.is_none()
                {
                    session.failed_closed_error = Some(err.to_string());
                }
            }
        }
    }

    fn handle_msg(&mut self, msg: WorkerMsg) {
        match msg {
            WorkerMsg::Begin {
                local_id,
                backend,
                level,
                icon,
                context,
                live_enabled,
            } => self.on_begin(local_id, backend, level, icon, context, live_enabled),
            WorkerMsg::StartResult {
                local_id,
                accepted,
                message,
                reply,
            } => self.on_start_result(local_id, accepted, message, reply),
            WorkerMsg::LevelReady(local_id) => {
                if let Some(session) = self.sessions.get_mut(&local_id) {
                    if session.phase == ManagedPhase::Capturing
                        && session.has_feature(FEATURE_VISUALIZATION)
                    {
                        if let Some(v) = session.level.take() {
                            session.pending_level = Some(v);
                        }
                    } else {
                        let _ = session.level.take();
                        session.pending_level = None;
                    }
                }
            }
            WorkerMsg::LiveTranscript {
                local_id,
                stable,
                tentative,
            } => self.on_live_transcript(local_id, stable, tentative),
            WorkerMsg::Status { local_id, status } => self.on_status(local_id, status),
            WorkerMsg::ResolveEnd {
                local_id,
                request_id,
                accepted,
                code,
                message,
                reply,
            } => self.on_resolve_end(local_id, request_id, accepted, code, message, reply),
            WorkerMsg::Complete {
                local_id,
                transcript,
                post_process,
                reply,
            } => self.on_complete(local_id, transcript, post_process, reply),
            WorkerMsg::Cancel {
                local_id,
                code,
                message,
            } => self.on_cancel(local_id, code, message),
            WorkerMsg::Inbound {
                backend,
                conn_gen,
                event,
            } => {
                if self
                    .slot(backend)
                    .is_some_and(|s| s.conn_gen == conn_gen && s.provider.is_some())
                {
                    self.on_provider_event(backend, event);
                }
            }
            WorkerMsg::TransportClosed {
                backend,
                conn_gen,
                error,
            } => {
                if self
                    .slot(backend)
                    .is_some_and(|s| s.conn_gen == conn_gen && s.provider.is_some())
                {
                    self.handle_disconnect(backend, &error);
                }
            }
            WorkerMsg::Shutdown => {}
        }
    }

    fn on_begin(
        &mut self,
        local_id: u64,
        backend: Backend,
        level: Arc<LevelSlot>,
        icon: Arc<Mutex<Option<Arc<crate::icon::Icon>>>>,
        context: Arc<Mutex<Option<DictationContext>>>,
        live_enabled: Arc<AtomicBool>,
    ) {
        if self.slot(backend).is_none() {
            // Requested Local slot when no local ASR is configured: fail gracefully.
            self.sessions.insert(
                local_id,
                ManagedSession {
                    backend,
                    broker_id: None,
                    phase: ManagedPhase::Done,
                    routing: RoutingState::Uncaptured,
                    active_features: Vec::new(),
                    level,
                    icon,
                    context,
                    live_enabled,
                    live_revision: 0,
                    latest_live: None,
                    sent_live: None,
                    last_activity: Instant::now(),
                    last_viz: None,
                    pending_level: None,
                    delivery_reply: None,
                    delivery_deadline: None,
                    failed_closed_error: None,
                },
            );
            (self.on_event)(BrokerEvent::Destination {
                id: local_id,
                icon: None,
            });
            return;
        }
        if self.provider_for(backend).is_none() {
            self.try_connect(backend);
        }
        let mut begin_result = self.provider_for(backend).map(|p| p.begin());

        // If the persistent socket went stale right before begin, reconnect once and retry.
        if let Some(Err(ref err)) = begin_result {
            if !matches!(err, ApiClientError::Broker(_)) {
                let is_timeout = matches!(err, ApiClientError::Timeout);
                self.handle_disconnect(backend, &err.to_string());
                if is_timeout {
                    // Uncertain whether the broker created & offered the session before timeout.
                    self.sessions.insert(
                        local_id,
                        ManagedSession {
                            backend,
                            broker_id: None,
                            phase: ManagedPhase::Done,
                            routing: RoutingState::OfferPending,
                            active_features: Vec::new(),
                            level,
                            icon,
                            context,
                            live_enabled,
                            live_revision: 0,
                            latest_live: None,
                            sent_live: None,
                            last_activity: Instant::now(),
                            last_viz: None,
                            pending_level: None,
                            delivery_reply: None,
                            delivery_deadline: None,
                            failed_closed_error: Some("dictation broker request timed out".into()),
                        },
                    );
                    (self.on_event)(BrokerEvent::Destination {
                        id: local_id,
                        icon: None,
                    });
                    return;
                }
                if self.try_connect(backend) {
                    begin_result = self.provider_for(backend).map(|p| p.begin());
                } else {
                    begin_result = None;
                }
            }
        }

        match begin_result {
            Some(Ok(broker_id)) => {
                if let Some(slot) = self.slot_mut(backend) {
                    slot.by_broker_id.insert(broker_id.clone(), local_id);
                }
                self.sessions.insert(
                    local_id,
                    ManagedSession {
                        backend,
                        broker_id: Some(broker_id),
                        phase: ManagedPhase::Capturing,
                        routing: RoutingState::OfferPending,
                        active_features: Vec::new(),
                        level,
                        icon,
                        context,
                        live_enabled,
                        live_revision: 0,
                        latest_live: None,
                        sent_live: None,
                        last_activity: Instant::now(),
                        last_viz: None,
                        pending_level: None,
                        delivery_reply: None,
                        delivery_deadline: None,
                        failed_closed_error: None,
                    },
                );
            }
            Some(Err(ApiClientError::Broker(err)))
                if err.code == error_codes::INSUFFICIENT_SECURITY =>
            {
                // Keep the Provider connection alive; fail closed and notify main loop.
                let session = ManagedSession {
                    backend,
                    broker_id: None,
                    phase: ManagedPhase::Done,
                    routing: RoutingState::OfferPending,
                    active_features: Vec::new(),
                    level,
                    icon,
                    context,
                    live_enabled,
                    live_revision: 0,
                    latest_live: None,
                    sent_live: None,
                    last_activity: Instant::now(),
                    last_viz: None,
                    pending_level: None,
                    delivery_reply: None,
                    delivery_deadline: None,
                    failed_closed_error: Some(err.message.clone()),
                };
                session.sync_live_enabled();
                self.sessions.insert(local_id, session);
                (self.on_event)(BrokerEvent::SecurityRejected {
                    id: local_id,
                    backend,
                    message: Some(err.message),
                });
            }
            Some(Err(ApiClientError::Broker(_))) | None => {
                // Broker absent or rejected `begin`: no Consumer could have captured it.
                self.sessions.insert(
                    local_id,
                    ManagedSession {
                        backend,
                        broker_id: None,
                        phase: ManagedPhase::Done,
                        routing: RoutingState::Uncaptured,
                        active_features: Vec::new(),
                        level,
                        icon,
                        context,
                        live_enabled,
                        live_revision: 0,
                        latest_live: None,
                        sent_live: None,
                        last_activity: Instant::now(),
                        last_viz: None,
                        pending_level: None,
                        delivery_reply: None,
                        delivery_deadline: None,
                        failed_closed_error: None,
                    },
                );
                (self.on_event)(BrokerEvent::Destination {
                    id: local_id,
                    icon: None,
                });
            }
            Some(Err(err)) => {
                self.handle_disconnect(backend, &err.to_string());
                self.sessions.insert(
                    local_id,
                    ManagedSession {
                        backend,
                        broker_id: None,
                        phase: ManagedPhase::Done,
                        routing: RoutingState::Uncaptured,
                        active_features: Vec::new(),
                        level,
                        icon,
                        context,
                        live_enabled,
                        live_revision: 0,
                        latest_live: None,
                        sent_live: None,
                        last_activity: Instant::now(),
                        last_viz: None,
                        pending_level: None,
                        delivery_reply: None,
                        delivery_deadline: None,
                        failed_closed_error: None,
                    },
                );
                (self.on_event)(BrokerEvent::Destination {
                    id: local_id,
                    icon: None,
                });
            }
        }
    }

    fn on_start_result(
        &mut self,
        local_id: u64,
        accepted: bool,
        message: Option<String>,
        reply: Option<mpsc::Sender<Result<(), String>>>,
    ) {
        let res = (|| {
            let (backend, broker_id) = {
                let Some(session) = self.sessions.get(&local_id) else {
                    return Err("session already ended".to_string());
                };
                let Some(broker_id) = session.broker_id.clone() else {
                    return Err("session already ended".to_string());
                };
                if session.phase != ManagedPhase::Starting {
                    return Err("session is not in starting phase".to_string());
                }
                (session.backend, broker_id)
            };
            let Some(provider) = self.provider_for(backend) else {
                return Err("dictation broker disconnected".to_string());
            };
            let msg = if accepted {
                None
            } else {
                message.map(|m| sanitize_diag(&m))
            };
            match provider.start_result(&broker_id, accepted, msg) {
                Ok(()) => {
                    if accepted {
                        if let Some(session) = self.sessions.get_mut(&local_id) {
                            session.phase = ManagedPhase::Capturing;
                            session.last_activity = Instant::now();
                            session.sync_live_enabled();
                        }
                    } else {
                        if let Some(session) = self.sessions.remove(&local_id) {
                            session.live_enabled.store(false, Ordering::Release);
                        }
                        if let Some(slot) = self.slot_mut(backend) {
                            slot.by_broker_id.remove(&broker_id);
                        }
                    }
                    Ok(())
                }
                Err(ApiClientError::Broker(err)) => {
                    if let Some(session) = self.sessions.remove(&local_id) {
                        session.live_enabled.store(false, Ordering::Release);
                    }
                    if let Some(slot) = self.slot_mut(backend) {
                        slot.by_broker_id.remove(&broker_id);
                    }
                    Err(err.to_string())
                }
                Err(err) => {
                    let msg = err.to_string();
                    self.handle_disconnect(backend, &msg);
                    Err(msg)
                }
            }
        })();
        if let Some(reply) = reply {
            let _ = reply.send(res);
        }
        if accepted {
            self.flush_live_transcript(local_id);
        }
    }

    fn on_live_transcript(&mut self, local_id: u64, stable: String, tentative: String) {
        let should_flush = {
            let Some(session) = self.sessions.get_mut(&local_id) else {
                return;
            };
            if session.broker_id.is_none()
                || session.routing == RoutingState::Uncaptured
                || !matches!(session.phase, ManagedPhase::Capturing | ManagedPhase::Processing)
            {
                return;
            }
            session.latest_live = Some((stable, tentative));
            session.routing == RoutingState::Captured
                && session.has_feature(FEATURE_LIVE_TRANSCRIPT)
        };
        if should_flush {
            self.flush_live_transcript(local_id);
        }
    }

    fn flush_live_transcript(&mut self, local_id: u64) {
        let Some(backend) = self.sessions.get(&local_id).map(|s| s.backend) else {
            return;
        };
        let Some(provider) = self.provider_for(backend) else {
            return;
        };
        let to_send = {
            let Some(session) = self.sessions.get_mut(&local_id) else {
                return;
            };
            if session.routing != RoutingState::Captured
                || !session.has_feature(FEATURE_LIVE_TRANSCRIPT)
                || !matches!(session.phase, ManagedPhase::Capturing | ManagedPhase::Processing)
            {
                return;
            }
            let Some(broker_id) = session.broker_id.clone() else {
                return;
            };
            let Some((stable, tentative)) = session.latest_live.clone() else {
                return;
            };
            if session
                .sent_live
                .as_ref()
                .is_some_and(|(s, t)| *s == stable && *t == tentative)
            {
                return;
            }
            if session.live_revision >= MAX_LIVE_REVISION {
                return;
            }
            session.live_revision += 1;
            Some((broker_id, session.live_revision, stable, tentative))
        };

        let Some((broker_id, revision, stable, tentative)) = to_send else {
            return;
        };
        let transcript = LiveTranscript {
            revision,
            stable: stable.clone(),
            tentative: tentative.clone(),
            acked_edit_revision: None,
        };
        match provider.live_transcript(&broker_id, transcript) {
            Ok(()) => {
                if let Some(session) = self.sessions.get_mut(&local_id) {
                    session.last_activity = Instant::now();
                    session.sent_live = Some((stable, tentative));
                }
            }
            Err(ApiClientError::Broker(err)) => {
                self.handle_session_api_error(local_id, backend, &broker_id, &err);
            }
            Err(err) => {
                self.handle_disconnect(backend, &err.to_string());
            }
        }
    }

    fn on_status(&mut self, local_id: u64, mut status: ProviderStatus) {
        let Some(backend) = self.sessions.get(&local_id).map(|s| s.backend) else {
            return;
        };
        let Some(provider) = self.provider_for(backend) else {
            return;
        };
        let broker_id = {
            let Some(session) = self.sessions.get_mut(&local_id) else {
                return;
            };
            let Some(broker_id) = session.broker_id.clone() else {
                return;
            };
            if !matches!(session.phase, ManagedPhase::Capturing | ManagedPhase::Processing) {
                return;
            }
            // RFC §5.4.3: phase never transitions backward from processing to capturing.
            if session.phase == ManagedPhase::Processing
                && status.phase == SessionPhase::Capturing
            {
                return;
            }
            // Keep uncaptured sessions alive through Processing so local ASR
            // `complete(post_process: true)` can run separate DDP processor stages.
            if status.phase == SessionPhase::Processing {
                session.phase = ManagedPhase::Processing;
                session.pending_level = None;
                session.sync_live_enabled();
            }
            broker_id
        };

        status.message = status.message.map(|m| sanitize_diag(&m));
        match provider.status(&broker_id, status) {
            Ok(()) => {
                if let Some(s) = self.sessions.get_mut(&local_id) {
                    s.last_activity = Instant::now();
                }
            }
            Err(ApiClientError::Broker(err)) => {
                self.handle_session_api_error(local_id, backend, &broker_id, &err);
            }
            Err(err) => {
                self.handle_disconnect(backend, &err.to_string());
            }
        }
    }

    fn on_resolve_end(
        &mut self,
        local_id: u64,
        request_id: u64,
        accepted: bool,
        code: Option<String>,
        message: Option<String>,
        reply: mpsc::Sender<Result<(), String>>,
    ) {
        let res = (|| {
            let (backend, broker_id) = {
                let Some(session) = self.sessions.get(&local_id) else {
                    return Err("unknown session".to_string());
                };
                let Some(broker_id) = session.broker_id.clone() else {
                    return Err("session has no active broker binding".to_string());
                };
                if session.phase != ManagedPhase::Capturing {
                    return Err("session is not capturing".to_string());
                }
                (session.backend, broker_id)
            };
            let Some(provider) = self.provider_for(backend) else {
                return Err("dictation broker disconnected".to_string());
            };
            let sanitized_msg = if accepted {
                None
            } else {
                message.map(|m| sanitize_diag(&m))
            };
            let reject_code = if accepted { None } else { code };
            match provider.resolve_end(&broker_id, request_id, accepted, reject_code, sanitized_msg)
            {
                Ok(()) => {
                    if let Some(session) = self.sessions.get_mut(&local_id) {
                        session.last_activity = Instant::now();
                        if accepted {
                            session.phase = ManagedPhase::Processing;
                            session.pending_level = None;
                            session.sync_live_enabled();
                        }
                    }
                    Ok(())
                }
                Err(ApiClientError::Broker(err)) => Err(err.to_string()),
                Err(err) => {
                    let msg = err.to_string();
                    self.handle_disconnect(backend, &msg);
                    Err(msg)
                }
            }
        })();
        let _ = reply.send(res);
    }

    fn on_complete(
        &mut self,
        local_id: u64,
        transcript: Transcript,
        post_process: bool,
        reply: mpsc::Sender<Delivery>,
    ) {
        let Some(backend) = self.sessions.get(&local_id).map(|s| s.backend) else {
            let _ = reply.send(Err("unknown dictation session".into()));
            return;
        };
        let provider = self.provider_for(backend);

        let Some(session) = self.sessions.get_mut(&local_id) else {
            let _ = reply.send(Err("unknown dictation session".into()));
            return;
        };

        if let Some(err) = session.failed_closed_error.take() {
            session.live_enabled.store(false, Ordering::Release);
            self.sessions.remove(&local_id);
            let _ = reply.send(Err(err));
            return;
        }

        // RFC §7.4: when an uncaptured session needs no post-processing (e.g.
        // Wispr Cloud), cancel it cleanly without sending private text through
        // the Broker. Also fall back immediately if no Broker session is bound.
        if session.routing == RoutingState::Uncaptured
            && (!post_process || session.broker_id.is_none() || provider.is_none())
        {
            session.live_enabled.store(false, Ordering::Release);
            let broker_id = session.broker_id.take();
            let cancel_needed = matches!(
                session.phase,
                ManagedPhase::Capturing | ManagedPhase::Processing
            );
            self.sessions.remove(&local_id);
            if let Some(broker_id) = broker_id {
                if let Some(slot) = self.slot_mut(backend) {
                    slot.by_broker_id.remove(&broker_id);
                }
                if cancel_needed {
                    if let Some(provider) = provider.as_ref() {
                        let _ = provider.cancel(&broker_id, None, None);
                    }
                }
            }
            let _ = reply.send(Ok(DeliveryOutcome::Fallback(None)));
            return;
        }

        let Some(provider) = provider else {
            session.live_enabled.store(false, Ordering::Release);
            self.sessions.remove(&local_id);
            let _ = reply.send(Err("dictation broker disconnected".into()));
            return;
        };
        let Some(broker_id) = session.broker_id.clone() else {
            session.live_enabled.store(false, Ordering::Release);
            self.sessions.remove(&local_id);
            let _ = reply.send(Err("dictation session already terminated".into()));
            return;
        };

        session.live_enabled.store(false, Ordering::Release);
        match provider.complete_with_options(&broker_id, transcript, Some(post_process)) {
            Ok(()) => {
                if let Some(session) = self.sessions.get_mut(&local_id) {
                    session.phase = ManagedPhase::Delivering;
                    session.pending_level = None;
                    session.latest_live = None;
                    session.sync_live_enabled();
                    session.delivery_reply = Some(reply);
                    let timeout = if post_process {
                        POST_PROCESS_DELIVERY_SAFETY_TIMEOUT
                    } else {
                        DELIVERY_SAFETY_TIMEOUT
                    };
                    session.delivery_deadline = Some(Instant::now() + timeout);
                }
            }
            Err(ApiClientError::Broker(err)) => {
                if let Some(slot) = self.slot_mut(backend) {
                    slot.by_broker_id.remove(&broker_id);
                }
                let uncaptured = self
                    .sessions
                    .remove(&local_id)
                    .is_some_and(|s| s.routing == RoutingState::Uncaptured);
                if uncaptured {
                    let _ = reply.send(Ok(DeliveryOutcome::Fallback(None)));
                } else {
                    let _ = reply.send(Err(err.to_string()));
                }
            }
            Err(err) => {
                if let Some(session) = self.sessions.get_mut(&local_id) {
                    session.delivery_reply = Some(reply);
                }
                self.handle_disconnect(backend, &err.to_string());
            }
        }
    }

    fn on_cancel(&mut self, local_id: u64, code: Option<String>, message: Option<String>) {
        let Some(session) = self.sessions.remove(&local_id) else {
            return;
        };
        let backend = session.backend;
        session.live_enabled.store(false, Ordering::Release);
        let Some(broker_id) = session.broker_id else {
            return;
        };
        if let Some(slot) = self.slot_mut(backend) {
            slot.by_broker_id.remove(&broker_id);
        }
        let Some(provider) = self.provider_for(backend) else {
            return;
        };
        let sanitized_msg = message.map(|m| sanitize_diag(&m));
        match session.phase {
            ManagedPhase::Starting => {
                if let Err(err) = provider.start_result(
                    &broker_id,
                    false,
                    sanitized_msg.or_else(|| Some("cancelled".into())),
                ) {
                    if !matches!(err, ApiClientError::Broker(_)) {
                        self.handle_disconnect(backend, &err.to_string());
                    }
                }
            }
            ManagedPhase::Capturing | ManagedPhase::Processing => {
                if let Err(err) = provider.cancel(&broker_id, code, sanitized_msg) {
                    if !matches!(err, ApiClientError::Broker(_)) {
                        self.handle_disconnect(backend, &err.to_string());
                    }
                }
            }
            ManagedPhase::Delivering | ManagedPhase::Done => {}
        }
    }

    fn on_provider_event(&mut self, backend: Backend, event: ProviderEvent) {
        match event {
            ProviderEvent::StartSession {
                session: broker_id,
                captured,
                target,
                context,
                features,
                reason,
            } => {
                let Some(inner) = self.weak_inner.upgrade() else {
                    if let Some(provider) = self.provider_for(backend) {
                        let _ = provider.start_result(
                            &broker_id,
                            false,
                            Some("provider shutting down".into()),
                        );
                    }
                    return;
                };
                let local_id = NEXT_LOCAL_ID.fetch_add(1, Ordering::Relaxed);
                let decoded_icon = target
                    .as_ref()
                    .and_then(|app| app.icon_png.as_deref())
                    .and_then(|png| crate::icon::Icon::load(png).ok())
                    .map(Arc::new);
                let active_features = if captured { features } else { Vec::new() };
                let initial_context = if captured
                    && active_features.iter().any(|f| f == FEATURE_CONTEXT)
                {
                    context
                } else {
                    None
                };
                let level = Arc::new(LevelSlot::default());
                let icon = Arc::new(Mutex::new(decoded_icon));
                let context_shared = Arc::new(Mutex::new(initial_context));
                let live_enabled = Arc::new(AtomicBool::new(
                    captured && active_features.iter().any(|f| f == FEATURE_LIVE_TRANSCRIPT),
                ));
                if let Some(slot) = self.slot_mut(backend) {
                    slot.by_broker_id.insert(broker_id.clone(), local_id);
                }
                self.sessions.insert(
                    local_id,
                    ManagedSession {
                        backend,
                        broker_id: Some(broker_id),
                        phase: ManagedPhase::Starting,
                        routing: if captured {
                            RoutingState::Captured
                        } else {
                            RoutingState::OfferPending
                        },
                        active_features,
                        level: Arc::clone(&level),
                        icon: Arc::clone(&icon),
                        context: Arc::clone(&context_shared),
                        live_enabled: Arc::clone(&live_enabled),
                        live_revision: 0,
                        latest_live: None,
                        sent_live: None,
                        last_activity: Instant::now(),
                        last_viz: None,
                        pending_level: None,
                        delivery_reply: None,
                        delivery_deadline: None,
                        failed_closed_error: None,
                    },
                );
                (self.on_event)(BrokerEvent::StartSession(IncomingStart {
                    id: local_id,
                    backend,
                    captured,
                    reason,
                    inner,
                    level,
                    icon,
                    context: context_shared,
                    live_enabled,
                    resolved: false,
                }));
            }
            ProviderEvent::TargetUpdated {
                session: broker_id,
                captured,
                target,
                context,
                features,
            } => {
                let Some(&local_id) = self
                    .slot(backend)
                    .and_then(|s| s.by_broker_id.get(&broker_id))
                else {
                    return;
                };
                let decoded_icon = if captured {
                    target
                        .as_ref()
                        .and_then(|app| app.icon_png.as_deref())
                        .and_then(|png| crate::icon::Icon::load(png).ok())
                        .map(Arc::new)
                } else {
                    None
                };
                let should_flush_live = {
                    let Some(session) = self.sessions.get_mut(&local_id) else {
                        return;
                    };
                    if captured {
                        session.routing = RoutingState::Captured;
                        session.active_features = features;
                        let new_ctx = if session.has_feature(FEATURE_CONTEXT) {
                            context
                        } else {
                            None
                        };
                        *session.context.lock().unwrap() = new_ctx;
                        *session.icon.lock().unwrap() = decoded_icon.clone();
                        session.sync_live_enabled();
                        session.has_feature(FEATURE_LIVE_TRANSCRIPT)
                    } else {
                        session.routing = RoutingState::Uncaptured;
                        session.active_features.clear();
                        session.pending_level = None;
                        session.latest_live = None;
                        *session.context.lock().unwrap() = None;
                        *session.icon.lock().unwrap() = None;
                        session.sync_live_enabled();
                        false
                    }
                };
                if should_flush_live {
                    self.flush_live_transcript(local_id);
                }
                (self.on_event)(BrokerEvent::Destination {
                    id: local_id,
                    icon: decoded_icon,
                });
            }
            ProviderEvent::Context {
                session: broker_id,
                context,
            } => {
                if let Some(&local_id) = self
                    .slot(backend)
                    .and_then(|s| s.by_broker_id.get(&broker_id))
                {
                    if let Some(session) = self.sessions.get(&local_id) {
                        *session.context.lock().unwrap() = context;
                    }
                }
            }
            ProviderEvent::EndRequested {
                session: broker_id,
                request_id,
            } => {
                if let Some(&local_id) = self
                    .slot(backend)
                    .and_then(|s| s.by_broker_id.get(&broker_id))
                {
                    if self
                        .sessions
                        .get(&local_id)
                        .is_some_and(|s| s.phase == ManagedPhase::Capturing)
                    {
                        (self.on_event)(BrokerEvent::EndRequested {
                            id: local_id,
                            request_id,
                        });
                    }
                }
            }
            ProviderEvent::ProcessSession { .. } | ProviderEvent::LiveTranscriptEdit { .. } => {}
            ProviderEvent::Finished {
                session: broker_id,
                applied,
                transcript,
                message,
            } => {
                let Some(local_id) = self
                    .slot_mut(backend)
                    .and_then(|s| s.by_broker_id.remove(&broker_id))
                else {
                    return;
                };
                if let Some(mut session) = self.sessions.remove(&local_id) {
                    session.live_enabled.store(false, Ordering::Release);
                    let result = if applied {
                        Ok(DeliveryOutcome::Applied)
                    } else if session.routing == RoutingState::Captured {
                        Err(message
                            .unwrap_or_else(|| "application did not apply dictation".into()))
                    } else {
                        Ok(DeliveryOutcome::Fallback(transcript))
                    };
                    if let Some(reply) = session.delivery_reply.take() {
                        let _ = reply.send(result);
                    }
                }
            }
            ProviderEvent::Ended {
                session: broker_id,
                code,
                message,
            } => {
                let Some(local_id) = self
                    .slot_mut(backend)
                    .and_then(|s| s.by_broker_id.remove(&broker_id))
                else {
                    return;
                };
                if code == ended_codes::INSUFFICIENT_SECURITY {
                    let Some(session) = self.sessions.get_mut(&local_id) else {
                        return;
                    };
                    let was_starting = session.phase == ManagedPhase::Starting;
                    session.broker_id = None;
                    session.phase = ManagedPhase::Done;
                    session.pending_level = None;
                    session.latest_live = None;
                    session.delivery_deadline = None;
                    session.sync_live_enabled();
                    let err_msg = message
                        .clone()
                        .unwrap_or_else(|| format!("dictation session ended ({code})"));
                    if let Some(reply) = session.delivery_reply.take() {
                        let _ = reply.send(Err(err_msg));
                        self.sessions.remove(&local_id);
                    } else if was_starting {
                        self.sessions.remove(&local_id);
                    } else {
                        session.failed_closed_error = Some(err_msg);
                    }
                    (self.on_event)(BrokerEvent::SecurityRejected {
                        id: local_id,
                        backend,
                        message,
                    });
                    return;
                }
                let notify_abort = {
                    let Some(session) = self.sessions.get_mut(&local_id) else {
                        return;
                    };
                    let was_capturing = session.phase == ManagedPhase::Capturing;
                    let was_starting = session.phase == ManagedPhase::Starting;
                    session.broker_id = None;
                    session.phase = ManagedPhase::Done;
                    session.pending_level = None;
                    session.latest_live = None;
                    session.delivery_deadline = None;
                    session.sync_live_enabled();
                    let err_msg = message
                        .clone()
                        .unwrap_or_else(|| format!("dictation session ended ({code})"));
                    if let Some(reply) = session.delivery_reply.take() {
                        let result = if session.routing == RoutingState::Uncaptured {
                            if matches!(
                                code.as_str(),
                                ended_codes::USER_CANCELLED | ended_codes::NO_SPEECH
                            ) {
                                Ok(DeliveryOutcome::Applied)
                            } else {
                                Ok(DeliveryOutcome::Fallback(None))
                            }
                        } else {
                            Err(err_msg)
                        };
                        let _ = reply.send(result);
                        self.sessions.remove(&local_id);
                        return;
                    }
                    if was_starting {
                        self.sessions.remove(&local_id);
                        return;
                    }
                    if session.routing != RoutingState::Uncaptured {
                        session.failed_closed_error = Some(err_msg);
                    }
                    was_capturing
                        && matches!(
                            code.as_str(),
                            ended_codes::USER_CANCELLED
                                | ended_codes::CONSUMER_DISCONNECTED
                                | ended_codes::TIMEOUT
                        )
                };
                if notify_abort {
                    (self.on_event)(BrokerEvent::SessionEnded {
                        id: local_id,
                        code,
                        message,
                    });
                }
            }
            ProviderEvent::Disconnected { code, message } => {
                let reason = message.unwrap_or(code);
                self.handle_disconnect(backend, &reason);
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use dictation_api::wire::{
        encode_error, encode_event, encode_ok, parse_raw_command, read_frame,
    };
    use dictation_api::{
        status_codes, ApiError, ApplicationInfo, BeginReply, EmptyOk, Endpoint, HelloReply,
        ProviderRequest, Transport, PROTOCOL_MAJOR, PROTOCOL_MINOR,
    };
    use image::ImageEncoder;
    use std::io::{BufReader, Write};
    use std::os::unix::net::{UnixListener, UnixStream};

    fn test_icon_png(rgba: [u8; 4]) -> String {
        let img = image::RgbaImage::from_pixel(8, 8, image::Rgba(rgba));
        let mut bytes = Vec::new();
        image::codecs::png::PngEncoder::new(&mut bytes)
            .write_image(
                img.as_raw(),
                img.width(),
                img.height(),
                image::ExtendedColorType::Rgba8,
            )
            .unwrap();
        dictation_api::encode_png_base64(&bytes).unwrap()
    }

    #[derive(Clone, Copy)]
    enum Scenario {
        Accepted,
        Declined,
        DeclinedProcessed,
        Rejected,
        Disconnect,
        LostOffer,
        CancelledOffer,
        PendingOffer,
        SlowOffer,
        SlowViz,
    }

    struct MockBroker {
        _home: tempfile::TempDir,
        endpoint: PathBuf,
        requests: mpsc::Receiver<ProviderRequest>,
        worker: Option<std::thread::JoinHandle<()>>,
    }

    impl MockBroker {
        fn new(scenario: Scenario) -> Self {
            let home = tempfile::tempdir().unwrap();
            let sock = home.path().join("provider.sock");
            let endpoint = home.path().join("endpoint.json");
            let listener = UnixListener::bind(&sock).unwrap();
            std::fs::write(
                &endpoint,
                serde_json::to_vec(&Endpoint {
                    major: PROTOCOL_MAJOR,
                    minor: PROTOCOL_MINOR,
                    transport: Transport::Unix,
                    consumer: None,
                    provider: Some(sock.to_string_lossy().into_owned()),
                })
                .unwrap(),
            )
            .unwrap();
            let (tx, requests) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut counter = 0u64;
                loop {
                    let frame = match read_frame(&mut reader) {
                        Ok(Some(f)) => f,
                        _ => return,
                    };
                    let cmd = parse_raw_command(&frame).unwrap();
                    let req = cmd.parse_provider_request().unwrap();
                    let _ = tx.send(req.clone());
                    if matches!(scenario, Scenario::SlowViz)
                        && matches!(req, ProviderRequest::Visualization { .. })
                    {
                        std::thread::sleep(Duration::from_millis(200));
                    }
                    match req {
                        ProviderRequest::Hello {
                            major,
                            minor,
                            features,
                            ..
                        } => {
                            assert_eq!(major, PROTOCOL_MAJOR);
                            assert_eq!(minor, PROTOCOL_MINOR);
                            write_all(
                                &mut stream,
                                &encode_ok(
                                    cmd.id,
                                    &HelloReply {
                                        major: PROTOCOL_MAJOR,
                                        minor: PROTOCOL_MINOR,
                                        features,
                                        security_levels: None,
                                    },
                                )
                                .unwrap(),
                            );
                        }
                        ProviderRequest::Begin => {
                            counter += 1;
                            let sid = format!("s-{counter}");
                            write_all(
                                &mut stream,
                                &encode_ok(
                                    cmd.id,
                                    &BeginReply {
                                        session: sid.clone(),
                                    },
                                )
                                .unwrap(),
                            );
                            if matches!(scenario, Scenario::LostOffer) {
                                return;
                            }
                            if matches!(scenario, Scenario::PendingOffer) {
                                continue;
                            }
                            if matches!(scenario, Scenario::SlowOffer) {
                                // Emit TargetUpdated only after complete arrives, or after 100 ms.
                                std::thread::sleep(Duration::from_millis(100));
                            }
                            if matches!(scenario, Scenario::CancelledOffer) {
                                std::thread::sleep(Duration::from_millis(50));
                                write_all(
                                    &mut stream,
                                    &encode_event(&ProviderEvent::Ended {
                                        session: sid,
                                        code: ended_codes::USER_CANCELLED.into(),
                                        message: Some("offer withdrawn".into()),
                                    })
                                    .unwrap(),
                                );
                                return;
                            }
                            let captured =
                                !matches!(scenario, Scenario::Declined | Scenario::DeclinedProcessed);
                            write_all(
                                &mut stream,
                                &encode_event(&ProviderEvent::TargetUpdated {
                                    session: sid,
                                    captured,
                                    target: captured.then(|| ApplicationInfo {
                                        id: "org.test.editor".into(),
                                        name: "Editor".into(),
                                        icon_png: Some(test_icon_png([255, 0, 0, 255])),
                                    }),
                                    context: None,
                                    features: if captured {
                                        vec![
                                            FEATURE_VISUALIZATION.into(),
                                            FEATURE_LIVE_TRANSCRIPT.into(),
                                            FEATURE_END_INTENT.into(),
                                            FEATURE_CONTEXT.into(),
                                        ]
                                    } else {
                                        Vec::new()
                                    },
                                })
                                .unwrap(),
                            );
                        }
                        ProviderRequest::Complete { session, .. } => {
                            write_all(&mut stream, &encode_ok(cmd.id, &EmptyOk {}).unwrap());
                            if matches!(scenario, Scenario::Disconnect) {
                                return;
                            }
                            let applied = !matches!(
                                scenario,
                                Scenario::Rejected
                                    | Scenario::Declined
                                    | Scenario::DeclinedProcessed
                            );
                            let refined = matches!(scenario, Scenario::DeclinedProcessed).then(
                                || Transcript {
                                    text: "refined fallback".into(),
                                    submit: true,
                                    acked_edit_revision: None,
                                },
                            );
                            write_all(
                                &mut stream,
                                &encode_event(&ProviderEvent::Finished {
                                    session,
                                    applied,
                                    transcript: refined,
                                    message: matches!(scenario, Scenario::Rejected)
                                        .then(|| "field destroyed".into()),
                                })
                                .unwrap(),
                            );
                        }
                        ProviderRequest::Cancel { .. } => {
                            write_all(&mut stream, &encode_ok(cmd.id, &EmptyOk {}).unwrap());
                            return;
                        }
                        _ => {
                            write_all(&mut stream, &encode_ok(cmd.id, &EmptyOk {}).unwrap());
                        }
                    }
                }
            });
            Self {
                _home: home,
                endpoint,
                requests,
                worker: Some(worker),
            }
        }

        fn client(&self) -> (BrokerClient, mpsc::Receiver<BrokerEvent>) {
            let (tx, rx) = mpsc::channel();
            let client = BrokerClient::start_with(
                Some(self.endpoint.clone()),
                false,
                Duration::from_millis(50),
                Duration::from_millis(100),
                move |event| {
                    let _ = tx.send(event);
                },
            );
            (client, rx)
        }

        fn request(&self) -> ProviderRequest {
            self.requests.recv_timeout(Duration::from_secs(3)).unwrap()
        }
    }

    impl Drop for MockBroker {
        fn drop(&mut self) {
            if let Some(worker) = self.worker.take() {
                let _ = worker.join();
            }
        }
    }

    fn write_all(stream: &mut UnixStream, bytes: &[u8]) {
        let _ = stream.write_all(bytes).and_then(|()| stream.flush());
    }

    #[test]
    fn captured_session_negotiates_visualization_and_acknowledges_delivery() {
        let broker = MockBroker::new(Scenario::Accepted);
        let (client, events) = broker.client();
        let session = client.begin(Backend::Wispr);
        let icon = match events.recv_timeout(Duration::from_secs(3)).unwrap() {
            BrokerEvent::Destination { icon, .. } => icon,
            _ => panic!("expected destination event"),
        };
        assert!(icon.is_some());
        assert!(matches!(
            broker.request(),
            ProviderRequest::Hello {
                major: 0,
                minor: 1,
                ..
            }
        ));
        assert!(matches!(broker.request(), ProviderRequest::Begin));
        session.level(0.4);
        assert!(matches!(
            broker.request(),
            ProviderRequest::Visualization { session, frame }
                if session == "s-1" && (frame.level - 0.4).abs() < 1e-6 && frame.bands.is_none()
        ));
        assert_eq!(
            session.complete("direct dictation", true),
            Ok(DeliveryOutcome::Applied)
        );
        assert!(matches!(
            broker.request(),
            ProviderRequest::Complete {
                session,
                transcript,
                post_process: Some(true),
            } if session == "s-1" && transcript.text == "direct dictation" && transcript.submit
        ));
        drop(client);
    }

    #[test]
    fn empty_transcript_with_submit_completes_and_without_submit_cancels_no_speech() {
        let broker = MockBroker::new(Scenario::Accepted);
        let (client, events) = broker.client();

        // 1. Empty text with submit=true MUST call complete({ text: "", submit: true }).
        let session = client.begin(Backend::Wispr);
        let _ = events.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(matches!(broker.request(), ProviderRequest::Hello { .. }));
        assert!(matches!(broker.request(), ProviderRequest::Begin));
        assert_eq!(session.complete("   ", true), Ok(DeliveryOutcome::Applied));
        assert!(matches!(
            broker.request(),
            ProviderRequest::Complete {
                session,
                transcript,
                post_process: Some(true),
            } if session == "s-1" && transcript.text.is_empty() && transcript.submit
        ));

        // 2. Empty text with submit=false MUST call cancel(code: "no_speech").
        let session2 = client.begin(Backend::Wispr);
        let _ = events.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(matches!(broker.request(), ProviderRequest::Begin));
        assert_eq!(session2.complete("  ", false), Ok(DeliveryOutcome::Applied));
        assert!(matches!(
            broker.request(),
            ProviderRequest::Cancel { session, code, .. }
                if session == "s-2" && code.as_deref() == Some(ended_codes::NO_SPEECH)
        ));
        drop(client);
    }

    #[test]
    fn slow_broker_visualization_never_blocks_the_microphone_thread() {
        let broker = MockBroker::new(Scenario::SlowViz);
        let (client, events) = broker.client();
        let session = client.begin(Backend::Wispr);
        let _ = events.recv_timeout(Duration::from_secs(3)).unwrap();
        broker.request();
        broker.request();
        session.level(0.4);
        assert!(matches!(
            broker.request(),
            ProviderRequest::Visualization { .. }
        ));
        let start = Instant::now();
        session.level(0.8);
        assert!(start.elapsed() < Duration::from_millis(100));
        assert_eq!(
            session.complete("still recording", false),
            Ok(DeliveryOutcome::Applied)
        );
        drop(client);
    }

    #[test]
    fn unavailable_or_declining_broker_allows_normal_typing() {
        let home = tempfile::tempdir().unwrap();
        let client = BrokerClient::start_with(
            Some(home.path().join("missing.json")),
            false,
            Duration::from_secs(60),
            Duration::from_secs(60),
            |_| {},
        );
        let session = client.begin(Backend::Wispr);
        assert_eq!(
            session.complete("ordinary", false),
            Ok(DeliveryOutcome::Fallback(None))
        );
        drop(client);

        let broker = MockBroker::new(Scenario::Declined);
        let (client, events) = broker.client();
        let session = client.begin(Backend::Wispr);
        let icon = match events.recv_timeout(Duration::from_secs(3)).unwrap() {
            BrokerEvent::Destination { icon, .. } => icon,
            _ => panic!("expected destination event"),
        };
        assert!(icon.is_none());
        assert_eq!(
            session.complete("ordinary", false),
            Ok(DeliveryOutcome::Fallback(None))
        );
        drop(client);
    }

    #[test]
    fn post_process_flag_routes_local_and_cloud_and_returns_uncaptured_refined_transcript() {
        // 1. Captured cloud dictation sends post_process: false.
        let broker = MockBroker::new(Scenario::Accepted);
        let (client, events) = broker.client();
        let cloud_session = client.begin(Backend::Wispr);
        let _ = events.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(matches!(broker.request(), ProviderRequest::Hello { .. }));
        assert!(matches!(broker.request(), ProviderRequest::Begin));
        assert_eq!(
            cloud_session.complete_with_post_process("already cleaned", false, false),
            Ok(DeliveryOutcome::Applied)
        );
        assert!(matches!(
            broker.request(),
            ProviderRequest::Complete {
                session,
                transcript,
                post_process: Some(false),
            } if session == "s-1" && transcript.text == "already cleaned"
        ));
        drop(client);

        // 2. Uncaptured local dictation stays alive through Processing, sends
        //    complete(post_process: true), and returns the refined transcript.
        let processed = MockBroker::new(Scenario::DeclinedProcessed);
        let (client, events) = processed.client();
        let local_session = client.begin(Backend::Wispr);
        let _ = events.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(matches!(processed.request(), ProviderRequest::Hello { .. }));
        assert!(matches!(processed.request(), ProviderRequest::Begin));
        local_session.processing_with(status_codes::TRANSCRIBING);
        assert!(matches!(
            processed.request(),
            ProviderRequest::Status { session, status }
                if session == "s-1" && status.phase == SessionPhase::Processing
        ));
        assert_eq!(
            local_session.complete_with_post_process("raw local", false, true),
            Ok(DeliveryOutcome::Fallback(Some(Transcript {
                text: "refined fallback".into(),
                submit: true,
                acked_edit_revision: None,
            })))
        );
        assert!(matches!(
            processed.request(),
            ProviderRequest::Complete {
                session,
                transcript,
                post_process: Some(true),
            } if session == "s-1" && transcript.text == "raw local"
        ));
        drop(client);
    }

    #[test]
    fn uncertain_or_rejected_delivery_never_allows_global_typing() {
        for scenario in [
            Scenario::Rejected,
            Scenario::Disconnect,
            Scenario::LostOffer,
            Scenario::CancelledOffer,
        ] {
            let broker = MockBroker::new(scenario);
            let (client, _) = broker.client();
            let session = client.begin(Backend::Wispr);
            let (done, completed) = mpsc::channel();
            std::thread::spawn(move || {
                let _ = done.send(session.complete("keep out of other windows", false));
            });
            assert!(
                completed
                    .recv_timeout(Duration::from_secs(3))
                    .expect("a failed offer must resolve even if completion arrived before target_updated")
                    .is_err()
            );
            drop(client);
        }
    }

    #[test]
    fn short_dictation_and_processing_preserve_order_without_more_visualization() {
        let broker = MockBroker::new(Scenario::SlowOffer);
        let (client, _) = broker.client();
        let session = client.begin(Backend::Wispr);
        session.processing_with(status_codes::UPLOADING);
        session.level(0.9);
        assert_eq!(session.complete("short", false), Ok(DeliveryOutcome::Applied));
        assert!(matches!(broker.request(), ProviderRequest::Hello { .. }));
        assert!(matches!(broker.request(), ProviderRequest::Begin));
        assert!(matches!(
            broker.request(),
            ProviderRequest::Status { session, status }
                if session == "s-1"
                    && status.phase == SessionPhase::Processing
                    && status.code.as_deref() == Some(status_codes::UPLOADING)
        ));
        assert!(matches!(broker.request(), ProviderRequest::Complete { .. }));
        drop(client);
    }

    #[test]
    fn dropping_recording_cancels_captured_or_pending_offer() {
        for scenario in [Scenario::Accepted, Scenario::PendingOffer] {
            let broker = MockBroker::new(scenario);
            let (client, events) = broker.client();
            let session = client.begin(Backend::Wispr);
            assert!(matches!(broker.request(), ProviderRequest::Hello { .. }));
            assert!(matches!(broker.request(), ProviderRequest::Begin));
            if matches!(scenario, Scenario::Accepted) {
                let _ = events.recv_timeout(Duration::from_secs(3)).unwrap();
            }
            drop(session);
            assert!(matches!(
                broker.request(),
                ProviderRequest::Cancel { session, .. } if session == "s-1"
            ));
            drop(client);
        }
    }

    #[test]
    fn heartbeat_keeps_processing_session_alive_and_stops_on_complete() {
        let broker = MockBroker::new(Scenario::Accepted);
        let (client, events) = broker.client();
        let session = client.begin(Backend::Wispr);
        let _ = events.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(matches!(broker.request(), ProviderRequest::Hello { .. }));
        assert!(matches!(broker.request(), ProviderRequest::Begin));
        session.processing_with(status_codes::UPLOADING);
        assert!(matches!(
            broker.request(),
            ProviderRequest::Status { session, .. } if session == "s-1"
        ));
        // Within ~700 ms, a heartbeat MUST arrive (interval is 500 ms).
        let hb = broker
            .requests
            .recv_timeout(Duration::from_millis(1200))
            .expect("heartbeat during Processing");
        assert!(matches!(hb, ProviderRequest::Heartbeat { session } if session == "s-1"));
        assert_eq!(session.complete("done", false), Ok(DeliveryOutcome::Applied));
        assert!(matches!(broker.request(), ProviderRequest::Complete { .. }));
        // No further heartbeats after complete.
        assert!(broker
            .requests
            .recv_timeout(Duration::from_millis(700))
            .is_err());
        drop(client);
    }

    #[test]
    fn start_session_target_updated_context_end_requested_and_stale_resolve_end() {
        let home = tempfile::tempdir().unwrap();
        let sock = home.path().join("provider.sock");
        let endpoint = home.path().join("endpoint.json");
        let listener = UnixListener::bind(&sock).unwrap();
        std::fs::write(
            &endpoint,
            serde_json::to_vec(&Endpoint {
                major: PROTOCOL_MAJOR,
                minor: PROTOCOL_MINOR,
                transport: Transport::Unix,
                consumer: None,
                provider: Some(sock.to_string_lossy().into_owned()),
            })
            .unwrap(),
        )
        .unwrap();

        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());

            // 1. hello
            let frame = read_frame(&mut reader).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            let req = cmd.parse_provider_request().unwrap();
            let features = match req {
                ProviderRequest::Hello { features, .. } => features,
                other => panic!("expected hello, got {other:?}"),
            };
            write_all(
                &mut stream,
                &encode_ok(
                    cmd.id,
                    &HelloReply {
                        major: PROTOCOL_MAJOR,
                        minor: PROTOCOL_MINOR,
                        features: features.clone(),
                        security_levels: None,
                    },
                )
                .unwrap(),
            );

            // 2. Broker sends start_session with target icon and initial context.
            write_all(
                &mut stream,
                &encode_event(&ProviderEvent::StartSession {
                    session: "s-start".into(),
                    captured: true,
                    target: Some(ApplicationInfo {
                        id: "org.app.one".into(),
                        name: "App One".into(),
                        icon_png: Some(test_icon_png([0, 255, 0, 255])),
                    }),
                    context: Some(DictationContext {
                        field_kind: Some("chat".into()),
                        before_cursor: Some("Hi ".into()),
                        ..Default::default()
                    }),
                    features: features.clone(),
                    reason: None,
                })
                .unwrap(),
            );

            // 3. Expect start_result(accepted: true).
            let frame = read_frame(&mut reader).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            assert!(matches!(
                cmd.parse_provider_request().unwrap(),
                ProviderRequest::StartResult {
                    session,
                    accepted: true,
                    ..
                } if session == "s-start"
            ));
            write_all(&mut stream, &encode_ok(cmd.id, &EmptyOk {}).unwrap());

            // 4. Mid-session claim transfer: target_updated replaces icon and clears context!
            write_all(
                &mut stream,
                &encode_event(&ProviderEvent::TargetUpdated {
                    session: "s-start".into(),
                    captured: true,
                    target: Some(ApplicationInfo {
                        id: "org.app.two".into(),
                        name: "App Two".into(),
                        icon_png: Some(test_icon_png([0, 0, 255, 255])),
                    }),
                    context: None,
                    features: vec![FEATURE_END_INTENT.into(), FEATURE_CONTEXT.into()],
                })
                .unwrap(),
            );

            // 5. Mid-session context update.
            write_all(
                &mut stream,
                &encode_event(&ProviderEvent::Context {
                    session: "s-start".into(),
                    context: Some(DictationContext {
                        field_kind: Some("code".into()),
                        ..Default::default()
                    }),
                })
                .unwrap(),
            );

            // 6. Broker sends stale end_requested(1), rejects resolve_end(1, accepted: true)
            //    with invalid_state, then sends fresh end_requested(2) and accepts resolve_end(2).
            write_all(
                &mut stream,
                &encode_event(&ProviderEvent::EndRequested {
                    session: "s-start".into(),
                    request_id: 1,
                })
                .unwrap(),
            );
            let frame = read_frame(&mut reader).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            assert!(matches!(
                cmd.parse_provider_request().unwrap(),
                ProviderRequest::ResolveEnd {
                    session,
                    request_id: 1,
                    accepted: true,
                    ..
                } if session == "s-start"
            ));
            write_all(
                &mut stream,
                &encode_error(cmd.id, &ApiError::new("invalid_state", "stale end request"))
                    .unwrap(),
            );

            write_all(
                &mut stream,
                &encode_event(&ProviderEvent::EndRequested {
                    session: "s-start".into(),
                    request_id: 2,
                })
                .unwrap(),
            );
            let frame = read_frame(&mut reader).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            assert!(matches!(
                cmd.parse_provider_request().unwrap(),
                ProviderRequest::ResolveEnd {
                    session,
                    request_id: 2,
                    accepted: true,
                    ..
                } if session == "s-start"
            ));
            write_all(&mut stream, &encode_ok(cmd.id, &EmptyOk {}).unwrap());

            // 7. Complete and finish.
            let frame = read_frame(&mut reader).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            assert!(matches!(
                cmd.parse_provider_request().unwrap(),
                ProviderRequest::Complete {
                    session,
                    transcript,
                    ..
                } if session == "s-start" && transcript.text == "transferred"
            ));
            write_all(&mut stream, &encode_ok(cmd.id, &EmptyOk {}).unwrap());
            write_all(
                &mut stream,
                &encode_event(&ProviderEvent::Finished {
                    session: "s-start".into(),
                    applied: true,
                    transcript: None,
                    message: None,
                })
                .unwrap(),
            );
        });

        let (ev_tx, ev_rx) = mpsc::channel();
        let client = BrokerClient::start_with(
            Some(endpoint),
            false,
            Duration::from_millis(50),
            Duration::from_millis(100),
            move |ev| {
                let _ = ev_tx.send(ev);
            },
        );

        let incoming = match ev_rx.recv_timeout(Duration::from_secs(3)).unwrap() {
            BrokerEvent::StartSession(s) => s,
            _ => panic!("expected StartSession"),
        };
        let session = incoming.accept().unwrap();
        assert_eq!(
            session.icon().unwrap().pixels.get_pixel(32, 32).0,
            [0, 255, 0, 255]
        );
        assert_eq!(
            session.context().unwrap().field_kind.as_deref(),
            Some("chat")
        );

        // Wait for claim TargetUpdated (icon switches to blue, context cleared then updated to code).
        let updated_icon = match ev_rx.recv_timeout(Duration::from_secs(3)).unwrap() {
            BrokerEvent::Destination { id, icon } if id == session.id => icon.unwrap(),
            _ => panic!("expected Destination update"),
        };
        assert_eq!(updated_icon.pixels.get_pixel(32, 32).0, [0, 0, 255, 255]);

        // Wait for first EndRequested (stale -> Broker rejects with invalid_state).
        match ev_rx.recv_timeout(Duration::from_secs(3)).unwrap() {
            BrokerEvent::EndRequested { id, request_id: 1 } if id == session.id => {}
            _ => panic!("expected EndRequested(1)"),
        }
        assert_eq!(
            session.context().unwrap().field_kind.as_deref(),
            Some("code")
        );
        assert!(client.resolve_end(session.id, 1, true, None, None).is_err());

        // Second EndRequested succeeds.
        match ev_rx.recv_timeout(Duration::from_secs(3)).unwrap() {
            BrokerEvent::EndRequested { id, request_id: 2 } if id == session.id => {}
            _ => panic!("expected EndRequested(2)"),
        }
        assert!(client.resolve_end(session.id, 2, true, None, None).is_ok());

        assert_eq!(
            session.complete("transferred", false),
            Ok(DeliveryOutcome::Applied)
        );
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn live_transcript_negotiates_deduplicates_and_increments_revisions() {
        let broker = MockBroker::new(Scenario::Accepted);
        let (client, events) = broker.client();
        let session = client.begin(Backend::Wispr);
        let _ = events.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(session.wants_live_transcript());
        assert!(matches!(
            broker.request(),
            ProviderRequest::Hello { features, .. }
                if features.iter().any(|f| f == FEATURE_LIVE_TRANSCRIPT)
        ));
        assert!(matches!(broker.request(), ProviderRequest::Begin));

        session.live_transcript("", "hello");
        // Identical duplicate MUST be suppressed without burning a revision.
        session.live_transcript("", "hello");
        session.live_transcript("Hello ", "world");
        session.processing_with(status_codes::TRANSCRIBING);
        session.live_transcript("Hello world.", "");

        assert!(matches!(
            broker.request(),
            ProviderRequest::LiveTranscript { session, transcript }
                if session == "s-1"
                    && transcript.revision == 1
                    && transcript.stable.is_empty()
                    && transcript.tentative == "hello"
        ));
        assert!(matches!(
            broker.request(),
            ProviderRequest::LiveTranscript { session, transcript }
                if session == "s-1"
                    && transcript.revision == 2
                    && transcript.stable == "Hello "
                    && transcript.tentative == "world"
        ));
        assert!(matches!(
            broker.request(),
            ProviderRequest::Status { session, status }
                if session == "s-1" && status.phase == SessionPhase::Processing
        ));
        assert!(matches!(
            broker.request(),
            ProviderRequest::LiveTranscript { session, transcript }
                if session == "s-1"
                    && transcript.revision == 3
                    && transcript.stable == "Hello world."
                    && transcript.tentative.is_empty()
        ));

        assert_eq!(
            session.complete("Hello world.", false),
            Ok(DeliveryOutcome::Applied)
        );
        assert!(matches!(broker.request(), ProviderRequest::Complete { .. }));
        drop(client);
    }

    #[test]
    fn live_transcript_suppressed_without_feature_or_uncaptured_and_flushed_on_claim() {
        // 1. Declined (uncaptured) session without post-processing MUST never
        //    send live_transcript and cancels cleanly without transmitting text.
        let declined = MockBroker::new(Scenario::Declined);
        let (client, events) = declined.client();
        let session = client.begin(Backend::Wispr);
        let _ = events.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(!session.wants_live_transcript());
        session.live_transcript("private", "");
        assert_eq!(
            session.complete_with_post_process("private", false, false),
            Ok(DeliveryOutcome::Fallback(None))
        );
        assert!(matches!(declined.request(), ProviderRequest::Hello { .. }));
        assert!(matches!(declined.request(), ProviderRequest::Begin));
        assert!(matches!(declined.request(), ProviderRequest::Cancel { .. }));
        drop(client);

        // 2. Consumer without live_transcript suppresses sends; claim transfer
        //    to a Consumer with live_transcript flips wants_live_transcript and
        //    flushes the buffered latest transcript immediately.
        let home = tempfile::tempdir().unwrap();
        let sock = home.path().join("provider.sock");
        let endpoint = home.path().join("endpoint.json");
        let listener = UnixListener::bind(&sock).unwrap();
        std::fs::write(
            &endpoint,
            serde_json::to_vec(&Endpoint {
                major: PROTOCOL_MAJOR,
                minor: PROTOCOL_MINOR,
                transport: Transport::Unix,
                consumer: None,
                provider: Some(sock.to_string_lossy().into_owned()),
            })
            .unwrap(),
        )
        .unwrap();

        let (stage_tx, stage_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());

            let frame = read_frame(&mut reader).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            let features = match cmd.parse_provider_request().unwrap() {
                ProviderRequest::Hello { features, .. } => features,
                other => panic!("expected hello, got {other:?}"),
            };
            write_all(
                &mut stream,
                &encode_ok(
                    cmd.id,
                    &HelloReply {
                        major: PROTOCOL_MAJOR,
                        minor: PROTOCOL_MINOR,
                        features,
                        security_levels: None,
                    },
                )
                .unwrap(),
            );

            let frame = read_frame(&mut reader).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            assert!(matches!(
                cmd.parse_provider_request().unwrap(),
                ProviderRequest::Begin
            ));
            write_all(
                &mut stream,
                &encode_ok(
                    cmd.id,
                    &BeginReply {
                        session: "s-claim".into(),
                    },
                )
                .unwrap(),
            );
            // First target does NOT support live_transcript.
            write_all(
                &mut stream,
                &encode_event(&ProviderEvent::TargetUpdated {
                    session: "s-claim".into(),
                    captured: true,
                    target: Some(ApplicationInfo {
                        id: "org.no.live".into(),
                        name: "No Live".into(),
                        icon_png: None,
                    }),
                    context: None,
                    features: vec![FEATURE_VISUALIZATION.into()],
                })
                .unwrap(),
            );

            // Wait until the test buffers a live update while unnegotiated,
            // then claim-transfer to a Consumer that DOES support live_transcript.
            stage_rx.recv_timeout(Duration::from_secs(3)).unwrap();
            write_all(
                &mut stream,
                &encode_event(&ProviderEvent::TargetUpdated {
                    session: "s-claim".into(),
                    captured: true,
                    target: Some(ApplicationInfo {
                        id: "org.with.live".into(),
                        name: "With Live".into(),
                        icon_png: None,
                    }),
                    context: None,
                    features: vec![FEATURE_LIVE_TRANSCRIPT.into()],
                })
                .unwrap(),
            );

            // The buffered live transcript MUST flush immediately as revision 1.
            let frame = read_frame(&mut reader).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            assert!(matches!(
                cmd.parse_provider_request().unwrap(),
                ProviderRequest::LiveTranscript { session, transcript }
                    if session == "s-claim"
                        && transcript.revision == 1
                        && transcript.stable == "buffered text"
                        && transcript.tentative.is_empty()
            ));
            write_all(&mut stream, &encode_ok(cmd.id, &EmptyOk {}).unwrap());

            let frame = read_frame(&mut reader).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            assert!(matches!(
                cmd.parse_provider_request().unwrap(),
                ProviderRequest::Complete { .. }
            ));
            write_all(&mut stream, &encode_ok(cmd.id, &EmptyOk {}).unwrap());
            write_all(
                &mut stream,
                &encode_event(&ProviderEvent::Finished {
                    session: "s-claim".into(),
                    applied: true,
                    transcript: None,
                    message: None,
                })
                .unwrap(),
            );
        });

        let (ev_tx, ev_rx) = mpsc::channel();
        let client = BrokerClient::start_with(
            Some(endpoint),
            false,
            Duration::from_millis(50),
            Duration::from_millis(100),
            move |ev| {
                let _ = ev_tx.send(ev);
            },
        );
        let session = client.begin(Backend::Wispr);
        let _ = ev_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(!session.wants_live_transcript());
        session.live_transcript("buffered text", "");
        // Give the worker a moment to process the buffered update before claim.
        std::thread::sleep(Duration::from_millis(40));
        stage_tx.send(()).unwrap();
        let _ = ev_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert!(session.wants_live_transcript());
        assert_eq!(
            session.complete("buffered text", false),
            Ok(DeliveryOutcome::Applied)
        );
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn dual_provider_routes_wispr_and_local_independently_and_gracefully_handles_missing_local() {
        // 1. Without a local slot, begin(Backend::Local) falls back cleanly without panicking.
        let broker = MockBroker::new(Scenario::Accepted);
        let (client, events) = broker.client();
        let local_session = client.begin(Backend::Local);
        assert!(matches!(
            events.recv_timeout(Duration::from_secs(3)).unwrap(),
            BrokerEvent::Destination { icon: None, .. }
        ));
        assert_eq!(
            local_session.complete("local without slot", false),
            Ok(DeliveryOutcome::Fallback(None))
        );
        drop(client);

        // 2. With has_local = true, both "Wispr Flow" and "Wispr Flow Local" connect
        //    persistently, route begin/complete independently, tag IncomingStart with
        //    backend + reason, and isolate disconnects per provider slot.
        let home = tempfile::tempdir().unwrap();
        let sock = home.path().join("provider.sock");
        let endpoint = home.path().join("endpoint.json");
        let listener = UnixListener::bind(&sock).unwrap();
        std::fs::write(
            &endpoint,
            serde_json::to_vec(&Endpoint {
                major: PROTOCOL_MAJOR,
                minor: PROTOCOL_MINOR,
                transport: Transport::Unix,
                consumer: None,
                provider: Some(sock.to_string_lossy().into_owned()),
            })
            .unwrap(),
        )
        .unwrap();

        let (wispr_done_tx, wispr_done_rx) = mpsc::channel();
        let server = std::thread::spawn(move || {
            let mut conns = HashMap::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let frame = read_frame(&mut reader).unwrap().unwrap();
                let cmd = parse_raw_command(&frame).unwrap();
                let (name, features) = match cmd.parse_provider_request().unwrap() {
                    ProviderRequest::Hello { name, features, .. } => (name, features),
                    other => panic!("expected hello, got {other:?}"),
                };
                write_all(
                    &mut stream,
                    &encode_ok(
                        cmd.id,
                        &HelloReply {
                            major: PROTOCOL_MAJOR,
                            minor: PROTOCOL_MINOR,
                            features,
                            security_levels: Some(vec!["online".into(), "offline".into()]),
                        },
                    )
                    .unwrap(),
                );
                conns.insert(name, (stream, reader));
            }
            assert!(conns.contains_key(PROVIDER_NAME_WISPR));
            assert!(conns.contains_key(PROVIDER_NAME_LOCAL));

            let (mut wispr_s, mut wispr_r) = conns.remove(PROVIDER_NAME_WISPR).unwrap();
            let (mut local_s, mut local_r) = conns.remove(PROVIDER_NAME_LOCAL).unwrap();

            // Wispr begin -> s-wispr
            let frame = read_frame(&mut wispr_r).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            assert!(matches!(
                cmd.parse_provider_request().unwrap(),
                ProviderRequest::Begin
            ));
            write_all(
                &mut wispr_s,
                &encode_ok(cmd.id, &BeginReply { session: "s-wispr".into() }).unwrap(),
            );
            write_all(
                &mut wispr_s,
                &encode_event(&ProviderEvent::TargetUpdated {
                    session: "s-wispr".into(),
                    captured: true,
                    target: None,
                    context: None,
                    features: Vec::new(),
                })
                .unwrap(),
            );

            // Local begin -> s-local
            let frame = read_frame(&mut local_r).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            assert!(matches!(
                cmd.parse_provider_request().unwrap(),
                ProviderRequest::Begin
            ));
            write_all(
                &mut local_s,
                &encode_ok(cmd.id, &BeginReply { session: "s-local".into() }).unwrap(),
            );
            write_all(
                &mut local_s,
                &encode_event(&ProviderEvent::TargetUpdated {
                    session: "s-local".into(),
                    captured: true,
                    target: None,
                    context: None,
                    features: Vec::new(),
                })
                .unwrap(),
            );

            // Drop the Wispr connection mid-flight: Local session MUST stay unaffected!
            drop(wispr_r);
            drop(wispr_s);
            let _ = wispr_done_tx.send(());

            // Local completes cleanly despite Wispr disconnect.
            let frame = read_frame(&mut local_r).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            assert!(matches!(
                cmd.parse_provider_request().unwrap(),
                ProviderRequest::Complete { session, transcript, .. }
                    if session == "s-local" && transcript.text == "still alive"
            ));
            write_all(&mut local_s, &encode_ok(cmd.id, &EmptyOk {}).unwrap());
            write_all(
                &mut local_s,
                &encode_event(&ProviderEvent::Finished {
                    session: "s-local".into(),
                    applied: true,
                    transcript: None,
                    message: None,
                })
                .unwrap(),
            );

            // Send security_switch StartSession on Local and verify reason + backend.
            write_all(
                &mut local_s,
                &encode_event(&ProviderEvent::StartSession {
                    session: "s-switch".into(),
                    captured: false,
                    target: None,
                    context: None,
                    features: Vec::new(),
                    reason: Some(dictation_api::start_reasons::SECURITY_SWITCH.into()),
                })
                .unwrap(),
            );
            let frame = read_frame(&mut local_r).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            assert!(matches!(
                cmd.parse_provider_request().unwrap(),
                ProviderRequest::StartResult {
                    session,
                    accepted: true,
                    ..
                } if session == "s-switch"
            ));
            write_all(&mut local_s, &encode_ok(cmd.id, &EmptyOk {}).unwrap());
            write_all(
                &mut local_s,
                &encode_event(&ProviderEvent::TargetUpdated {
                    session: "s-switch".into(),
                    captured: true,
                    target: None,
                    context: None,
                    features: Vec::new(),
                })
                .unwrap(),
            );
            let frame = read_frame(&mut local_r).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            assert!(matches!(
                cmd.parse_provider_request().unwrap(),
                ProviderRequest::Complete { session, .. } if session == "s-switch"
            ));
            write_all(&mut local_s, &encode_ok(cmd.id, &EmptyOk {}).unwrap());
            write_all(
                &mut local_s,
                &encode_event(&ProviderEvent::Finished {
                    session: "s-switch".into(),
                    applied: true,
                    transcript: None,
                    message: None,
                })
                .unwrap(),
            );
        });

        let (ev_tx, ev_rx) = mpsc::channel();
        let client = BrokerClient::start_with(
            Some(endpoint),
            true,
            Duration::from_secs(60),
            Duration::from_secs(60),
            move |ev| {
                let _ = ev_tx.send(ev);
            },
        );

        let w = client.begin(Backend::Wispr);
        assert!(matches!(
            ev_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            BrokerEvent::Destination { id, .. } if id == w.id
        ));
        let l = client.begin(Backend::Local);
        assert!(matches!(
            ev_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            BrokerEvent::Destination { id, .. } if id == l.id
        ));

        wispr_done_rx.recv_timeout(Duration::from_secs(3)).unwrap();
        // Give the Wispr pump a moment to observe EOF and disconnect Wispr only.
        std::thread::sleep(Duration::from_millis(50));
        assert!(w.complete("dropped", false).is_err());
        assert_eq!(
            l.complete("still alive", false),
            Ok(DeliveryOutcome::Applied)
        );

        let incoming = match ev_rx.recv_timeout(Duration::from_secs(3)).unwrap() {
            BrokerEvent::StartSession(s) => s,
            _ => panic!("expected security_switch StartSession"),
        };
        assert_eq!(incoming.backend, Backend::Local);
        assert_eq!(
            incoming.reason.as_deref(),
            Some(dictation_api::start_reasons::SECURITY_SWITCH)
        );
        let switched = incoming.accept().unwrap();
        assert!(matches!(
            ev_rx.recv_timeout(Duration::from_secs(3)).unwrap(),
            BrokerEvent::Destination { id, .. } if id == switched.id
        ));
        assert_eq!(
            switched.complete("secure", false),
            Ok(DeliveryOutcome::Applied)
        );
        drop(client);
        server.join().unwrap();
    }

    #[test]
    fn insufficient_security_on_begin_and_ended_emits_security_rejected_without_disconnecting() {
        let home = tempfile::tempdir().unwrap();
        let sock = home.path().join("provider.sock");
        let endpoint = home.path().join("endpoint.json");
        let listener = UnixListener::bind(&sock).unwrap();
        std::fs::write(
            &endpoint,
            serde_json::to_vec(&Endpoint {
                major: PROTOCOL_MAJOR,
                minor: PROTOCOL_MINOR,
                transport: Transport::Unix,
                consumer: None,
                provider: Some(sock.to_string_lossy().into_owned()),
            })
            .unwrap(),
        )
        .unwrap();

        let server = std::thread::spawn(move || {
            // Only ONE accept: if either security rejection disconnected the
            // provider, the subsequent begin() would hang waiting for accept.
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());

            // 1. Handshake
            let frame = read_frame(&mut reader).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            let features = match cmd.parse_provider_request().unwrap() {
                ProviderRequest::Hello { features, .. } => features,
                other => panic!("expected hello, got {other:?}"),
            };
            write_all(
                &mut stream,
                &encode_ok(
                    cmd.id,
                    &HelloReply {
                        major: PROTOCOL_MAJOR,
                        minor: PROTOCOL_MINOR,
                        features,
                        security_levels: Some(vec!["online".into(), "offline".into()]),
                    },
                )
                .unwrap(),
            );

            // 2. First begin -> proactive ApiError(insufficient_security).
            let frame = read_frame(&mut reader).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            assert!(matches!(
                cmd.parse_provider_request().unwrap(),
                ProviderRequest::Begin
            ));
            write_all(
                &mut stream,
                &encode_error(
                    cmd.id,
                    &ApiError::new(
                        error_codes::INSUFFICIENT_SECURITY,
                        "focused app requires offline",
                    ),
                )
                .unwrap(),
            );

            // 3. Second begin on the SAME persistent connection succeeds, then
            //    receives Ended(insufficient_security) during Capturing.
            let frame = read_frame(&mut reader).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            assert!(matches!(
                cmd.parse_provider_request().unwrap(),
                ProviderRequest::Begin
            ));
            write_all(
                &mut stream,
                &encode_ok(cmd.id, &BeginReply { session: "s-reactive".into() }).unwrap(),
            );
            write_all(
                &mut stream,
                &encode_event(&ProviderEvent::Ended {
                    session: "s-reactive".into(),
                    code: ended_codes::INSUFFICIENT_SECURITY.into(),
                    message: Some("consumer requires offline".into()),
                })
                .unwrap(),
            );

            // 4. Third begin on the SAME connection enters Delivering, then
            //    Ended(insufficient_security) unblocks delivery_reply fail-closed.
            let frame = read_frame(&mut reader).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            assert!(matches!(
                cmd.parse_provider_request().unwrap(),
                ProviderRequest::Begin
            ));
            write_all(
                &mut stream,
                &encode_ok(
                    cmd.id,
                    &BeginReply {
                        session: "s-delivering".into(),
                    },
                )
                .unwrap(),
            );
            let frame = read_frame(&mut reader).unwrap().unwrap();
            let cmd = parse_raw_command(&frame).unwrap();
            assert!(matches!(
                cmd.parse_provider_request().unwrap(),
                ProviderRequest::Complete { session, .. } if session == "s-delivering"
            ));
            write_all(&mut stream, &encode_ok(cmd.id, &EmptyOk {}).unwrap());
            write_all(
                &mut stream,
                &encode_event(&ProviderEvent::Ended {
                    session: "s-delivering".into(),
                    code: ended_codes::INSUFFICIENT_SECURITY.into(),
                    message: Some("blocked in delivery".into()),
                })
                .unwrap(),
            );
        });

        let (ev_tx, ev_rx) = mpsc::channel();
        let client = BrokerClient::start_with(
            Some(endpoint),
            false,
            Duration::from_secs(60),
            Duration::from_secs(60),
            move |ev| {
                let _ = ev_tx.send(ev);
            },
        );

        // Proactive rejection on begin
        let s1 = client.begin(Backend::Wispr);
        match ev_rx.recv_timeout(Duration::from_secs(3)).unwrap() {
            BrokerEvent::SecurityRejected {
                id,
                backend,
                message,
            } => {
                assert_eq!(id, s1.id);
                assert_eq!(backend, Backend::Wispr);
                assert_eq!(message.as_deref(), Some("focused app requires offline"));
            }
            _ => panic!("expected SecurityRejected from begin"),
        }
        assert!(
            s1.complete("must fail closed", false).is_err(),
            "security-rejected begin must never fall back to global typing"
        );

        // Reactive rejection via Ended(insufficient_security) on the SAME connection
        let s2 = client.begin(Backend::Wispr);
        match ev_rx.recv_timeout(Duration::from_secs(3)).unwrap() {
            BrokerEvent::SecurityRejected {
                id,
                backend,
                message,
            } => {
                assert_eq!(id, s2.id);
                assert_eq!(backend, Backend::Wispr);
                assert_eq!(message.as_deref(), Some("consumer requires offline"));
            }
            _ => panic!("expected SecurityRejected from Ended"),
        }
        assert!(
            s2.complete("must fail closed", false).is_err(),
            "security-rejected session must fail closed"
        );

        // Ended(insufficient_security) while Delivering unblocks delivery_reply with Err
        let s3 = client.begin(Backend::Wispr);
        let s3_id = s3.id;
        assert!(s3.complete("blocked", false).is_err());
        match ev_rx.recv_timeout(Duration::from_secs(3)).unwrap() {
            BrokerEvent::SecurityRejected {
                id,
                backend,
                message,
            } => {
                assert_eq!(id, s3_id);
                assert_eq!(backend, Backend::Wispr);
                assert_eq!(message.as_deref(), Some("blocked in delivery"));
            }
            _ => panic!("expected SecurityRejected from Delivering Ended"),
        }

        drop(client);
        server.join().unwrap();
    }
}
