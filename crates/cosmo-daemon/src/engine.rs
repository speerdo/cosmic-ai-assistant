//! The engine: daemon state machine + turn handling.
//!
//! Phase 1 scope: `Say` runs the reasoning loop once `cosmo-reason` exists;
//! until then the engine executes locally-recognisable turns and holds
//! everything the gate parks, so the IPC surface and the CLI are real.
//!
//! ## Span names (plan §1.1 — agreed now, parsed by scripts/bench-*)
//!
//! One span per hop, named exactly:
//! - `turn` — the whole user turn
//! - `transcript` — (phase 3) audio → committed transcript
//! - `gate` — every gate verdict
//! - `tool` — every tool execution (`tool` field carries the name)
//! - `reason` — every model round trip
//! - `ack` — (phase 4) reflex dispatch → ack started
//! - `speak/synthesize`, `speak/push`, `speak/first_audio` — (phase 2) the
//!   spoken reply's hops (`speech.rs`, `cosmo-audio`)

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use std::time::Duration;

use tokio::sync::{broadcast, oneshot};
use tracing::Instrument;

use cosmo_config::Config;
use cosmo_gate::{
    ConfirmResult, Gate, LockSource, LockState, ParkedCall, UtteranceSource, Verdict,
};
use cosmo_mcp::McpHost;
use cosmo_reason::Progress;
use cosmo_reason::history::{self, Interruption};
use cosmo_reason::secret::ProviderKey;
use cosmo_reason::tools::ToolHost;

use crate::confirm::{self, Surroundings, Target};
use crate::hold_details;
use crate::speech::{DefaultSpeechKey, Speech, SpeechSink, SpeechStream, StateCell};
use crate::task::{Guarded, Task, Tasks, Working};
use crate::toolhost::DaemonToolHost;

/// How `announce` reaches the user (spec §2.7): spoken in the active voice
/// when speech is live, else — or if speaking fails — a desktop
/// notification, else only the log line the announcer always writes.
struct AnnounceDelivery {
    speech: Option<Arc<Speech>>,
}

impl cosmo_tools::announce::Delivery for AnnounceDelivery {
    fn deliver<'a>(
        &'a self,
        text: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            if let Some(speech) = &self.speech {
                match speech.announce(text).await {
                    Ok(()) => return,
                    Err(e) => tracing::warn!(error = %e, "announce not spoken; notifying instead"),
                }
            }
            if let Err(e) = notify(text).await {
                tracing::warn!(error = %e, "announce notification failed");
            }
        })
    }
}

/// `org.freedesktop.Notifications.Notify` on the session bus. Never a
/// ping: no sound (`suppress-sound`), low urgency, and it doesn't pile up
/// in the notification history (`transient`). Cosmo makes no noise the user
/// didn't ask for.
async fn notify(body: &str) -> zbus::Result<()> {
    use zbus::zvariant::Value;
    let conn = zbus::Connection::session().await?;
    let hints: std::collections::HashMap<&str, Value<'_>> = std::collections::HashMap::from([
        ("suppress-sound", Value::from(true)),
        ("urgency", Value::from(0u8)),
        ("transient", Value::from(true)),
    ]);
    conn.call_method(
        Some("org.freedesktop.Notifications"),
        "/org/freedesktop/Notifications",
        Some("org.freedesktop.Notifications"),
        "Notify",
        &(
            "Cosmo",
            0u32,
            "",
            "Cosmo",
            body,
            Vec::<&str>::new(),
            hints,
            8_000i32,
        ),
    )
    .await?;
    Ok(())
}

/// Lock policy mode (findings §L).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LockMode {
    /// logind `LockedHint` is authoritative (GNOME sets it; COSMIC today
    /// does not, so this mode must never be selected on COSMIC).
    LogindHint,
    /// COSMIC: deny lock-sensitive tools outright until a verified source
    /// exists. Fail-closed, not a bug.
    CosmicDenyAll,
}

/// The `Failed` reason of a task replaced by a new instruction.
const INTERRUPTED: &str = "interrupted";
/// The `Failed` reason of a task cut off by Stop.
const STOPPED: &str = "stopped";
/// How the `Failed` reason of a task past its deadline begins.
const TOO_LONG: &str = "ran out of time";
/// The `Failed` reason of an instruction given while paused.
const PAUSED: &str = "daemon is paused (cosmo toggle to resume)";
/// Shown for a spoken Stop that found nothing.
const NOTHING_TO_STOP: &str = "Nothing to stop.";
/// How long a reply that isn't spoken stays up on the overlay.
const NOTICE: Duration = Duration::from_secs(3);

/// Where to start the retained tail of `history` so the result is a *valid*
/// conversation, keeping at most `keep` messages.
///
/// A `role: "tool"` message is only meaningful as the answer to an assistant
/// message that announced that `tool_call` id. Cutting the window so it opens
/// on one leaves an orphan the chat-completions API rejects — so the cut
/// point walks forward past any leading tool results. Trimming a few extra
/// messages is free; poisoning every later turn is not.
fn tail_start(history: &[serde_json::Value], keep: usize) -> usize {
    let mut start = history.len().saturating_sub(keep);
    while start < history.len() && history[start]["role"] == "tool" {
        start += 1;
    }
    start
}

fn failed(reason: &str) -> TurnResult {
    TurnResult::Failed {
        reason: reason.into(),
    }
}

/// What a reasoning turn leaves for `finish_reasoning`.
struct Finished<'a> {
    /// Held until the history is saved and the result recorded.
    slot: tokio::sync::MutexGuard<'a, Option<cosmo_reason::Reasoner>>,
    source: UtteranceSource,
    provider: &'static str,
    usage: Option<cosmo_reason::TurnUsage>,
    /// Dropped before anything is published, so it no longer shows.
    working: Working,
    outcome: Result<Result<cosmo_reason::ToolOutcome, cosmo_reason::ReasonError>, Interruption>,
    history: Vec<serde_json::Value>,
    /// The history's length before the turn.
    before: usize,
    /// What the user asked; `None` for a task carrying on.
    text: Option<&'a str>,
    /// The approved tool a task carrying on has just run.
    ran: Option<String>,
    /// What to keep about the call the turn held.
    held: Option<HeldCall>,
    /// A tool call was running when the turn was cut.
    running: bool,
    spoken: Option<SpeechStream>,
    /// A harmless command came in while the turn ran.
    silenceable: bool,
}

/// What a turn is for.
enum Ask<'a> {
    /// The user said something.
    Say(&'a str),
    /// A held call has run: carry its task on. `ran` is the tool.
    CarryOn {
        task: Box<Unfinished>,
        ran: String,
        /// How often the history had grown when the call's result went in.
        history_writes: u64,
    },
}

/// An approved call that hasn't run yet.
struct Approved {
    parked: ParkedCall,
    held: HeldCall,
    /// Has it in hand from the moment it is approved.
    working: Working,
    /// Says why, if it is called off before it runs.
    called_off: oneshot::Receiver<&'static str>,
}

/// What the daemon keeps about a held call, next to the gate's own record of
/// its tool and exact arguments. In memory only: a restart loses both.
struct HeldCall {
    /// What it would act on, or why that couldn't be told.
    target: Result<Target, String>,
    /// The task to carry on once it has run; `None` for a hold no task made.
    task: Option<Unfinished>,
}

