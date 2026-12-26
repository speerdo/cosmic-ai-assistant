//! Headless replay through ears, Engine, Reasoner, and Speech.
//! Use scripts/bench-replay to generate and isolate the fixtures.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use cosmo_audio::{AudioError, CAPTURE_RATE, Clip, Outcome, Ring};
use cosmo_daemon::ears::{self, Host, Models, Trigger};
use cosmo_daemon::engine::Engine;
use cosmo_daemon::reflex::{Actuator, Reflex};
use cosmo_daemon::speech::SpeechSink;
use cosmo_gate::{Annotations, UtteranceSource};
use cosmo_ipc::{Event, State, TurnResult};
use cosmo_reason::tools::{ToolHost, function_schema};
use cosmo_reflex::{AppIndex, Intent, Matcher};
use cosmo_stt::{Stt, SttConfig};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc, watch};
use tracing_subscriber::layer::SubscriberExt;

const TURN_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Default)]
struct DesktopStub {
    calls: AtomicU32,
}

impl Actuator for DesktopStub {
    fn act<'a>(&'a self, intent: &'a Intent) -> BoxFuture<'a, Result<String, String>> {
        Box::pin(async move {
            match intent {
                Intent::Maximize => Ok("Synthetic window maximized.".into()),
                _ => Err("Unexpected reflex in replay".into()),
            }
        })
    }
}

impl ToolHost for DesktopStub {
    fn tool_schemas(&self) -> Vec<Value> {
        vec![function_schema(
            "list_windows",
            "List the application windows that are open.",
            json!({"type": "object", "properties": {}}),
        )]
    }

    fn annotations_of(&self, name: &str) -> Annotations {
        Annotations {
            read_only: name == "list_windows",
            destructive: false,
        }
    }

    fn execute(&self, name: &str, _: Value) -> BoxFuture<'_, String> {
        let result = if name == "list_windows" {
            self.calls.fetch_add(1, Relaxed);
            "One open app: Calculator."
        } else {
            "Unexpected tool in replay."
        };
        Box::pin(async { result.into() })
    }
}

/// Count HTTP responses using the Reasoner's existing per-request trace.
/// A request which never returns headers is instead represented by the
/// attempt's failure or timeout.
#[derive(Default)]
struct Rounds(AtomicU32);
struct RoundLayer(Arc<Rounds>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for RoundLayer {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        let metadata = event.metadata();
        if metadata.target() == "cosmo_reason"
            && metadata.fields().field("remaining_requests").is_some()
        {
            self.0.0.fetch_add(1, Relaxed);
        }
    }
}

enum Playback {
    Audible(Instant),
    Cancelled(Instant),
}

/// Schedule clips back to back at sample rate. A 5 ms run above -40 dBFS
/// marks audible onset. This times the headless sink boundary and models
/// leading silence, without claiming PipeWire, resampler or device latency.
struct TimedSink {
    queue_end: Mutex<Instant>,
    generation: watch::Sender<u64>,
    events: mpsc::UnboundedSender<Playback>,
}

impl SpeechSink for TimedSink {
    fn play(&self, clip: Clip) -> BoxFuture<'static, Result<Outcome, AudioError>> {
        let mut end = self.queue_end.lock().unwrap();
        let start = (*end).max(Instant::now());
        *end = start + clip.duration();
        let finish = *end;
        let mut generation = self.generation.subscribe();
        let events = self.events.clone();
        Box::pin(async move {
            let rate = clip.sample_rate();
            let window = (rate / 200).max(1) as usize;
            let onset = clip.samples().chunks_exact(window).position(|samples| {
                samples.iter().map(|x| x * x).sum::<f32>() / window as f32 >= 0.0001
            });
            let play = async {
                if let Some(at) = onset {
                    let audible =
                        start + Duration::from_secs_f64((at * window) as f64 / f64::from(rate));
                    tokio::time::sleep_until(audible.into()).await;
                    let _ = events.send(Playback::Audible(Instant::now()));
                }
                tokio::time::sleep_until(finish.into()).await;
                Ok(Outcome::Played)
            };
            tokio::select! {
                biased;
                _ = generation.changed() => {
                    let _ = events.send(Playback::Cancelled(Instant::now()));
                    Ok(Outcome::Cancelled)
                }
                outcome = play => outcome,
            }
        })
    }

    fn stop(&self) {
        let mut end = self.queue_end.lock().unwrap();
        *end = Instant::now();
        self.generation.send_modify(|n| *n += 1);
    }
}

