//! Stop, the task deadline and what an interrupted task leaves behind
//! (`docs/task-control.md`), through the engine, against a fake provider,
//! tools, actuator and audio sink.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

mod common;

use cosmo_audio::{AudioError, Clip, Outcome};
use cosmo_config::Config;
use cosmo_daemon::engine::Engine;
use cosmo_daemon::reflex::{Actuator, Reflex};
use cosmo_daemon::speech::SpeechSink;
use cosmo_gate::{LockState, UtteranceSource};
use cosmo_ipc::{Command, ConfirmOutcome, Event, Response, State, TurnResult};
use cosmo_reason::tools::{ToolHost, function_schema};
use cosmo_reflex::{AppIndex, Intent, Matcher};
use cosmo_tts::{LatencyClass, Pcm, Registry, TtsError, Voice, VoiceProvider};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::{Notify, broadcast};
use tokio::task::JoinHandle;

/// How long anything that should be immediate may take.
const PROMPT: Duration = Duration::from_secs(5);

// --- the fake provider ---

/// What the fake provider does with one chat request.
enum Step {
    /// Stream these payloads and finish.
    Stream(Vec<String>),
    /// Start the response and then go quiet.
    Hang,
    /// Reject the key.
    Reject,
}

#[derive(Default)]
struct Api {
    /// Chat request bodies, in order.
    bodies: Mutex<Vec<Value>>,
    asked: Notify,
}

impl Api {
    fn requests(&self) -> usize {
        self.bodies.lock().unwrap().len()
    }

    /// The messages of request `n`, without the system prompt.
    fn messages(&self, n: usize) -> Vec<Value> {
        self.bodies.lock().unwrap()[n]["messages"]
            .as_array()
            .unwrap()[1..]
            .to_vec()
    }
}

async fn fake_api(steps: Vec<Step>) -> (String, Arc<Api>) {
    let api = Arc::new(Api::default());
    let seen = Arc::clone(&api);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut steps = steps.into_iter();
        let mut hung = Vec::new();
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut head = Vec::new();
            let mut one = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if sock.read_exact(&mut one).await.is_err() {
                    break;
                }
                head.push(one[0]);
            }
            let head = String::from_utf8_lossy(&head).to_lowercase();
            let len: usize = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length:"))
                .and_then(|v| v.trim().parse().ok())
                .unwrap_or(0);
            let mut body = vec![0u8; len];
            let _ = sock.read_exact(&mut body).await;
            let Some(step) = steps.next() else { continue };
            seen.bodies
                .lock()
                .unwrap()
                .push(serde_json::from_slice(&body).unwrap());
            if matches!(step, Step::Reject) {
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\n\
                          content-length: 2\r\nconnection: close\r\n\r\n{}",
                    )
                    .await;
                let _ = sock.shutdown().await;
                seen.asked.notify_one();
                continue;
            }
            let _ = sock
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                      connection: close\r\n\r\n",
                )
                .await;
            match step {
                Step::Stream(payloads) => {
                    for p in payloads {
                        let _ = sock.write_all(format!("data: {p}\n\n").as_bytes()).await;
                    }
                    let _ = sock.write_all(b"data: [DONE]\n\n").await;
                    let _ = sock.shutdown().await;
                }
                Step::Hang => hung.push(sock),
                Step::Reject => unreachable!("answered above"),
            }
            seen.asked.notify_one();
        }
    });
    (format!("http://{addr}"), api)
}

fn chunk(delta: Value, finish: Option<&str>) -> String {
    json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}).to_string()
}

/// A response asking for `calls`, as (tool, arguments).
fn calls(calls: &[(&str, Value)]) -> Step {
    let tool_calls: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(i, (name, args))| {
            json!({"index": i, "id": format!("c{i}"), "type": "function",
                "function": {"name": name, "arguments": args.to_string()}})
        })
        .collect();
    Step::Stream(vec![
        chunk(json!({"tool_calls": tool_calls}), None),
        chunk(json!({}), Some("tool_calls")),
    ])
}

fn says(text: &str) -> Step {
    Step::Stream(vec![
        chunk(json!({"content": text}), None),
        chunk(json!({}), Some("stop")),
    ])
}

/// A call the gate holds.
fn reboot() -> (&'static str, Value) {
    ("run_in_terminal", json!({"command": "systemctl reboot"}))
}

// --- the fake tools, actuator and sink ---

/// Something a fake does in the middle of a call.
#[derive(Default)]
struct Hook(Mutex<Option<Box<dyn FnMut() + Send>>>);

impl Hook {
    fn set(&self, f: impl FnMut() + Send + 'static) {
        *self.0.lock().unwrap() = Some(Box::new(f));
    }

    fn run(&self) {
        if let Some(f) = self.0.lock().unwrap().as_mut() {
            f();
        }
    }
}

#[derive(Default)]
struct Tools {
    /// Run inside a call to `hooked`, which then returns at once.
    hook: Hook,
    /// Calls that started, by tool name.
    ran: Mutex<Vec<String>>,
    /// Calls to these tools never return.
    stuck: Mutex<Vec<&'static str>>,
    /// Lets a `gated` call return.
    release: Notify,
    /// Makes `run_in_terminal` wait for `release_terminal`.
    hold_terminal: AtomicBool,
    release_terminal: Notify,
    started: Notify,
    /// Set when a stuck call is dropped.
    dropped: Arc<AtomicBool>,
}

