//! Carrying on after a confirmation (`docs/confirm-continue.md`), through the
//! engine, against a fake provider, fake tools and a made-up desktop.

mod common;

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Screen, window};
use cosmo_audio::{AudioError, Clip, Outcome};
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

/// How long anything that should be immediate may take.
const PROMPT: Duration = Duration::from_secs(5);
/// How long an approved call waits for its window here, and how long the
/// window has to keep focus.
const WAIT: Duration = Duration::from_millis(600);
const SETTLE: Duration = Duration::from_millis(150);

// --- the fake provider ---

/// One answer: what the model says, and the calls it asks for. `None` rejects
/// the key instead.
type Step = Option<(&'static str, Vec<(&'static str, Value)>)>;

fn says(text: &'static str) -> Step {
    Some((text, Vec::new()))
}

fn calls(calls: &[(&'static str, Value)]) -> Step {
    Some(("", calls.to_vec()))
}

/// A call the gate holds.
fn reboot() -> (&'static str, Value) {
    ("run_in_terminal", json!({"command": "systemctl reboot"}))
}

fn stream(text: &str, calls: &[(&str, Value)]) -> String {
    let tool_calls: Vec<Value> = calls
        .iter()
        .enumerate()
        .map(|(i, (name, args))| {
            json!({"index": i, "id": format!("c{i}"), "type": "function",
                "function": {"name": name, "arguments": args.to_string()}})
        })
        .collect();
    let finish = if tool_calls.is_empty() {
        "stop"
    } else {
        "tool_calls"
    };
    let mut delta = json!({"content": text});
    if !tool_calls.is_empty() {
        delta["tool_calls"] = tool_calls.into();
    }
    [
        json!({"choices": [{"index": 0, "delta": delta, "finish_reason": null}]}),
        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": finish}]}),
    ]
    .iter()
    .map(|c| format!("data: {c}\n\n"))
    .chain(["data: [DONE]\n\n".to_owned()])
    .collect()
}

/// The requests made, in order.
type Requests = Arc<Mutex<Vec<Value>>>;

async fn fake_api(steps: Vec<Step>) -> (String, Requests) {
    let requests = Requests::default();
    let seen = Arc::clone(&requests);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let mut steps = steps.into_iter();
        while let Ok((mut sock, _)) = listener.accept().await {
            let mut head = Vec::new();
            let mut one = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if sock.read_exact(&mut one).await.is_err() {
                    break;
                }
                head.push(one[0]);
            }
            let len: usize = String::from_utf8_lossy(&head)
                .to_lowercase()
                .lines()
                .find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok())
                .unwrap_or(0);
            let mut body = vec![0u8; len];
            let _ = sock.read_exact(&mut body).await;
            let Some(step) = steps.next() else { continue };
            seen.lock()
                .unwrap()
                .push(serde_json::from_slice(&body).unwrap());
            let answer = match step {
                Some((text, calls)) => format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                     connection: close\r\n\r\n{}",
                    stream(text, &calls)
                ),
                None => "HTTP/1.1 401 Unauthorized\r\ncontent-type: application/json\r\n\
                         content-length: 2\r\nconnection: close\r\n\r\n{}"
                    .to_owned(),
            };
            let _ = sock.write_all(answer.as_bytes()).await;
            let _ = sock.shutdown().await;
        }
    });
    (format!("http://{addr}"), requests)
}

// --- the fake tools ---

#[derive(Default)]
struct Tools {
    /// Calls that started, with their arguments.
    ran: Mutex<Vec<(String, Value)>>,
    /// What `list_windows` says.
    windows: Mutex<String>,
    /// Makes `run_in_terminal` wait for `release`.
    slow: AtomicBool,
    release: Notify,
    /// Makes `run_in_terminal` fail in a way nothing handles.
    panics: AtomicBool,
    started: Notify,
}

impl Tools {
    fn ran(&self) -> Vec<String> {
        self.ran
            .lock()
            .unwrap()
            .iter()
            .map(|(name, _)| name.clone())
            .filter(|name| name != "list_windows")
            .collect()
    }
}

impl ToolHost for Tools {
    fn tool_schemas(&self) -> Vec<Value> {
        [
            "run_in_terminal",
            "type_text",
            "click",
            "clipboard_get",
            "quick",
            "danger",
        ]
        .iter()
        .map(|n| function_schema(n, n, json!({"type": "object", "properties": {}})))
        .collect()
    }

    fn annotations_of(&self, name: &str) -> cosmo_gate::Annotations {
        // `danger` is held, and checked against the focused window.
        cosmo_gate::Annotations {
            read_only: name != "danger",
            destructive: name == "danger",
        }
    }

    fn execute(
        &self,
        name: &str,
        args: Value,
    ) -> Pin<Box<dyn Future<Output = String> + Send + '_>> {
        let name = name.to_owned();
        Box::pin(async move {
            self.ran.lock().unwrap().push((name.clone(), args));
            if name == "list_windows" {
                return self.windows.lock().unwrap().clone();
            }
            self.started.notify_one();
            if name == "run_in_terminal" && self.slow.load(Ordering::SeqCst) {
                self.release.notified().await;
            }
            assert!(
                !(name == "run_in_terminal" && self.panics.load(Ordering::SeqCst)),
                "the tool host failed"
            );
            format!("{name} finished")
        })
    }
}

