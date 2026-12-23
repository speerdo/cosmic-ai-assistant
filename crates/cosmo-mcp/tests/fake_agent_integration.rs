//! Integration test against a fake stdio MCP server (plan §1.3): the gate
//! mapping must be testable without the real agent.

use std::sync::Arc;
use std::time::Duration;

use cosmo_config::Config;
use cosmo_gate::{Annotations, LockState, Verdict};
use cosmo_mcp::McpHost;

fn test_config() -> Config {
    Config {
        agent_command: "python3".into(),
        agent_args: vec![
            "-u".into(),
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fake_agent.py").into(),
        ],
        allowed_tools: vec![
            "list_windows".into(),
            "list_apps".into(),
            "get_app_state".into(),
            "click".into(),
            "screenshot".into(),
            "press_key".into(),
            // run_shell deliberately absent — invariant #2.
        ],
        ..Config::default()
    }
}

#[tokio::test]
async fn fake_agent_discovery_and_gate_mapping() {
    let cfg = Arc::new(test_config());
    let host = McpHost::connect(cfg)
        .await
        .expect("fake agent must spawn and initialize");

    let tools = host.registered_tools();
    let names: Vec<_> = tools.iter().map(|t| t.name.as_str()).collect();

    // run_shell refused even though the agent advertises it (invariant #2).
    assert!(
        !names.contains(&"run_shell"),
        "run_shell must never register"
    );
    // Not on the allowlist ⇒ not registered.
    assert!(!names.contains(&"not_in_allowlist"));

    // Allowlisted tools registered, with annotations mapped to the gate.
    let by_name = |n: &str| tools.iter().find(|t| t.name == n).expect(n);
    let list_windows = by_name("list_windows");
    assert!(list_windows.read_only && !list_windows.destructive);

    let click = by_name("click");
    assert!(!click.read_only && click.destructive);

    let screenshot = by_name("screenshot");
    assert!(!screenshot.read_only && !screenshot.destructive);

    // A tool advertised with no `annotations` at all defaults to destructive
    // (MCP's own default) so the gate holds it rather than allowing it.
    let press_key = by_name("press_key");
    assert!(
        !press_key.read_only && press_key.destructive,
        "an unannotated agent tool must default to destructive"
    );

    // The agent's `inputSchema` is passed through verbatim: dropping it tells
    // the model that `click` exists but nothing about x/y, so it invents
    // arguments.
    assert_eq!(click.input_schema["properties"]["x"]["type"], "integer");
    assert_eq!(click.input_schema["properties"]["y"]["type"], "integer");
    assert_eq!(click.input_schema["required"][0], "x");

    // Gate mapping from the discovered annotations, unlocked session.
    let gate = cosmo_gate::Gate::new();
    gate.set_lock_state(LockState::Unlocked);
    let ro = Annotations {
        read_only: list_windows.read_only,
        destructive: list_windows.destructive,
    };
    assert_eq!(
        gate.verdict_for_call("list_windows", &serde_json::json!({}), &ro),
        Verdict::Allow
    );
    let cd = Annotations {
        read_only: click.read_only,
        destructive: click.destructive,
    };
    assert_eq!(
        gate.verdict_for_call("click", &serde_json::json!({}), &cd),
        Verdict::Hold
    );

    // Calling a registered tool reaches the fake server and comes back.
    let result = host
        .call_agent_tool(
            "list_windows",
            serde_json::json!({}).as_object().unwrap().clone(),
        )
        .await
        .expect("registered tool must call");
    assert!(result.contains("Demo Terminal"));

    // Calling an unregistered tool is refused at the host, before any gate.
    let err = host
        .call_agent_tool(
            "not_in_allowlist",
            serde_json::json!({}).as_object().unwrap().clone(),
        )
        .await
        .expect_err("unregistered tool must be refused");
    assert!(err.to_string().contains("not in the configured allowlist"));

    host.shutdown();
}

fn hang_and_die_config() -> Config {
    Config {
        allowed_tools: vec!["list_windows".into(), "hang".into(), "die".into()],
        ..test_config()
    }
}