enum Turn {
    Transcript(Instant, String),
    Result(TurnResult),
}

/// Delegate every ears hook to Engine. Observe the final transcript and
/// join the same independently spawned utterance that Engine::turn runs.
struct ObservedHost {
    engine: Arc<Engine>,
    turn: mpsc::UnboundedSender<Turn>,
    running: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Host for ObservedHost {
    fn set_state(&self, state: State) {
        Host::set_state(&*self.engine, state);
    }

    fn emit(&self, event: Event) {
        if let Event::Transcript {
            text,
            r#final: true,
            ..
        } = &event
        {
            let _ = self
                .turn
                .send(Turn::Transcript(Instant::now(), text.clone()));
        }
        self.engine.emit(event);
    }

    fn interrupt_speech(&self) {
        Host::interrupt_speech(&*self.engine);
    }

    fn paused(&self) -> bool {
        self.engine.paused()
    }

    fn hotwords(&self) -> String {
        self.engine.hotwords()
    }

    fn turn(self: Arc<Self>, text: String, source: UtteranceSource) {
        let engine = Arc::clone(&self.engine);
        let turn = self.turn.clone();
        *self.running.lock().unwrap() = Some(tokio::spawn(async move {
            let result = engine.utterance(text, source).await;
            let _ = turn.send(Turn::Result(result));
        }));
    }
}

#[derive(Clone, Copy, Debug)]
enum Task {
    Maximize,
    Windows,
}

impl Task {
    fn file(self) -> &'static str {
        match self {
            Self::Maximize => "maximize.wav",
            Self::Windows => "windows.wav",
        }
    }

    fn success(self, result: &TurnResult, tool_ran: bool) -> bool {
        match (self, result) {
            (Self::Maximize, TurnResult::Reflexed { summary, .. }) => {
                summary == "Synthetic window maximized."
            }
            (Self::Windows, TurnResult::Completed { reply, held, .. }) => {
                tool_ran && held.is_empty() && reply.to_ascii_lowercase().contains("calculator")
            }
            _ => false,
        }
    }
}