struct OnDrop(Arc<AtomicBool>);

impl Drop for OnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl Tools {
    fn ran(&self) -> Vec<String> {
        self.ran.lock().unwrap().clone()
    }
}

impl ToolHost for Tools {
    fn tool_schemas(&self) -> Vec<Value> {
        ["quick", "slow", "gated", "hooked", "run_in_terminal"]
            .iter()
            .map(|n| function_schema(n, n, json!({"type": "object", "properties": {}})))
            .collect()
    }

    fn annotations_of(&self, _: &str) -> cosmo_gate::Annotations {
        cosmo_gate::Annotations {
            read_only: true,
            destructive: false,
        }
    }

    fn execute(&self, name: &str, _: Value) -> Pin<Box<dyn Future<Output = String> + Send + '_>> {
        let name = name.to_owned();
        Box::pin(async move {
            self.ran.lock().unwrap().push(name.clone());
            self.started.notify_one();
            if self.stuck.lock().unwrap().contains(&name.as_str()) {
                let _dropped = OnDrop(Arc::clone(&self.dropped));
                std::future::pending::<()>().await;
            }
            if name == "hooked" {
                self.hook.run();
            }
            if name == "gated" {
                self.release.notified().await;
            }
            if name == "run_in_terminal" && self.hold_terminal.load(Ordering::SeqCst) {
                self.release_terminal.notified().await;
            }
            format!("{name} finished")
        })
    }
}

#[derive(Default)]
struct Desktop {
    /// Run inside every action, before it returns.
    hook: Hook,
    acted: Mutex<Vec<Intent>>,
    /// Actions never return.
    stuck: AtomicBool,
    /// Actions fail.
    failing: AtomicBool,
    started: Notify,
}

impl Desktop {
    fn acted(&self) -> usize {
        self.acted.lock().unwrap().len()
    }
}

impl Actuator for Desktop {
    fn act<'a>(&'a self, intent: &'a Intent) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            self.acted.lock().unwrap().push(intent.clone());
            self.started.notify_one();
            if self.stuck.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            self.hook.run();
            if self.failing.load(Ordering::SeqCst) {
                return Err("no player".into());
            }
            Ok("done".into())
        })
    }
}

/// Clips never drain on their own: only `stop` or `drain` ends them.
#[derive(Default)]
struct Sink {
    played: AtomicUsize,
    stops: AtomicUsize,
    playing: Notify,
    stop: Arc<Notify>,
}

impl Sink {
    /// Play out what is queued.
    fn drain(&self) {
        self.stop.notify_waiters();
    }
}

impl SpeechSink for Sink {
    fn play(&self, _: Clip) -> BoxFuture<'static, Result<Outcome, AudioError>> {
        self.played.fetch_add(1, Ordering::SeqCst);
        self.playing.notify_one();
        let stop = Arc::clone(&self.stop);
        Box::pin(async move {
            stop.notified().await;
            Ok(Outcome::Cancelled)
        })
    }

    fn stop(&self) {
        self.stops.fetch_add(1, Ordering::SeqCst);
        self.stop.notify_waiters();
    }
}

/// A voice that synthesizes a short silence for anything.
struct FakeVoice;

impl VoiceProvider for FakeVoice {
    fn id(&self) -> &str {
        "fake"
    }
    fn list_voices(&self) -> Vec<Voice> {
        Vec::new()
    }
    fn synthesize(&self, _: &str, _: &str) -> BoxFuture<'_, Result<Pcm, TtsError>> {
        Box::pin(async { Ok(Pcm::new(24_000, vec![0.0; 240])) })
    }
    fn is_local(&self) -> bool {
        true
    }
    fn latency_class(&self) -> LatencyClass {
        LatencyClass::Fast
    }
}

fn voices() -> Registry {
    let mut registry = Registry::new();
    registry.register("fake", |_| Ok(Box::new(FakeVoice)));
    registry
}

// --- the rig ---

/// The provider settings in the environment are process-wide: tests take turns.
async fn exclusive() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    LOCK.lock().await
}

struct Rig {
    engine: Arc<Engine>,
    api: Arc<Api>,
    tools: Arc<Tools>,
    desktop: Arc<Desktop>,
    events: broadcast::Receiver<Event>,
}

impl Rig {
    async fn new(steps: Vec<Step>) -> Self {
        Self::with(steps, Config::default(), None).await
    }

