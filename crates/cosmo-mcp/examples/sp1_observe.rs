//! SP-1 probe, part A: what `computer-use-linux` can say about one window.
//!
//! `cargo run -p cosmo-mcp --example sp1_observe -- <app_id> [runs] [name prefix]`
//!
//! Read-only: `list_windows` and `get_app_state` with the screenshot turned
//! off. Prints counts, timings and the matching controls. The only element
//! names it prints are those starting with the prefix (default `save`), and
//! it never prints window titles or a tree dump, because both can hold the
//! user's own text.

use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use rmcp::{
    Peer, RoleClient, ServiceExt,
    model::{CallToolRequestParams, ContentBlock},
    transport::{ConfigureCommandExt, TokioChildProcess},
};
use serde_json::{Value, json};
use tokio::process::Command;

const CALL_TIMEOUT: Duration = Duration::from_secs(30);

/// Call a tool; return its JSON, the length of its text and the time taken.
async fn call(
    peer: &Peer<RoleClient>,
    name: &'static str,
    args: Value,
) -> Result<(Value, usize, Duration)> {
    let args = args.as_object().cloned().unwrap_or_default();
    let start = Instant::now();
    let params = CallToolRequestParams::new(name).with_arguments(args);
    let result = tokio::time::timeout(CALL_TIMEOUT, peer.call_tool(params))
        .await
        .with_context(|| format!("{name} timed out"))??;
    let took = start.elapsed();
    let text: String = result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect();
    if result.is_error.unwrap_or(false) {
        bail!("{name} returned an error");
    }
    let value = serde_json::from_str(&text).with_context(|| format!("{name}: not JSON"))?;
    Ok((value, text.chars().count(), took))
}

/// p50 (nearest rank) and max, in milliseconds.
fn summary(mut times: Vec<Duration>) -> String {
    times.sort();
    let p50 = times[(times.len() - 1) / 2];
    let max = times[times.len() - 1];
    format!("p50 {} ms, max {} ms", p50.as_millis(), max.as_millis())
}

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let app_id = args
        .next()
        .context("usage: sp1_observe <app_id> [runs] [name prefix]")?;
    let runs: usize = args.next().map_or(Ok(10), |r| r.parse())?;
    let prefix = args.next().unwrap_or_else(|| "save".into()).to_lowercase();
    if runs == 0 {
        bail!("runs must be at least 1");
    }

    let client = ()
        .serve(TokioChildProcess::new(
            Command::new("computer-use-linux").configure(|c| {
                c.arg("mcp");
            }),
        )?)
        .await
        .context("spawn computer-use-linux mcp")?;
    let peer = client.peer().clone();

    let (listed, _, took) = call(&peer, "list_windows", json!({})).await?;
    let windows = listed["windows"].as_array().cloned().unwrap_or_default();
    let window = windows
        .iter()
        .find(|w| w["app_id"] == app_id.as_str())
        .with_context(|| format!("no window with app_id {app_id}"))?;
    println!(
        "list_windows: {} ms; bounds={} pid={} focused={}",
        took.as_millis(),
        window["bounds"],
        window["pid"],
        window["focused"]
    );

    let request = json!({ "window_id": window["window_id"], "include_screenshot": false });
    let mut times = Vec::with_capacity(runs);
    let mut last = (Value::Null, 0);
    for _ in 0..runs {
        let (state, chars, took) = call(&peer, "get_app_state", request.clone()).await?;
        times.push(took);
        last = (state, chars);
    }
    let (state, chars) = last;
    println!(
        "get_app_state x{runs}: {}; {chars} characters",
        summary(times)
    );
    if let Some(error) = state["accessibility_error"].as_str() {
        println!("accessibility_error: {error}");
    }

    let nodes = state["accessibility_tree"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let bounded = nodes.iter().filter(|n| !n["bounds"].is_null()).count();
    println!("nodes: {} ({bounded} with bounds)", nodes.len());
    // The top-level frame's origin tells screen from window coordinates: a
    // toolkit that can't know where its window is reports 0,0.
    for frame in nodes
        .iter()
        .filter(|n| matches!(n["role"].as_str(), Some("frame" | "window" | "dialog")))
    {
        println!("  {} bounds={}", frame["role"], frame["bounds"]);
    }
    for node in nodes.iter().filter(|n| {
        n["name"]
            .as_str()
            .is_some_and(|name| name.to_lowercase().starts_with(&prefix))
    }) {
        println!(
            "  match role={} name={} states={} bounds={} actions={}",
            node["role"], node["name"], node["states"], node["bounds"], node["actions"]
        );
    }

    let _ = client.cancel().await;
    Ok(())
}
