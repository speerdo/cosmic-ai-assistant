//! A single overlay connection owns the editor. It cannot switch back to
//! the ordinary (trusted) CLI protocol. Only that connection can consume a
//! Show, and only once, after the editor has actually been unmapped.
use crate::engine::Engine;
use cosmo_focus::control::WindowService;
use cosmo_gate::{Annotations, Gate, is_confirm_utterance};
use cosmo_ipc::{Command, PromptNotice, Request, Response, State};
use cosmo_reason::tools::ToolHost;
use serde_json::Value;
use std::{
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};
use tokio::{
    io::{AsyncWriteExt, BufReader, Lines},
    net::unix::{OwnedReadHalf, OwnedWriteHalf},
    sync::{OwnedRwLockWriteGuard, RwLock, mpsc, oneshot},
};

type Open = oneshot::Sender<Response>;
#[derive(Default)]
pub(crate) struct Prompt {
    overlay: Mutex<Option<mpsc::Sender<Open>>>,
    // Turns can still interrupt one another. Only editing is exclusive.
    pub turns: Arc<RwLock<()>>,
}
fn error(message: &str) -> Response {
    Response::Error {
        message: message.into(),
    }
}
impl Prompt {
    pub async fn open(&self) -> Response {
        let (tx, rx) = oneshot::channel();
        if self
            .overlay
            .lock()
            .unwrap()
            .as_ref()
            .is_none_or(|o| o.try_send(tx).is_err())
        {
            return error("The COSMIC typing overlay is unavailable.");
        }
        tokio::time::timeout(Duration::from_secs(3), rx)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_else(|| error("Cosmo is busy or the overlay disconnected."))
    }
}

// Retain the read permit even when barge-in drops a tool future. In
// particular, spawn_blocking dictation can still be physically typing.
pub(crate) struct GuardedTools {
    pub host: Arc<dyn ToolHost>,
    pub turns: Arc<RwLock<()>>,
    pub gate: Arc<Gate>,
}
impl ToolHost for GuardedTools {
    fn tool_schemas(&self) -> Vec<Value> {
        self.host.tool_schemas()
    }
    fn annotations_of(&self, tool: &str) -> Annotations {
        self.host.annotations_of(tool)
    }
    fn execute(
        &self,
        tool: &str,
        args: Value,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = String> + Send + '_>> {
        self.dispatch(tool, args, false)
    }
}

impl GuardedTools {
    // Only the daemon's local confirmation path has this method. The
    // reasoner receives a dyn ToolHost and cannot opt out via arguments.
    pub(crate) fn execute_approved(
        &self,
        parked: &cosmo_gate::ParkedCall,
    ) -> futures::future::BoxFuture<'_, String> {
        self.dispatch(&parked.tool, parked.args.clone(), true)
    }

    fn dispatch(
        &self,
        tool: &str,
        args: Value,
        approved: bool,
    ) -> futures::future::BoxFuture<'_, String> {
        if !matches!(
            tool,
            "click"
                | "double_click"
                | "right_click"
                | "scroll"
                | "drag"
                | "type_text"
                | "press_key"
                | "dictate"
                | "set_value"
                | "perform_action"
                | "cosmo_type_into_terminal"
        ) {
            return self.host.execute(tool, args);
        }
        let name = tool.to_owned();
        let host = self.host.clone();
        let gate = self.gate.clone();
        let turns = self.turns.clone();
        Box::pin(async move {
            let Ok(permit) = turns.try_read_owned() else {
                return "Input blocked while editing.".into();
            };
            if !approved && !gate.pending().is_empty() {
                return "Input blocked during approval.".into();
            }
            // Start in the caller's poll, so cancellation cannot leave
            // a queued task that has yet to dispatch its input.
            let mut call = Box::pin(async move {
                let _permit = permit;
                host.execute(&name, args).await
            });
            if let std::task::Poll::Ready(result) = futures::poll!(&mut call) {
                return result;
            }
            tokio::spawn(call)
                .await
                .unwrap_or_else(|_| "Input outcome unknown.".into())
        })
    }
}