    async fn with(steps: Vec<Step>, cfg: Config, sink: Option<Arc<Sink>>) -> Self {
        let (base, api) = fake_api(steps).await;
        // A provider switch writes the config file: not the real one.
        let config =
            std::env::temp_dir().join(format!("cosmo-task-control-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&config);
        std::fs::create_dir_all(config.join("cosmo")).unwrap();
        // SAFETY: tests serialize on `exclusive()`; nothing else reads these.
        #[allow(unsafe_code)] // env writes are unsafe in Rust 2024; see SAFETY
        unsafe {
            std::env::set_var("COSMO_API_BASE", base);
            std::env::set_var("OPENAI_API_KEY", "sk-test");
            std::env::set_var("COSMO_API_KEY", "sk-test");
            std::env::set_var("XDG_CONFIG_HOME", config);
        }
        let (tx, events) = broadcast::channel::<Event>(256);
        let mut engine = Engine::new(cfg, tx).await;
        if let Some(sink) = sink {
            engine.attach_speech_with(voices(), sink);
        }
        let tools = Arc::new(Tools::default());
        engine.attach_tools(Arc::clone(&tools) as Arc<dyn ToolHost>, 1);
        let desktop = Arc::new(Desktop::default());
        engine.attach_reflex(Reflex::new(
            Matcher::new(AppIndex::default()),
            Arc::clone(&desktop) as Arc<dyn Actuator>,
        ));
        let engine = engine.shared();
        common::attach(&engine);
        Self {
            engine,
            api,
            tools,
            desktop,
            events,
        }
    }

    /// A turn said with the trigger key held, in the background.
    fn say(&self, text: &str) -> JoinHandle<TurnResult> {
        self.hear(text, UtteranceSource::KeyHeld)
    }

    fn hear(&self, text: &str, source: UtteranceSource) -> JoinHandle<TurnResult> {
        let engine = Arc::clone(&self.engine);
        let text = text.to_owned();
        tokio::spawn(async move { engine.utterance(text, source).await })
    }

    /// Run a turn to its end.
    async fn turn(&self, text: &str) -> TurnResult {
        finished(self.say(text)).await
    }

    async fn stop(&self) -> (bool, u32) {
        match self.engine.handle(Command::Stop).await {
            Response::Stopped { task, holds } => (task, holds),
            other => panic!("{other:?}"),
        }
    }

    /// Wait for the next `n`th tool call to start.
    async fn tool_started(&self) {
        within(self.tools.started.notified()).await;
    }

    async fn state(&self) -> State {
        match self.engine.handle(Command::Status).await {
            Response::Status(s) => s.state,
            other => panic!("{other:?}"),
        }
    }

    async fn last_ai_failure(&self) -> Option<String> {
        match self.engine.handle(Command::Status).await {
            Response::Status(s) => s.last_ai_failure,
            other => panic!("{other:?}"),
        }
    }

    async fn switch_provider(&self) {
        let response = self
            .engine
            .handle(Command::ReasoningSet {
                provider: "openrouter".into(),
                model: String::new(),
            })
            .await;
        assert!(
            matches!(response, Response::ReasoningSet { .. }),
            "{response:?}"
        );
    }

    /// Play out the speech until the daemon no longer shows `Speaking`.
    async fn drained(&self, sink: &Sink) -> State {
        within(async {
            loop {
                sink.drain();
                tokio::time::sleep(Duration::from_millis(5)).await;
                let state = self.state().await;
                if state != State::Speaking {
                    return state;
                }
            }
        })
        .await
    }

    /// Wait for `clips` clips to have been queued.
    async fn queued(&self, sink: &Sink, clips: usize) {
        within(async {
            while sink.played.load(Ordering::SeqCst) < clips {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
    }

    fn events(&mut self) -> Vec<Event> {
        std::iter::from_fn(|| self.events.try_recv().ok()).collect()
    }
}

async fn within<T>(f: impl Future<Output = T>) -> T {
    tokio::time::timeout(PROMPT, f).await.expect("too slow")
}

async fn finished(turn: JoinHandle<TurnResult>) -> TurnResult {
    within(turn).await.unwrap()
}

fn failed_with(result: &TurnResult, reason: &str) -> bool {
    matches!(result, TurnResult::Failed { reason: r } if r == reason)
}

/// Every tool call is answered by the results that directly follow it. (The
/// fake reuses call ids between rounds, as some providers do.)
fn assert_answered(messages: &[Value]) {
    for (at, m) in messages.iter().enumerate() {
        let Some(calls) = m["tool_calls"].as_array() else {
            continue;
        };
        let answers: Vec<&Value> = messages[at + 1..]
            .iter()
            .take_while(|m| m["role"] == "tool")
            .map(|m| &m["tool_call_id"])
            .collect();
        let asked: Vec<&Value> = calls.iter().map(|c| &c["id"]).collect();
        assert_eq!(answers, asked, "{messages:#?}");
    }
}

fn content(m: &Value) -> &str {
    m["content"].as_str().unwrap_or("")
}

fn replies(events: &[Event]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Reply { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

// --- Stop ---

#[tokio::test(flavor = "multi_thread")]
async fn stop_during_a_provider_call() {
    let _turn = exclusive().await;
    let mut rig = Rig::new(vec![Step::Hang, says("Hello.")]).await;
    let first = rig.say("plan my week");
    within(rig.api.asked.notified()).await;

    assert_eq!(rig.stop().await, (true, 0));
    assert!(failed_with(&finished(first).await, "stopped"));
    assert_eq!(rig.state().await, State::Idle);
    assert!(replies(&rig.events()).is_empty());

    rig.turn("hello there").await;
    let sent = rig.api.messages(1);
    assert_eq!(content(&sent[0]), "plan my week");
    assert_eq!(sent[1]["role"], "assistant");
    assert!(content(&sent[1]).contains("stopped me"), "{sent:?}");
    assert_eq!(content(&sent[2]), "hello there");
    assert_eq!(sent.len(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_during_a_tool_call() {
    let _turn = exclusive().await;
    let rig = Rig::new(vec![
        calls(&[
            ("quick", json!({})),
            ("slow", json!({})),
            ("gated", json!({})),
        ]),
        says("Hello."),
    ])
    .await;
    rig.tools.stuck.lock().unwrap().push("slow");
    let first = rig.say("do three things");
    while rig.tools.ran().len() < 2 {
        rig.tool_started().await;
    }

    assert_eq!(rig.stop().await, (true, 0));
    assert!(failed_with(&finished(first).await, "stopped"));
    assert!(
        rig.tools.dropped.load(Ordering::SeqCst),
        "the call is dropped"
    );
    assert_eq!(rig.tools.ran(), ["quick", "slow"], "nothing new started");

    rig.turn("what happened").await;
    let sent = rig.api.messages(1);
    assert_answered(&sent);
    assert_eq!(content(&sent[0]), "do three things");
    assert_eq!(content(&sent[2]), "quick finished");
    assert!(content(&sent[3]).contains("outcome unknown"), "{sent:?}");
    assert!(content(&sent[4]).starts_with("NOT RUN"), "{sent:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_with_a_hold_pending() {
    let _turn = exclusive().await;
    let mut rig = Rig::new(vec![calls(&[reboot()]), says("Hello.")]).await;
    rig.turn("reboot the machine").await;
    let token = rig.engine.gate().pending()[0].token.clone();
    rig.events();

    assert_eq!(rig.stop().await, (false, 1));
    assert!(rig.engine.gate().pending().is_empty());
    assert_eq!(rig.state().await, State::Idle);
    assert!(rig.events().iter().any(|e| matches!(
        e,
        Event::HoldResolved { token: t, executed: false, .. } if *t == token
    )));
    let confirm = rig.engine.handle(Command::Confirm { token }).await;
    assert!(matches!(
        confirm,
        Response::Confirm {
            outcome: ConfirmOutcome::Unknown
        }
    ));
    assert!(rig.tools.ran().is_empty(), "never run");

    rig.turn("did it restart").await;
    let sent = rig.api.messages(1);
    assert_answered(&sent);
    assert!(content(&sent[2]).starts_with("NOT RUN"), "{sent:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_while_speaking() {
    let _turn = exclusive().await;
    let sink = Arc::new(Sink::default());
    let cfg = Config {
        voice_provider: "fake".into(),
        ..Config::default()
    };
    let rig = Rig::with(
        vec![says("One sentence here. Then another one. And a third.")],
        cfg,
        Some(Arc::clone(&sink)),
    )
    .await;
    rig.turn("tell me something").await;
    within(sink.playing.notified()).await;
    while rig.state().await != State::Speaking {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let stops = sink.stops.load(Ordering::SeqCst);

    assert_eq!(rig.stop().await, (true, 0));
    assert!(sink.stops.load(Ordering::SeqCst) > stops, "speech is cut");
    let played = sink.played.load(Ordering::SeqCst);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(sink.played.load(Ordering::SeqCst), played, "no late audio");
    assert_eq!(rig.state().await, State::Idle);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spoken_stop_needs_no_model_and_stop_the_music_is_a_player_command() {
    let _turn = exclusive().await;
    let mut rig = Rig::new(vec![calls(&[("slow", json!({}))])]).await;
    rig.tools.stuck.lock().unwrap().push("slow");
    let first = rig.say("do the slow thing");
    rig.tool_started().await;

    let result = finished(rig.hear("Hey Cosmo, stop.", UtteranceSource::OpenMic)).await;
    assert!(
        matches!(
            result,
            TurnResult::Stopped {
                task: true,
                holds: 0
            }
        ),
        "{result:?}"
    );
    assert!(failed_with(&finished(first).await, "stopped"));
    assert_eq!(rig.api.requests(), 1, "no model for the stop");
    assert_eq!(rig.desktop.acted(), 0);
    assert!(replies(&rig.events()).is_empty(), "something was stopped");

    let result = rig.turn("stop the music").await;
    assert!(matches!(result, TurnResult::Reflexed { .. }), "{result:?}");
    assert_eq!(rig.api.requests(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_works_while_paused_and_locked() {
    let _turn = exclusive().await;
    let rig = Rig::new(vec![
        calls(&[("slow", json!({}))]),
        calls(&[("slow", json!({}))]),
    ])
    .await;
    rig.tools.stuck.lock().unwrap().push("slow");
    for spoken in [false, true] {
        let turn = rig.say("do the slow thing");
        rig.tool_started().await;
        rig.engine.handle(Command::Toggle).await;
        rig.engine.gate().set_lock_state(LockState::Locked);
        if spoken {
            let result = finished(rig.say("cancel")).await;
            assert!(matches!(result, TurnResult::Stopped { task: true, .. }));
        } else {
            assert_eq!(rig.stop().await, (true, 0));
        }
        assert!(failed_with(&finished(turn).await, "stopped"));
        rig.engine.handle(Command::Toggle).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_spoken_stop_with_nothing_to_stop_says_so_and_starts_nothing() {
    let _turn = exclusive().await;
    let mut rig = Rig::new(vec![]).await;
    let result = rig.turn("stop").await;
    assert!(
        matches!(
            result,
            TurnResult::Stopped {
                task: false,
                holds: 0
            }
        ),
        "{result:?}"
    );
    assert_eq!(replies(&rig.events()), ["Nothing to stop."]);
    assert_eq!(rig.state().await, State::Speaking, "shown on the overlay");
    assert_eq!((rig.api.requests(), rig.desktop.acted()), (0, 0));

    // The command line prints its own line, so nothing is shown for it.
    assert_eq!(rig.stop().await, (false, 0));
    finished(rig.hear("stop", UtteranceSource::Typed)).await;
    assert!(replies(&rig.events()).is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_during_a_local_action() {
    let _turn = exclusive().await;
    let mut rig = Rig::new(vec![]).await;
    rig.desktop.stuck.store(true, Ordering::SeqCst);
    let turn = rig.say("maximize this window");
    within(rig.desktop.started.notified()).await;

    assert_eq!(rig.stop().await, (true, 0));
    assert!(failed_with(&finished(turn).await, "stopped"));
    assert_eq!(rig.state().await, State::Idle);
    assert_eq!(rig.api.requests(), 0, "a stopped action doesn't escalate");
    let events = rig.events();
    assert_no_tool_finished(&events);
    // What takes the action off the overlay instead.
    assert!(matches!(
        events.iter().rfind(|e| matches!(e, Event::State { .. })),
        Some(Event::State { state: State::Idle })
    ));
}

fn assert_no_tool_finished(events: &[Event]) {
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::ToolFinished { .. })),
        "{events:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn stop_during_a_confirmed_action() {
    let _turn = exclusive().await;
    let mut rig = Rig::new(vec![calls(&[reboot()]), says("Hello.")]).await;
    rig.turn("reboot the machine").await;
    let token = rig.engine.gate().pending()[0].token.clone();
    rig.tools.stuck.lock().unwrap().push("run_in_terminal");
    let engine = Arc::clone(&rig.engine);
    let confirm = tokio::spawn(async move { engine.handle(Command::Confirm { token }).await });
    rig.tool_started().await;
    rig.events();

    // A new instruction leaves it running.
    rig.turn("hello there").await;
    assert!(!rig.tools.dropped.load(Ordering::SeqCst));
    assert!(!confirm.is_finished());

    assert!(rig.stop().await.0);
    let response = within(confirm).await.unwrap();
    assert!(
        matches!(&response, Response::Confirm { outcome: ConfirmOutcome::Executed { summary, .. } }
            if summary.contains("outcome unknown")),
        "{response:?}"
    );
    assert!(rig.tools.dropped.load(Ordering::SeqCst));
    assert!(
        rig.events()
            .iter()
            .any(|e| matches!(e, Event::HoldResolved { executed: true, .. }))
    );
}

/// A local command that fails just as Stop lands must not go on to the model.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_during_a_failing_local_action_ends_there() {
    let _turn = exclusive().await;
    let mut rig = Rig::new(vec![says("Hello.")]).await;
    rig.desktop.failing.store(true, Ordering::SeqCst);
    let engine = Arc::clone(&rig.engine);
    rig.desktop.hook.set(move || {
        engine.stop();
    });

    let result = rig.turn("maximize this window").await;
    assert!(failed_with(&result, "stopped"), "{result:?}");
    assert_eq!(rig.api.requests(), 0);
    assert_no_tool_finished(&rig.events());

    // Nor does the model hear of it later.
    rig.turn("hello there").await;
    let sent = rig.api.messages(0);
    assert_eq!(sent.len(), 1, "{sent:#?}");
}

/// The same for a harmless command, which would otherwise take over as a new
/// instruction and cancel what the user started after the Stop.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_during_a_failing_harmless_command_leaves_later_work_alone() {
    let _turn = exclusive().await;
    let rig = Rig::new(vec![]).await;
    rig.desktop.failing.store(true, Ordering::SeqCst);
    let engine = Arc::clone(&rig.engine);
    rig.desktop.hook.set(move || {
        engine.stop();
        // Held after the Stop.
        engine
            .gate()
            .park("run_in_terminal", reboot().1, "reboot".into());
    });

    let result = rig.turn("pause").await;
    assert!(failed_with(&result, "stopped"), "{result:?}");
    assert_eq!(rig.engine.gate().pending().len(), 1);
    assert_eq!(rig.api.requests(), 0);
}

/// A second Stop finds nothing, even while the first task is still letting go.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_stop_in_a_row_finds_nothing() {
    let _turn = exclusive().await;
    let rig = Rig::new(vec![calls(&[("hooked", json!({}))])]).await;
    let stops = Arc::new(Mutex::new(Vec::new()));
    let (engine, seen) = (Arc::clone(&rig.engine), Arc::clone(&stops));
    rig.tools.hook.set(move || {
        // Called from inside the task, so it cannot have ended.
        seen.lock().unwrap().extend([engine.stop(), engine.stop()]);
    });
    finished(rig.say("do the thing")).await;
    assert_eq!(*stops.lock().unwrap(), [(true, 0), (false, 0)]);
}

/// Stop lands as the model's turn completes: the tokens still count, but no
/// event follows the Stop.
#[tokio::test(flavor = "multi_thread")]
async fn a_stopped_task_sends_no_late_usage() {
    let _turn = exclusive().await;
    let Step::Stream(mut payloads) = calls(&[("hooked", json!({})), reboot()]) else {
        unreachable!()
    };
    payloads.push(
        json!({"choices": [], "usage": {"prompt_tokens": 40, "completion_tokens": 2,
            "total_tokens": 42}})
        .to_string(),
    );
    let mut rig = Rig::new(vec![Step::Stream(payloads)]).await;
    let engine = Arc::clone(&rig.engine);
    rig.tools.hook.set(move || {
        engine.stop();
    });

    let result = rig.turn("do two things").await;
    assert!(failed_with(&result, "stopped"), "{result:?}");
    let events = rig.events();
    assert!(
        !events.iter().any(|e| matches!(e, Event::Usage { .. })),
        "{events:?}"
    );
    let Response::Doctor(report) = rig.engine.handle(Command::Doctor).await else {
        panic!()
    };
    let usage = report
        .checks
        .iter()
        .find(|c| c.name == "token use")
        .unwrap();
    assert!(usage.detail.contains("42"), "{}", usage.detail);
}

// --- a new instruction ---

#[tokio::test(flavor = "multi_thread")]
async fn a_redirect_remembers_the_finished_action() {
    let _turn = exclusive().await;
    let rig = Rig::new(vec![
        calls(&[("quick", json!({})), ("slow", json!({}))]),
        says("Right."),
    ])
    .await;
    rig.tools.stuck.lock().unwrap().push("slow");
    let first = rig.say("open the report and print it");
    while rig.tools.ran().len() < 2 {
        rig.tool_started().await;
    }

    let second = rig.turn("actually email it instead").await;
    assert!(
        matches!(&second, TurnResult::Completed { reply, .. } if reply == "Right."),
        "{second:?}"
    );
    assert!(failed_with(&finished(first).await, "interrupted"));

    let sent = rig.api.messages(1);
    assert_answered(&sent);
    assert_eq!(content(&sent[0]), "open the report and print it");
    assert_eq!(content(&sent[2]), "quick finished");
    assert!(content(&sent[3]).contains("outcome unknown"), "{sent:?}");
    assert!(content(&sent[4]).contains("new instruction"), "{sent:?}");
    assert_eq!(content(&sent[5]), "actually email it instead");
}

#[tokio::test(flavor = "multi_thread")]
async fn harmless_commands_leave_the_task_and_the_hold_alone() {
    let _turn = exclusive().await;
    let rig = Rig::new(vec![
        calls(&[("gated", json!({}))]),
        says("All done."),
        calls(&[reboot()]),
        says("Hello."),
    ])
    .await;
    let harmless = ["pause", "next track", "volume down", "what time is it"];

    let task = rig.say("do the long thing");
    rig.tool_started().await;
    for said in harmless {
        let result = rig.turn(said).await;
        assert!(matches!(result, TurnResult::Reflexed { .. }), "{said}");
    }
    rig.tools.release.notify_one();
    let result = finished(task).await;
    assert!(
        matches!(&result, TurnResult::Completed { reply, .. } if reply == "All done."),
        "{result:?}"
    );

    rig.turn("reboot the machine").await;
    for said in harmless {
        rig.turn(said).await;
        assert_eq!(rig.engine.gate().pending().len(), 1, "{said}");
    }
    assert_eq!(rig.desktop.acted(), 8);

    // Neither does a yes from an open mic, which confirms nothing.
    let result = finished(rig.hear("yes", UtteranceSource::OpenMic)).await;
    assert!(matches!(result, TurnResult::ConfirmNeedsKey), "{result:?}");
    assert_eq!(rig.engine.gate().pending().len(), 1);

    // Anything else clears it: the target may have changed.
    rig.turn("maximize this window").await;
    assert!(rig.engine.gate().pending().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_open_mic_yes_does_not_cancel_the_task() {
    let _turn = exclusive().await;
    let rig = Rig::new(vec![calls(&[("gated", json!({}))]), says("All done.")]).await;
    let task = rig.say("do the long thing");
    rig.tool_started().await;
    finished(rig.hear("yes", UtteranceSource::OpenMic)).await;
    rig.tools.release.notify_one();
    assert!(matches!(finished(task).await, TurnResult::Completed { .. }));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_harmless_command_that_fails_goes_to_the_model_as_an_instruction() {
    let _turn = exclusive().await;
    let rig = Rig::new(vec![calls(&[("slow", json!({}))]), says("No player.")]).await;
    rig.tools.stuck.lock().unwrap().push("slow");
    rig.desktop.failing.store(true, Ordering::SeqCst);
    let first = rig.say("do the slow thing");
    rig.tool_started().await;

    let second = rig.turn("pause").await;
    assert!(
        matches!(&second, TurnResult::Completed { reply, .. } if reply == "No player."),
        "{second:?}"
    );
    assert!(failed_with(&finished(first).await, "interrupted"));
}

/// A turn that overlaps a confirmed action works from a copy of the history.
/// Saving it must not undo what the action recorded meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn a_confirmed_action_is_remembered_by_a_turn_that_overlaps_it() {
    let _turn = exclusive().await;
    for action_ends_first in [true, false] {
        let rig = Rig::new(vec![
            calls(&[reboot()]),
            calls(&[("gated", json!({}))]),
            says("Right."),
            says("Yes."),
        ])
        .await;
        rig.turn("reboot the machine").await;
        let token = rig.engine.gate().pending()[0].token.clone();
        rig.tools.hold_terminal.store(true, Ordering::SeqCst);
        let engine = Arc::clone(&rig.engine);
        let confirm = tokio::spawn(async move { engine.handle(Command::Confirm { token }).await });
        rig.tool_started().await;
        let second = rig.say("do the long thing");
        rig.tool_started().await;

        if action_ends_first {
            rig.tools.release_terminal.notify_one();
            within(confirm).await.unwrap();
            assert_eq!(rig.state().await, State::Thinking, "the turn goes on");
            rig.tools.release.notify_one();
            finished(second).await;
        } else {
            rig.tools.release.notify_one();
            finished(second).await;
            rig.tools.release_terminal.notify_one();
            within(confirm).await.unwrap();
        }

        rig.turn("did it restart").await;
        let after = rig.api.messages(3);
        assert_answered(&after);
        // As the tool gave it, with no word of approval (CAA-13).
        assert_eq!(
            content(&after[2]),
            "run_in_terminal finished",
            "action_ends_first={action_ends_first}: {after:#?}"
        );
        // While it ran, the model wasn't told it had not.
        let during = rig.api.messages(1);
        assert!(content(&during[2]).contains("running now"), "{during:#?}");
    }
}

// --- AI failures ---

fn ai_failures(events: &[Event]) -> usize {
    events
        .iter()
        .filter(|e| matches!(e, Event::AiFailure { .. }))
        .count()
}

/// The provider isn't blamed for a task the user or the clock cut off: nothing
/// is reported, and it is still the one to switch back to.
#[tokio::test(flavor = "multi_thread")]
async fn a_cut_task_is_not_an_ai_failure() {
    let _turn = exclusive().await;
    for cut in ["stop", "new instruction", "deadline"] {
        let cfg = Config {
            task_deadline_secs: if cut == "deadline" { 1 } else { 180 },
            ..Config::default()
        };
        let mut steps = vec![Step::Hang];
        if cut == "new instruction" {
            steps.push(says("Right."));
        }
        steps.push(Step::Reject);
        let mut rig = Rig::with(steps, cfg, None).await;
        let task = rig.say("plan my week");
        within(rig.api.asked.notified()).await;
        match cut {
            "stop" => {
                rig.stop().await;
            }
            "new instruction" => {
                rig.turn("actually plan my month").await;
            }
            _ => {}
        }
        finished(task).await;
        assert_eq!(ai_failures(&rig.events()), 0, "{cut}");
        assert_eq!(rig.last_ai_failure().await, None, "{cut}");

        rig.switch_provider().await;
        let TurnResult::Failed { reason } = rig.turn("hello there").await else {
            panic!("{cut}")
        };
        assert!(reason.contains("cosmo use openai"), "{cut}: {reason}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_provider_error_is_still_an_ai_failure() {
    let _turn = exclusive().await;
    let mut rig = Rig::new(vec![Step::Reject, Step::Reject]).await;
    let TurnResult::Failed { reason } = rig.turn("plan my week").await else {
        panic!()
    };
    assert!(reason.contains("rejected the API key"), "{reason}");
    assert_eq!(ai_failures(&rig.events()), 1);
    assert_eq!(rig.last_ai_failure().await, Some(reason));
    assert_eq!(rig.state().await, State::Idle);

    rig.switch_provider().await;
    let TurnResult::Failed { reason } = rig.turn("hello there").await else {
        panic!()
    };
    assert!(!reason.contains("cosmo use openai"), "{reason}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_request_beside_a_running_action_does_not_show_idle() {
    let _turn = exclusive().await;
    let rig = Rig::new(vec![calls(&[reboot()]), Step::Reject]).await;
    rig.turn("reboot the machine").await;
    let token = rig.engine.gate().pending()[0].token.clone();
    rig.tools.hold_terminal.store(true, Ordering::SeqCst);
    let engine = Arc::clone(&rig.engine);
    let confirm = tokio::spawn(async move { engine.handle(Command::Confirm { token }).await });
    rig.tool_started().await;

    let result = rig.turn("plan my week").await;
    assert!(matches!(result, TurnResult::Failed { .. }), "{result:?}");
    assert_eq!(rig.state().await, State::Acting);
    rig.tools.release_terminal.notify_one();
    within(confirm).await.unwrap();
    assert_eq!(rig.state().await, State::Idle);
}

/// Out of time while the client is being set up is not the provider failing.
#[tokio::test(flavor = "multi_thread")]
async fn a_deadline_passed_before_the_client_exists_is_not_an_ai_failure() {
    let _turn = exclusive().await;
    let cfg = Config {
        provider: "no-such-provider".into(),
        task_deadline_secs: 0,
        ..Config::default()
    };
    let mut rig = Rig::with(vec![], cfg, None).await;
    let result = rig.turn("plan my week").await;
    assert!(
        matches!(&result, TurnResult::Failed { reason } if reason.starts_with("ran out of time")),
        "{result:?}"
    );
    assert_eq!(ai_failures(&rig.events()), 0);
    assert_eq!(rig.last_ai_failure().await, None);
}

/// The switch waits for the turn to save its history, then clears it.
#[tokio::test(flavor = "multi_thread")]
async fn a_provider_switch_is_not_undone_by_the_turn_it_waited_for() {
    let _turn = exclusive().await;
    let rig = Rig::new(vec![
        calls(&[("gated", json!({}))]),
        says("All done."),
        says("Hello."),
    ])
    .await;
    let task = rig.say("do the long thing");
    rig.tool_started().await;
    let engine = Arc::clone(&rig.engine);
    let switch = tokio::spawn(async move {
        engine
            .handle(Command::ReasoningSet {
                provider: "openrouter".into(),
                model: String::new(),
            })
            .await
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!switch.is_finished(), "a turn is in hand");

    rig.tools.release.notify_one();
    finished(task).await;
    within(switch).await.unwrap();
    rig.turn("hello there").await;
    let sent = rig.api.messages(2);
    assert_eq!(sent.len(), 1, "{sent:#?}");
    assert_eq!(content(&sent[0]), "hello there");
}

// --- what the daemon shows ---

#[tokio::test(flavor = "multi_thread")]
async fn a_spoken_aside_gives_way_to_what_is_still_in_hand() {
    let _turn = exclusive().await;
    let sink = Arc::new(Sink::default());
    let cfg = Config {
        voice_provider: "fake".into(),
        ..Config::default()
    };
    // Words, then a call: the reply is being spoken while the tool runs.
    let preamble = Step::Stream(vec![
        chunk(json!({"content": "Let me check that. One moment. "}), None),
        chunk(
            json!({"tool_calls": [{"index": 0, "id": "c0", "type": "function",
                "function": {"name": "gated", "arguments": "{}"}}]}),
            None,
        ),
        chunk(json!({}), Some("tool_calls")),
    ]);
    let rig = Rig::with(
        vec![preamble, says("All done."), calls(&[reboot()])],
        cfg,
        Some(Arc::clone(&sink)),
    )
    .await;
    let task = rig.say("do the long thing");
    rig.tool_started().await;
    rig.queued(&sink, 1).await;

    rig.turn("what time is it").await;
    rig.queued(&sink, 2).await;
    assert_eq!(rig.drained(&sink).await, State::Thinking);

    // The aside silenced the reply, so the task itself leaves `Thinking`.
    rig.tools.release.notify_one();
    finished(task).await;
    assert_eq!(rig.state().await, State::Idle);

    // With only a held action, it goes back to waiting on it.
    rig.turn("reboot the machine").await;
    assert_eq!(rig.state().await, State::Waiting);
    let played = sink.played.load(Ordering::SeqCst);
    rig.turn("what time is it").await;
    rig.queued(&sink, played + 1).await;
    assert_eq!(rig.drained(&sink).await, State::Waiting);
}

/// The ears say `Idle` when a recording ends; a task may still be running.
#[cfg(feature = "ears")]
#[tokio::test(flavor = "multi_thread")]
async fn a_recording_over_a_running_task_goes_back_to_it() {
    use cosmo_daemon::ears::Host;

    let _turn = exclusive().await;
    let rig = Rig::new(vec![calls(&[("gated", json!({}))]), says("All done.")]).await;
    let task = rig.say("do the long thing");
    rig.tool_started().await;

    Host::set_state(rig.engine.as_ref(), State::Listening);
    Host::set_state(rig.engine.as_ref(), State::Idle);
    assert_eq!(rig.state().await, State::Thinking);
    rig.turn("pause").await;
    assert_eq!(rig.state().await, State::Thinking);

    rig.tools.release.notify_one();
    finished(task).await;
    assert_eq!(rig.state().await, State::Idle);
}

// --- the deadline ---

#[tokio::test(flavor = "multi_thread")]
async fn the_deadline_stops_the_task_and_says_what_got_done() {
    let _turn = exclusive().await;
    let cfg = Config {
        task_deadline_secs: 1,
        ..Config::default()
    };
    let mut rig = Rig::with(
        vec![
            calls(&[("quick", json!({})), ("slow", json!({}))]),
            says("Hello."),
            Step::Hang,
        ],
        cfg,
        None,
    )
    .await;
    rig.tools.stuck.lock().unwrap().push("slow");
    let started = Instant::now();
    let result = rig.turn("do two things").await;
    assert!(
        matches!(&result, TurnResult::Failed { reason } if reason.starts_with("ran out of time")),
        "{result:?}"
    );
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert!(rig.tools.dropped.load(Ordering::SeqCst));
    assert_eq!(
        replies(&rig.events()),
        ["I ran out of time and stopped. Done: quick. Not finished: slow."]
    );

    rig.turn("hello there").await;
    let sent = rig.api.messages(1);
    assert_answered(&sent);
    assert!(content(&sent[4]).contains("ran out of time"), "{sent:?}");

    // Before any tool call.
    rig.events();
    rig.turn("and another").await;
    assert_eq!(
        replies(&rig.events()),
        ["I ran out of time and stopped. I hadn't done anything yet."]
    );
}

// --- latency ---

/// Time from asking for Stop to the task having ended, with its call dropped.
#[tokio::test(flavor = "multi_thread")]
async fn stop_latency() {
    const RUNS: usize = 100;
    let _turn = exclusive().await;
    for during in ["provider", "tool"] {
        let steps = (0..RUNS)
            .map(|_| match during {
                "provider" => Step::Hang,
                _ => calls(&[("slow", json!({}))]),
            })
            .collect();
        let rig = Rig::new(steps).await;
        rig.tools.stuck.lock().unwrap().push("slow");
        let mut took = Vec::with_capacity(RUNS);
        for _ in 0..RUNS {
            let turn = rig.say("do the slow thing");
            match during {
                "provider" => within(rig.api.asked.notified()).await,
                _ => rig.tool_started().await,
            }
            let asked = Instant::now();
            rig.stop().await;
            let result = finished(turn).await;
            took.push(asked.elapsed());
            assert!(failed_with(&result, "stopped"), "{result:?}");
        }
        took.sort();
        let (median, p99, max) = (took[RUNS / 2], took[RUNS * 99 / 100 - 1], took[RUNS - 1]);
        eprintln!(
            "stop during a {during} call, {RUNS} runs: median {median:?}, p99 {p99:?}, max {max:?}"
        );
        assert!(max < Duration::from_millis(500), "{max:?}");
    }
}
