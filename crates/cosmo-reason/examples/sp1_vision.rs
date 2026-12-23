//! SP-1 probe, part B: can a small vision model point at one control?
//!
//! `cargo run -p cosmo-reason --example sp1_vision -- <still.png> <x,y,w,h> [runs] [control]`
//!
//! Sends one PNG to Claude Haiku 5.5 on OpenRouter `runs` times, using the
//! key Cosmo already stores, and checks whether the centre of the box that
//! comes back is inside the real control (`x,y,w,h`, in the still's own
//! pixels). THE STILL LEAVES THIS MACHINE: only pass a capture of a test
//! window with made-up text.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use cosmo_reason::secret::{KeySource, ProviderKey};
use serde_json::{Value, json};

const URL: &str = "https://openrouter.ai/api/v1/chat/completions";
const MODEL: &str = "anthropic/claude-haiku-5.5";

/// Width and height from a PNG's header.
fn png_size(png: &[u8]) -> Result<(u32, u32)> {
    if png.len() < 24 || !png.starts_with(b"\x89PNG\r\n\x1a\n") {
        bail!("not a PNG");
    }
    let word = |at: usize| u32::from_be_bytes([png[at], png[at + 1], png[at + 2], png[at + 3]]);
    Ok((word(16), word(20)))
}

/// Four comma-separated numbers.
fn four(text: &str) -> Result<[f64; 4]> {
    let parsed: Vec<f64> = text
        .split(',')
        .map(|n| n.trim().parse())
        .collect::<Result<_, _>>()?;
    parsed
        .try_into()
        .map_err(|_| anyhow::anyhow!("expected x,y,w,h"))
}

/// The `[left, top, right, bottom]` box in a reply, if there is one.
fn reply_box(reply: &str) -> Option<[f64; 4]> {
    let start = reply.find('[')?;
    let end = start + reply[start..].find(']')?;
    four(&reply[start + 1..end]).ok()
}

#[tokio::main]
async fn main() -> Result<()> {
    let usage = "usage: sp1_vision <still.png> <x,y,w,h> [runs] [control]";
    let mut args = std::env::args().skip(1);
    let png = std::fs::read(args.next().context(usage)?)?;
    let [x, y, w, h] = four(&args.next().context(usage)?)?;
    let runs: u32 = args.next().map_or(Ok(10), |r| r.parse())?;
    let control = args.next().unwrap_or_else(|| "Save button".into());

    let (width, height) = png_size(&png)?;
    let key = ProviderKey::reasoning("openrouter").resolve()?;
    let image = format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&png)
    );
    let prompt = format!(
        "This is a {width}x{height} pixel screenshot of one window. Find the {control}. \
         Reply with only its bounding box in pixels of this image, as [left, top, right, bottom]. \
         If it isn't visible, reply with only: none"
    );
    let body = json!({
        "model": MODEL,
        "max_tokens": 1024,
        "usage": { "include": true },
        "messages": [{ "role": "user", "content": [
            { "type": "image_url", "image_url": { "url": image } },
            { "type": "text", "text": prompt },
        ]}],
    });
    println!(
        "still {width}x{height}, {} bytes; {MODEL}; {runs} runs",
        png.len()
    );

    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()?;
    let (mut hits, mut cost, mut times) = (0, 0.0, Vec::new());
    for run in 1..=runs {
        let start = Instant::now();
        let response = http
            .post(URL)
            .bearer_auth(key.expose())
            .json(&body)
            .send()
            .await?;
        let status = response.status();
        let answer: Value = response.json().await?;
        let took = start.elapsed();
        if !status.is_success() {
            bail!("run {run}: HTTP {status}: {}", answer["error"]["message"]);
        }
        let reply = answer["choices"][0]["message"]["content"]
            .as_str()
            .unwrap_or("");
        let found = reply_box(reply);
        let hit = found.is_some_and(|[left, top, right, bottom]| {
            let (cx, cy) = ((left + right) / 2.0, (top + bottom) / 2.0);
            cx >= x && cx <= x + w && cy >= y && cy <= y + h
        });
        hits += u32::from(hit);
        cost += answer["usage"]["cost"].as_f64().unwrap_or(0.0);
        times.push(took);
        println!(
            "run {run}: hit={hit} box={found:?} {} ms, {} in / {} out tokens",
            took.as_millis(),
            answer["usage"]["prompt_tokens"],
            answer["usage"]["completion_tokens"]
        );
    }
    times.sort();
    if let (Some(p50), Some(max)) = (times.get(times.len().saturating_sub(1) / 2), times.last()) {
        println!(
            "{hits}/{runs} hits; p50 {} ms, max {} ms; ${cost:.5} total",
            p50.as_millis(),
            max.as_millis()
        );
    }
    Ok(())
}
