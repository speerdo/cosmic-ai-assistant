# CAA-1 headless replay baseline

Base commit `fb75758`. Measured on the Thelio with Fedora Linux 45,
Linux 7.3.8, an AMD Ryzen 9 3950X (16 cores, 32 threads), and 64 GiB RAM.
ASR, reasoning, and TTS ran on CPU. The benchmark did not use the RTX 3060.

## Run

Install the [source build prerequisites](../README.md) and the PipeWire
development headers, plus eSpeak NG, FFmpeg, and Ollama. From this checkout:

```sh
scripts/fetch-native
scripts/fetch-models --asr --vad
scripts/fetch-models
# Start this in a separate terminal if you don't have a local Ollama server.
CUDA_VISIBLE_DEVICES=-1 OLLAMA_NO_CLOUD=1 OLLAMA_HOST=127.0.0.1:11439 ollama serve
```

```sh
OLLAMA_HOST=127.0.0.1:11439 ollama pull granite4.1:8b
curl -fsS http://127.0.0.1:11439/api/generate \
    -H 'Content-Type: application/json' \
    -d '{"model":"granite4.1:8b","keep_alive":"60m"}'
scripts/bench-replay 1 granite4.1:8b 11439  # prime the model and phrase caches
scripts/bench-replay 5 granite4.1:8b 11439
scripts/bench-replay 5 granite4.1:8b 11439
```

Arguments are groups per task, local Ollama model, and Ollama port. Each
group runs one cold turn and two warm turns. The script generates PCM16,
mono, 16 kHz WAVs with eSpeak NG on each invocation. It isolates the profile
and state directories and runs without desktop D-Bus. The lock probe reports
unknown and the standard gate still applies. The harness uses the normal model
and phrase cache. It inherits `XDG_DATA_HOME`, so ASR hotwords can still come
from installed desktop entries in `~/.local/share/applications` by default.

**Cold** is the first turn after constructing a fresh daemon engine,
loading ASR, and waiting for Kokoro's boot-time phrase cache to be ready.
Both cold and warm measurements start at release, after startup. Ollama
is resident for both. **Warm** turns share the group's engine, ASR, TTS,
and HTTP client. Warm turn 1 carries one prior turn of conversation history,
and warm turn 2 carries two. Keep the same group shape for later comparisons,
with one cold turn followed by two warm turns.

## Tasks and boundaries

- **Maximize:** “Maximize this window.” Success requires the actual reflex,
  synthetic actuator, and an audible cached acknowledgement. A synthetic
  push-to-talk tap interrupts the acknowledgement after its onset. Stop
  latency runs from the press to cancellation observed by the playback
  future. This base has no standalone Stop command.
- **Windows:** “Use the list windows tool. What application is open?”
  Success requires a gate-approved tool call and a final reply containing
  the fixture answer, Calculator, plus audible output. The desktop tool
  supplies synthetic data. The actual Ollama model chooses when to call
  the tool and writes the reply. The stub registers one tool schema
  (`list_windows`). A live daemon registers around 25 or more, so the
  841-token cold prompt and its prefill timing describe the single-tool setup.

The harness replays the WAVs at capture rate into the same ring and ears
controller the daemon uses. It records committed transcript time, real
engine turn results and provider usage, and first PCM onset in the
headless sink. The sink schedules clips back to back and defines onset
as the first 5 ms window at or above −40 dBFS RMS. This includes leading
silence in the clip. The cached `ack-focused` WAV first crosses that threshold
385 ms into the clip. PipeWire, device latency, room acoustics, COSMIC,
and MCP transport are outside the measured path.

A turn times out after 30 seconds from release. Each percentile uses
nearest rank and each metric reports its own sample count. Missing
landmarks leave that metric unsampled. Reasoning rounds count model
responses with HTTP headers. Tokens come from provider usage events.
The local model and local voice incur **$0 provider charges per run**.

## Models

| Stage | Model |
| --- | --- |
| VAD | Silero |
| Streaming ASR | sherpa-onnx Nemotron Speech Streaming English 0.6B, 560 ms, int8, two threads |
| Final ASR | sherpa-onnx NeMo Parakeet Unified English 0.6B int8, non-streaming, four threads |
| Reasoning | Ollama 0.15.2, `granite4.1:8b` (`444af1c4b2fe`) |
| Voice | Kokoro v1.0 fp32, `af_heart` |
| Fixture synthesis | eSpeak NG 1.52.0, `en-us`, 150 words/min |