fn ms(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

#[derive(Default)]
struct Sample {
    transcript: Option<f64>,
    audible: Option<f64>,
    stop: Option<f64>,
    rounds: Option<f64>,
    prompt: Option<f64>,
    completion: Option<f64>,
    success: bool,
    timeout: bool,
}

struct Rig {
    engine: Arc<Engine>,
    desktop: Arc<DesktopStub>,
    events: broadcast::Receiver<Event>,
    playback: mpsc::UnboundedReceiver<Playback>,
    models: Models,
}

impl Rig {
    async fn start(cfg: &cosmo_config::Config) -> Result<Self> {
        let (events, mut rx) = broadcast::channel(256);
        let (played, playback) = mpsc::unbounded_channel();
        let mut engine = Engine::new(cfg.clone(), events).await;
        let desktop = Arc::new(DesktopStub::default());
        engine.attach_tools(desktop.clone(), 1);
        engine.attach_reflex(Reflex::new(
            Matcher::new(AppIndex::default()),
            desktop.clone(),
        ));
        engine.attach_speech(Arc::new(TimedSink {
            queue_end: Mutex::new(Instant::now()),
            generation: watch::channel(0).0,
            events: played,
        }));
        let stt_cfg = SttConfig::from_config(cfg).context("missing model cache directory")?;
        let stt = tokio::task::spawn_blocking(move || Stt::load(&stt_cfg)).await??;
        eprintln!(
            "ASR streaming={:?}, offline={:?}",
            stt.streaming_model.as_ref().map(|m| &m.name),
            stt.offline_model.as_ref().map(|m| &m.name)
        );
        engine.warm_speech();
        tokio::time::timeout(Duration::from_secs(180), async {
            loop {
                if let Event::VoiceCacheDone { ok, detail, .. } = rx.recv().await? {
                    ensure!(ok, "voice cache: {detail}");
                    return Ok(());
                }
            }
        })
        .await
        .context("waiting for Kokoro phrase cache")??;
        Ok(Self {
            engine: Arc::new(engine),
            desktop,
            events: rx,
            playback,
            models: Models::ready(stt),
        })
    }

    async fn attempt(&mut self, task: Task, input: &[f32], rounds: &Rounds) -> Result<Sample> {
        while !matches!(
            self.events.try_recv(),
            Err(broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed)
        ) {}
        while self.playback.try_recv().is_ok() {}
        let rounds_before = rounds.0.load(Relaxed);
        let calls_before = self.desktop.calls.load(Relaxed);
        let ring = Arc::new(Ring::with_seconds(30));
        let (turn, mut turns) = mpsc::unbounded_channel();
        let (triggers, trigger_rx) = mpsc::unbounded_channel();
        let host = Arc::new(ObservedHost {
            engine: Arc::clone(&self.engine),
            turn,
            running: Mutex::new(None),
        });
        let ears = tokio::spawn(ears::run(
            Arc::clone(&ring),
            self.models.clone(),
            trigger_rx,
            host.clone(),
            Arc::new(AtomicBool::new(false)),
            None,
        ));

        let t0 = Instant::now();
        let chunk_size = CAPTURE_RATE as usize / 100;
        for (i, chunk) in input.chunks(chunk_size).enumerate() {
            let start_ms = i as u64 * 10;
            if start_ms == u64::from(ears::PREROLL_MS) {
                triggers.send(Trigger::Press(Instant::now()))?;
            }
            tokio::time::sleep_until((t0 + Duration::from_millis(start_ms + 10)).into()).await;
            ring.write(chunk);
        }

        // Discard notifications from the preceding turn's cleanup.
        while self.playback.try_recv().is_ok() {}
        let released = Instant::now();
        triggers.send(Trigger::Release(released))?;
        // The microphone keeps delivering frames after key-up. Feed silence at
        // capture cadence once the fixture ends so ears can detect that tail.
        let tail = tokio::spawn(async move {
            let silence = vec![0.0; chunk_size];
            let frame = Duration::from_millis(10);
            let mut at = released + frame;
            while at <= released + ears::MAX_TAIL {
                tokio::time::sleep_until(at.into()).await;
                ring.write(&silence);
                at += frame;
            }
        });
        let mut sample = Sample::default();
        let measured = tokio::time::timeout(TURN_TIMEOUT, async {
            let Some(Turn::Transcript(commit, text)) = turns.recv().await else {
                bail!("ears closed before committing the transcript");
            };
            sample.transcript = Some(ms(commit.duration_since(released)));
            eprintln!("{task:?} transcript: {text}");
            let mut result = None;
            while result.is_none() || sample.audible.is_none() {
                tokio::select! {
                    message = turns.recv(), if result.is_none() => {
                        let Some(Turn::Result(value)) = message else {
                            bail!("utterance closed before producing a result");
                        };
                        if matches!(value, TurnResult::Failed { .. }) {
                            eprintln!("{value:?}");
                            break;
                        }
                        result = Some(value);
                    }
                    playback = self.playback.recv(), if sample.audible.is_none() => {
                        if let Some(Playback::Audible(at)) = playback {
                            sample.audible = Some(ms(at.saturating_duration_since(commit)));
                        }
                    }
                }
            }
            // The final engine result can race its last broadcast events.
            loop {
                match self.events.try_recv() {
                    Ok(Event::Usage {
                        prompt_tokens,
                        completion_tokens,
                        ..
                    }) => {
                        sample.prompt = Some(prompt_tokens as f64);
                        sample.completion = Some(completion_tokens as f64);
                    }
                    Ok(_) | Err(broadcast::error::TryRecvError::Lagged(_)) => {}
                    Err(
                        broadcast::error::TryRecvError::Empty
                        | broadcast::error::TryRecvError::Closed,
                    ) => break,
                }
            }
            if matches!(task, Task::Maximize) && sample.audible.is_some() {
                // A tap triggers the same speech interrupt as a real key press
                // and is discarded by ears as a sub-minimum hold.
                let stop = Instant::now();
                triggers.send(Trigger::Press(stop))?;
                triggers.send(Trigger::Release(Instant::now()))?;
                while let Some(event) = self.playback.recv().await {
                    if let Playback::Cancelled(at) = event {
                        sample.stop = Some(ms(at.duration_since(stop)));
                        break;
                    }
                }
            }
            let tool_ran = self.desktop.calls.load(Relaxed) > calls_before;
            sample.success = result.is_some_and(|r| task.success(&r, tool_ran))
                && sample.audible.is_some()
                && (!matches!(task, Task::Maximize) || sample.stop.is_some());
            Ok::<_, anyhow::Error>(())
        })
        .await;

        tail.abort();
        let _ = tail.await;
        drop(triggers);
        ears.await?;
        let running = host.running.lock().unwrap().take();
        if let Some(running) = running {
            if !running.is_finished() {
                running.abort();
            }
            let _ = running.await;
        }
        self.engine.interrupt_speech();
        sample.rounds = Some(f64::from(rounds.0.load(Relaxed) - rounds_before));
        match measured {
            Ok(result) => result?,
            Err(_) => sample.timeout = true,
        }
        if sample.rounds == Some(0.0) && sample.success {
            sample.prompt = Some(0.0);
            sample.completion = Some(0.0);
        }
        Ok(sample)
    }
}

fn read_wav(path: &Path) -> Result<Vec<f32>> {
    let reader = hound::WavReader::open(path).with_context(|| path.display().to_string())?;
    let spec = reader.spec();
    ensure!(
        spec.sample_rate == CAPTURE_RATE
            && spec.channels == 1
            && spec.bits_per_sample == 16
            && spec.sample_format == hound::SampleFormat::Int,
        "expected mono 16 kHz PCM16: {}",
        path.display()
    );
    let samples = reader
        .into_samples::<i16>()
        .map(|x| x.map(|x| f32::from(x) / 32768.0))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    ensure!(
        samples.len() >= (CAPTURE_RATE as usize * 11 / 10),
        "fixture too short: {}",
        path.display()
    );
    Ok(samples)
}

fn report(task: Task, state: &str, samples: &[Sample]) {
    println!(
        "{task:?} {state}: {}/{} success, {} timeouts",
        samples.iter().filter(|s| s.success).count(),
        samples.len(),
        samples.iter().filter(|s| s.timeout).count()
    );
    type Metric = (&'static str, fn(&Sample) -> Option<f64>);
    let metrics: &[Metric] = &[
        ("release → transcript (ms)", |s| s.transcript),
        ("transcript → audible (ms)", |s| s.audible),
        ("release → audible reflex ack (ms)", |s| {
            s.transcript.zip(s.audible).map(|(t, a)| t + a)
        }),
        ("Stop press → sink cancelled (ms)", |s| s.stop),
        ("reasoning rounds", |s| s.rounds),
        ("prompt tokens", |s| s.prompt),
        ("completion tokens", |s| s.completion),
        ("total tokens", |s| Some(s.prompt? + s.completion?)),
        ("provider cost (USD)", |_| Some(0.0)),
    ];
    for (label, read) in metrics {
        if label.contains("reflex ack") && !matches!(task, Task::Maximize) {
            continue;
        }
        let mut values: Vec<_> = samples.iter().filter_map(read).collect();
        values.sort_by(f64::total_cmp);
        if values.is_empty() {
            println!("  {label:<42} n=0");
        } else {
            let pct = |p: f64| values[((p * values.len() as f64).ceil() as usize) - 1];
            println!(
                "  {label:<42} n={:<3} p50={:>9.3} p95={:>9.3}",
                values.len(),
                pct(0.50),
                pct(0.95)
            );
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [dir, runs, model, port] = args.as_slice() else {
        bail!("usage: scripts/bench-replay [groups] [local Ollama model] [port]");
    };
    let runs: usize = runs.parse()?;
    let port: u16 = port.parse()?;
    ensure!(runs > 0 && port > 0, "groups and port must be positive");
    ensure!(
        !model.contains(":cloud") && !model.ends_with("-cloud"),
        "use a local model"
    );
    ensure!(
        std::env::var("COSMO_API_KEY").as_deref() == Ok("bench-placeholder")
            && std::env::var_os("COSMO_API_BASE").is_none(),
        "launch via scripts/bench-replay"
    );
    let cfg = cosmo_config::Config {
        provider: "local".into(),
        api_base: format!("http://127.0.0.1:{port}/v1/chat/completions"),
        model: model.clone(),
        ..Default::default()
    };
    let rounds = Arc::new(Rounds::default());
    tracing::subscriber::set_global_default(
        tracing_subscriber::registry().with(RoundLayer(rounds.clone())),
    )?;
    println!("Local reasoning: {model}, local TTS: Kokoro fp32 af_heart, provider fees: $0");
    let mut passed = true;
    for task in [Task::Maximize, Task::Windows] {
        let input = read_wav(&Path::new(dir).join(task.file()))?;
        let mut cold = Vec::new();
        let mut warm = Vec::new();
        for _ in 0..runs {
            let mut rig = Rig::start(&cfg).await?;
            cold.push(rig.attempt(task, &input, &rounds).await?);
            for _ in 0..2 {
                warm.push(rig.attempt(task, &input, &rounds).await?);
            }
        }
        report(task, "cold", &cold);
        report(task, "warm", &warm);
        passed &= cold.iter().chain(&warm).all(|s| s.success);
    }
    ensure!(passed, "one or more benchmark attempts failed");
    Ok(())
}