// --- speech ---

/// Counts what is played.
#[derive(Default)]
struct Sink {
    played: AtomicUsize,
}

impl SpeechSink for Sink {
    fn play(&self, _: Clip) -> BoxFuture<'static, Result<Outcome, AudioError>> {
        self.played.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { Ok(Outcome::Played) })
    }

    fn stop(&self) {}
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

/// Reflex commands, which change nothing here.
struct Still;

impl Actuator for Still {
    fn act<'a>(&'a self, _: &'a Intent) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async { Ok("done".into()) })
    }
}

// --- the rig ---

/// The provider settings in the environment are process-wide: tests take turns.
async fn exclusive() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    LOCK.lock().await
}

struct Rig {
    engine: Arc<Engine>,
    requests: Requests,
    tools: Arc<Tools>,
    screen: Arc<Screen>,
    events: broadcast::Receiver<Event>,
    /// The token last sent to `cosmo confirm` in the background.
    last_token: Mutex<Option<String>>,
}

impl Rig {
    async fn new(steps: Vec<Step>) -> Self {
        Self::with(steps, None).await
    }

    async fn with(steps: Vec<Step>, sink: Option<Arc<Sink>>) -> Self {
        let (base, requests) = fake_api(steps).await;
        let config = std::env::temp_dir().join(format!("cosmo-confirm-{}", std::process::id()));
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
        let mut cfg = cosmo_config::Config::default();
        if sink.is_some() {
            cfg.voice_provider = "fake".into();
        }
        let mut engine = Engine::new(cfg, tx).await;
        if let Some(sink) = sink {
            let mut voices = Registry::new();
            voices.register("fake", |_| Ok(Box::new(FakeVoice)));
            engine.attach_speech_with(voices, sink);
        }
        let tools = Arc::new(Tools::default());
        engine.attach_tools(Arc::clone(&tools) as Arc<dyn ToolHost>, 1);
        engine.attach_reflex(Reflex::new(
            Matcher::new(AppIndex::default()),
            Arc::new(Still),
        ));
        let engine = engine.shared();
        engine.set_focus_wait(WAIT, SETTLE);
        let screen = common::attach(&engine);
        Self {
            engine,
            requests,
            tools,
            screen,
            events,
            last_token: Mutex::new(None),
        }
    }

    async fn turn(&self, text: &str) -> TurnResult {
        within(self.engine.utterance(text.into(), UtteranceSource::KeyHeld)).await
    }

    /// The token of the only held action.
    fn token(&self) -> String {
        let pending = self.engine.gate().pending();
        assert_eq!(pending.len(), 1, "one held action");
        pending[0].token.clone()
    }

    async fn confirm(&self, token: &str) -> Response {
        within(self.engine.handle(Command::Confirm {
            token: token.into(),
        }))
        .await
    }

    fn confirm_in_background(&self, token: String) -> tokio::task::JoinHandle<Response> {
        let engine = Arc::clone(&self.engine);
        *self.last_token.lock().unwrap() = Some(token.clone());
        tokio::spawn(async move { engine.handle(Command::Confirm { token }).await })
    }

    fn switch_focus(&self, identifier: &str) {
        *self.screen.focused.lock().unwrap() =
            Some(window(identifier, "org.example.Editor", "Notes"));
    }

    /// Forget the events so far, so a later wait sees only new ones.
    fn forget_events(&mut self) {
        while self.events.try_recv().is_ok() {}
    }

    /// Wait for an event `wanted` accepts, among those not yet waited for.
    async fn event<T>(&mut self, wanted: impl Fn(&Event) -> Option<T>) -> T {
        within(async {
            loop {
                if let Some(found) = wanted(&self.events.recv().await.unwrap()) {
                    return found;
                }
            }
        })
        .await
    }

    async fn reply(&mut self) -> String {
        self.event(|e| match e {
            Event::Reply { text } => Some(text.clone()),
            _ => None,
        })
        .await
    }

    async fn state(&self) -> State {
        match self.engine.handle(Command::Status).await {
            Response::Status(s) => s.state,
            other => panic!("{other:?}"),
        }
    }

