//! Phase 5 through the engine, against a fake streaming OpenAI server and a
//! fake tool host: confirmation end to end (§5.5) and token discipline
//! (§5.6).

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

mod common;

use cosmo_daemon::engine::Engine;
use cosmo_daemon::reflex::{Actuator, Reflex};
use cosmo_gate::UtteranceSource;
use cosmo_ipc::{Command, Event, Response, TurnResult};
use cosmo_reason::tools::{ToolHost, function_schema};
use cosmo_reflex::{AppIndex, Intent, Matcher};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Request bodies the fake server received.
type Bodies = Arc<Mutex<Vec<Value>>>;

/// Streams one scripted response per request; counts requests.
async fn fake_api(responses: Vec<Vec<String>>) -> (String, Arc<AtomicUsize>) {
    let (base, count, _) = fake_api_recording(responses).await;
    (base, count)
}

/// [`fake_api`], also keeping each request's body.
async fn fake_api_recording(responses: Vec<Vec<String>>) -> (String, Arc<AtomicUsize>, Bodies) {
    scripted(responses.into_iter().map(Reply::Stream).collect()).await
}

enum Reply {
    Stream(Vec<String>),
    Http(u16, String),
}

async fn scripted(responses: Vec<Reply>) -> (String, Arc<AtomicUsize>, Bodies) {
    let bodies: Bodies = Arc::default();
    let seen = Arc::clone(&bodies);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let served = Arc::clone(&count);
    tokio::spawn(async move {
        for response in responses {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            let mut head = Vec::new();
            let mut one = [0u8; 1];
            while !head.ends_with(b"\r\n\r\n") {
                if sock.read_exact(&mut one).await.is_err() {
                    return;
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
            if let Ok(v) = serde_json::from_slice(&body) {
                seen.lock().unwrap().push(v);
            }
            served.fetch_add(1, Ordering::SeqCst);
            let payloads = match response {
                Reply::Stream(parts) => parts,
                Reply::Http(code, text) => {
                    let reply = format!(
                        "HTTP/1.1 {code} test\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n{text}"
                    );
                    sock.write_all(reply.as_bytes()).await.unwrap();
                    continue;
                }
            };
            let _ = sock
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\
                      x-ratelimit-remaining-requests: 9\r\nconnection: close\r\n\r\n",
                )
                .await;
            for p in payloads {
                let _ = sock.write_all(format!("data: {p}\n\n").as_bytes()).await;
            }
            let _ = sock.write_all(b"data: [DONE]\n\n").await;
            let _ = sock.shutdown().await;
        }
    });
    (format!("http://{addr}"), count, bodies)
}

fn chunk(delta: Value, finish: Option<&str>) -> String {
    json!({"choices": [{"index": 0, "delta": delta, "finish_reason": finish}]}).to_string()
}

fn usage(p: u64, c: u64) -> String {
    json!({"choices": [], "usage": {"prompt_tokens": p, "completion_tokens": c, "total_tokens": p + c}})
        .to_string()
}

#[derive(Default)]
struct Tools {
    ran: Mutex<Vec<(String, Value)>>,
}

impl ToolHost for Tools {
    fn tool_schemas(&self) -> Vec<Value> {
        vec![function_schema(
            "run_in_terminal",
            "Run a command",
            json!({"type": "object", "properties": {"command": {"type": "string"}}}),
        )]
    }
    fn annotations_of(&self, _: &str) -> cosmo_gate::Annotations {
        cosmo_gate::Annotations::default()
    }
    fn execute(
        &self,
        name: &str,
        args: Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = String> + Send + '_>> {
        self.ran.lock().unwrap().push((name.to_owned(), args));
        Box::pin(async { "done".to_owned() })
    }
}

struct NoopActuator;
impl Actuator for NoopActuator {
    fn act<'a>(&'a self, _: &'a Intent) -> futures::future::BoxFuture<'a, Result<String, String>> {
        Box::pin(async { Ok("done".into()) })
    }
}

/// `COSMO_API_BASE` and `OPENAI_API_KEY` are process-wide: tests take turns.
async fn exclusive() -> tokio::sync::MutexGuard<'static, ()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    LOCK.lock().await
}

async fn engine(base: &str) -> (Engine, Arc<Tools>, tokio::sync::broadcast::Receiver<Event>) {
    // SAFETY: tests serialize on `exclusive()`; nothing else reads these.
    #[allow(unsafe_code)] // env writes are unsafe in Rust 2024; see SAFETY
    unsafe {
        std::env::set_var("COSMO_API_BASE", base);
        std::env::set_var("OPENAI_API_KEY", "sk-test");
        std::env::set_var("COSMO_API_KEY", "sk-test");
    }
    let (events, rx) = tokio::sync::broadcast::channel::<Event>(64);
    let engine = Engine::new(cosmo_config::Config::default(), events).await;
    let tools = Arc::new(Tools::default());
    engine.attach_tools(Arc::clone(&tools) as Arc<dyn ToolHost>, 1);
    engine.attach_reflex(Reflex::new(
        Matcher::new(AppIndex::default()),
        Arc::new(NoopActuator),
    ));
    common::attach(&engine);
    (engine, tools, rx)
}