/// The closure owns the same connection and opaque handle from capture
/// through retry. Only an application label crosses the socket.
struct Target {
    label: Option<String>,
    matches: Arc<dyn Fn() -> anyhow::Result<bool> + Send + Sync>,
}

fn capture() -> anyhow::Result<Target> {
    let windows = WindowService::start()?;
    let target = windows.prompt_target()?;
    let label = target.as_ref().map(|t| {
        t.app_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || "._-".contains(*c))
            .take(40)
            .collect()
    });
    Ok(Target {
        label,
        matches: Arc::new(move || Ok(windows.prompt_target()? == target)),
    })
}

struct Editor {
    id: u64,
    permit: OwnedRwLockWriteGuard<()>,
    target: Target,
}

fn ready(engine: &Engine) -> bool {
    engine.state() == State::Idle
        && !engine.paused.load(Ordering::SeqCst)
        && engine.gate().pending().is_empty()
}

impl Editor {
    async fn begin(
        engine: &Engine,
        id: u64,
        capture: fn() -> anyhow::Result<Target>,
    ) -> Result<Self, Response> {
        let busy = || error("Resume Cosmo and finish any pending task or approval first.");
        let permit = engine
            .prompt
            .turns
            .clone()
            .try_write_owned()
            .map_err(|_| busy())?;
        if !ready(engine) {
            return Err(busy());
        }
        let target = tokio::task::spawn_blocking(capture)
            .await
            .ok()
            .and_then(Result::ok)
            .ok_or_else(|| error("Couldn’t check the active window."))?;
        if !engine
            .lock_tracker
            .get()
            .is_some_and(|t| t.lock().unwrap().permits_prompt(target.label.is_some()))
        {
            return Err(error("Unlock the session and try again."));
        }
        Ok(Self { id, permit, target })
    }
    fn show(&self, retry: Option<&str>) -> PromptNotice {
        PromptNotice::Show {
            id: self.id,
            target: self.target.label.clone(),
            retry: retry.map(String::from),
        }
    }
    async fn returned(&self, engine: &Engine) -> bool {
        // Wait for compositor evidence, never assume a fixed delay restored focus.
        for _ in 0..16 {
            let matches = self.target.matches.clone();
            let Ok(Ok(matched)) = tokio::task::spawn_blocking(move || matches()).await else {
                return false;
            };
            if matched
                && engine.lock_tracker.get().is_some_and(|t| {
                    t.lock()
                        .unwrap()
                        .permits_prompt(self.target.label.is_some())
                })
            {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        false
    }
}
async fn notify(writer: &mut OwnedWriteHalf, n: PromptNotice) -> anyhow::Result<()> {
    let mut bytes = serde_json::to_vec(&n)?;
    bytes.push(b'\n');
    writer.write_all(&bytes).await?;
    Ok(())
}

fn refusal(text: &str) -> Option<&'static str> {
    if text.trim().is_empty() {
        Some("Type a request first.")
    } else if is_confirm_utterance(text) {
        Some("Use the approval card to confirm.")
    } else {
        None
    }
}

type Reader = Lines<BufReader<OwnedReadHalf>>;

pub(crate) async fn serve(
    engine: Arc<Engine>,
    lines: Reader,
    writer: OwnedWriteHalf,
) -> anyhow::Result<()> {
    run(engine, lines, writer, capture).await
}

enum Input {
    Reset,
    Open(Open),
    Reply(Request),
}

async fn run(
    engine: Arc<Engine>,
    mut lines: Reader,
    mut writer: OwnedWriteHalf,
    capture: fn() -> anyhow::Result<Target>,
) -> anyhow::Result<()> {
    let Some(tracker) = engine.lock_tracker.get() else {
        return Ok(());
    };
    let mut reset = tracker.lock().unwrap().resets();
    let (tx, mut opens) = mpsc::channel(1);
    {
        let mut slot = engine.prompt.overlay.lock().unwrap();
        if slot.as_ref().is_some_and(|s| !s.is_closed()) {
            return Ok(());
        }
        *slot = Some(tx);
    }
    let mut active: Option<Editor> = None;
    let mut id = 0;
    let mut invalid = false;
    loop {
        let input = tokio::select! {
            biased;
            changed = reset.changed() => {
                changed?;
                Input::Reset
            }
            line = lines.next_line() => {
                let Some(line) = line? else { break };
                Input::Reply(serde_json::from_str(&line)?)
            }
            Some(reply) = opens.recv() => Input::Open(reply),
        };
        match input {
            Input::Reset => {
                invalid = true;
                // Keep the permit until the editor acknowledges destruction.
                notify(&mut writer, PromptNotice::Clear).await?;
            }
            Input::Open(reply) => {
                if reply.is_closed() {
                    continue;
                }
                if active.is_some() {
                    let _ = reply.send(error("The typing box is already open."));
                    continue;
                }
                id += 1;
                match Editor::begin(&engine, id, capture).await {
                    Err(e) => {
                        let _ = reply.send(e);
                    }
                    Ok(editor) if !reset.has_changed()? && !reply.is_closed() => {
                        invalid = false;
                        notify(&mut writer, editor.show(None)).await?;
                        active = Some(editor);
                        let _ = reply.send(Response::PromptOpened);
                    }
                    _ => {
                        let _ = reply.send(error("Session changed. Try again."));
                    }
                }
            }
            Input::Reply(req) => {
                if active.as_ref().map(|e| e.id) != Some(req.id) {
                    continue;
                }
                let mut editor = active.take().unwrap();
                let Command::Say { text } = req.cmd else {
                    continue;
                };
                if invalid {
                    continue;
                }
                let retry = if let Some(reason) = refusal(&text) {
                    Some(reason)
                } else if !editor.returned(&engine).await {
                    Some(
                        "Focus didn’t return. Retry or select the intended window and reopen Cosmo.",
                    )
                } else if !ready(&engine) {
                    Some("Cosmo is busy or paused. Try again.")
                } else {
                    None
                };
                if reset.has_changed()? {
                    continue;
                }
                if let Some(reason) = retry {
                    id += 1;
                    editor.id = id;
                    notify(&mut writer, editor.show(Some(reason))).await?;
                    active = Some(editor);
                } else {
                    let _turn = OwnedRwLockWriteGuard::downgrade(editor.permit);
                    // Start Say immediately and erase the UI draft without
                    // waiting for the model. A disconnect cannot replay it.
                    let (_, cleared) = tokio::join!(
                        biased;
                        engine.say(text),
                        notify(&mut writer, PromptNotice::Clear)
                    );
                    cleared?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        lock::Tracker,
        reflex::{Actuator, Reflex},
    };
    use cosmo_reflex::{AppIndex, AppRef, Intent, Matcher};
    use std::sync::atomic::AtomicUsize;
    use tokio::{io::AsyncBufReadExt, net::UnixStream, sync::broadcast};

    #[derive(Default)]
    struct Counter(AtomicUsize, tokio::sync::Notify);
    impl Actuator for Counter {
        fn act<'a>(
            &'a self,
            _: &'a Intent,
        ) -> futures::future::BoxFuture<'a, Result<String, String>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async { Ok("done".into()) })
        }
    }
    impl ToolHost for Counter {
        fn tool_schemas(&self) -> Vec<Value> {
            vec![]
        }
        fn annotations_of(&self, _: &str) -> Annotations {
            Annotations::default()
        }
        fn execute(&self, _: &str, _: Value) -> futures::future::BoxFuture<'_, String> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Box::pin(async move {
                self.1.notified().await;
                "done".into()
            })
        }
    }
    struct Client {
        engine: Arc<Engine>,
        count: Arc<Counter>,
        tracker: Arc<Mutex<Tracker>>,
        lines: Reader,
        writer: OwnedWriteHalf,
    }
    impl Client {
        async fn new(target: fn() -> anyhow::Result<Target>, active: bool) -> Self {
            let engine = Arc::new(Engine::new(Default::default(), broadcast::channel(32).0).await);
            let count = Arc::new(Counter::default());
            let apps = AppIndex::new([AppRef {
                id: "firefox".into(),
                name: "Firefox".into(),
            }]);
            engine.attach_reflex(Reflex::new(Matcher::new(apps), count.clone()));
            let tracker = Arc::new(Mutex::new(Tracker::default()));
            tracker.lock().unwrap().windows(Ok(active));
            engine.lock_tracker.set(tracker.clone()).unwrap();
            let (client, server) = UnixStream::pair().unwrap();
            let (r, w) = server.into_split();
            tokio::spawn(run(engine.clone(), BufReader::new(r).lines(), w, target));
            let (r, writer) = client.into_split();
            tokio::time::timeout(Duration::from_secs(2), async {
                while engine.prompt.overlay.lock().unwrap().is_none() {
                    tokio::task::yield_now().await
                }
            })
            .await
            .unwrap();
            Self {
                engine,
                count,
                tracker,
                lines: BufReader::new(r).lines(),
                writer,
            }
        }
        async fn notice(&mut self) -> PromptNotice {
            let line = tokio::time::timeout(Duration::from_secs(3), self.lines.next_line())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            serde_json::from_str(&line).unwrap()
        }
        async fn open(&mut self) -> u64 {
            assert!(matches!(
                self.engine.handle(Command::Prompt).await,
                Response::PromptOpened
            ));
            let PromptNotice::Show {
                id, retry: None, ..
            } = self.notice().await
            else {
                panic!()
            };
            id
        }
        async fn submit(&mut self, id: u64, text: &str) {
            let mut line = serde_json::to_vec(&Request {
                id,
                cmd: Command::Say { text: text.into() },
            })
            .unwrap();
            line.push(b'\n');
            self.writer.write_all(&line).await.unwrap();
        }
    }

    fn empty() -> anyhow::Result<Target> {
        Ok(Target {
            label: None,
            matches: Arc::new(|| Ok(true)),
        })
    }

    #[tokio::test]
    async fn cancelled_turn_cannot_open_over_unfinished_input() {
        let c = Client::new(empty, false).await;
        let tools = GuardedTools {
            host: c.count.clone(),
            turns: c.engine.prompt.turns.clone(),
            gate: c.engine.gate().clone(),
        };
        let mut input = tools.execute("dictate", Value::Null);
        assert!(futures::poll!(&mut input).is_pending());
        drop(input);
        assert_eq!(c.count.0.load(Ordering::SeqCst), 1);
        assert!(matches!(
            c.engine.handle(Command::Prompt).await,
            Response::Error { .. }
        ));
        c.count.1.notify_one();
        let _idle = tokio::time::timeout(Duration::from_secs(2), c.engine.prompt.turns.write())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn retry_sends_only_after_the_original_target_returns() {
        let mut c = Client::new(
            || {
                let calls = AtomicUsize::new(0);
                Ok(Target {
                    label: Some("Editor".into()),
                    matches: Arc::new(move || {
                        if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                            anyhow::bail!("no reading")
                        }
                        Ok(true)
                    }),
                })
            },
            true,
        )
        .await;
        let id = c.open().await;
        c.submit(id, "Open Firefox").await;
        let PromptNotice::Show {
            id: retry,
            retry: Some(_),
            ..
        } = c.notice().await
        else {
            panic!()
        };
        assert_eq!(c.count.0.load(Ordering::SeqCst), 0);
        c.submit(id, "Open Firefox").await;
        c.submit(retry, "Open Firefox").await;
        assert!(matches!(c.notice().await, PromptNotice::Clear));
        assert_eq!(c.count.0.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn no_target_sends_once_even_if_enter_repeats() {
        let mut c = Client::new(empty, false).await;
        let id = c.open().await;
        c.submit(id, "open Firefox").await;
        c.submit(id, "open Firefox").await;
        assert!(matches!(c.notice().await, PromptNotice::Clear));
        let next = c.open().await;
        assert_ne!(id, next);
        assert_eq!(c.count.0.load(Ordering::SeqCst), 1);
        assert_eq!(c.engine.gate().lock_state(), cosmo_gate::LockState::Unknown);
    }
    #[tokio::test]
    async fn different_window_never_dispatches() {
        let mut c = Client::new(
            || {
                Ok(Target {
                    label: Some("Editor".into()),
                    matches: Arc::new(|| Ok(false)),
                })
            },
            true,
        )
        .await;
        let id = c.open().await;
        c.submit(id, "open Firefox").await;
        assert!(
            matches!(c.notice().await,PromptNotice::Show{id:new,retry:Some(reason),..} if new!=id && reason.contains("Focus"))
        );
        assert_eq!(c.count.0.load(Ordering::SeqCst), 0);
    }
    #[tokio::test]
    async fn neither_prompt_nor_competing_turn_can_confirm_or_inject() {
        let mut c = Client::new(empty, false).await;
        let mut id = c.open().await;
        let gate = c.engine.gate().clone();
        let tools = GuardedTools {
            host: c.count.clone(),
            turns: c.engine.prompt.turns.clone(),
            gate: gate.clone(),
        };
        for name in ["click", "press_key", "type_text", "dictate"] {
            assert!(tools.execute(name, Value::Null).await.contains("editing"));
        }
        let token = gate.park("click", serde_json::json!({}), "click".into());
        let parked = gate.pending().pop().unwrap();
        assert!(tools.execute_approved(&parked).await.contains("editing"));
        for phrase in [" ", "yes please", "Confirm!", "do it"] {
            c.submit(id, phrase).await;
            let PromptNotice::Show {
                id: next,
                retry: Some(reason),
                ..
            } = c.notice().await
            else {
                panic!()
            };
            assert!(reason.contains("approval") || reason.contains("request"));
            id = next;
        }
        assert!(matches!(
            c.engine
                .handle(Command::Confirm {
                    token: token.clone()
                })
                .await,
            Response::Error { .. }
        ));
        assert!(matches!(
            c.engine
                .handle(Command::Say {
                    text: "confirm".into()
                })
                .await,
            Response::Said {
                result: cosmo_ipc::TurnResult::Failed { .. }
            }
        ));
        assert_eq!(gate.pending()[0].token, token);
        drop(c.writer);
        drop(
            tokio::time::timeout(Duration::from_secs(2), c.engine.prompt.turns.read())
                .await
                .unwrap(),
        );
        for name in ["click", "press_key", "type_text", "dictate"] {
            assert!(tools.execute(name, Value::Null).await.contains("approval"));
        }
        assert_eq!(c.count.0.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn lock_or_sleep_invalidates_a_submission_even_after_resume() {
        let mut c = Client::new(empty, false).await;
        let id = c.open().await;
        {
            let mut tracker = c.tracker.lock().unwrap();
            tracker.lock_signal();
            tracker.windows(Ok(false));
            assert!(!tracker.permits_prompt(false));
            tracker.windows(Ok(true));
            tracker.windows(Ok(false));
        }
        c.submit(id, "open Firefox").await;
        assert!(matches!(c.notice().await, PromptNotice::Clear));
        assert_ne!(id, c.open().await);
        assert_eq!(c.count.0.load(Ordering::SeqCst), 0);
    }
    #[test]
    fn only_healthy_empty_desktop_is_allowed_under_unknown() {
        let mut t = Tracker::default();
        assert!(!t.permits_prompt(false));
        t.windows(Ok(false));
        assert!(t.permits_prompt(false));
        assert!(!t.permits_prompt(true));
        t.windows(Err(()));
        assert!(!t.permits_prompt(false));
        t.lose_signals();
        t.windows(Ok(false));
        assert!(!t.permits_prompt(false));
    }
}