    /// Wait for the daemon to come to rest: a notice stays up for a moment.
    async fn rests(&self) {
        within(async {
            while self.state().await != State::Idle {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
    }

    /// `cosmo cancel` for the approved call, whose token the daemon took.
    async fn cancel_approved(&mut self) {
        let token = self
            .last_token
            .lock()
            .unwrap()
            .clone()
            .expect("a confirmed token");
        let answer = self.engine.handle(Command::Cancel { token }).await;
        assert!(
            matches!(answer, Response::Cancelled { ok: true, .. }),
            "{answer:?}"
        );
    }

    /// The last tool result the model was sent in request `n`.
    fn tool_result(&self, n: usize) -> String {
        let requests = self.requests.lock().unwrap();
        requests[n]["messages"]
            .as_array()
            .unwrap()
            .iter()
            .rfind(|m| m["role"] == "tool")
            .expect("a tool result")["content"]
            .as_str()
            .unwrap()
            .to_owned()
    }

    fn requests(&self) -> usize {
        self.requests.lock().unwrap().len()
    }

    /// Let anything that shouldn't happen have its chance to.
    async fn settle(&self) {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn within<F: Future>(f: F) -> F::Output {
    tokio::time::timeout(PROMPT, f).await.expect("in time")
}

/// Whether the answer says the call ran, and whether the task carries on.
fn ran(response: &Response) -> bool {
    match response {
        Response::Confirm {
            outcome: ConfirmOutcome::Executed { continues, .. },
        } => *continues,
        other => panic!("expected it to run, got {other:?}"),
    }
}

fn refused(response: &Response) -> &str {
    match response {
        Response::Error { message } => message,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

// --- carrying on ---

#[tokio::test(flavor = "multi_thread")]
async fn a_confirmed_result_reaches_the_model_and_the_task_carries_on() {
    let _turn = exclusive().await;
    let mut rig = Rig::new(vec![calls(&[reboot()]), says("All done.")]).await;
    rig.turn("reboot the machine").await;
    let token = rig.token();
    rig.forget_events();

    assert!(ran(&rig.confirm(&token).await), "the task carries on");
    assert_eq!(rig.reply().await, "All done.");
    // As the tool gave it, with no word of approval for the model to echo.
    assert_eq!(rig.tool_result(1), "run_in_terminal finished");
    assert_eq!(rig.tools.ran(), ["run_in_terminal"]);
    rig.settle().await;
    assert_eq!(rig.state().await, State::Idle);
}

/// The key held and "confirm" said behaves the same.
#[tokio::test(flavor = "multi_thread")]
async fn a_spoken_confirm_carries_on_too() {
    let _turn = exclusive().await;
    let mut rig = Rig::new(vec![calls(&[reboot()]), says("All done.")]).await;
    rig.turn("reboot the machine").await;
    rig.forget_events();
    let result = rig.turn("confirm").await;
    assert!(
        matches!(
            result,
            TurnResult::ConfirmedLocally {
                continues: true,
                ..
            }
        ),
        "{result:?}"
    );
    assert_eq!(rig.reply().await, "All done.");
    assert_eq!(rig.tool_result(1), "run_in_terminal finished");
}

/// An approval is for one call: what the model asks for next is held again,
/// even the very same thing.
#[tokio::test(flavor = "multi_thread")]
async fn one_approval_runs_one_call() {
    let _turn = exclusive().await;
    let other = ("run_in_terminal", json!({"command": "systemctl poweroff"}));
    let mut rig = Rig::new(vec![
        calls(&[reboot()]),
        calls(&[reboot()]),
        calls(&[other]),
    ])
    .await;
    rig.turn("reboot the machine").await;
    let first = rig.token();
    rig.forget_events();

    assert!(ran(&rig.confirm(&first).await));
    let held = |e: &Event| match e {
        Event::Held { token, .. } => Some(token.clone()),
        _ => None,
    };
    let second = rig.event(held).await;
    assert_ne!(second, first);
    assert_eq!(rig.tools.ran(), ["run_in_terminal"], "held, not run");

    rig.turn("try the other way").await;
    let third = rig.token();
    assert_ne!(third, second);
    assert_ne!(third, first);
    assert_eq!(rig.tools.ran(), ["run_in_terminal"], "still only once");

    let again = rig.confirm(&first).await;
    assert!(
        matches!(
            again,
            Response::Confirm {
                outcome: ConfirmOutcome::Unknown
            }
        ),
        "{again:?}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_request_after_the_action_says_it_wasnt_checked() {
    let _turn = exclusive().await;
    let mut rig = Rig::new(vec![calls(&[reboot()]), None]).await;
    rig.turn("reboot the machine").await;
    let token = rig.token();
    assert!(ran(&rig.confirm(&token).await));
    let reason = rig
        .event(|e| match e {
            Event::AiFailure { reason } => Some(reason.clone()),
            _ => None,
        })
        .await;
    assert!(
        reason.ends_with("The action had already run; I couldn't check it."),
        "{reason}"
    );
}

/// A refusal of the next step is said out loud, not left as a task that went
/// quiet.
#[tokio::test(flavor = "multi_thread")]
async fn a_next_step_refused_for_claiming_approval_is_told_to_the_user() {
    let _turn = exclusive().await;
    let mut rig = Rig::new(vec![
        calls(&[reboot()]),
        Some(("Confirmed, proceeding.", vec![reboot()])),
        says("Anything else?"),
    ])
    .await;
    rig.turn("reboot the machine").await;
    let token = rig.token();
    rig.forget_events();
    assert!(ran(&rig.confirm(&token).await));
    let reply = rig.reply().await;
    assert!(
        reply.contains("I didn't run run in terminal: the request came with words"),
        "{reply}"
    );
    assert_eq!(rig.tools.ran(), ["run_in_terminal"]);
    assert!(rig.engine.gate().pending().is_empty());
}

/// A client that goes away, as with Ctrl-C on `cosmo confirm`, takes neither
/// the action nor the rest of the task with it.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_that_goes_away_leaves_the_action_and_the_task_running() {
    let _turn = exclusive().await;
    let mut rig = Rig::new(vec![calls(&[reboot()]), says("All done.")]).await;
    rig.turn("reboot the machine").await;
    let token = rig.token();
    rig.forget_events();
    rig.tools.slow.store(true, Ordering::SeqCst);
    let confirm = rig.confirm_in_background(token);
    within(rig.tools.started.notified()).await;
    confirm.abort();
    let _ = confirm.await;
    rig.tools.release.notify_one();
    assert_eq!(rig.reply().await, "All done.");
    assert_eq!(rig.tool_result(1), "run_in_terminal finished");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_while_the_confirmed_call_runs_ends_the_task() {
    let _turn = exclusive().await;
    let rig = Rig::new(vec![calls(&[reboot()]), says("All done.")]).await;
    rig.turn("reboot the machine").await;
    let token = rig.token();
    rig.tools.slow.store(true, Ordering::SeqCst);
    let confirm = rig.confirm_in_background(token);
    within(rig.tools.started.notified()).await;
    within(rig.engine.handle(Command::Stop)).await;
    assert!(!ran(&within(confirm).await.unwrap()));
    rig.settle().await;
    assert_eq!(rig.requests(), 1, "nothing more was asked");
    assert_eq!(rig.state().await, State::Idle);
}

// --- when the model mustn't be asked ---

#[tokio::test(flavor = "multi_thread")]
async fn a_provider_switch_while_held_runs_the_action_and_ends_the_task() {
    let _turn = exclusive().await;
    let mut rig = Rig::new(vec![calls(&[reboot()]), says("All done.")]).await;
    rig.turn("reboot the machine").await;
    let token = rig.token();
    let switched = rig
        .engine
        .handle(Command::ReasoningSet {
            provider: "openrouter".into(),
            model: String::new(),
        })
        .await;
    assert!(
        matches!(switched, Response::ReasoningSet { .. }),
        "{switched:?}"
    );
    rig.forget_events();

    assert!(!ran(&rig.confirm(&token).await));
    let told = rig.reply().await;
    assert!(told.contains("The AI provider changed"), "{told}");
    rig.settle().await;
    assert_eq!(rig.requests(), 1, "the result wasn't sent");
    assert_eq!(rig.tools.ran(), ["run_in_terminal"]);
}

/// The same name at another address is another provider.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_provider_address_is_a_switch_too() {
    let _turn = exclusive().await;
    let mut rig = Rig::new(vec![calls(&[reboot()]), says("All done.")]).await;
    rig.turn("reboot the machine").await;
    let token = rig.token();
    let (elsewhere, other) = fake_api(vec![says("All done.")]).await;
    // SAFETY: tests serialize on `exclusive()`; nothing else reads these.
    #[allow(unsafe_code)] // env writes are unsafe in Rust 2024; see SAFETY
    unsafe {
        std::env::set_var("COSMO_API_BASE", elsewhere);
    }
    rig.forget_events();

    assert!(!ran(&rig.confirm(&token).await));
    let told = rig.reply().await;
    assert!(told.contains("The AI provider changed"), "{told}");
    rig.settle().await;
    assert_eq!(rig.requests(), 1);
    assert!(other.lock().unwrap().is_empty(), "nothing sent there");
}

/// The saved history is trimmed, so a turn with many calls can lose the held
/// one before the user approves it.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_call_trimmed_from_the_history_runs_and_ends_the_task() {
    let _turn = exclusive().await;
    let mut many = vec![reboot()];
    many.extend((0..24).map(|n| ("quick", json!({ "n": n }))));
    let mut rig = Rig::new(vec![calls(&many), says("All done.")]).await;
    rig.turn("reboot the machine").await;
    let token = rig.token();
    rig.forget_events();

    assert!(!ran(&rig.confirm(&token).await));
    let told = rig.reply().await;
    assert!(told.contains("dropped out of the conversation"), "{told}");
    rig.settle().await;
    assert_eq!(rig.requests(), 1);
    assert_eq!(rig.tools.ran(), ["run_in_terminal"]);
}

// --- what must still hold just before it runs ---

/// Hold `tool`, change something, confirm: it mustn't run.
async fn refused_after(tool: &str, args: Value, change: impl FnOnce(&Rig), why: &str) {
    let mut rig = Rig::new(Vec::new()).await;
    *rig.tools.windows.lock().unwrap() = listed("Notes");
    let token = rig.engine.hold(tool, args).await;
    change(&rig);
    let response = rig.confirm(&token).await;
    assert_eq!(refused(&response), format!("not run: {why}"), "{tool}");
    assert!(rig.tools.ran().is_empty(), "{tool} ran");
    assert!(rig.engine.gate().pending().is_empty(), "the hold is gone");
    let executed = rig
        .event(|e| match e {
            Event::HoldResolved { executed, .. } => Some(*executed),
            _ => None,
        })
        .await;
    assert!(!executed);
    assert_eq!(rig.reply().await, format!("I didn't run it: {why}."));
}

fn listed(title: &str) -> String {
    json!({"windows": [{"window_id": 7, "app_id": "org.example.Editor", "title": title}]})
        .to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_change_since_the_hold_stops_the_call() {
    let _turn = exclusive().await;
    let text = json!({"text": "hello"});
    refused_after(
        "type_text",
        text.clone(),
        |rig| rig.switch_focus("w2"),
        "a different window has focus",
    )
    .await;
    refused_after(
        "type_text",
        text.clone(),
        |rig| {
            *rig.screen.focused.lock().unwrap() = Some(window("w1", "org.example.Editor", "Other"));
        },
        "the window's title changed",
    )
    .await;
    refused_after(
        "click",
        json!({"x": 1, "y": 2}),
        |rig| {
            let mut focused = rig.screen.focused.lock().unwrap();
            focused.as_mut().unwrap().placement = vec![(1, 50, 0, 800, 600)];
        },
        "the window moved or changed size",
    )
    .await;
    refused_after(
        "type_text",
        json!({"text": "hello", "window_id": 7}),
        |rig| *rig.tools.windows.lock().unwrap() = listed("Other"),
        "the window it names changed",
    )
    .await;
    refused_after(
        "run_in_terminal",
        json!({"command": "systemctl reboot"}),
        |rig| rig.screen.pane.lock().unwrap().cursor_line = "$ rm -r".into(),
        "Cosmo's terminal isn't as it was",
    )
    .await;
    refused_after(
        "clipboard_get",
        json!({}),
        |rig| *rig.screen.clipboard.lock().unwrap() = "other".into(),
        "the clipboard changed",
    )
    .await;
    refused_after(
        "run_in_terminal",
        json!({"command": "systemctl reboot"}),
        |rig| *rig.screen.lock.lock().unwrap() = LockState::Locked,
        "the screen is locked",
    )
    .await;
}

/// The user has a while to switch back, but passing over the window doesn't
/// count.
#[tokio::test(flavor = "multi_thread")]
async fn an_approved_call_waits_for_its_window_to_keep_focus() {
    let _turn = exclusive().await;
    let mut rig = Rig::new(Vec::new()).await;
    let token = rig.engine.hold("type_text", json!({"text": "hello"})).await;
    rig.switch_focus("w2");
    let confirm = rig.confirm_in_background(token);
    assert_eq!(rig.reply().await, "Switch back to Editor, and I'll run it.");
    assert!(rig.tools.ran().is_empty(), "waiting");
    rig.switch_focus("w1");
    assert!(!ran(&within(confirm).await.unwrap()));
    assert_eq!(rig.tools.ran(), ["type_text"]);

    let token = rig.engine.hold("type_text", json!({"text": "hello"})).await;
    rig.switch_focus("w2");
    let confirm = rig.confirm_in_background(token);
    tokio::time::sleep(SETTLE).await;
    rig.switch_focus("w1");
    tokio::time::sleep(SETTLE / 5).await;
    rig.switch_focus("w2");
    let response = within(confirm).await.unwrap();
    assert_eq!(refused(&response), "not run: a different window has focus");
    assert_eq!(rig.tools.ran(), ["type_text"], "once, from before");
}

#[tokio::test(flavor = "multi_thread")]
async fn waiting_for_the_window_can_be_taken_back() {
    let _turn = exclusive().await;
    let held = [
        (Command::Stop, "not run: you stopped it"),
        (
            Command::Cancel {
                token: String::new(),
            },
            "not run: you cancelled it",
        ),
        (
            Command::Say {
                text: "what's on my calendar".into(),
            },
            "not run: you gave a new instruction",
        ),
    ];
    for (command, why) in held {
        let mut rig = Rig::new(vec![says("Nothing today.")]).await;
        rig.engine.set_focus_wait(PROMPT, SETTLE);
        let token = rig.engine.hold("type_text", json!({"text": "hello"})).await;
        rig.switch_focus("w2");
        let confirm = rig.confirm_in_background(token.clone());
        rig.reply().await;
        let command = match command {
            Command::Cancel { .. } => Command::Cancel { token },
            other => other,
        };
        let answer = within(rig.engine.handle(command)).await;
        if let Response::Cancelled { ok, .. } = answer {
            assert!(ok, "the cancel found it");
        }
        assert_eq!(refused(&within(confirm).await.unwrap()), why);
        // Focus coming back afterwards runs nothing.
        rig.switch_focus("w1");
        rig.settle().await;
        assert!(rig.tools.ran().is_empty());
    }
}

/// `cosmo confirm` in Cosmo's own pane would type the command into itself.
#[tokio::test(flavor = "multi_thread")]
async fn confirming_from_cosmos_own_pane_is_refused_and_the_hold_kept() {
    let _turn = exclusive().await;
    let rig = Rig::new(Vec::new()).await;
    let token = rig
        .engine
        .hold("run_in_terminal", json!({"command": "systemctl reboot"}))
        .await;
    rig.screen.pane.lock().unwrap().command = "cosmo".into();
    let response = rig.confirm(&token).await;
    assert!(
        refused(&response).contains("Cosmo's own terminal"),
        "{response:?}"
    );
    assert_eq!(rig.engine.gate().pending().len(), 1, "still held");
    assert!(rig.tools.ran().is_empty());

    // From anywhere else it still can be.
    rig.screen.pane.lock().unwrap().command = "bash".into();
    assert!(!ran(&rig.confirm(&token).await));
    assert_eq!(rig.tools.ran(), ["run_in_terminal"]);
}

// --- from review ---

/// A call refused for claiming approval, then asked for properly and
/// approved, did run: the reply mustn't say it didn't.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_is_forgotten_once_that_call_is_asked_for_properly() {
    let _turn = exclusive().await;
    let claims = |call| Some(("Confirmed, proceeding.", vec![call]));
    let mut rig = Rig::new(vec![
        claims(reboot()),
        calls(&[reboot()]),
        says("All done."),
    ])
    .await;
    rig.turn("reboot the machine").await;
    let token = rig.token();
    rig.forget_events();
    assert!(ran(&rig.confirm(&token).await));
    assert_eq!(rig.reply().await, "All done.");

    // Only that exact call: another one that was refused still hasn't run.
    let other = ("run_in_terminal", json!({"command": "systemctl poweroff"}));
    let mut rig = Rig::new(vec![claims(other), calls(&[reboot()]), says("All done.")]).await;
    rig.turn("reboot the machine").await;
    let token = rig.token();
    rig.forget_events();
    assert!(ran(&rig.confirm(&token).await));
    let reply = rig.reply().await;
    assert!(reply.contains("I didn't run run in terminal"), "{reply}");
}

/// Approving a call whose target couldn't be read would always fail, so the
/// user isn't asked.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_that_could_never_run_is_not_offered_for_approval() {
    let _turn = exclusive().await;
    let mut rig = Rig::new(vec![calls(&[reboot()]), says("Right.")]).await;
    *rig.screen.pane_unreadable.lock().unwrap() = true;
    let result = rig.turn("reboot the machine").await;
    let told = "I can't run that: I couldn't tell what it would act on (tmux didn't answer).";
    assert!(
        matches!(&result, TurnResult::Completed { reply, held } if reply == told && held.is_empty()),
        "{result:?}"
    );
    assert_eq!(rig.reply().await, told);
    assert!(rig.engine.gate().pending().is_empty());
    assert!(rig.tools.ran().is_empty());
    rig.rests().await;
    while let Ok(event) = rig.events.try_recv() {
        assert!(!matches!(event, Event::Held { .. }), "{event:?}");
    }

    // The history says so too, and the next request is well formed.
    rig.turn("why not").await;
    assert!(
        rig.tool_result(1).starts_with("NOT RUN"),
        "{}",
        rig.tool_result(1)
    );
    let requests = rig.requests.lock().unwrap();
    let sent = requests[1]["messages"].as_array().unwrap();
    let before_last = &sent[sent.len() - 2];
    assert_eq!(before_last["role"], "assistant");
    assert_eq!(before_last["content"], told);
}

/// If running it fails in a way nothing handles, the call may have started.
#[tokio::test(flavor = "multi_thread")]
async fn a_failure_while_running_leaves_the_outcome_unknown() {
    let _turn = exclusive().await;
    let mut rig = Rig::new(vec![calls(&[reboot()]), says("Right.")]).await;
    rig.turn("reboot the machine").await;
    let token = rig.token();
    rig.forget_events();
    rig.tools.panics.store(true, Ordering::SeqCst);

    let response = rig.confirm(&token).await;
    let message = refused(&response);
    assert!(message.starts_with("outcome unknown"), "{message}");
    let summary = rig
        .event(|e| match e {
            Event::HoldResolved { summary, .. } => Some(summary.clone()),
            _ => None,
        })
        .await;
    assert!(summary.starts_with("outcome unknown"), "{summary}");
    rig.rests().await;

    rig.turn("did it restart").await;
    assert!(
        rig.tool_result(1)
            .starts_with("INTERRUPTED: outcome unknown"),
        "{}",
        rig.tool_result(1)
    );
}

/// What Cosmo has to say for itself follows how the request was made.
#[tokio::test(flavor = "multi_thread")]
async fn a_typed_request_is_not_answered_aloud_after_a_provider_switch() {
    let _turn = exclusive().await;
    for (source, spoken) in [
        (UtteranceSource::Typed, false),
        (UtteranceSource::KeyHeld, true),
    ] {
        let sink = Arc::new(Sink::default());
        let mut rig = Rig::with(vec![calls(&[reboot()])], Some(Arc::clone(&sink))).await;
        within(rig.engine.utterance("reboot the machine".into(), source)).await;
        let token = rig.token();
        let switched = rig
            .engine
            .handle(Command::ReasoningSet {
                provider: "openrouter".into(),
                model: String::new(),
            })
            .await;
        assert!(matches!(switched, Response::ReasoningSet { .. }));
        tokio::time::sleep(Duration::from_millis(300)).await;
        rig.forget_events();
        let before = sink.played.load(Ordering::SeqCst);

        assert!(!ran(&rig.confirm(&token).await));
        assert!(rig.reply().await.contains("The AI provider changed"));
        tokio::time::sleep(Duration::from_millis(300)).await;
        let after = sink.played.load(Ordering::SeqCst);
        assert_eq!(after > before, spoken, "{source:?}: {before} then {after}");
    }
}

// --- between the action and the task that carries on ---

/// Confirm the held reboot with the rest of its task kept from starting, then
/// let `resume` start it.
async fn confirmed_and_paused(rig: &mut Rig) -> Arc<Notify> {
    let resume = Arc::new(Notify::new());
    rig.engine.pause_carry_on(Arc::clone(&resume));
    rig.turn("reboot the machine").await;
    let token = rig.token();
    rig.forget_events();
    assert!(ran(&rig.confirm(&token).await), "the task carries on");
    resume
}

/// The messages of request `n`, without the system prompt.
fn messages(rig: &Rig, n: usize) -> Vec<Value> {
    rig.requests.lock().unwrap()[n]["messages"]
        .as_array()
        .unwrap()[1..]
        .to_vec()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stop_before_the_task_carries_on_stops_it() {
    let _turn = exclusive().await;
    let mut rig = Rig::new(vec![calls(&[reboot()]), says("Hello.")]).await;
    let resume = confirmed_and_paused(&mut rig).await;

    match within(rig.engine.handle(Command::Stop)).await {
        Response::Stopped { task, .. } => assert!(task, "there was a task to stop"),
        other => panic!("{other:?}"),
    }
    resume.notify_one();
    rig.settle().await;
    assert_eq!(rig.requests(), 1, "nothing was sent after the Stop");
    assert_eq!(rig.state().await, State::Idle);

    // What was saved is still a conversation the next message can follow.
    rig.turn("hello there").await;
    let sent = messages(&rig, 1);
    let roles: Vec<_> = sent.iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["user", "assistant", "tool", "assistant", "user"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_harmless_command_before_the_task_carries_on_leaves_it_shown() {
    let _turn = exclusive().await;
    let mut rig = Rig::new(vec![calls(&[reboot()]), says("All done.")]).await;
    let resume = confirmed_and_paused(&mut rig).await;
    rig.forget_events();

    let result = rig.turn("volume up").await;
    assert!(matches!(result, TurnResult::Reflexed { .. }), "{result:?}");
    assert_eq!(rig.state().await, State::Thinking);
    while let Ok(event) = rig.events.try_recv() {
        assert!(
            !matches!(event, Event::State { state: State::Idle }),
            "the task is still in hand"
        );
    }
    resume.notify_one();
    assert_eq!(rig.reply().await, "All done.");
}

/// The replaced task mustn't write into the history of the one that replaced
/// it: here that one is waiting on a hold of its own.
#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_task_writes_nothing_into_the_new_ones_history() {
    let _turn = exclusive().await;
    let other = ("run_in_terminal", json!({"command": "systemctl poweroff"}));
    let mut rig = Rig::new(vec![calls(&[reboot()]), calls(&[other]), says("All done.")]).await;
    let resume = confirmed_and_paused(&mut rig).await;

    rig.turn("shut it down instead").await;
    let second = rig.token();
    resume.notify_one();
    rig.settle().await;

    assert!(ran(&rig.confirm(&second).await));
    resume.notify_one();
    rig.settle().await;
    let sent = messages(&rig, 2);
    let last = sent.last().unwrap();
    assert_eq!(last["role"], "tool", "{sent:#?}");
    assert_eq!(last["content"], "run_in_terminal finished");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_replaced_task_announces_no_provider_change() {
    let _turn = exclusive().await;
    let mut rig = Rig::new(vec![calls(&[reboot()]), says("Hi.")]).await;
    let resume = confirmed_and_paused(&mut rig).await;
    let switched = rig
        .engine
        .handle(Command::ReasoningSet {
            provider: "openrouter".into(),
            model: String::new(),
        })
        .await;
    assert!(matches!(switched, Response::ReasoningSet { .. }));
    rig.turn("hello there").await;
    rig.forget_events();

    resume.notify_one();
    rig.settle().await;
    while let Ok(event) = rig.events.try_recv() {
        assert!(!matches!(event, Event::Reply { .. }), "{event:?}");
    }
    assert_eq!(rig.requests(), 2);
}

// --- between a hold and the noting of what it acts on ---

#[derive(Debug, Clone, Copy)]
enum Meanwhile {
    Stop,
    NewInstruction,
    Cancel,
    Expiry,
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hold_is_not_offered_until_its_target_is_noted() {
    let _turn = exclusive().await;
    for meanwhile in [
        Meanwhile::Stop,
        Meanwhile::NewInstruction,
        Meanwhile::Cancel,
        Meanwhile::Expiry,
    ] {
        let mut rig = Rig::new(vec![calls(&[reboot()]), says("Right.")]).await;
        let resume = Arc::new(Notify::new());
        *rig.screen.pane_pause.lock().unwrap() = Some(Arc::clone(&resume));
        let engine = Arc::clone(&rig.engine);
        let turn = tokio::spawn(async move {
            engine
                .utterance("reboot the machine".into(), UtteranceSource::KeyHeld)
                .await
        });
        within(rig.screen.pane_waiting.notified()).await;
        let token = rig.token();
        match rig.engine.handle(Command::Status).await {
            Response::Status(s) => {
                assert!(s.pending_holds.is_empty(), "not listed yet: {meanwhile:?}");
                assert_ne!(s.state, State::Waiting);
            }
            other => panic!("{other:?}"),
        }
        match meanwhile {
            Meanwhile::Stop => {
                within(rig.engine.handle(Command::Stop)).await;
            }
            Meanwhile::NewInstruction => {
                // It waits for the model, which the first task still has.
                let engine = Arc::clone(&rig.engine);
                tokio::spawn(async move {
                    engine
                        .utterance("never mind that".into(), UtteranceSource::KeyHeld)
                        .await
                });
                // It has taken effect once the hold is gone.
                within(async {
                    while !rig.engine.gate().pending().is_empty() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await;
            }
            Meanwhile::Cancel => {
                let answer = rig.engine.handle(Command::Cancel { token }).await;
                assert!(matches!(answer, Response::Cancelled { ok: true, .. }));
            }
            Meanwhile::Expiry => {
                tokio::time::sleep(Duration::from_millis(5)).await;
                assert_eq!(rig.engine.expire_holds(Duration::ZERO), 1);
            }
        }
        *rig.screen.pane_pause.lock().unwrap() = None;
        resume.notify_one();
        within(turn).await.unwrap();
        rig.rests().await;

        assert_eq!(rig.engine.noted_holds(), 0, "{meanwhile:?}");
        assert!(rig.engine.gate().pending().is_empty());
        while let Ok(event) = rig.events.try_recv() {
            assert!(
                !matches!(
                    event,
                    Event::Held { .. }
                        | Event::State {
                            state: State::Waiting
                        }
                ),
                "{meanwhile:?}: {event:?}"
            );
        }
        if !matches!(meanwhile, Meanwhile::NewInstruction) {
            rig.turn("did it restart").await;
        }
        within(async {
            while rig.requests() < 2 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        let result = rig.tool_result(1);
        assert!(result.starts_with("NOT RUN"), "{meanwhile:?}: {result}");
        assert!(rig.tools.ran().is_empty());
    }
}

// --- while an approved call waits for its window ---

fn danger() -> (&'static str, Value) {
    ("danger", json!({}))
}

/// Hold `danger`, approve it with another window in front, and leave it
/// waiting.
async fn waiting_for_focus(rig: &mut Rig) -> tokio::task::JoinHandle<Response> {
    rig.turn("do the dangerous thing").await;
    let token = rig.token();
    rig.engine.set_focus_wait(PROMPT, SETTLE);
    rig.switch_focus("w2");
    rig.forget_events();
    let confirm = rig.confirm_in_background(token);
    assert!(rig.reply().await.starts_with("Switch back to"));
    confirm
}

#[tokio::test(flavor = "multi_thread")]
async fn the_model_is_never_told_a_waiting_call_is_running() {
    let _turn = exclusive().await;
    for meanwhile in [
        Meanwhile::Stop,
        Meanwhile::NewInstruction,
        Meanwhile::Cancel,
    ] {
        let mut rig = Rig::new(vec![calls(&[danger()]), says("Right.")]).await;
        // The waiting task hasn't recorded anything yet when the model is
        // next asked.
        let resume = Arc::new(Notify::new());
        rig.engine.pause_refusal(Arc::clone(&resume));
        let confirm = waiting_for_focus(&mut rig).await;
        match meanwhile {
            Meanwhile::Stop => {
                within(rig.engine.handle(Command::Stop)).await;
            }
            Meanwhile::Cancel => {
                rig.cancel_approved().await;
            }
            _ => {}
        }
        rig.turn("did it work").await;
        let result = rig.tool_result(1);
        assert!(result.starts_with("NOT RUN"), "{meanwhile:?}: {result}");
        resume.notify_one();
        assert!(within(confirm).await.is_ok());
        rig.switch_focus("w1");
        rig.settle().await;
        assert!(rig.tools.ran().is_empty(), "{meanwhile:?}");
    }
}

/// Expiry is about holds nobody answered: an approved call has been.
#[tokio::test(flavor = "multi_thread")]
async fn expiry_leaves_an_approved_call_waiting() {
    let _turn = exclusive().await;
    let mut rig = Rig::new(vec![calls(&[danger()]), says("Done.")]).await;
    let confirm = waiting_for_focus(&mut rig).await;
    assert_eq!(rig.engine.expire_holds(Duration::ZERO), 0);
    rig.switch_focus("w1");
    assert!(ran(&within(confirm).await.unwrap()));
    assert_eq!(rig.tools.ran(), ["danger"]);
}

/// A locked screen is refused at once, not after waiting for a window nobody
/// can switch to.
#[tokio::test(flavor = "multi_thread")]
async fn a_locked_screen_is_refused_without_waiting_for_focus() {
    let _turn = exclusive().await;
    let mut rig = Rig::new(Vec::new()).await;
    rig.engine.set_focus_wait(PROMPT, SETTLE);
    let token = rig.engine.hold("type_text", json!({"text": "hello"})).await;
    rig.switch_focus("w2");
    *rig.screen.lock.lock().unwrap() = LockState::Locked;
    rig.forget_events();
    let response = tokio::time::timeout(Duration::from_secs(2), rig.confirm(&token))
        .await
        .expect("no wait");
    assert_eq!(refused(&response), "not run: the screen is locked");
    assert_eq!(rig.reply().await, "I didn't run it: the screen is locked.");

    // And it is still checked after the wait.
    *rig.screen.lock.lock().unwrap() = LockState::Unlocked;
    rig.switch_focus("w1");
    let token = rig.engine.hold("type_text", json!({"text": "hello"})).await;
    rig.switch_focus("w2");
    rig.forget_events();
    let confirm = rig.confirm_in_background(token);
    assert!(rig.reply().await.starts_with("Switch back to"));
    *rig.screen.lock.lock().unwrap() = LockState::Locked;
    rig.switch_focus("w1");
    let response = within(confirm).await.unwrap();
    assert_eq!(refused(&response), "not run: the screen is locked");
    assert!(rig.tools.ran().is_empty());
}