## Verification

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy -p cosmo-daemon --features ears --example bench_replay -- -D warnings
DBUS_SYSTEM_BUS_ADDRESS=unix:path=/tmp/caa1-nonexistent-bus cargo test --workspace
```

All 323 workspace tests passed with the system bus isolated. On this
Thelio's live desktop session, plain `cargo test --workspace` already
failed two `hold_confirm` tests at the base. The logind lock probe calls
`zbus::block_on` inside Tokio. The replay uses the same bus isolation
as the passing test command.

## Measurements

Both runs completed 30/30 trials with zero timeouts. All paired p50s
changed by at most 4.8%, within the 10% repeatability gate.

The table shows both consecutive CPU-only runs on 2026-12-20. Each run
used a local Ollama server on port 11439 and followed a one-group smoke
run that primed the caches. Values are **n / p50 / p95**. The p50 change
is the absolute difference divided by run A's p50.

### Maximize · cold

Run A succeeded on 5/5 turns with 0 timeouts. Run B succeeded on 5/5 with 0 timeouts.

| Metric | Run A | Run B | p50 change |
| --- | ---: | ---: | ---: |
| release → transcript (ms) | 5 / 194.181 / 207.297 | 5 / 191.962 / 219.978 | 1.1% |
| transcript → audible (ms) | 5 / 386.249 / 386.514 | 5 / 386.294 / 386.526 | 0.0% |
| release → audible reflex ack (ms) | 5 / 580.666 / 592.840 | 5 / 578.488 / 605.512 | 0.4% |
| Stop press → sink cancelled (ms) | 5 / 6.123 / 8.011 | 5 / 5.941 / 43.957 | 3.0% |
| reasoning rounds | 5 / 0 / 0 | 5 / 0 / 0 | 0.0% |
| prompt tokens | 5 / 0 / 0 | 5 / 0 / 0 | 0.0% |
| completion tokens | 5 / 0 / 0 | 5 / 0 / 0 | 0.0% |
| total tokens | 5 / 0 / 0 | 5 / 0 / 0 | 0.0% |
| provider cost (USD) | 5 / 0 / 0 | 5 / 0 / 0 | 0.0% |

### Maximize · warm

Run A succeeded on 10/10 turns with 0 timeouts. Run B succeeded on 10/10 with 0 timeouts.

| Metric | Run A | Run B | p50 change |
| --- | ---: | ---: | ---: |
| release → transcript (ms) | 10 / 187.130 / 191.553 | 10 / 190.050 / 203.026 | 1.6% |
| transcript → audible (ms) | 10 / 386.246 / 386.501 | 10 / 386.289 / 386.558 | 0.0% |
| release → audible reflex ack (ms) | 10 / 572.834 / 577.987 | 10 / 575.567 / 589.584 | 0.5% |
| Stop press → sink cancelled (ms) | 10 / 5.761 / 6.645 | 10 / 5.855 / 6.886 | 1.6% |
| reasoning rounds | 10 / 0 / 0 | 10 / 0 / 0 | 0.0% |
| prompt tokens | 10 / 0 / 0 | 10 / 0 / 0 | 0.0% |
| completion tokens | 10 / 0 / 0 | 10 / 0 / 0 | 0.0% |
| total tokens | 10 / 0 / 0 | 10 / 0 / 0 | 0.0% |
| provider cost (USD) | 10 / 0 / 0 | 10 / 0 / 0 | 0.0% |

### Windows · cold

Run A succeeded on 5/5 turns with 0 timeouts. Run B succeeded on 5/5 with 0 timeouts.

| Metric | Run A | Run B | p50 change |
| --- | ---: | ---: | ---: |
| release → transcript (ms) | 5 / 179.731 / 190.155 | 5 / 181.886 / 188.349 | 1.2% |
| transcript → audible (ms) | 5 / 5923.434 / 6761.757 | 5 / 5641.327 / 6243.017 | 4.8% |
| reasoning rounds | 5 / 2 / 2 | 5 / 2 / 2 | 0.0% |
| prompt tokens | 5 / 841 / 841 | 5 / 841 / 841 | 0.0% |
| completion tokens | 5 / 23 / 24 | 5 / 23 / 24 | 0.0% |
| total tokens | 5 / 864 / 865 | 5 / 864 / 865 | 0.0% |
| provider cost (USD) | 5 / 0 / 0 | 5 / 0 / 0 | 0.0% |

### Windows · warm

The first warm turn adds 126 prompt tokens (967 total) and the second adds
252 (1,093 total) relative to the cold turn. This makes the prompt-token
bucket bimodal. Nearest-rank p50 falls on the first warm turn and p95 on the
second. On CPU, the median transcript-to-audible latency was about 0.5–0.6 s
slower in the warm bucket than in the cold bucket across the two runs.

Run A succeeded on 10/10 turns with 0 timeouts. Run B succeeded on 10/10 with 0 timeouts.

| Metric | Run A | Run B | p50 change |
| --- | ---: | ---: | ---: |
| release → transcript (ms) | 10 / 184.535 / 194.828 | 10 / 175.960 / 220.833 | 4.6% |
| transcript → audible (ms) | 10 / 6442.621 / 7013.137 | 10 / 6272.898 / 6798.971 | 2.6% |
| reasoning rounds | 10 / 2 / 2 | 10 / 2 / 2 | 0.0% |
| prompt tokens | 10 / 967 / 1093 | 10 / 967 / 1093 | 0.0% |
| completion tokens | 10 / 24 / 25 | 10 / 24 / 25 | 0.0% |
| total tokens | 10 / 991 / 1118 | 10 / 991 / 1118 | 0.0% |
| provider cost (USD) | 10 / 0 / 0 | 10 / 0 / 0 | 0.0% |
