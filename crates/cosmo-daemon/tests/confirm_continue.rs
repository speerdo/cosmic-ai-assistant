//! Carrying on after a confirmation (`docs/confirm-continue.md`), through the
//! engine, against a fake provider, fake tools and a made-up desktop.

mod common;

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Screen, window};
use cosmo_daemon::engine::Engine;
use cosmo_gate::{LockState, UtteranceSource};
use cosmo_ipc::{Command, ConfirmOutcome, Event, Response, State, TurnResult};
use cosmo_reason::tools::{ToolHost, function_schema};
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
        ]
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
            format!("{name} finished")
        })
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
}

impl Rig {
    async fn new(steps: Vec<Step>) -> Self {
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
        let engine = Engine::new(cosmo_config::Config::default(), tx).await;
        let tools = Arc::new(Tools::default());
        engine.attach_tools(Arc::clone(&tools) as Arc<dyn ToolHost>, 1);
        let engine = engine.shared();
        engine.set_focus_wait(WAIT, SETTLE);
        let screen = common::attach(&engine);
        Self {
            engine,
            requests,
            tools,
            screen,
            events,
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