fn no_args() -> serde_json::Map<String, serde_json::Value> {
    serde_json::json!({}).as_object().unwrap().clone()
}

#[tokio::test]
async fn a_tool_that_never_answers_times_out() {
    let mut host = McpHost::connect(Arc::new(hang_and_die_config()))
        .await
        .unwrap();
    host.set_call_timeout(Duration::from_millis(300));
    let err = host.call_agent_tool("hang", no_args()).await.unwrap_err();
    assert!(err.to_string().contains("did not answer"), "{err}");
    // The host is still usable.
    let ok = host.call_agent_tool("list_windows", no_args()).await;
    assert!(ok.is_ok(), "{ok:?}");
}

#[tokio::test]
async fn a_dead_agent_is_respawned_on_the_next_call() {
    let host = McpHost::connect(Arc::new(hang_and_die_config()))
        .await
        .unwrap();
    // The agent exits mid-call: that call fails...
    host.call_agent_tool("die", no_args())
        .await
        .expect_err("the agent died");
    // ...and the next one reaches a fresh agent.
    let ok = host
        .call_agent_tool("list_windows", no_args())
        .await
        .expect("respawned agent must answer");
    assert!(ok.contains("Demo Terminal"));
}

/// The fake agent's results carry a command line with a made-up secret. What
/// the host returns goes to the model, so it must hold the names only.
#[tokio::test]
async fn command_lines_never_reach_the_model() {
    let host = McpHost::connect(Arc::new(test_config())).await.unwrap();
    for (tool, name) in [
        ("list_apps", "demo-player"),
        ("list_windows", "Demo Terminal"),
    ] {
        let text = host.call_agent_tool(tool, no_args()).await.expect(tool);
        assert!(text.contains(name), "{tool}: {text}");
        assert!(!text.contains("made-up-token-123"), "{tool}: {text}");
        assert!(!text.contains("--token"), "{tool}: {text}");
    }
}

#[tokio::test]
async fn output_in_the_wrong_shape_is_an_error_without_the_text() {
    let host = McpHost::connect(Arc::new(test_config())).await.unwrap();
    let broken = serde_json::json!({ "broken": true });
    for tool in ["list_apps", "list_windows"] {
        let err = host
            .call_agent_tool(tool, broken.as_object().unwrap().clone())
            .await
            .expect_err(tool);
        let shown = format!("{err} {err:?}");
        assert!(shown.contains("unexpected format"), "{shown}");
        assert!(!shown.contains("made-up-token-123"), "{shown}");
        assert!(!shown.contains("unstructured"), "{shown}");
    }
}

/// `get_app_state` takes a screenshot unless told not to. Cosmo always tells
/// it not to, even when the model asks, and drops an image sent anyway.
#[tokio::test]
async fn get_app_state_never_carries_a_screenshot() {
    let host = McpHost::connect(Arc::new(test_config())).await.unwrap();
    for asked in [
        serde_json::json!({ "window_id": 7 }),
        serde_json::json!({ "window_id": 7, "include_screenshot": true }),
    ] {
        let args = asked.as_object().unwrap().clone();
        let text = host.call_agent_tool("get_app_state", args).await.unwrap();
        assert!(text.contains("Save"), "{text}");
        assert!(!text.contains("base64"), "{text}");
        assert!(!text.contains("bWFkZS11cA"), "{text}");

        let result: serde_json::Value = serde_json::from_str(&text).unwrap();
        let received: serde_json::Value =
            serde_json::from_str(result["message"].as_str().unwrap()).unwrap();
        assert_eq!(
            received,
            serde_json::json!({ "window_id": 7, "include_screenshot": false })
        );
    }

    // The model isn't offered the arguments either.
    let tools = host.registered_tools();
    let tool = tools.iter().find(|t| t.name == "get_app_state").unwrap();
    assert_eq!(
        tool.input_schema["properties"],
        serde_json::json!({ "window_id": { "type": "integer" } })
    );
}