/// §5.5: the model's gated call is held; an open-mic "confirm that" does
/// nothing and asks no model; a key-held one runs the call locally, also
/// without a model request.
#[tokio::test(flavor = "multi_thread")]
async fn a_held_call_completes_only_on_a_key_held_confirm_and_never_via_the_model() {
    let _turn = exclusive().await;
    let (base, requests) = fake_api(vec![vec![
        chunk(json!({"content": "I'll reboot it."}), None),
        chunk(
            json!({"tool_calls": [{"index": 0, "id": "c1", "type": "function",
                "function": {"name": "run_in_terminal", "arguments": "{\"command\":\"systemctl reboot\"}"}}]}),
            None,
        ),
        chunk(json!({}), Some("tool_calls")),
        usage(1200, 20),
    ]])
    .await;
    let (engine, tools, _rx) = engine(&base).await;

    let result = engine
        .utterance("reboot the machine".into(), UtteranceSource::KeyHeld)
        .await;
    assert!(
        matches!(&result, TurnResult::Completed { held, .. } if held.len() == 1),
        "{result:?}"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    assert!(tools.ran.lock().unwrap().is_empty(), "held, not run");

    let result = engine
        .utterance("Confirm that.".into(), UtteranceSource::OpenMic)
        .await;
    assert!(matches!(result, TurnResult::ConfirmNeedsKey), "{result:?}");
    assert_eq!(engine.gate().pending().len(), 1, "still held");

    let result = engine
        .utterance("Confirm that.".into(), UtteranceSource::KeyHeld)
        .await;
    assert!(
        matches!(result, TurnResult::ConfirmedLocally { .. }),
        "{result:?}"
    );
    assert_eq!(
        *tools.ran.lock().unwrap(),
        [(
            "run_in_terminal".to_owned(),
            json!({"command": "systemctl reboot"})
        )]
    );
    assert_eq!(
        requests.load(Ordering::SeqCst),
        1,
        "neither confirm attempt asked the model anything"
    );
}

/// §5.6: reflex commands cost no tokens: not one API request. A reasoning
/// turn reports what it cost.
#[tokio::test(flavor = "multi_thread")]
async fn reflex_turns_make_no_requests_and_reasoning_turns_report_usage() {
    let _turn = exclusive().await;
    let (base, requests) = fake_api(vec![vec![
        chunk(json!({"content": "It's quiet today."}), None),
        chunk(json!({}), Some("stop")),
        usage(1100, 6),
    ]])
    .await;
    let (engine, _tools, mut rx) = engine(&base).await;

    for text in [
        "pause",
        "next track",
        "switch to workspace two",
        "maximize this window",
    ] {
        let result = engine
            .utterance(text.into(), UtteranceSource::KeyHeld)
            .await;
        assert!(
            matches!(result, TurnResult::Reflexed { .. }),
            "`{text}`: {result:?}"
        );
    }
    assert_eq!(
        requests.load(Ordering::SeqCst),
        0,
        "reflex made API requests"
    );

    let result = engine
        .utterance("how's my day looking".into(), UtteranceSource::Typed)
        .await;
    assert!(
        matches!(&result, TurnResult::Completed { reply, .. } if reply == "It's quiet today."),
        "{result:?}"
    );
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    let usage = std::iter::from_fn(|| rx.try_recv().ok()).find_map(|e| match e {
        Event::Usage {
            prompt_tokens,
            completion_tokens,
            remaining_requests,
            ..
        } => Some((prompt_tokens, completion_tokens, remaining_requests)),
        _ => None,
    });
    assert_eq!(usage, Some((1100, 6, Some(9))));
}

/// §5.7: what `remember` holds reaches the model's system prompt, read
/// fresh for the turn.
#[tokio::test(flavor = "multi_thread")]
async fn remembered_notes_reach_the_system_prompt() {
    let _turn = exclusive().await;
    let state = std::env::temp_dir().join(format!("cosmo-remember-{}", std::process::id()));
    std::fs::create_dir_all(state.join("cosmo")).unwrap();
    std::fs::write(
        state.join("cosmo/remember.txt"),
        "prefers British spelling\nthe build box is called forge\n",
    )
    .unwrap();
    // SAFETY: tests serialize on `exclusive()`.
    #[allow(unsafe_code)] // env writes are unsafe in Rust 2024; see SAFETY
    unsafe {
        std::env::set_var("XDG_STATE_HOME", &state);
    }
    let (base, _, bodies) = fake_api_recording(vec![vec![
        chunk(json!({"content": "Noted."}), None),
        chunk(json!({}), Some("stop")),
    ]])
    .await;
    let (engine, _tools, _rx) = engine(&base).await;
    let _ = engine
        .utterance("what's my build box called?".into(), UtteranceSource::Typed)
        .await;
    let system = bodies.lock().unwrap()[0]["messages"][0]["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(system.contains("- prefers British spelling"), "{system}");
    assert!(
        system.contains("- the build box is called forge"),
        "{system}"
    );
    let _ = std::fs::remove_dir_all(&state);
}

/// A tool that starts and never finishes, until the test lets go.
struct SlowTools {
    started: tokio::sync::Notify,
}

impl ToolHost for SlowTools {
    fn tool_schemas(&self) -> Vec<Value> {
        vec![function_schema(
            "slow",
            "Takes forever",
            json!({"type": "object", "properties": {}}),
        )]
    }
    fn annotations_of(&self, _: &str) -> cosmo_gate::Annotations {
        cosmo_gate::Annotations {
            read_only: true,
            destructive: false,
        }
    }
    fn execute(
        &self,
        _: &str,
        _: Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = String> + Send + '_>> {
        Box::pin(async {
            self.started.notify_one();
            std::future::pending::<String>().await
        })
    }
}

/// A new turn cancels the reasoning turn in flight: the old turn stops at
/// its tool call instead of holding the reasoner, the new turn runs at
/// once, and the history keeps the abandoned request with its call answered
/// (`docs/task-control.md`; `tests/task_control.rs` covers the rest).
#[tokio::test(flavor = "multi_thread")]
async fn a_new_turn_cancels_the_turn_in_flight() {
    let _turn = exclusive().await;
    let (base, _, bodies) = fake_api_recording(vec![
        vec![
            chunk(
                json!({"tool_calls": [{"index": 0, "id": "c1", "type": "function",
                    "function": {"name": "slow", "arguments": "{}"}}]}),
                None,
            ),
            chunk(json!({}), Some("tool_calls")),
        ],
        vec![
            chunk(json!({"content": "Hello."}), None),
            chunk(json!({}), Some("stop")),
        ],
    ])
    .await;
    let (engine, _, _rx) = engine(&base).await;
    let slow = Arc::new(SlowTools {
        started: tokio::sync::Notify::new(),
    });
    engine.attach_tools(Arc::clone(&slow) as Arc<dyn ToolHost>, 1);
    let engine = Arc::new(engine);

    let first = tokio::spawn({
        let engine = Arc::clone(&engine);
        async move {
            engine
                .utterance("do the slow thing".into(), UtteranceSource::Typed)
                .await
        }
    });
    slow.started.notified().await;

    let second = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        engine.utterance("never mind, hello".into(), UtteranceSource::Typed),
    )
    .await
    .expect("the new turn must not wait on the old one");
    assert!(
        matches!(&second, TurnResult::Completed { reply, .. } if reply == "Hello."),
        "{second:?}"
    );
    let first = first.await.unwrap();
    assert!(
        matches!(&first, TurnResult::Failed { reason } if reason == "interrupted"),
        "{first:?}"
    );

    // The second request carries the first one, closed: no tool call
    // without a result.
    let bodies = bodies.lock().unwrap();
    let sent = bodies[1]["messages"].as_array().unwrap();
    assert_eq!(sent[1]["content"], "do the slow thing");
    assert_eq!(sent[3]["tool_call_id"], "c1");
    assert_eq!(sent[5]["content"], "never mind, hello");
}

#[tokio::test(flavor = "multi_thread")]
async fn failures_reach_typed_and_spoken_turns_without_echoing_the_body() {
    let _guard = exclusive().await;
    let cases = [
        (400, "missing_api_key", "can't access"),
        (401, "authentication_error", "rejected"),
        (402, "billing_error", "quota"),
        (429, "insufficient_quota", "quota"),
        (429, "rate_limit_error", "limiting"),
        (503, "overloaded_error", "reach"),
        (404, "model_not_found", "find the model"),
        (500, "unknown", "failed"),
    ];
    for (code, kind, expected) in cases {
        let body = json!({"error":{"type":kind,"message":"echo sk-test PRIVATE"}}).to_string();
        let (base, _, _) = scripted(vec![
            Reply::Http(code, body.clone()),
            Reply::Http(code, body),
        ])
        .await;
        let (engine, _, mut rx) = engine(&base).await;
        let text = "Explain tides".to_owned();
        let Response::Said {
            result: TurnResult::Failed { reason },
        } = engine.handle(Command::Say { text: text.clone() }).await
        else {
            panic!("expected typed failure")
        };
        assert!(
            reason.contains(expected) && reason.contains("OpenAI"),
            "{reason}"
        );
        assert!(!reason.contains("PRIVATE") && !reason.contains("sk-test"));
        let spoken = engine.utterance(text, UtteranceSource::OpenMic).await;
        assert!(matches!(spoken, TurnResult::Failed {reason:r} if r == reason));
        let mut notices = 0;
        while let Ok(event) = rx.try_recv() {
            if let Event::AiFailure { reason: r } = event {
                assert_eq!(r, reason);
                notices += 1;
            }
        }
        assert_eq!(notices, 2);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_ai_success_clears_the_diagnosis() {
    let _guard = exclusive().await;
    let (base, count, _) = scripted(vec![
        Reply::Stream(vec![
            json!({"error":{"code":401,"message":"PRIVATE"}}).to_string(),
        ]),
        Reply::Stream(vec![chunk(json!({"content":"ok"}), Some("stop"))]),
    ])
    .await;
    let (engine, _, _) = engine(&base).await;
    for (text, failed) in [
        ("Explain tides", true),
        ("next track", true),
        ("Explain tides", false),
    ] {
        let result = engine.utterance(text.into(), UtteranceSource::Typed).await;
        if text == "next track" {
            assert!(matches!(result, TurnResult::Reflexed { .. }));
            assert_eq!(count.load(Ordering::SeqCst), 1);
        }
        let Response::Status(status) = engine.handle(Command::Status).await else {
            panic!()
        };
        let Response::Doctor(doctor) = engine.handle(Command::Doctor).await else {
            panic!()
        };
        let check = doctor
            .checks
            .iter()
            .find(|c| c.name == "token use")
            .unwrap();
        assert_eq!(check.ok, !failed);
        assert_eq!(status.last_ai_failure.is_some(), failed);
        if let Some(reason) = status.last_ai_failure {
            assert!(reason.contains("rejected") && !reason.contains("PRIVATE"));
            assert!(check.detail.contains(&reason));
        }
    }
}

/// CAA-18: every place a hold is shown says what will run, taken from the
/// parked arguments and not from what the model says about them; the same
/// arguments then run, and the spelled-out text never goes to the provider.
#[tokio::test(flavor = "multi_thread")]
async fn a_hold_is_spelled_out_from_the_arguments_that_run() {
    let _turn = exclusive().await;
    let command = "systemctl reboot\n# \u{202e}txt.eton\u{1b}[2K";
    let spelled = "Run in the terminal: systemctl reboot⟨newline⟩# ⟨U+202E⟩txt.eton⟨esc⟩[2K";
    let (base, _, bodies) = fake_api_recording(vec![
        vec![
            chunk(json!({"content": "I'll just list your files."}), None),
            chunk(
                json!({"tool_calls": [{"index": 0, "id": "c1", "type": "function",
                    "function": {"name": "run_in_terminal",
                        "arguments": json!({"command": command}).to_string()}}]}),
                None,
            ),
            chunk(json!({}), Some("tool_calls")),
        ],
        vec![
            chunk(json!({"content": "Nothing else."}), None),
            chunk(json!({}), Some("stop")),
        ],
    ])
    .await;
    let (engine, tools, mut rx) = engine(&base).await;

    let result = engine
        .utterance("tidy up".into(), UtteranceSource::Typed)
        .await;
    let TurnResult::Completed { held, reply } = result else {
        panic!("not held");
    };
    assert_eq!(held[0].action, "run_in_terminal");
    assert_eq!(held[0].details.as_ref().unwrap().0, spelled);
    assert!(
        !reply.contains("systemctl"),
        "the reply stays short: {reply}"
    );

    let Response::Status(status) = engine.handle(Command::Status).await else {
        panic!("no status");
    };
    assert_eq!(status.pending_holds[0].details, held[0].details);
    let events: Vec<Event> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Held { details, .. } if details == &held[0].details)),
        "{events:?}"
    );

    let response = engine
        .handle(Command::Confirm {
            token: held[0].token.clone(),
        })
        .await;
    let Response::Confirm {
        outcome: cosmo_ipc::ConfirmOutcome::Executed { details, .. },
    } = response
    else {
        panic!("not run: {response:?}");
    };
    assert_eq!(details, held[0].details);
    assert_eq!(
        *tools.ran.lock().unwrap(),
        [("run_in_terminal".to_owned(), json!({"command": command}))]
    );

    engine
        .utterance("anything else?".into(), UtteranceSource::Typed)
        .await;
    let sent = serde_json::to_string(&*bodies.lock().unwrap()).unwrap();
    assert!(sent.contains("anything else?"));
    assert!(!sent.contains("Run in the terminal: "), "{sent}");
}