/// A task waiting on the user.
struct Unfinished {
    /// What its deadline still allows: waiting doesn't use it up.
    time_left: Duration,
    source: UtteranceSource,
    progress: Progress,
    /// The provider's name and address: only these may be sent the result.
    provider: (&'static str, String),
}

/// What an utterance came to for the oldest hold.
enum Heard {
    /// It approved the call of this token.
    Confirmed(String, Box<Option<Approved>>),
    /// Said where a confirmation needs the key.
    NeedsKey,
    Other,
}

/// What became of an approved call.
enum Approval {
    /// It ran (or was cut off while running).
    Ran {
        summary: String,
        continues: bool,
        /// What ran, as the hold showed it.
        details: HoldDetails,
    },
    /// It didn't, and this says why.
    NotRun(String),
    /// Running it failed in a way that doesn't say whether it ran.
    Unknown(String),
}

/// The least time a task carrying on is given, however little it had left.
const LEAST_TIME: Duration = Duration::from_secs(30);
/// How long an approved call waits for its window to have focus again, and how
/// long the window has to keep it.
const FOCUS_WAIT: (Duration, Duration) = (Duration::from_secs(10), Duration::from_millis(500));

fn endpoint_url(reasoner: &cosmo_reason::Reasoner) -> String {
    reasoner.endpoint().url.clone()
}

/// Why an approval's wait or checks ended early.
fn cut_short(why: Interruption) -> String {
    match why {
        Interruption::Stopped => STOPPED_IT,
        Interruption::Replaced => NEW_INSTRUCTION,
        Interruption::TooLong => "it ran out of time",
    }
    .into()
}

/// A failure notice for a task whose approved action had already run.
fn unchecked((sentence, reason): (String, String), ran: bool) -> (String, String) {
    if !ran {
        return (sentence, reason);
    }
    const NOTE: &str = " The action had already run; I couldn't check it.";
    (sentence + NOTE, reason + NOTE)
}

/// What calls off an approved call that hasn't run yet.
const STOPPED_IT: &str = "you stopped it";
const NEW_INSTRUCTION: &str = "you gave a new instruction";
const CANCELLED_IT: &str = "you cancelled it";

const PROVIDER_CHANGED: &str =
    "I ran it. The AI provider changed meanwhile, so I haven't sent it the result or checked it.";
const DROPPED: &str =
    "I ran it. That step has dropped out of the conversation, so I haven't checked it.";
const OWN_PANE: &str = "you're confirming from Cosmo's own terminal, which is where the command \
                        would be typed: confirm from another terminal, with the overlay, or by \
                        holding the key and saying \"confirm\"";

/// What a task that ran out of time says.
fn too_long_line(done: &[String], not_done: &[String]) -> String {
    let mut line = "I ran out of time and stopped.".to_owned();
    if done.is_empty() && not_done.is_empty() {
        line.push_str(" I hadn't done anything yet.");
        return line;
    }
    if !done.is_empty() {
        line.push_str(&format!(" Done: {}.", tool_names(done)));
    }
    if not_done.is_empty() {
        line.push_str(" I didn't get to an answer.");
    } else {
        line.push_str(&format!(" Not finished: {}.", tool_names(not_done)));
    }
    line
}

/// Tool names as words, each once, with how often.
fn tool_names(names: &[String]) -> String {
    let mut counted: Vec<(&str, usize)> = Vec::new();
    for name in names {
        match counted.iter_mut().find(|(n, _)| n == name) {
            Some((_, count)) => *count += 1,
            None => counted.push((name, 1)),
        }
    }
    counted
        .iter()
        .map(|&(name, count)| {
            let name = name.replace('_', " ");
            match count {
                1 => name,
                2 => format!("{name} twice"),
                n => format!("{name} {n} times"),
            }
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The holds a client may be told of: those with what they act on noted.
fn listed(gate: &Gate, held: &Mutex<HashMap<String, HeldCall>>) -> Vec<ParkedCall> {
    let held = held.lock().unwrap();
    let mut pending = gate.pending();
    pending.retain(|p| held.contains_key(&p.token));
    pending
}

/// logind `LockedHint` probe over the system bus.
struct LogindLock {
    conn: zbus::Connection,
    session_path: String,
}

impl LogindLock {
    async fn connect() -> anyhow::Result<Self> {
        let conn = zbus::Connection::system().await?;
        // $XDG_SESSION_ID, or (as a systemd user service, which lacks it)
        // logind's display session for this user.
        let session_path = crate::lock::session_path(&conn).await?;
        Ok(Self { conn, session_path })
    }
}

impl LockSource for LogindLock {
    fn probe(&self) -> LockState {
        let locked = zbus::block_on(async {
            use zbus::fdo::PropertiesProxy;
            let iface = PropertiesProxy::builder(&self.conn)
                .destination("org.freedesktop.login1")?
                .path(self.session_path.clone())?
                .interface("org.freedesktop.login1.Session")?
                .build()
                .await?;
            let value: zbus::zvariant::OwnedValue = iface
                .get("org.freedesktop.login1.Session".try_into()?, "LockedHint")
                .await?;
            Ok::<_, zbus::Error>(bool::try_from(&value)?)
        });
        match locked {
            Ok(true) => LockState::Locked,
            Ok(false) => LockState::Unlocked,
            Err(e) => {
                tracing::warn!(error = %e, "LockedHint probe failed; failing closed");
                LockState::Unknown
            }
        }
    }
}
use cosmo_ipc::{
    Command, ConfirmOutcome as IpcConfirmOutcome, DoctorCheck, DoctorReport, Event, HoldDetails,
    PendingHold, Response, State, StatusInfo, TurnResult,
};

/// Whether a local server is up and has `model`; the reason, with its fix,
/// when not.
async fn local_ready(url: &str, model: &str) -> Result<(), String> {
    match cosmo_reason::provider::local_models(url).await {
        Err(why) => Err(format!(
            "{why}: start a local model server (Ollama: ollama.com/download, then \
             `ollama serve`), or point api_base at yours"
        )),
        Ok(models) if !models.iter().any(|m| m == model) => Err(format!(
            "the local server doesn't have {model}: `ollama pull {model}`, or pick one it has \
             ({})",
            if models.is_empty() {
                "none yet".to_owned()
            } else {
                models.join(", ")
            }
        )),
        Ok(_) => Ok(()),
    }
}

/// Shared with the asynchronous browser sign-in completion task.
struct Reasoning {
    /// Sanitized diagnostic, retained through local turns until success or a settings change.
    recovery: Mutex<crate::ai_failure::Recovery>,
    /// The reasoning client, created on the first reasoning turn (the key
    /// is resolved then, not at start-up) and kept: its HTTP connection
    /// stays warm instead of a TLS handshake per turn (phase-5 spec §5.2).
    /// Async lock: held across the turn, so reasoning turns take turns.
    reasoner: tokio::sync::Mutex<Option<cosmo_reason::Reasoner>>,
    /// The last reasoning turn's usage, for `doctor`.
    last_usage: Mutex<Option<cosmo_reason::TurnUsage>>,
    /// The reasoning settings (provider, model, api_base, api_format):
    /// switchable while running (`Command::ReasoningSet`), unlike the rest
    /// of `cfg`. Everything reasoning reads them from here.
    reasoning_cfg: Mutex<Config>,
}

impl Reasoning {
    // Called under the reasoning lock, just like recording a turn's result.
    // Keep failed providers excluded from switch-back advice until success.
    fn clear_diagnostics(&self) {
        self.recovery.lock().unwrap().last_failure = None;
        *self.last_usage.lock().unwrap() = None;
    }

    async fn key_changed(&self, provider: &str) {
        let mut slot = self.reasoner.lock().await;
        if self.reasoning_cfg.lock().unwrap().provider == provider {
            *slot = None;
            self.clear_diagnostics();
        }
    }
}

pub struct Engine {
    cfg: Config,
    gate: Arc<Gate>,
    events: broadcast::Sender<Event>,
    state: Arc<StateCell>,
    paused: AtomicBool,
    version: &'static str,
    /// Lock policy mode from findings §L: `Logind` on GNOME (hint flips),
    /// `DenyAll` on COSMIC (logind stays `no` even when locked — upstream
    /// greeter never sets it — so sensitive tools are denied outright and
    /// the logind probe is not trusted).
    lock_mode: LockMode,
    logind: Option<LogindLock>,
    /// Combined agent + native tool host (None until the agent connects).
    tools: Mutex<Option<Arc<dyn ToolHost>>>,
    /// How many agent tools that host carries, for `doctor`.
    agent_tools: std::sync::atomic::AtomicUsize,
    /// Conversation history for the reasoning loop (compacted per turn by
    /// keeping only the tail; phase 5 replaces with the Realtime session).
    history: Mutex<Vec<serde_json::Value>>,
    /// Counts the times `history` has grown or been cleared; changed only
    /// with its lock held.
    history_writes: AtomicU64,
    /// Spoken replies; `None` when there is no audio sink (built without
    /// the `speech` feature, or PipeWire unreachable at startup).
    speech: Option<Arc<Speech>>,
    /// Why `speech` is `None`, for `doctor`.
    speech_absent: String,
    /// Hotword biasing for transcripts: installed app names today; phase 4
    /// adds the reflex phrases and per-app sets.
    #[cfg(feature = "ears")]
    hotwords: cosmo_stt::hotwords::Hotwords,
    /// Microphone, trigger key and speech models (phase 3). Set once, after
    /// the engine is shared, since the controller holds the engine.
    #[cfg(feature = "ears")]
    ears: OnceLock<crate::ears::Ears>,
    /// Why there are no ears, for `doctor` and `cosmo listen`.
    ears_absent: OnceLock<String>,
    /// The reflex path (phase 4): safe verbs, matched and carried out
    /// locally. Set once, after start-up; until then turns go to reasoning.
    reflex: OnceLock<crate::reflex::Reflex>,
    /// Numbers reflex tool calls for their events.
    reflex_calls: AtomicU64,
    ai: Arc<Reasoning>,
    /// Counts harmless commands taken without cancelling the task in hand:
    /// one may have silenced that task's reply.
    asides: AtomicU64,
    /// The user's last key press or `cosmo listen` cut off speech, so a
    /// "stop" said into that recording did find something.
    hushed: AtomicBool,
    /// The tasks in hand and what cuts them short (`crate::task`).
    tasks: Arc<Tasks>,
    /// A browser sign-in waiting for its browser; a new one replaces it.
    sign_in: Mutex<Option<tokio::task::AbortHandle>>,
    /// COSMIC's lock state, tracked live (`crate::lock`) once started. It
    /// sets the gate itself; without it COSMIC stays deny-all.
    lock_tracker: OnceLock<Arc<Mutex<crate::lock::Tracker>>>,
    /// Asked for the lock state instead of logind, when attached.
    lock_source: OnceLock<Arc<dyn cosmo_gate::LockSource>>,
    /// The desktop, for checking a held call's target.
    surroundings: OnceLock<Arc<dyn Surroundings>>,
    /// What is kept about each held call, by token. A hold is listed once it
    /// is in here ([`listed`]).
    held: Arc<Mutex<HashMap<String, HeldCall>>>,
    /// Set by [`Engine::shared`]: a task can only carry on if the engine can
    /// be handed to it.
    myself: OnceLock<Weak<Engine>>,
    focus_wait: OnceLock<(Duration, Duration)>,
    /// Holds a carried-on task back before it starts (tests).
    carry_on_pause: OnceLock<Arc<tokio::sync::Notify>>,
    /// Holds back the record of an approved call that didn't run (tests).
    refusal_pause: OnceLock<Arc<tokio::sync::Notify>>,
    /// Approved calls that haven't run yet, by token: a Stop, a new
    /// instruction or a cancel calls them off.
    approved: Mutex<HashMap<String, oneshot::Sender<&'static str>>>,
}

impl Engine {
    pub async fn new(cfg: Config, events: broadcast::Sender<Event>) -> Self {
        let logind = LogindLock::connect().await.ok();
        let lock_mode = match std::env::var("XDG_CURRENT_DESKTOP").as_deref() {
            Ok(d) if d.eq_ignore_ascii_case("COSMIC") => LockMode::CosmicDenyAll,
            _ => LockMode::LogindHint,
        };
        let tasks = Arc::new(Tasks::new());
        let gate = Arc::new(Gate::new());
        let state = Arc::new(StateCell::new(events.clone()));
        let held = Arc::new(Mutex::new(HashMap::new()));
        let (in_hand, parked, noted) = (Arc::clone(&tasks), Arc::clone(&gate), Arc::clone(&held));
        state.set_resting(move || {
            in_hand.state().unwrap_or_else(|| {
                if listed(&parked, &noted).is_empty() {
                    State::Idle
                } else {
                    State::Waiting
                }
            })
        });
        Self {
            ai: Arc::new(Reasoning {
                reasoning_cfg: Mutex::new(cfg.clone()),
                recovery: Mutex::default(),
                reasoner: tokio::sync::Mutex::new(None),
                last_usage: Mutex::new(None),
            }),
            tasks,
            sign_in: Mutex::new(None),
            lock_tracker: OnceLock::new(),
            lock_source: OnceLock::new(),
            surroundings: OnceLock::new(),
            held,
            myself: OnceLock::new(),
            focus_wait: OnceLock::new(),
            carry_on_pause: OnceLock::new(),
            refusal_pause: OnceLock::new(),
            approved: Mutex::new(HashMap::new()),
            cfg,
            gate,
            state,
            events,
            paused: AtomicBool::new(false),
            version: env!("CARGO_PKG_VERSION"),
            lock_mode,
            logind,
            tools: Mutex::new(None),
            agent_tools: std::sync::atomic::AtomicUsize::new(0),
            history: Mutex::new(Vec::new()),
            history_writes: AtomicU64::new(0),
            speech: None,
            speech_absent: "built without the `speech` feature".into(),
            #[cfg(feature = "ears")]
            hotwords: cosmo_stt::hotwords::curated(&cosmo_stt::hotwords::desktop_apps()),
            #[cfg(feature = "ears")]
            ears: OnceLock::new(),
            ears_absent: OnceLock::new(),
            reflex: OnceLock::new(),
            reflex_calls: AtomicU64::new(0),
            asides: AtomicU64::new(0),
            hushed: AtomicBool::new(false),
        }
    }

    /// Give the engine its ears (`crate::ears::start`).
    #[cfg(feature = "ears")]
    pub fn attach_ears(&self, ears: crate::ears::Ears) {
        let _ = self.ears.set(ears);
    }

    /// Give the engine its reflex path.
    pub fn attach_reflex(&self, reflex: crate::reflex::Reflex) {
        let _ = self.reflex.set(reflex);
    }

    /// What the reflex path makes of `text`, if it is sure enough to act.
    fn reflex_match(&self, text: &str) -> Option<cosmo_reflex::Intent> {
        let matched = self.reflex.get()?.matcher.match_text(text)?;
        if matched.confidence < cosmo_reflex::THRESHOLD {
            tracing::debug!(confidence = matched.confidence, intent = ?matched.intent, "reflex: below threshold, escalating");
            return None;
        }
        Some(matched.intent)
    }

    /// Carry out a reflex intent: `Some` if it handled the turn, `None` to
    /// escalate to reasoning, which happens when the action failed
    /// (blueprint §2's escalation rule: escalate rather than report the
    /// failure). `owns_state` is false while another task is in hand.
    async fn run_reflex(
        &self,
        intent: &cosmo_reflex::Intent,
        task: &Task,
        owns_state: bool,
    ) -> Option<TurnResult> {
        let reflex = self.reflex.get()?;
        let (tool, args) = intent.tool_call();
        // Defence in depth: reflex verbs are Allow by construction (the
        // gate test in cosmo-reflex), and are checked again here anyway.
        let annotations = cosmo_gate::Annotations {
            read_only: cosmo_reflex::Intent::READ_ONLY,
            destructive: cosmo_reflex::Intent::DESTRUCTIVE,
        };
        if self.gate.verdict_for_call(tool, &args, &annotations) != cosmo_gate::Verdict::Allow {
            tracing::error!(tool, "reflex: gate did not allow a reflex verb; escalating");
            return None;
        }
        let working = self.tasks.begin(task, State::Acting, false);
        let call_id = format!(
            "reflex-{}",
            self.reflex_calls.fetch_add(1, Ordering::Relaxed) + 1
        );
        let _ = self.events.send(Event::ToolStarted {
            call_id: call_id.clone(),
            tool: tool.to_owned(),
            args: args.to_string(),
        });
        if owns_state {
            self.set_state(State::Acting);
        }
        let started = std::time::Instant::now();
        // A new instruction leaves it to finish; Stop and the deadline don't.
        let outcome = task
            .run(
                false,
                reflex
                    .actuator
                    .act(intent)
                    .instrument(tracing::info_span!("ack", tool)),
            )
            .await;
        let latency_ms = started.elapsed().as_millis() as u64;
        let _commit = self.tasks.commit();
        // Nothing follows a Stop: clients take the action down on `Idle`.
        if !task.stopped() {
            let _ = self.events.send(Event::ToolFinished {
                call_id,
                tool: tool.to_owned(),
                ok: matches!(outcome, Ok(Ok(_))),
                latency_ms,
                summary: match &outcome {
                    Ok(Ok(s) | Err(s)) => s.clone(),
                    Err(_) => "cut off: outcome unknown".into(),
                },
            });
        }
        let action = intent.describe();
        // Over: what shows from here is whatever else is in hand.
        drop(working);
        match outcome {
            Ok(Ok(summary)) => {
                if task.stopped() {
                    return Some(failed(STOPPED));
                }
                if let (Some(speech), Some(ack)) = (&self.speech, intent.ack()) {
                    speech.play_phrase(ack);
                }
                tracing::info!(%action, latency_ms, "reflex");
                if task.superseded().is_none() {
                    // An action beside another task leaves what that one is
                    // saying, and a recording, alone.
                    if owns_state {
                        self.set_state(self.state.resting());
                    } else {
                        self.settle_state();
                    }
                }
                // A question's answer is the action's result.
                if intent.speaks()
                    && let Some(speech) = &self.speech
                {
                    speech.speak(summary.clone());
                }
                Some(TurnResult::Reflexed { action, summary })
            }
            // Stopped as it failed: it goes no further.
            Ok(Err(_)) if task.stopped() => Some(failed(STOPPED)),
            Ok(Err(why)) => {
                tracing::info!(%action, %why, "reflex action failed; escalating");
                None
            }
            Err(why) => Some(self.cut_off(task, why, &[], &[tool.to_owned()])),
        }
    }

    /// Record why there are no ears.
    pub fn ears_unavailable(&self, reason: String) {
        let _ = self.ears_absent.set(reason);
    }

    fn ears_absent(&self) -> String {
        self.ears_absent
            .get()
            .cloned()
            .unwrap_or_else(|| "built without the `ears` feature".into())
    }

    fn listen(&self) -> Response {
        #[cfg(feature = "ears")]
        if let Some(ears) = self.ears.get() {
            if self.paused.load(Ordering::SeqCst) {
                return Response::Error {
                    message: "daemon is paused (cosmo toggle to resume)".into(),
                };
            }
            if let Err(message) = ears.models().doctor().0.then_some(()).ok_or_else(|| {
                format!("speech recognition not ready: {}", ears.models().doctor().1)
            }) {
                return Response::Error { message };
            }
            return Response::Listening {
                active: ears.toggle(),
            };
        }
        Response::Error {
            message: format!("not listening — {}", self.ears_absent()),
        }
    }

    fn ears_check(&self) -> DoctorCheck {
        #[cfg(feature = "ears")]
        if let Some(ears) = self.ears.get() {
            let (models_ok, models) = ears.models().doctor();
            let (capture, keyboards) = ears.devices();
            let capture_ok = capture.as_ref().is_some_and(|c| c.streaming);
            let capture = match capture {
                Some(c) if c.streaming => format!(
                    "mic streaming (longest callback gap {} ms, {} reconnects)",
                    c.max_gap.as_millis(),
                    c.reconnects
                ),
                _ => "mic not streaming — is a PipeWire source available?".into(),
            };
            let key = if keyboards == 0 {
                format!(
                    "trigger key {}: no readable keyboard has it — if \
                     /dev/input/event* is permission denied, {}; \
                     `cosmo listen` still works",
                    self.cfg.trigger_key,
                    cosmo_hotkey::ACCESS_HINT
                )
            } else {
                format!(
                    "trigger key {} on {keyboards} keyboard{}",
                    self.cfg.trigger_key,
                    if keyboards == 1 { "" } else { "s" }
                )
            };
            let wake = match ears.wake() {
                None => "; wake word off (wake_word: true to use it)".to_owned(),
                Some(w) => format!(
                    "; wake word \"{}\" on: {} checks, {} wakes{}",
                    w.phrase,
                    w.stats.checks.load(Ordering::Relaxed),
                    w.stats.wakes.load(Ordering::Relaxed),
                    w.stats
                        .last
                        .lock()
                        .unwrap()
                        .as_ref()
                        .map(|t| format!(", last heard \"{t}\""))
                        .unwrap_or_default()
                ),
            };
            let barge = if self.cfg.barge_in {
                "; ⚠ barge_in is on: the mic stays open while cosmo speaks, so on \
                 speakers it will hear itself (use a headset, or set barge_in: false)"
            } else {
                ""
            };
            return DoctorCheck {
                name: "ears".into(),
                ok: models_ok && capture_ok && keyboards > 0,
                warn: self.cfg.barge_in,
                detail: format!("{capture}; {key}; {models}{wake}{barge}"),
            };
        }
        DoctorCheck {
            name: "ears".into(),
            ok: false,
            warn: false,
            detail: format!("not listening — {}", self.ears_absent()),
        }
    }

    /// Give the engine an audio sink: replies are spoken from now on.
    pub fn attach_speech(&mut self, sink: Arc<dyn SpeechSink>) {
        self.speech = Some(Arc::new(Speech::new(
            self.cfg.clone(),
            sink,
            Arc::new(DefaultSpeechKey),
            Arc::clone(&self.state),
        )));
    }

    /// [`Engine::attach_speech`] with the caller's voices (tests).
    pub fn attach_speech_with(&mut self, voices: cosmo_tts::Registry, sink: Arc<dyn SpeechSink>) {
        self.speech = Some(Arc::new(Speech::with_registry(
            self.cfg.clone(),
            voices,
            sink,
            Arc::new(DefaultSpeechKey),
            Arc::clone(&self.state),
        )));
    }

    /// Load the voice provider in the background (see [`Speech::warm`]).
    pub fn warm_speech(&self) {
        if let Some(speech) = &self.speech {
            speech.warm();
        }
    }

    /// Record why no sink could be attached (shown by `doctor`).
    pub fn speech_unavailable(&mut self, reason: String) {
        self.speech = None;
        self.speech_absent = reason;
    }

    fn no_speech(&self) -> Response {
        Response::Error {
            message: format!("speech is off — {}", self.speech_absent),
        }
    }

    async fn voice_list(&self, provider: Option<&str>) -> Response {
        let Some(speech) = &self.speech else {
            return self.no_speech();
        };
        match speech.list_voices(provider).await {
            Ok((provider, active, voices)) => Response::Voices {
                provider,
                active,
                voices: voices
                    .into_iter()
                    .map(|v| cosmo_ipc::VoiceInfo {
                        id: v.id,
                        label: v.label,
                        accent: v.accent.as_str().to_owned(),
                        gender: v.gender.map(|g| format!("{g:?}").to_lowercase()),
                    })
                    .collect(),
            },
            Err(message) => Response::Error { message },
        }
    }

    /// Cut off any reply still being spoken. Only that: a trigger-key press
    /// alone is also the user's Right Ctrl (a stray Ctrl+C), so the task in
    /// hand is cancelled only once a new instruction actually arrives.
    fn interrupt_speech(&self) {
        if let Some(speech) = &self.speech {
            speech.interrupt();
        }
    }

    /// Connect the MCP agent and register the combined tool host. Called at
    /// startup; a failure is not fatal — doctor reports it and `say` errors
    /// per turn (graceful absence, plan §1.3).
    pub async fn connect_tools(&self) -> anyhow::Result<()> {
        let cfg = Arc::new(self.cfg.clone());
        let host = McpHost::connect(cfg)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let tmux_session = cosmo_config::load()?.tmux_session;
        // The reflex path's desktop actions, as tools reasoning can call
        // too: "open a browser on workspace 2 and…" needs them in sequence.
        let desktop = self.reflex.get().map(|r| crate::toolhost::DesktopTools {
            matcher: Arc::clone(&r.matcher),
            actuator: Arc::clone(&r.actuator),
        });
        let host = DaemonToolHost::new(
            Arc::new(host),
            &tmux_session,
            cosmo_tools::announce::Announcer::with_delivery(Arc::new(AnnounceDelivery {
                speech: self.speech.clone(),
            })),
            desktop,
        );
        let count = host.agent_tool_count();
        self.attach_tools(Arc::new(host), count);
        Ok(())
    }

    /// Register the tool host the reasoning path uses. `connect_tools` does
    /// this with the MCP agent; tests pass a fake.
    pub fn attach_tools(&self, host: Arc<dyn ToolHost>, agent_tool_count: usize) {
        self.agent_tools.store(agent_tool_count, Ordering::SeqCst);
        *self.tools.lock().unwrap() = Some(host);
    }

    /// On COSMIC, track the lock from logind's signals and the compositor
    /// (`crate::lock`), so screen tools work while unlocked. If that can't
    /// start, COSMIC stays deny-all.
    pub async fn track_cosmic_lock(&self) {
        if self.lock_mode != LockMode::CosmicDenyAll {
            return;
        }
        match crate::lock::start(Arc::clone(&self.gate)).await {
            Ok(tracker) => {
                let _ = self.lock_tracker.set(tracker);
                tracing::info!("COSMIC lock state tracked (logind Lock + activated window)");
            }
            Err(e) => {
                tracing::warn!(error = %e, "can't track COSMIC's lock; screen tools stay denied")
            }
        }
    }

    /// Refresh the gate's lock state according to the active policy and
    /// log (once per call) the decision. Called at startup and before each
    /// turn.
    pub fn refresh_lock(&self) {
        if let Some(source) = self.lock_source.get() {
            self.gate.refresh_lock(source.as_ref());
            return;
        }
        let state = match self.lock_mode {
            // Findings §L: no unprivileged lock source on COSMIC today —
            // sensitive tools are denied outright (gate denies `Unknown`).
            // Tracked: the tracker keeps the gate current by itself.
            LockMode::CosmicDenyAll if self.lock_tracker.get().is_some() => self.gate.lock_state(),
            LockMode::CosmicDenyAll => {
                self.gate.set_lock_state(LockState::Unknown);
                LockState::Unknown
            }
            LockMode::LogindHint => match self.logind.as_ref() {
                Some(src) => self.gate.refresh_lock(src),
                None => {
                    self.gate.set_lock_state(LockState::Unknown);
                    LockState::Unknown
                }
            },
        };
        tracing::debug!(?state, mode = ?self.lock_mode, "lock state refreshed");
    }

    /// The engine as the daemon runs it. Only a shared engine can carry a
    /// task on after a confirmation, or finish an approved action for a
    /// client that has gone.
    pub fn shared(self) -> Arc<Self> {
        let engine = Arc::new(self);
        let _ = engine.myself.set(Arc::downgrade(&engine));
        engine
    }

    /// The desktop to check held calls against. Without one, none that needs
    /// checking runs.
    pub fn attach_surroundings(&self, surroundings: Arc<dyn Surroundings>) {
        let _ = self.surroundings.set(surroundings);
    }

    /// Ask `source` for the lock state instead of logind (tests).
    pub fn attach_lock_source(&self, source: Arc<dyn cosmo_gate::LockSource>) {
        let _ = self.lock_source.set(source);
    }

    /// Change how long an approved call waits for focus, and how long the
    /// window must keep it (tests).
    pub fn set_focus_wait(&self, wait: Duration, settle: Duration) {
        let _ = self.focus_wait.set((wait, settle));
    }

    /// Keep each carried-on task from starting until `resume` is notified, so
    /// a test can act between the action and the rest of its task.
    #[doc(hidden)]
    pub fn pause_carry_on(&self, resume: Arc<tokio::sync::Notify>) {
        let _ = self.carry_on_pause.set(resume);
    }

    /// Keep the refusal of an approved call from being recorded until `resume`
    /// is notified, so a test can act between the two.
    #[doc(hidden)]
    pub fn pause_refusal(&self, resume: Arc<tokio::sync::Notify>) {
        let _ = self.refusal_pause.set(resume);
    }

    /// How many holds have what they act on noted (tests).
    #[doc(hidden)]
    pub fn noted_holds(&self) -> usize {
        self.held.lock().unwrap().len()
    }

    /// Hold `tool` with `args`, noting what it would act on, as a task does
    /// when the gate holds its call; there's no task to carry on afterwards.
    pub async fn hold(&self, tool: &str, args: serde_json::Value) -> String {
        let target = self.observe(tool, &args).await;
        let token = self.gate.park(tool, args, tool.to_owned());
        self.held
            .lock()
            .unwrap()
            .insert(token.clone(), HeldCall { target, task: None });
        token
    }

    async fn observe(&self, tool: &str, args: &serde_json::Value) -> Result<Target, String> {
        let surroundings = self
            .surroundings
            .get()
            .ok_or("Cosmo can't see the desktop")?;
        let tools = self.tools.lock().unwrap().clone();
        confirm::observe(tool, args, surroundings.as_ref(), tools.as_deref()).await
    }

    /// The policy gate this engine runs every tool call through.
    ///
    /// Exposed so the hold/confirm path can be driven end to end in tests
    /// without an API key: a hold is normally parked by the reasoning loop,
    /// which needs a model. The bug this enabled catching — `cosmo confirm`
    /// never resolving anything — lived through a green gate suite precisely
    /// because no test drove `Engine::handle` itself.
    pub fn gate(&self) -> &Arc<Gate> {
        &self.gate
    }

    pub fn set_state(&self, state: State) {
        self.state.set(state);
    }

    fn state(&self) -> State {
        self.state.get()
    }

    /// Remove a held action without running it, and say so. True when it
    /// was pending. Call with [`Tasks::commit`] held.
    fn drop_hold(&self, token: &str, why: &str) -> bool {
        let ok = self.gate.reject(token);
        if ok {
            self.held.lock().unwrap().remove(token);
            self.settle_hold(
                token,
                &format!("NOT RUN: the held action was cancelled ({why})."),
            );
            let _ = self.events.send(Event::HoldResolved {
                token: token.to_owned(),
                executed: false,
                summary: why.into(),
            });
            // Nothing left to wait on: leave Waiting, or the next turn
            // starts from a state that is no longer true.
            if listed(&self.gate, &self.held).is_empty() && self.state() == State::Waiting {
                self.set_state(self.state.resting());
            }
        }
        ok
    }

    /// Record in the history what became of a held call. False if the
    /// history no longer has it: trimmed, or cleared by a provider switch.
    fn settle_hold(&self, token: &str, result: &str) -> bool {
        history::settle_held(&mut self.history.lock().unwrap(), token, result)
    }

    /// Cancel every held action. Returns how many there were.
    fn drop_holds(&self, why: &str) -> u32 {
        self.gate
            .pending()
            .iter()
            .filter(|p| self.drop_hold(&p.token, why))
            .count() as u32
    }

    /// Take back an approval before its call runs, and record that at once,
    /// so no later turn reads anything else. True when there was one. Call
    /// with [`Tasks::commit`] held.
    fn call_off(&self, token: &str, why: &'static str) -> bool {
        let Some(tell) = self.approved.lock().unwrap().remove(token) else {
            return false;
        };
        self.settle_hold(
            token,
            &format!("NOT RUN: the held action was cancelled ({why})."),
        );
        // Nobody listening means whoever asked went away with it.
        let _ = tell.send(why);
        true
    }

    /// [`Engine::call_off`] for every approved call that hasn't run.
    fn call_off_all(&self, why: &'static str) {
        let tokens: Vec<String> = self.approved.lock().unwrap().keys().cloned().collect();
        for token in tokens {
            self.call_off(&token, why);
        }
    }

    /// Stop (`docs/task-control.md`): cancel the task in hand and any held
    /// action, and cut speech. It works paused or locked, and never starts
    /// anything. Returns whether there was a task or speech, and how many
    /// held actions.
    pub fn stop(&self) -> (bool, u32) {
        let _commit = self.tasks.commit();
        // A task already cut may still be letting go: it isn't one to stop.
        let task = self.tasks.state().is_some() || self.state.speaking();
        self.tasks.cut(true);
        self.interrupt_speech();
        self.call_off_all(STOPPED_IT);
        let holds = self.drop_holds("stopped");
        // A recording carries on: its state is the ears' to end.
        if self.state() != State::Listening {
            self.set_state(State::Idle);
        }
        tracing::info!(task, holds, "stop");
        (task, holds)
    }

    /// A "stop" said or typed as a turn.
    fn stop_turn(&self, source: UtteranceSource) -> TurnResult {
        let hushed = source != UtteranceSource::Typed && self.hushed.swap(false, Ordering::SeqCst);
        let (task, holds) = self.stop();
        let task = task || hushed;
        // So a spoken Stop with nothing to do doesn't look like a miss.
        if !task && holds == 0 && source != UtteranceSource::Typed {
            self.show(NOTHING_TO_STOP);
        }
        TurnResult::Stopped { task, holds }
    }

    /// Show `text` on the overlay briefly, without speaking it.
    fn show(&self, text: &str) {
        let _ = self.events.send(Event::Reply { text: text.into() });
        self.state.flash(State::Speaking, NOTICE);
    }

    fn deadline(&self) -> Duration {
        Duration::from_secs(self.cfg.task_deadline_secs)
    }

    /// Go back to resting, unless a recording or speech is on top.
    fn settle_state(&self) {
        if self.state() != State::Listening && !self.state.speaking() {
            self.set_state(self.state.resting());
        }
    }

    /// A new instruction: cancel the task in hand and the held actions it
    /// replaces, cut speech, and return the new task. `after` is the harmless
    /// command it grew out of: if that was stopped, nothing is cancelled and
    /// there is no new task.
    fn new_task(&self, after: Option<&Task>) -> Option<Task> {
        let _commit = self.tasks.commit();
        if after.is_some_and(Task::stopped) {
            return None;
        }
        self.tasks.cut(false);
        self.interrupt_speech();
        self.call_off_all(NEW_INSTRUCTION);
        self.drop_holds("replaced by a new instruction");
        Some(self.tasks.watch(self.deadline()))
    }

    /// How a cut task ends. Only one that ran out of time says anything: what
    /// it got done and what it didn't. Call with [`Tasks::commit`] held.
    fn cut_off(
        &self,
        task: &Task,
        why: Interruption,
        done: &[String],
        not_done: &[String],
    ) -> TurnResult {
        // A Stop or a new instruction that arrived since outranks the clock.
        match task.superseded().unwrap_or(why) {
            Interruption::Replaced => failed(INTERRUPTED),
            Interruption::Stopped => failed(STOPPED),
            Interruption::TooLong => {
                let said = too_long_line(done, not_done);
                self.interrupt_speech();
                if let Some(speech) = &self.speech {
                    let _ = self.events.send(Event::Reply { text: said.clone() });
                    self.set_state(State::Thinking);
                    speech.speak(said);
                } else {
                    self.show(&said);
                }
                let secs = self.cfg.task_deadline_secs;
                tracing::warn!(secs, "task deadline reached; stopped");
                failed(&format!("{TOO_LONG} ({secs} s limit)"))
            }
        }
    }

    /// Cancel held actions older than `max_age`: a voice request nobody
    /// confirmed within minutes is stale, and the overlay shouldn't wait
    /// on it forever. Expiring never runs anything. Returns how many.
    pub fn expire_holds(&self, max_age: std::time::Duration) -> usize {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let stale: Vec<String> = self
            .gate
            .pending()
            .into_iter()
            .filter(|p| now.saturating_sub(p.parked_at_ms) > max_age.as_millis() as u64)
            .map(|p| p.token)
            .collect();
        let _commit = self.tasks.commit();
        let n = stale
            .iter()
            .filter(|t| self.drop_hold(t, "expired: not confirmed in time"))
            .count();
        if n > 0 {
            tracing::info!(expired = n, "unconfirmed held actions expired");
        }
        n
    }

    /// Handle one command. This is the single entry point from the socket.
    pub async fn handle(&self, cmd: Command) -> Response {
        tracing::debug!(?cmd, "command");
        match cmd {
            Command::Status => Response::Status(self.status()),
            Command::Doctor => Response::Doctor(self.doctor().await),
            Command::Say { text } => self.say(text).await,
            Command::Confirm { token } => self.confirm(token).await,
            Command::Cancel { token } => {
                let ok = {
                    let _commit = self.tasks.commit();
                    self.drop_hold(&token, "rejected") || self.call_off(&token, CANCELLED_IT)
                };
                Response::Cancelled {
                    ok,
                    reason: (!ok).then(|| "no pending hold with that token".to_string()),
                }
            }
            Command::VoiceList { provider } => self.voice_list(provider.as_deref()).await,
            Command::VoicePreview { provider, voice } => {
                let Some(speech) = &self.speech else {
                    return self.no_speech();
                };
                match speech.preview(provider.as_deref(), &voice).await {
                    Ok(key) => Response::VoicePreviewed {
                        provider: key.provider,
                        voice: key.voice,
                    },
                    Err(message) => Response::Error { message },
                }
            }
            Command::VoiceSet { provider, voice } => {
                let Some(speech) = &self.speech else {
                    return self.no_speech();
                };
                let path = cosmo_config::config_path();
                match speech.set_voice(provider.as_deref(), &voice, &path).await {
                    Ok(key) => Response::VoiceSet {
                        provider: key.provider,
                        voice: key.voice,
                        persisted_to: path.display().to_string(),
                    },
                    Err(message) => Response::Error { message },
                }
            }
            Command::Reasoning => Response::Reasoning(self.reasoning_info().await),
            Command::ReasoningSet { provider, model } => {
                self.set_reasoning(&provider, &model).await
            }
            Command::SignInStart { provider } => self.sign_in_start(&provider).await,
            Command::KeyChanged { provider } => {
                self.ai.key_changed(&provider).await;
                Response::KeyStored { provider }
            }
            Command::StoreKey { provider, key } => {
                if cosmo_reason::provider::preset(&provider).is_none() {
                    return Response::Error {
                        message: format!("unknown provider {provider:?}"),
                    };
                }
                match cosmo_reason::secret::store_key(&provider, key.0.trim()).await {
                    Ok(()) => {
                        self.ai.key_changed(&provider).await;
                        Response::KeyStored { provider }
                    }
                    Err(e) => Response::Error {
                        message: format!("storing the key failed: {e}"),
                    },
                }
            }
            Command::Listen => self.listen(),
            Command::Stop => {
                let (task, holds) = self.stop();
                Response::Stopped { task, holds }
            }
            Command::Toggle => {
                let paused = !self.paused.load(Ordering::SeqCst);
                self.paused.store(paused, Ordering::SeqCst);
                Response::Toggled { paused }
            }
        }
    }

    /// Every provider, whether it's connected, and what's in use.
    async fn reasoning_info(&self) -> cosmo_ipc::ReasoningInfo {
        use cosmo_ipc::{Connect, ProviderInfo};
        use cosmo_reason::provider::{
            Auth, Endpoint, PRESETS, anthropic_models, choices, list_models, local_models,
            runs_remotely,
        };
        let rcfg = self.ai.reasoning_cfg.lock().unwrap().clone();
        let model = Endpoint::resolve(&rcfg, None)
            .map(|e| e.model)
            .unwrap_or_default();
        let probes = PRESETS.iter().map(|p| {
            let (rcfg, model) = (&rcfg, &model);
            async move {
                let (connected, models, why) = if p.needs_key {
                    let stored = tokio::time::timeout(
                        std::time::Duration::from_secs(2),
                        cosmo_reason::secret::resolve_keyring(p.name),
                    )
                    .await;
                    match stored {
                        Ok(Ok(key)) => {
                            // A cloud provider's own model list; failing to
                            // fetch it leaves its shortlist (or default).
                            let models = match (p.lists_models, p.chat_url) {
                                (false, _) => Vec::new(),
                                (true, Some(url)) => list_models(url, Some(key.expose()))
                                    .await
                                    .unwrap_or_default(),
                                (true, None) if p.messages_auth == Auth::XApiKey => {
                                    anthropic_models(key.expose()).await.unwrap_or_default()
                                }
                                (true, None) => Vec::new(),
                            };
                            (true, models, None)
                        }
                        Ok(Err(e)) => (false, Vec::new(), Some(e.to_string())),
                        Err(_) => (false, Vec::new(), Some("the keyring didn't answer".into())),
                    }
                } else {
                    // The local server this config would use.
                    let url = if rcfg.provider == p.name && !rcfg.api_base.is_empty() {
                        rcfg.api_base.clone()
                    } else {
                        p.chat_url.unwrap_or_default().to_owned()
                    };
                    match local_models(&url).await {
                        Ok(m) => (true, m, None),
                        Err(why) => (false, Vec::new(), Some(why)),
                    }
                };
                ProviderInfo {
                    name: p.name.into(),
                    label: p.label.into(),
                    connect: match (p.needs_key, p.browser_login) {
                        (false, _) => Connect::Local,
                        (true, Some(_)) => Connect::Browser,
                        (true, None) => Connect::Key,
                    },
                    connected,
                    key_page: p.key_page.into(),
                    default_model: p.default_model.into(),
                    remote_models: models
                        .iter()
                        .filter(|m| runs_remotely(m))
                        .cloned()
                        .collect(),
                    models: choices(
                        p,
                        models.into_iter().filter(|m| !runs_remotely(m)).collect(),
                        (rcfg.provider == p.name && p.needs_key).then_some(model.as_str()),
                    ),
                    note: why.or(p.note.map(str::to_owned)),
                }
            }
        });
        let providers = futures::future::join_all(probes).await;
        cosmo_ipc::ReasoningInfo {
            active: rcfg.provider.clone(),
            model,
            providers,
        }
    }

    /// Reason with `provider` (and `model`, empty = its default) from the
    /// next turn, and persist it.
    async fn set_reasoning(&self, provider: &str, model: &str) -> Response {
        if cosmo_reason::provider::preset(provider).is_none() {
            return Response::Error {
                message: format!(
                    "unknown provider {provider:?} (known: {})",
                    cosmo_reason::provider::names()
                ),
            };
        }
        self.set_reasoning_at(&cosmo_config::config_path(), provider, model)
            .await
    }

    async fn set_reasoning_at(
        &self,
        path: &std::path::Path,
        provider: &str,
        model: &str,
    ) -> Response {
        let mut slot = self.ai.reasoner.lock().await;
        let old = self.ai.reasoning_cfg.lock().unwrap().clone();
        let same = old.provider == provider;
        let mut fields = vec![("provider", provider), ("model", model)];
        // Another provider: an endpoint or wire set for the old one would
        // send this one's requests to the wrong place.
        if !same {
            fields.extend([("api_base", ""), ("api_format", "")]);
        }
        match cosmo_config::set_string_fields(path, &fields) {
            Ok(cfg) => {
                if !same || old.model != cfg.model {
                    self.ai.clear_diagnostics();
                }
                *self.ai.reasoning_cfg.lock().unwrap() = cfg;
                *slot = None;
                // The conversation so far belongs to the old model.
                if !same {
                    self.ai.recovery.lock().unwrap().leaving(&old);
                    let mut history = self.history.lock().unwrap();
                    history.clear();
                    self.history_writes.fetch_add(1, Ordering::SeqCst);
                }
                tracing::info!(provider, model, "reasoning switched");
                let model = cosmo_reason::provider::Endpoint::resolve(
                    &self.ai.reasoning_cfg.lock().unwrap(),
                    None,
                )
                .map(|e| e.model)
                .unwrap_or_default();
                Response::ReasoningSet {
                    provider: provider.to_owned(),
                    model,
                }
            }
            Err(e) => Response::Error {
                message: format!("couldn't update {}: {e}", path.display()),
            },
        }
    }

    /// Start a browser sign-in; the URL goes back to the asking client to
    /// open (only it should: there's an applet per monitor), and the
    /// outcome arrives as `Event::SignIn`.
    async fn sign_in_start(&self, provider: &str) -> Response {
        let Some(login) = cosmo_reason::provider::preset(provider).and_then(|p| p.browser_login)
        else {
            return Response::Error {
                message: format!("{provider} has no browser sign-in; paste an API key instead"),
            };
        };
        let (url, pending) = match cosmo_reason::login::start(&login).await {
            Ok(started) => started,
            Err(e) => {
                return Response::Error {
                    message: e.to_string(),
                };
            }
        };
        let events = self.events.clone();
        let name = provider.to_owned();
        let ai = Arc::clone(&self.ai);
        let task = tokio::spawn(async move {
            let (ok, detail) = match pending.finish().await {
                Ok(key) => match cosmo_reason::secret::store_key(&name, &key).await {
                    Ok(()) => {
                        ai.key_changed(&name).await;
                        (true, format!("signed in to {name}"))
                    }
                    Err(e) => (false, format!("signed in, but storing the key failed: {e}")),
                },
                Err(e) => (false, e.to_string()),
            };
            tracing::info!(provider = %name, ok, "browser sign-in finished");
            let _ = events.send(Event::SignIn {
                provider: name,
                ok,
                detail,
            });
        });
        if let Some(old) = self.sign_in.lock().unwrap().replace(task.abort_handle()) {
            old.abort();
        }
        Response::SignInUrl {
            provider: provider.to_owned(),
            url,
        }
    }

    fn status(&self) -> StatusInfo {
        StatusInfo {
            state: self.state(),
            paused: self.paused.load(Ordering::SeqCst),
            version: self.version.to_owned(),
            // Set by build.rs; absent in a build without git.
            commit: option_env!("COSMO_BUILD_COMMIT").map(str::to_owned),
            last_ai_failure: self.ai.recovery.lock().unwrap().last_failure.clone(),
            pending_holds: self.pending_ipc_holds(),
        }
    }

    /// The last reasoning turn's token use and the server's rate limit
    /// (invariant #7), so they're visible without watching events.
    fn usage_check(&self) -> DoctorCheck {
        if let Some(reason) = self.ai.recovery.lock().unwrap().last_failure.clone() {
            return DoctorCheck {
                name: "token use".into(),
                ok: false,
                warn: false,
                detail: format!("Last AI failure — {reason}"),
            };
        }
        let detail = match &*self.ai.last_usage.lock().unwrap() {
            None => "no reasoning turn yet (reflex commands use none)".to_owned(),
            Some(u) => {
                let mut d = format!(
                    "last turn: {} tokens ({} in, {} out)",
                    u.total_tokens, u.prompt_tokens, u.completion_tokens
                );
                match (u.remaining_requests, u.remaining_tokens) {
                    (None, None) => d.push_str("; the provider reports no rate limit"),
                    (r, t) => {
                        d.push_str("; remaining:");
                        if let Some(r) = r {
                            d.push_str(&format!(" {r} requests"));
                        }
                        if let Some(t) = t {
                            d.push_str(&format!(" {t} tokens"));
                        }
                    }
                }
                d
            }
        };
        DoctorCheck {
            name: "token use".into(),
            ok: true,
            warn: false,
            detail,
        }
    }

    async fn doctor(&self) -> DoctorReport {
        let cfg_ok = cosmo_config::load().is_ok();
        let socket_ok = std::path::Path::new(&cosmo_ipc::socket_path()).exists();
        let tools = self.tools.lock().unwrap().clone();
        let (agent_ok, agent_detail) = match tools.as_ref() {
            Some(_) => {
                let n = self.agent_tools.load(Ordering::SeqCst);
                (true, format!("agent connected, {n} tools allowlisted"))
            }
            None => (
                false,
                "agent not connected — is computer-use-linux installed? \
                 (`npm install -g @agent-sh/computer-use-linux@0.5.0`)"
                    .to_owned(),
            ),
        };
        let tracked = self.lock_tracker.get();
        let lock_warn = self.lock_mode == LockMode::CosmicDenyAll
            && tracked.is_none_or(|_| self.gate.lock_state() != LockState::Unlocked);
        let (lock_ok, lock_detail) = match (self.lock_mode, self.gate.lock_state()) {
            (LockMode::CosmicDenyAll, _) if tracked.is_some() => (
                true,
                format!(
                    "COSMIC, tracked from logind's Lock signal and the active window: {}",
                    tracked.expect("checked").lock().unwrap().describe()
                ),
            ),
            (LockMode::LogindHint, LockState::Unlocked) => (
                true,
                "logind LockedHint says unlocked — screenshot/click/type available".to_owned(),
            ),
            (LockMode::LogindHint, LockState::Locked) => (
                true,
                "session locked — sensitive tools refuse until unlock".to_owned(),
            ),
            (LockMode::LogindHint, LockState::Unknown) => (
                false,
                "logind probe failed — sensitive tools refuse (fail-closed)".to_owned(),
            ),
            // Fail-closed by design until upstream sets LockedHint: a
            // warning, so a working install can read green.
            (LockMode::CosmicDenyAll, _) => (
                true,
                "no lock-state source on COSMIC (findings §L) — screenshot / \
                 click / type / clipboard denied outright until the upstream \
                 greeter sets LockedHint. run_in_terminal is unaffected: it \
                 is governed by the command matcher, not by lock state"
                    .to_owned(),
            ),
        };
        let (speech_ok, speech_detail) = match &self.speech {
            Some(speech) => speech.doctor(),
            None => (
                false,
                format!("replies are text only — {}", self.speech_absent),
            ),
        };
        // Key presence: the doctor's third distinct state set (plan §1.4).
        let rcfg = self.ai.reasoning_cfg.lock().unwrap().clone();
        let provider = &rcfg.provider;
        let needs_key = cosmo_reason::provider::preset(provider).is_none_or(|p| p.needs_key);
        let env_key = ["COSMO_API_KEY"]
            .into_iter()
            .chain((provider == "openai").then_some("OPENAI_API_KEY"))
            .any(|v| std::env::var(v).is_ok_and(|k| !k.trim().is_empty()));
        // A reasoner exists only once its key resolved. Busy (mid-turn)
        // means it exists too.
        let key_loaded = self
            .ai
            .reasoner
            .try_lock()
            .map(|slot| slot.is_some())
            .unwrap_or(true);
        let key_detail = if !needs_key {
            (
                true,
                "none needed: the model runs on this computer".to_owned(),
            )
        } else if env_key {
            (true, "key present (source: env — dev/CI only)".to_owned())
        } else if key_loaded {
            (
                true,
                format!("the {provider} key is loaded (source: keyring)"),
            )
        } else {
            // Not loaded yet (it's read at the first turn): ask the keyring
            // whether one is there, so a stored key isn't reported missing.
            // The key itself is dropped at once.
            use cosmo_reason::secret::{ReasonKind, resolve_keyring};
            let probe =
                tokio::time::timeout(std::time::Duration::from_secs(3), resolve_keyring(provider))
                    .await;
            match probe {
                Ok(Ok(_)) => (
                    true,
                    format!("the {provider} key is stored in the keyring (read at the first turn)"),
                ),
                Ok(Err(ReasonKind::Missing)) => (
                    false,
                    match cosmo_reason::provider::preset(provider).and_then(|p| p.browser_login) {
                        Some(_) => format!(
                            "not connected to {provider} — run `cosmo auth-login` \
                             to sign in with your browser"
                        ),
                        None => format!(
                            "no {provider} key stored — run `cosmo auth-login` to paste one, \
                             or `cosmo auth-login --provider openrouter` to sign in with \
                             your browser instead"
                        ),
                    },
                ),
                Ok(Err(ReasonKind::KeyringLocked)) => (
                    false,
                    "the keyring is locked — unlock it (log in again, or open Passwords and Keys)"
                        .to_owned(),
                ),
                Ok(Err(e)) => (false, format!("keyring unavailable — {e}")),
                Err(_) => (false, "the keyring didn't answer within 3 s".to_owned()),
            }
        };
        // Which service reasoning goes to, and as what.
        let env_base = std::env::var("COSMO_API_BASE").ok();
        let reasoning_detail =
            match cosmo_reason::provider::Endpoint::resolve(&rcfg, env_base.as_deref()) {
                Ok(e) => {
                    let format = match e.format {
                        cosmo_reason::provider::Format::OpenAiChat => "chat completions",
                        cosmo_reason::provider::Format::AnthropicMessages => "Messages API",
                    };
                    let note = e
                        .provider
                        .note
                        .map(|n| format!(" — note: {n}"))
                        .unwrap_or_default();
                    (
                        true,
                        format!(
                            "{} · {} · {format} at {}{note}",
                            e.provider.name, e.model, e.url
                        ),
                    )
                }
                Err(err) => (false, format!("{err} — fix `provider` in config.ron")),
            };
        // A local model: is the server up, and is the model on it?
        let reasoning_detail =
            match cosmo_reason::provider::Endpoint::resolve(&rcfg, env_base.as_deref()) {
                Ok(e) if !needs_key => match local_ready(&e.url, &e.model).await {
                    Ok(()) if cosmo_reason::provider::runs_remotely(&e.model) => (
                        true,
                        format!(
                            "⚠ {} is one of Ollama's cloud models: it runs on ollama.com, not \
                             this computer, so what you say leaves the machine. Pick a model \
                             without :cloud to keep it local",
                            e.model
                        ),
                    ),
                    Ok(()) => (
                        true,
                        format!("{} on the local server at {}", e.model, e.url),
                    ),
                    Err(why) => (false, why),
                },
                _ => reasoning_detail,
            };
        DoctorReport {
            checks: vec![
                DoctorCheck {
                    name: "config".into(),
                    ok: cfg_ok,
                    warn: false,
                    detail: if cfg_ok {
                        "config.ron loads".into()
                    } else {
                        "config.ron unreadable — delete it to regenerate defaults".into()
                    },
                },
                DoctorCheck {
                    name: "control socket".into(),
                    ok: socket_ok,
                    warn: false,
                    detail: "the daemon is listening (you are talking to it)".into(),
                },
                DoctorCheck {
                    name: "lock policy".into(),
                    ok: lock_ok,
                    warn: lock_warn,
                    detail: lock_detail,
                },
                DoctorCheck {
                    name: "api key".into(),
                    ok: key_detail.0,
                    warn: false,
                    detail: key_detail.1,
                },
                DoctorCheck {
                    name: "reasoning".into(),
                    ok: reasoning_detail.0,
                    warn: false,
                    detail: reasoning_detail.1,
                },
                DoctorCheck {
                    name: "agent (MCP)".into(),
                    ok: agent_ok,
                    warn: false,
                    detail: agent_detail,
                },
                DoctorCheck {
                    name: "speech".into(),
                    ok: speech_ok,
                    warn: false,
                    detail: speech_detail,
                },
                self.ears_check(),
                self.usage_check(),
            ],
        }
    }

    /// A typed turn (`cosmo say`).
    async fn say(&self, text: String) -> Response {
        Response::Said {
            result: self.utterance(text, UtteranceSource::Typed).await,
        }
    }

    fn local_failure(&self, source: UtteranceSource, reason: &str) -> TurnResult {
        if source != UtteranceSource::Typed
            && let Some(speech) = &self.speech
        {
            speech.play_phrase("err-cant");
        }
        TurnResult::Failed {
            reason: reason.into(),
        }
    }

    fn ai_failure(
        &self,
        source: UtteranceSource,
        provider: &str,
        error: &cosmo_reason::ReasonError,
        ran: bool,
    ) -> TurnResult {
        let notice = self.ai.recovery.lock().unwrap().failure(provider, error);
        self.report_failure(source, unchecked(notice, ran))
    }

    fn report_failure(
        &self,
        source: UtteranceSource,
        (sentence, reason): (String, String),
    ) -> TurnResult {
        self.set_state(self.state.resting());
        let _ = self.events.send(Event::AiFailure {
            reason: reason.clone(),
        });
        if source != UtteranceSource::Typed
            && let Some(speech) = &self.speech
        {
            speech.speak(sentence);
        }
        TurnResult::Failed { reason }
    }

    /// One user turn, typed or spoken; `source` is where it came from.
    /// Stop, whole-utterance confirms and reflexes stay local (a confirm only
    /// from a source that may confirm: gate invariant #5); everything else
    /// runs the reasoning tool loop.
    pub async fn utterance(&self, text: String, source: UtteranceSource) -> TurnResult {
        // Stop comes first: it works paused, locked or mid-call, needs no
        // model, and only ever stops things.
        if cosmo_reflex::is_stop(&text) {
            return self.stop_turn(source);
        }
        if self.paused.load(Ordering::SeqCst) {
            return self.local_failure(source, PAUSED);
        }

        let turn_span = tracing::info_span!("turn");
        self.gate.begin_turn();
        // Refresh lock state before every turn (plan §1.2: between turns
        // and on lock-source signals).
        self.refresh_lock();

        // Whole-utterance confirm: resolve locally, no model round trip. It
        // isn't a new instruction, so it cancels nothing. Watched from
        // before the hold is taken, so a Stop in between isn't missed.
        let confirming = self.tasks.watch(self.deadline());
        if source.may_confirm()
            && cosmo_gate::is_confirm_utterance(&text)
            && let Some(oldest) = self.gate.pending().into_iter().next()
        {
            // Both leave the hold as it is.
            if !self.held.lock().unwrap().contains_key(&oldest.token) {
                return cosmo_ipc::TurnResult::ConfirmIgnored;
            }
            if let Some(why) = self.cannot_confirm_here(&oldest).await {
                return self.local_failure(source, &why);
            }
        }
        // The approval is taken in hand in the same breath.
        let heard = {
            let commit = self.tasks.commit();
            match self.gate.confirm_utterance(&text, source) {
                ConfirmResult::Executed(parked) => Heard::Confirmed(
                    parked.token.clone(),
                    Box::new(self.take_in_hand(&commit, parked, &confirming)),
                ),
                ConfirmResult::NeedsKey => Heard::NeedsKey,
                _ => Heard::Other,
            }
        };
        match heard {
            Heard::NeedsKey => {
                // Heard on an open mic: it confirms nothing, and it must not
                // reach the model dressed as the user's approval either.
                self.interrupt_speech();
                if let Some(speech) = &self.speech {
                    speech.play_phrase("confirm-needs-key");
                }
                return cosmo_ipc::TurnResult::ConfirmNeedsKey;
            }
            Heard::Confirmed(token, approved) => {
                self.interrupt_speech();
                return match self.approve(&token, *approved, confirming).await {
                    Approval::Ran {
                        summary,
                        continues,
                        details,
                    } => cosmo_ipc::TurnResult::ConfirmedLocally {
                        token,
                        summary,
                        continues,
                        details: Some(details),
                    },
                    Approval::NotRun(why) => failed(&format!("not run: {why}")),
                    Approval::Unknown(why) => failed(&why),
                };
            }
            Heard::Other => {}
        }

        // Reflex path: a safe verb, done locally, no model. Player controls,
        // volume, time and date leave the task in hand and its holds alone.
        let intent = self.reflex_match(&text);
        let mut aside = None;
        if let Some(intent) = intent.as_ref().filter(|i| i.is_harmless()) {
            let task = self.tasks.watch(self.deadline());
            let alone = self.tasks.working() == 0;
            self.asides.fetch_add(1, Ordering::SeqCst);
            if let Some(result) = self.run_reflex(intent, &task, alone).await {
                return result;
            }
            // It failed, so the model gets it, as a new instruction.
            aside = Some(task);
        }
        let Some(task) = self.new_task(aside.as_ref()) else {
            return failed(STOPPED);
        };
        if let Some(intent) = intent.filter(|i| !i.is_harmless())
            && let Some(result) = self.run_reflex(&intent, &task, true).await
        {
            return result;
        }

        self.reason(task, source, Ask::Say(&text), None)
            .instrument(turn_span)
            .await
    }

    /// The reasoning path: the model and tool loop for a new request, or for
    /// a task carrying on after its held call ran, which is already `in_hand`.
    async fn reason(
        &self,
        task: Task,
        source: UtteranceSource,
        ask: Ask<'_>,
        in_hand: Option<Working>,
    ) -> TurnResult {
        // Reasoning path.
        let Some(tools) = self.tools.lock().unwrap().clone() else {
            // A local action that failed on the way here left `Acting`.
            drop(in_hand);
            self.settle_state();
            return self.local_failure(source, "agent not connected — check `cosmo doctor`");
        };
        let working = in_hand.unwrap_or_else(|| self.tasks.begin(&task, State::Thinking, true));

        // Key resolution is lazy (first reasoning turn) — a locked keyring
        // at boot must not have killed the daemon (plan §1.4). A failure
        // isn't kept: the next turn tries again.
        let mut slot = self.ai.reasoner.lock().await;
        if slot.is_none() {
            let rcfg = self.ai.reasoning_cfg.lock().unwrap().clone();
            let provider = rcfg.provider.clone();
            let key = ProviderKey::reasoning(&provider);
            match cosmo_reason::Reasoner::new(Arc::new(rcfg), &key) {
                Ok(r) => *slot = Some(r),
                Err(e) => {
                    let _commit = self.tasks.commit();
                    drop(working);
                    let late = task.expired().then_some(Interruption::TooLong);
                    if let Some(why) = task.superseded().or(late) {
                        return self.cut_off(&task, why, &[], &[]);
                    }
                    let ran = matches!(ask, Ask::CarryOn { .. });
                    return self.ai_failure(source, &provider, &e, ran);
                }
            }
        }
        let reasoner = slot.as_mut().expect("just created");
        // A result goes only to the provider that was there for the call.
        if let Ask::CarryOn {
            task: unfinished, ..
        } = &ask
            && unfinished.provider != (reasoner.endpoint().provider.name, endpoint_url(reasoner))
        {
            let _commit = self.tasks.commit();
            drop(working);
            if task.superseded().is_none() {
                self.tell(source, PROVIDER_CHANGED);
            }
            return failed(PROVIDER_CHANGED);
        }
        // What `remember` holds, fresh each turn: a note added last turn
        // applies to this one (phase-5 spec §5.7). No file is no notes.
        let memory = tokio::fs::read_to_string(cosmo_tools::memory::memory_path())
            .await
            .unwrap_or_default();
        // The profile too, fresh each turn (setup may have just run).
        let profile = cosmo_config::profile::load()
            .map(|p| p.prompt_line())
            .unwrap_or_default();
        // The date: "how long ago…" and "is it out yet?" need it, and a
        // model's own sense of it is its training cut-off.
        let context = format!("Today is {}. {profile}", cosmo_tools::search::today());
        reasoner.set_context(context.trim(), &memory);

        // The turn works on a copy; only what it adds is saved back, so what
        // a confirmed action records meanwhile is kept.
        let (mut history, writes) = {
            let history = self.history.lock().unwrap();
            (history.clone(), self.history_writes.load(Ordering::SeqCst))
        };
        // Something else has gone in since the call's result did, or it was
        // cleared: there is nothing of this task's left to carry on, and it
        // must not write into what came after.
        if let Ask::CarryOn { history_writes, .. } = &ask
            && *history_writes != writes
        {
            let _commit = self.tasks.commit();
            drop(working);
            if let Some(why) = task.superseded() {
                return self.cut_off(&task, why, &[], &[]);
            }
            self.tell(source, DROPPED);
            return failed(DROPPED);
        }
        let before = history.len();
        let asides = self.asides.load(Ordering::SeqCst);
        // The reply is spoken as it streams, sentence by sentence (§5.3).
        let spoken = {
            let _commit = self.tasks.commit();
            if task.superseded().is_none() {
                self.set_state(State::Thinking);
                self.speech.as_ref().map(|s| s.speak_stream())
            } else {
                None
            }
        };
        let on_text = |t: &str| {
            if let Some(stream) = &spoken {
                stream.push(t);
            }
        };
        // Cut by Stop, a newer instruction or the deadline, the turn is
        // dropped where it stands, between awaits, so the reasoner is free
        // for the next one at once. `history` keeps what got done, and
        // `finish_reasoning` closes it.
        let guarded = Guarded::new(tools.as_ref(), &self.tasks, &task);
        let outcome = task
            .run(true, async {
                match &ask {
                    Ask::Say(text) => {
                        reasoner
                            .turn_streaming(text, &self.gate, &guarded, &mut history, &on_text)
                            .await
                    }
                    Ask::CarryOn { task, .. } => {
                        let progress = task.progress.clone();
                        reasoner
                            .resume_streaming(
                                progress,
                                &self.gate,
                                &guarded,
                                &mut history,
                                &on_text,
                            )
                            .await
                    }
                }
            })
            .await;
        let usage = outcome
            .is_ok()
            .then(|| reasoner.last_usage().clone())
            .filter(|usage| usage.requests > 0);
        // The history is saved, and the result recorded, before the reasoner
        // is released, so the next turn and a settings change see both.
        let provider = reasoner.endpoint().provider.name;
        // A held call is noted against what it would act on now, so the check
        // at confirmation has something to compare with.
        let held = match &outcome {
            Ok(Ok(cosmo_reason::ToolOutcome::Held {
                token, progress, ..
            })) => match self.gate.pending().into_iter().find(|p| &p.token == token) {
                Some(parked) => {
                    let time_left = task.remaining();
                    let target = task
                        .run(true, self.observe(&parked.tool, &parked.args))
                        .await
                        .unwrap_or_else(|why| Err(cut_short(why)));
                    Some(HeldCall {
                        target,
                        task: Some(Unfinished {
                            time_left,
                            source,
                            progress: progress.clone(),
                            provider: (provider, endpoint_url(reasoner)),
                        }),
                    })
                }
                None => None,
            },
            _ => None,
        };
        let (text, ran) = match ask {
            Ask::Say(text) => (Some(text), None),
            Ask::CarryOn { ran, .. } => (None, Some(ran)),
        };
        self.finish_reasoning(
            &task,
            Finished {
                slot,
                source,
                provider,
                usage,
                working,
                outcome,
                history,
                before,
                text,
                ran,
                held,
                running: guarded.running(),
                spoken,
                silenceable: self.asides.load(Ordering::SeqCst) != asides,
            },
        )
    }

    /// Save what a reasoning turn did and publish how it ended.
    fn finish_reasoning(&self, task: &Task, turn: Finished<'_>) -> TurnResult {
        let Finished {
            slot,
            source,
            provider,
            usage,
            working,
            outcome,
            mut history,
            before,
            text,
            ran,
            held,
            running,
            spoken,
            silenceable,
        } = turn;
        let _commit = self.tasks.commit();
        let cut = match &outcome {
            Err(why) => Some(*why),
            Ok(_) => task.superseded(),
        };
        // A hold that can't be approved: what the user is told now instead of
        // being asked, and what the history records.
        let dead = match (&outcome, cut) {
            (Ok(Ok(cosmo_reason::ToolOutcome::Held { token, .. })), None) => {
                if !self.gate.pending().iter().any(|p| &p.token == token) {
                    // Cancelled or expired before its target was noted.
                    Some((
                        "I didn't run that: it was cancelled.".to_owned(),
                        "NOT RUN: the held action was cancelled.",
                    ))
                } else if let Some(HeldCall {
                    target: Err(why), ..
                }) = &held
                {
                    Some((
                        format!("I can't run that: I couldn't tell what it would act on ({why})."),
                        "NOT RUN: it couldn't be told what the call would act on.",
                    ))
                } else {
                    None
                }
            }
            _ => None,
        };
        // A task that was cut off isn't the provider failing.
        let notice = {
            let mut recovery = self.ai.recovery.lock().unwrap();
            match &outcome {
                Ok(Ok(_)) => {
                    recovery.success(provider);
                    None
                }
                Ok(Err(error)) if cut.is_none() => Some(recovery.failure(provider, error)),
                _ => None,
            }
        };
        if let Some(usage) = &usage {
            *self.ai.last_usage.lock().unwrap() = Some(usage.clone());
        }
        match &outcome {
            Err(why) => history::close_interrupted(&mut history, before, text, *why, running),
            // Parked just as the task was cut: the user never heard of it.
            Ok(Ok(cosmo_reason::ToolOutcome::Held { token, .. })) if cut.is_some() => {
                self.gate.reject(token);
                history::settle_held(
                    &mut history,
                    token,
                    "NOT RUN: the held action was cancelled.",
                );
            }
            Ok(Ok(cosmo_reason::ToolOutcome::Held { token, .. })) => {
                if let Some((told, record)) = &dead {
                    self.gate.reject(token);
                    history::settle_held(&mut history, token, record);
                    history.push(serde_json::json!({"role": "assistant", "content": told}));
                }
            }
            Ok(_) => {}
        }
        // A reply or an error can leave a call unanswered, which every
        // later request would be rejected for.
        history::answer_calls(&mut history, false);
        let (mut done, not_done) = history::progress(&history, before);
        done.splice(0..0, ran.clone());
        // Persist a bounded tail of the history (phase 5 replaces this).
        {
            let mut hist = self.history.lock().unwrap();
            if history.len() > before {
                self.history_writes.fetch_add(1, Ordering::SeqCst);
            }
            hist.extend(history.drain(before..));
            let tail_from = tail_start(&hist, 20);
            hist.drain(0..tail_from);
        }
        // Kept before the history is visible to a confirmation.
        if let (None, None, Ok(Ok(cosmo_reason::ToolOutcome::Held { token, .. })), Some(held)) =
            (cut, &dead, &outcome, held)
        {
            self.held.lock().unwrap().insert(token.clone(), held);
        }
        drop(slot);
        // Counted above either way; a stopped task sends nothing more.
        if let Some(usage) = usage.filter(|_| !task.stopped()) {
            let _ = self.events.send(Event::Usage {
                prompt_tokens: usage.prompt_tokens,
                completion_tokens: usage.completion_tokens,
                total_tokens: usage.total_tokens,
                remaining_requests: usage.remaining_requests,
                remaining_tokens: usage.remaining_tokens,
            });
        }
        // A harmless command in between may have silenced the reply before
        // any of it was queued.
        let unheard = silenceable && spoken.as_ref().is_some_and(SpeechStream::unheard);
        // Whatever the outcome, the stream ends here: text already written
        // (a reply, or words before a held call) is spoken in full.
        let streamed = spoken.is_some();
        let cut_short = spoken.as_ref().is_some_and(SpeechStream::superseded);
        drop(working);
        // Aloud only for a request that wasn't typed, after the model's words.
        let aloud = streamed && source != UtteranceSource::Typed;
        if let Some(stream) = spoken {
            if let Some((told, _)) = dead.as_ref().filter(|_| aloud) {
                stream.push(&format!(" {told}"));
            }
            stream.finish();
        }
        let outcome = match (cut, outcome) {
            (None, Ok(outcome)) => outcome,
            (Some(why), _) => return self.cut_off(task, why, &done, &not_done),
            (None, Err(why)) => return self.cut_off(task, why, &done, &not_done),
        };

        match outcome {
            Ok(cosmo_reason::ToolOutcome::Reply(reply)) => {
                let _ = self.events.send(Event::Reply {
                    text: reply.clone(),
                });
                // Already being spoken as it streamed; that task moves
                // Thinking → Speaking → Idle. The CLI gets its text now.
                if !streamed {
                    self.set_state(self.state.resting());
                } else if unheard
                    && self.state() != State::Listening
                    && let Some(speech) = &self.speech
                {
                    speech.speak(reply.clone());
                } else if cut_short {
                    self.settle_state();
                }
                cosmo_ipc::TurnResult::Completed {
                    reply,
                    held: self.pending_ipc_holds(),
                }
            }
            Ok(cosmo_reason::ToolOutcome::Held { .. }) if dead.is_some() => {
                let (told, _) = dead.expect("checked by the guard");
                if aloud {
                    let _ = self.events.send(Event::Reply { text: told.clone() });
                } else {
                    self.show(&told);
                }
                cosmo_ipc::TurnResult::Completed {
                    reply: told,
                    held: self.pending_ipc_holds(),
                }
            }
            Ok(cosmo_reason::ToolOutcome::Held { token, tool, .. }) => {
                self.set_state(State::Waiting);
                // The phrase cache's first live consumer: an instant spoken
                // cue that something is waiting on the user. The token
                // itself is never spoken; confirmation stays local.
                if let Some(speech) = &self.speech {
                    speech.play_phrase("confirm-hold");
                }
                let held = self.pending_ipc_holds();
                let details = held
                    .iter()
                    .find(|h| h.token == token)
                    .and_then(|h| h.details.clone());
                let tool = hold_details::visible(&tool);
                let action = format!("{tool} — confirm with: cosmo confirm {token}");
                // The event carries what's held, not how to approve it:
                // clients add their own confirm affordance (the CLI prints
                // the command, the overlay draws a button).
                let _ = self.events.send(Event::Held {
                    token: token.clone(),
                    action: tool,
                    details,
                });
                cosmo_ipc::TurnResult::Completed {
                    reply: action,
                    held,
                }
            }
            Ok(cosmo_reason::ToolOutcome::ToolRan { .. }) => {
                self.set_state(self.state.resting());
                cosmo_ipc::TurnResult::Completed {
                    reply: "tool ran".into(),
                    held: self.pending_ipc_holds(),
                }
            }
            Err(_) => self.report_failure(
                source,
                unchecked(notice.expect("recorded above"), ran.is_some()),
            ),
        }
    }

    fn pending_ipc_holds(&self) -> Vec<PendingHold> {
        listed(&self.gate, &self.held)
            .into_iter()
            .map(|p| PendingHold {
                details: Some(hold_details::describe(&p.tool, &p.args)),
                token: p.token,
                // The tool's name, which the model wrote.
                action: hold_details::visible(&p.description),
                parked_at_ms: p.parked_at_ms,
            })
            .collect()
    }

    /// `cosmo confirm <token>` — executes the parked call locally (invariant
    /// #4: never a model round trip).
    ///
    /// The `begin_turn()` is load-bearing, not bookkeeping. Invariant #2 says
    /// a confirmation only takes effect after a *genuinely new user turn*,
    /// and the gate enforces it by refusing to resolve a hold parked in the
    /// current turn. A `cosmo confirm <token>` is exactly such a new turn: a
    /// separate, deliberate act by the user, out of band from the model, with
    /// the token in hand. Without this line the counter still reads the turn
    /// the hold was parked in, `confirm_token` returns `Unknown`, and **no
    /// CLI confirmation can ever succeed** — which is what DoD §1.5's
    /// `say "shut the machine down"` → `cosmo confirm` path did.
    ///
    /// What invariant #2 actually forbids — a model approving its own gated
    /// call inside one response — is unaffected: that path is
    /// [`Gate::same_response_verdict`], which escalates to Deny before
    /// anything is ever parked.
    async fn confirm(&self, token: String) -> Response {
        self.interrupt_speech();
        let task = self.tasks.watch(self.deadline());
        // A hold this daemon can't check, or one that can't be taken from
        // where the user is, stays as it is.
        let pending = self.gate.pending().into_iter().find(|p| p.token == token);
        let Some(pending) = pending.filter(|p| self.held.lock().unwrap().contains_key(&p.token))
        else {
            return Response::Confirm {
                outcome: IpcConfirmOutcome::Unknown,
            };
        };
        if let Some(why) = self.cannot_confirm_here(&pending).await {
            return Response::Error { message: why };
        }
        self.gate.begin_turn();
        // The approval is taken in hand in the same breath.
        let approved = {
            let commit = self.tasks.commit();
            match self.gate.confirm_token(&token) {
                ConfirmResult::Executed(parked) => Some(self.take_in_hand(&commit, parked, &task)),
                // Neither other answer comes from a token confirm; all are
                // answered as unknown.
                ConfirmResult::Unknown
                | ConfirmResult::NonePending
                | ConfirmResult::NotAConfirm
                | ConfirmResult::NeedsKey => None,
            }
        };
        match approved {
            Some(approved) => match self.approve(&token, approved, task).await {
                Approval::Ran {
                    summary,
                    continues,
                    details,
                } => Response::Confirm {
                    outcome: IpcConfirmOutcome::Executed {
                        token,
                        summary,
                        continues,
                        details: Some(details),
                    },
                },
                Approval::NotRun(why) => Response::Error {
                    message: format!("not run: {why}"),
                },
                Approval::Unknown(message) => Response::Error { message },
            },
            None => Response::Confirm {
                outcome: IpcConfirmOutcome::Unknown,
            },
        }
    }

    /// Why the user can't confirm `parked` from where they are. `cosmo
    /// confirm` run in Cosmo's own pane keeps that pane busy, and the command
    /// would be typed into it.
    async fn cannot_confirm_here(&self, parked: &ParkedCall) -> Option<String> {
        if parked.tool != "run_in_terminal" {
            return None;
        }
        let pane = self.surroundings.get()?.pane().await.ok()??;
        (pane.command == "cosmo").then(|| OWN_PANE.to_owned())
    }

    /// Take a call the gate has just released in hand, in the same hold of
    /// [`Tasks::commit`] as the release, so a Stop, a new instruction or a
    /// cancel never finds it in neither place. `None` if nothing is noted
    /// about it.
    fn take_in_hand(
        &self,
        commit: &MutexGuard<'_, ()>,
        parked: ParkedCall,
        task: &Task,
    ) -> Option<Approved> {
        let held = self.held.lock().unwrap().remove(&parked.token)?;
        let working = self
            .tasks
            .begin_committed(commit, task, State::Acting, true);
        let (call_off, called_off) = oneshot::channel();
        self.approved
            .lock()
            .unwrap()
            .insert(parked.token.clone(), call_off);
        Some(Approved {
            parked,
            held,
            working,
            called_off,
        })
    }

    /// Run an approved call, apart from whoever asked: a client that goes
    /// away (Ctrl-C on `cosmo confirm`) takes neither the action nor the task
    /// with it.
    async fn approve(&self, token: &str, approved: Option<Approved>, task: Task) -> Approval {
        let Some(approved) = approved else {
            return Approval::NotRun("it isn't held any more".into());
        };
        let Some(engine) = self.myself.get().and_then(Weak::upgrade) else {
            return self.run_confirmed(approved, task).await;
        };
        match tokio::spawn(async move { engine.run_confirmed(approved, task).await }).await {
            Ok(approval) => approval,
            Err(error) => self.outcome_unknown(token, &error),
        }
    }

    /// The approved call's task failed: it may or may not have run. Say that,
    /// and close what it left open.
    fn outcome_unknown(&self, token: &str, error: &tokio::task::JoinError) -> Approval {
        tracing::error!(%error, "a confirmed call failed");
        const UNKNOWN: &str = "outcome unknown: Cosmo failed while running it";
        self.approved.lock().unwrap().remove(token);
        let _commit = self.tasks.commit();
        self.settle_hold(
            token,
            "INTERRUPTED: outcome unknown. Cosmo failed while running it.",
        );
        let _ = self.events.send(Event::HoldResolved {
            token: token.to_owned(),
            executed: true,
            summary: UNKNOWN.into(),
        });
        self.settle_state();
        self.show("I don't know whether that ran: something failed. Please check.");
        Approval::Unknown(UNKNOWN.into())
    }

    /// Check an approved call once more, run it, and start the rest of its
    /// task. Stop and the deadline cut it off; a new instruction doesn't, once
    /// the call is running.
    async fn run_confirmed(&self, approved: Approved, mut task: Task) -> Approval {
        let Approved {
            parked,
            held,
            working,
            mut called_off,
        } = approved;
        {
            let _commit = self.tasks.commit();
            if task.superseded().is_none() {
                self.set_state(State::Acting);
            }
        }
        let checked = tokio::select! {
            biased;
            Ok(why) = &mut called_off => Err(why.to_owned()),
            checked = self.ready(&parked, &held.target, &mut task) => checked,
        };
        // From here on it either runs or it doesn't: nothing calls it off
        // once it is running.
        let starting = {
            let commit = self.tasks.commit();
            let still_approved = self.approved.lock().unwrap().remove(&parked.token);
            match (still_approved, checked) {
                // Whoever called it off has recorded that.
                (None, checked) => Err(called_off
                    .try_recv()
                    .map(str::to_owned)
                    .ok()
                    .or(checked.err())
                    .unwrap_or_else(|| CANCELLED_IT.into())),
                (Some(_), Err(why)) => Err(why),
                (Some(_), Ok(())) => match task.superseded() {
                    Some(why) => Err(cut_short(why)),
                    None => {
                        self.settle_hold(&parked.token, &history::confirmed_running(&parked.token));
                        working.set(&commit, &task, State::Acting, false);
                        self.set_state(State::Acting);
                        Ok(())
                    }
                },
            }
        };
        if let Err(why) = starting {
            drop(working);
            if let Some(resume) = self.refusal_pause.get() {
                resume.notified().await;
            }
            self.refuse(&parked.token, &why, &task);
            return Approval::NotRun(why);
        }
        // Waiting for the user didn't use up the deadline.
        let left = held.task.as_ref().map_or(self.deadline(), |t| t.time_left);
        task.set_limit(left.max(LEAST_TIME.min(self.deadline())));
        let mut started = false;
        let outcome = task
            .run(false, async {
                started = true;
                self.execute_parked(&parked.tool, &parked.args).await
            })
            .await;

        // The result goes into the history as it came, like any tool result,
        // with no word of approval for the model to repeat.
        let (executed, summary, record) = match &outcome {
            Ok(output) => (true, output.clone(), output.clone()),
            Err(_) if started => (
                true,
                "cut off while running: outcome unknown".into(),
                "INTERRUPTED: outcome unknown. It was cut off while it ran.".into(),
            ),
            Err(_) => (
                false,
                "stopped before it ran".into(),
                "NOT RUN: stopped before it began.".to_owned(),
            ),
        };
        let next = held.task.filter(|_| outcome.is_ok());
        let commit = self.tasks.commit();
        let in_history = self.settle_hold(&parked.token, &record);
        let _ = self.events.send(Event::HoldResolved {
            token: parked.token.clone(),
            executed,
            summary: summary.clone(),
        });
        // Whether there's a task left to carry on, and why it can't.
        let next = next.filter(|_| task.superseded().is_none());
        let engine = self.myself.get().and_then(Weak::upgrade);
        let why_not = next.as_ref().and_then(|next| {
            if self.provider_now().as_ref() != Some(&next.provider) {
                Some((next.source, PROVIDER_CHANGED))
            } else if !in_history {
                Some((next.source, DROPPED))
            } else {
                None
            }
        });
        let continues = match (next, engine) {
            (Some(next), Some(engine)) if why_not.is_none() => {
                // In hand and shown before the lock is let go and the answer
                // goes out, so a Stop finds it and a client following the task
                // doesn't take a moment's rest for its end.
                working.set(&commit, &task, State::Thinking, true);
                self.set_state(State::Thinking);
                let ran = parked.tool.clone();
                let history_writes = self.history_writes.load(Ordering::SeqCst);
                tokio::spawn(async move {
                    let source = next.source;
                    let ask = Ask::CarryOn {
                        task: Box::new(next),
                        ran,
                        history_writes,
                    };
                    if let Some(resume) = engine.carry_on_pause.get() {
                        resume.notified().await;
                    }
                    // The result isn't logged: it can quote what the call read.
                    engine.reason(task, source, ask, Some(working)).await;
                    tracing::info!("carried-on task ended");
                });
                drop(commit);
                return Approval::Ran {
                    summary,
                    continues: true,
                    details: hold_details::describe(&parked.tool, &parked.args),
                };
            }
            _ => false,
        };
        // Still under the lock, so nothing is said for a task that a Stop or a
        // new instruction cuts meanwhile.
        drop(working);
        match (why_not, outcome) {
            _ if task.stopped() => {}
            (Some((source, why_not)), _) => {
                self.settle_state();
                self.tell(source, why_not);
            }
            (None, Err(Interruption::TooLong)) => {
                self.cut_off(
                    &task,
                    Interruption::TooLong,
                    &[],
                    std::slice::from_ref(&parked.tool),
                );
            }
            _ => self.settle_state(),
        }
        Approval::Ran {
            summary,
            continues,
            details: hold_details::describe(&parked.tool, &parked.args),
        }
    }

    /// Everything that must still hold just before an approved call runs:
    /// its window has focus (waiting a while for it), the screen's lock and
    /// the gate allow it, and what it acts on hasn't changed.
    async fn ready(
        &self,
        parked: &ParkedCall,
        held: &Result<Target, String>,
        task: &mut Task,
    ) -> Result<(), String> {
        let age = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
            .saturating_sub(parked.parked_at_ms);
        if u128::from(age) > crate::HOLD_LIFETIME.as_millis() {
            return Err("it waited too long to be confirmed".into());
        }
        let held = held
            .as_ref()
            .map_err(|why| format!("Cosmo couldn't tell what it would act on: {why}"))?;
        let surroundings = self
            .surroundings
            .get()
            .ok_or("Cosmo can't see the desktop")?;
        // Now, so nobody is sent to another window for nothing, and again
        // after the wait.
        self.allowed_now(parked)?;
        if let Target::Focused(window) = held {
            let (wait, settle) = *self.focus_wait.get().unwrap_or(&FOCUS_WAIT);
            if !confirm::has_focus(window, surroundings.as_ref()).await {
                let app = window.app_id.rsplit('.').next().unwrap_or(&window.app_id);
                self.show(&format!("Switch back to {app}, and I'll run it."));
            }
            // Waiting for the user isn't the task's time.
            task.set_limit(wait + settle + self.deadline());
            // A new instruction ends the wait: nothing has run.
            task.run(
                true,
                confirm::wait_for_focus(window, surroundings.as_ref(), wait, settle),
            )
            .await
            .map_err(cut_short)??;
        }
        self.allowed_now(parked)?;
        let now = task
            .run(true, self.observe(&parked.tool, &parked.args))
            .await
            .map_err(cut_short)?
            .map_err(|why| format!("Cosmo couldn't check what it would act on: {why}"))?;
        if let Some(why) = confirm::changed(held, &now) {
            return Err(why.into());
        }
        match task.superseded() {
            Some(why) => Err(cut_short(why)),
            None => Ok(()),
        }
    }

    /// The screen's lock and the gate both still allow `parked`.
    fn allowed_now(&self, parked: &ParkedCall) -> Result<(), String> {
        self.refresh_lock();
        if self.gate.lock_state() == LockState::Locked {
            return Err("the screen is locked".into());
        }
        let annotations = self
            .tools
            .lock()
            .unwrap()
            .as_ref()
            .map(|t| t.annotations_of(&parked.tool))
            .unwrap_or_default();
        if self
            .gate
            .verdict_for_call(&parked.tool, &parked.args, &annotations)
            == Verdict::Deny
        {
            return Err("it isn't allowed while the screen may be locked".into());
        }
        Ok(())
    }

    /// An approved call that didn't run: say so, and why.
    fn refuse(&self, token: &str, why: &str, task: &Task) {
        let _commit = self.tasks.commit();
        self.settle_hold(
            token,
            &format!("NOT RUN: the held action was cancelled ({why})."),
        );
        let _ = self.events.send(Event::HoldResolved {
            token: token.to_owned(),
            executed: false,
            summary: why.into(),
        });
        if !task.stopped() {
            self.settle_state();
            self.show(&format!("I didn't run it: {why}."));
        }
    }

    /// Say something Cosmo itself has to say: on screen, and aloud unless the
    /// request was typed.
    fn tell(&self, source: UtteranceSource, said: &str) {
        match &self.speech {
            Some(speech) if source != UtteranceSource::Typed => {
                let _ = self.events.send(Event::Reply { text: said.into() });
                speech.speak(said.into());
            }
            _ => self.show(said),
        }
    }

    /// The provider a request would go to now: its name and address.
    fn provider_now(&self) -> Option<(&'static str, String)> {
        let cfg = self.ai.reasoning_cfg.lock().unwrap().clone();
        cosmo_reason::provider::Endpoint::resolve(
            &cfg,
            std::env::var("COSMO_API_BASE").ok().as_deref(),
        )
        .ok()
        .map(|e| (e.provider.name, e.url))
    }

    /// Execute a parked (confirmed) call through the same tool host the loop
    /// uses. Sensitive tools still respect the lock policy: the gate denied
    /// them at park time, so anything parked here passed Surface A/B.
    async fn execute_parked(&self, tool: &str, args: &serde_json::Value) -> String {
        let Some(tools) = self.tools.lock().unwrap().clone() else {
            return "agent not connected".into();
        };
        tools
            .execute(tool, args.clone())
            .instrument(tracing::info_span!("tool", tool = %tool, confirmed = true))
            .await
    }
}

#[cfg(feature = "ears")]
impl crate::ears::Host for Engine {
    fn set_state(&self, state: State) {
        // The ears are done with `Idle`; a task may still be in hand.
        self.state.set(match state {
            State::Idle => self.state.resting(),
            other => other,
        });
    }

    fn emit(&self, event: Event) {
        let _ = self.events.send(event);
    }

    fn interrupt_speech(&self) {
        self.hushed.store(self.state.speaking(), Ordering::SeqCst);
        Engine::interrupt_speech(self);
    }

    fn can_stop(&self) -> bool {
        self.tasks.state().is_some() || !self.gate.pending().is_empty() || self.state.speaking()
    }

    fn paused(&self) -> bool {
        self.paused.load(Ordering::SeqCst)
    }

    fn hotwords(&self) -> String {
        // The focus lookup is a Wayland round trip: only paid for when a
        // per-app set exists (none until phase 4).
        let app = self
            .hotwords
            .has_app_sets()
            .then(|| cosmo_focus::FocusMirror::connect().ok()?.focused_app_id())
            .flatten();
        self.hotwords.for_app(app.as_deref())
    }

    fn turn(self: Arc<Self>, text: String, source: UtteranceSource) {
        tokio::spawn(async move {
            let result = self.utterance(text, source).await;
            tracing::info!(?source, ?result, "spoken turn");
        });
    }
}

#[cfg(test)]
mod tests {
    use super::tail_start;
    use serde_json::json;

    #[tokio::test]
    async fn speak_only_the_reason_and_show_the_switch_back_command() {
        use super::{Engine, UtteranceSource};
        use cosmo_reason::{Failure, ReasonError};
        let mut engine =
            Engine::new(Default::default(), tokio::sync::broadcast::channel(8).0).await;
        engine
            .ai
            .recovery
            .lock()
            .unwrap()
            .leaving(&cosmo_config::Config {
                provider: "openrouter".into(),
                ..Default::default()
            });
        let (speech, sink, _, _) = crate::speech::tests::setup();
        engine.speech = Some(speech);
        let error = ReasonError::Provider(Failure::RejectedKey);
        let sentence = "Anthropic rejected the API key.";
        let typed = engine.ai_failure(UtteranceSource::Typed, "anthropic", &error, false);
        let cosmo_ipc::TurnResult::Failed { reason } = typed else {
            panic!()
        };
        assert!(reason.starts_with(sentence) && reason.contains("cosmo use openrouter"));
        assert!(crate::speech::tests::played(&sink, 0).await.is_empty());
        engine.ai_failure(UtteranceSource::KeyHeld, "anthropic", &error, false);
        // FakeVoice produces one sample per byte.
        assert_eq!(
            crate::speech::tests::played(&sink, 1).await,
            [sentence.len()]
        );
    }

    #[tokio::test]
    async fn two_failed_providers_still_offer_the_original_model() {
        use super::{Engine, Response, TurnResult, UtteranceSource};
        use cosmo_reason::{Failure, ReasonError};
        let cfg = cosmo_config::Config {
            provider: "openrouter".into(),
            model: "example/sky_blue-2.3:fast".into(),
            api_base: "https://private.invalid".into(),
            ..Default::default()
        };
        let engine = Engine::new(cfg, tokio::sync::broadcast::channel(8).0).await;
        let dir = std::env::temp_dir().join(format!("cosmo-switch-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("config.ron");
        for (provider, failure) in [
            ("anthropic", Failure::RejectedKey),
            ("ollama", Failure::Unreachable),
        ] {
            assert!(matches!(
                engine.set_reasoning_at(&path, provider, "").await,
                Response::ReasoningSet { .. }
            ));
            assert!(engine.status().last_ai_failure.is_none());
            assert!(engine.usage_check().ok);
            let TurnResult::Failed { reason } = engine.ai_failure(
                UtteranceSource::Typed,
                provider,
                &ReasonError::Provider(failure),
                false,
            ) else {
                panic!()
            };
            assert!(
                reason.contains("cosmo use openrouter --model example/sky_blue-2.3:fast"),
                "{reason}"
            );
            assert!(reason.contains("custom endpoint") && !reason.contains("private.invalid"));
            assert!(!reason.contains("cosmo use anthropic"));
        }
        assert!(matches!(
            engine
                .set_reasoning_at(&path, "ollama", "example:blue")
                .await,
            Response::ReasoningSet { .. }
        ));
        assert!(engine.status().last_ai_failure.is_none());
        assert!(engine.usage_check().ok);
        let error = ReasonError::Provider(Failure::RejectedKey);
        engine.ai_failure(UtteranceSource::Typed, "ollama", &error, false);
        engine.ai.key_changed("openrouter").await;
        assert!(engine.status().last_ai_failure.is_some());
        assert!(!engine.usage_check().ok);
        engine
            .handle(super::Command::KeyChanged {
                provider: "ollama".into(),
            })
            .await;
        assert!(engine.status().last_ai_failure.is_none());
        assert!(engine.usage_check().ok);
        engine.set_reasoning_at(&path, "openai", "").await;
        let TurnResult::Failed { reason } =
            engine.ai_failure(UtteranceSource::Typed, "openai", &error, false)
        else {
            panic!()
        };
        assert!(reason.contains("cosmo use openrouter --model example/sky_blue-2.3:fast"));
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    fn assistant_with_call(id: &str) -> serde_json::Value {
        json!({"role": "assistant", "tool_calls": [{"id": id}]})
    }
    fn tool_result(id: &str) -> serde_json::Value {
        json!({"role": "tool", "tool_call_id": id, "content": "ok"})
    }

    /// Truncating the retained history must never open the window on a
    /// `role: "tool"` message: it answers an assistant `tool_call` that the
    /// cut just discarded, and the API rejects the orphan — turning history
    /// compaction into a delayed, hard-to-attribute 400.
    #[test]
    fn tail_never_starts_on_an_orphan_tool_result() {
        let history = vec![
            json!({"role": "user", "content": "one"}),
            assistant_with_call("a"),
            tool_result("a"),
            tool_result("a2"),
            json!({"role": "assistant", "content": "done"}),
        ];
        // Keeping 3 would cut at index 2, a tool result. Walk forward past
        // every leading tool result instead.
        let start = tail_start(&history, 3);
        assert_eq!(start, 4);
        assert_eq!(history[start]["role"], "assistant");

        // A cut that already lands on a valid boundary is left alone.
        assert_eq!(tail_start(&history, 4), 1);
        // Keeping more than there is keeps everything.
        assert_eq!(tail_start(&history, 99), 0);
    }

    /// All-tool-results is degenerate but must not index out of bounds.
    #[test]
    fn tail_start_handles_all_tool_results() {
        let history = vec![tool_result("a"), tool_result("b")];
        assert_eq!(tail_start(&history, 1), history.len());
        assert_eq!(tail_start(&[], 5), 0);
    }
}
