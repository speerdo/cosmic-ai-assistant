//! What the model may see of an agent tool's result.
//!
//! `computer-use-linux` describes apps and windows with more than their
//! names: `list_apps` adds each process's full command line, and any tool
//! that returns a window can add the command line and working directory of
//! the terminal in it. A token passed as an argument would go to the model's
//! provider with them.
//!
//! So results from those tools are rebuilt from the fields listed here, and
//! everything else is dropped. It's a list of what to keep, not a search for
//! secrets: a field the agent adds later stays out until it's added here.
//! Output that doesn't have the expected shape is refused, never passed on.
//!
//! `get_app_state` also takes a screenshot unless it's told not to, of the
//! whole desktop when no window is named, and returns it as text. A model
//! can't see a picture that way, so Cosmo never asks for one
//! ([`fix_arguments`]) and drops any that comes back.

use serde_json::{Map, Value};

/// How much of one JSON value to keep.
enum Keep {
    /// A string, number, boolean or null. A list or object is refused.
    Plain,
    /// The value as it is.
    All,
    /// Every item of a list, each reduced the same way.
    Each(&'static Keep),
    /// An object's `fields`; its other fields are dropped. Fields in `must`
    /// have to be there.
    Fields {
        must: &'static [&'static str],
        fields: &'static [(&'static str, Keep)],
    },
}

/// The output isn't what the tool is known to return. Carries no detail, so
/// none of the output can travel with it.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Unexpected;

/// A running process: its command line (`command`) is left out.
const PROCESS: Keep = Keep::Fields {
    must: &["name", "pid"],
    fields: &[("name", Keep::Plain), ("pid", Keep::Plain)],
};

/// An app on the accessibility bus.
const ACCESSIBLE_APP: Keep = Keep::Fields {
    must: &[],
    fields: &[("name", Keep::Plain), ("pid", Keep::Plain)],
};

/// A window: the process details of a terminal (`terminal`) are left out.
///
/// Titles are kept on purpose, because they're how the model and the user
/// tell windows apart. A terminal can put the command it's running in its
/// title, so a command line can still get through that way.
const WINDOW: Keep = Keep::Fields {
    must: &["window_id"],
    fields: &[
        ("window_id", Keep::Plain),
        ("title", Keep::Plain),
        ("app_id", Keep::Plain),
        ("wm_class", Keep::Plain),
        ("pid", Keep::Plain),
        ("bounds", Keep::All),
        ("workspace", Keep::Plain),
        ("focused", Keep::Plain),
        ("hidden", Keep::Plain),
        ("client_type", Keep::Plain),
        ("backend", Keep::Plain),
    ],
};

const LIST_APPS: Keep = Keep::Fields {
    must: &["apps", "accessible_apps"],
    fields: &[
        ("apps", Keep::Each(&PROCESS)),
        ("accessible_apps", Keep::Each(&ACCESSIBLE_APP)),
        ("accessibility_error", Keep::Plain),
        ("note", Keep::Plain),
    ],
};

const LIST_WINDOWS: Keep = Keep::Fields {
    must: &["windows"],
    fields: &[
        ("windows", Keep::Each(&WINDOW)),
        ("backend", Keep::Plain),
        ("error", Keep::Plain),
        ("permissions_hint", Keep::Plain),
        ("note", Keep::Plain),
    ],
};

const FOCUSED_WINDOW: Keep = Keep::Fields {
    must: &["message"],
    fields: &[
        ("focused_window", WINDOW),
        ("backend", Keep::Plain),
        ("error", Keep::Plain),
        ("permissions_hint", Keep::Plain),
        ("message", Keep::Plain),
    ],
};

/// What the agent can do on this desktop: yes/no answers and fixed advice.
const READINESS: Keep = Keep::Fields {
    must: &[],
    fields: &[
        ("can_register_mcp_tools", Keep::Plain),
        ("can_build_accessibility_tree", Keep::Plain),
        ("can_query_windows", Keep::Plain),
        ("can_focus_apps", Keep::Plain),
        ("can_focus_windows", Keep::Plain),
        ("can_send_development_input", Keep::Plain),
        ("recommended_next_step", Keep::Plain),
        ("blockers", Keep::Each(&Keep::Plain)),
    ],
};

/// The accessibility tree is the point of this one, so it's kept whole. The
/// `verbose` diagnostics are not: they hold process and session dumps. Nor
/// is `screenshot`, an image as base64 text.
const GET_APP_STATE: Keep = Keep::Fields {
    must: &["accessibility_tree", "message"],
    fields: &[
        ("app_name_or_bundle_identifier", Keep::Plain),
        ("backend", Keep::Plain),
        ("window_context", WINDOW),
        ("window_error", Keep::Plain),
        ("window_permissions_hint", Keep::Plain),
        ("accessibility_tree", Keep::All),
        ("accessibility_tree_raw_count", Keep::Plain),
        ("accessibility_error", Keep::Plain),
        ("readiness", READINESS),
        ("message", Keep::Plain),
    ],
};

const ACTIVATE_WINDOW: Keep = Keep::Fields {
    must: &["ok"],
    fields: &[
        ("ok", Keep::Plain),
        ("implemented", Keep::Plain),
        ("backend", Keep::Plain),
        ("error", Keep::Plain),
        ("permissions_hint", Keep::Plain),
        (
            "focus",
            Keep::Fields {
                must: &["requested_window"],
                fields: &[
                    ("requested_window", WINDOW),
                    ("focused_window", WINDOW),
                    ("exact_window_focused", Keep::Plain),
                    ("app_focused", Keep::Plain),
                    ("backend", Keep::Plain),
                    ("note", Keep::Plain),
                ],
            },
        ),
    ],
};

/// `move_window` and `resize_window`.
const CHANGE_WINDOW: Keep = Keep::Fields {
    must: &["ok", "message"],
    fields: &[
        ("ok", Keep::Plain),
        ("implemented", Keep::Plain),
        ("backend", Keep::Plain),
        ("window", WINDOW),
        ("message", Keep::Plain),
        ("permissions_hint", Keep::Plain),
    ],
};

const SETUP_WINDOW_TARGETING: Keep = Keep::Fields {
    must: &["windows", "message"],
    fields: &[
        ("windows", Keep::Each(&WINDOW)),
        ("windows_error", Keep::Plain),
        ("wrote_files", Keep::Plain),
        ("requires_shell_reload", Keep::Plain),
        ("permissions_hint", Keep::Plain),
        ("message", Keep::Plain),
    ],
};

/// The rest of the report is command output: processes, sockets, session
/// paths.
const DOCTOR: Keep = Keep::Fields {
    must: &["readiness"],
    fields: &[("readiness", READINESS)],
};

const SETUP_ACCESSIBILITY: Keep = Keep::Fields {
    must: &["message"],
    fields: &[
        ("after", DOCTOR),
        ("changed_accessibility", Keep::Plain),
        ("requires_target_app_restart", Keep::Plain),
        ("message", Keep::Plain),
    ],
};

/// The rule for a tool, or `None` when its result has no app, window or
/// process details. The last four aren't allowed by default, but a config
/// can add them.
fn rule(tool: &str) -> Option<&'static Keep> {
    Some(match tool {
        "list_apps" => &LIST_APPS,
        "list_windows" => &LIST_WINDOWS,
        "get_app_state" => &GET_APP_STATE,
        "activate_window" => &ACTIVATE_WINDOW,
        "move_window" | "resize_window" => &CHANGE_WINDOW,
        "focused_window" => &FOCUSED_WINDOW,
        "setup_window_targeting" => &SETUP_WINDOW_TARGETING,
        "doctor" => &DOCTOR,
        "setup_accessibility" => &SETUP_ACCESSIBILITY,
        _ => return None,
    })
}

/// `get_app_state`'s screenshot switch.
const INCLUDE_SCREENSHOT: &str = "include_screenshot";

/// `get_app_state`'s other arguments that only shape the screenshot.
const IMAGE_OPTIONS: &[&str] = &[
    "max_width",
    "max_height",
    "max_bytes",
    "scale",
    "format",
    "quality",
];

/// The arguments Cosmo decides, whatever the model sent.
pub(crate) fn fix_arguments(tool: &str, args: &mut Map<String, Value>) {
    if tool == "get_app_state" {
        args.insert(INCLUDE_SCREENSHOT.to_owned(), Value::Bool(false));
    }
}

/// Take the arguments [`fix_arguments`] decides, and those that then do
/// nothing, out of the schema the model is shown.
pub(crate) fn trim_schema(tool: &str, schema: &mut Map<String, Value>) {
    if tool != "get_app_state" {
        return;
    }
    if let Some(Value::Object(properties)) = schema.get_mut("properties") {
        properties.remove(INCLUDE_SCREENSHOT);
        for option in IMAGE_OPTIONS {
            properties.remove(*option);
        }
    }
}

/// `text`, a result of `tool`, reduced to what the model may see.
pub(crate) fn for_model(tool: &str, text: String) -> Result<String, Unexpected> {
    let Some(rule) = rule(tool) else {
        return Ok(text);
    };
    let value = serde_json::from_str(&text).map_err(|_| Unexpected)?;
    Ok(reduce(value, rule)?.to_string())
}

fn reduce(value: Value, keep: &Keep) -> Result<Value, Unexpected> {
    match (keep, value) {
        (Keep::All, value) => Ok(value),
        (Keep::Plain, Value::Array(_) | Value::Object(_)) => Err(Unexpected),
        (Keep::Plain, value) => Ok(value),
        (Keep::Each(rule), Value::Array(items)) => items
            .into_iter()
            .map(|item| reduce(item, rule))
            .collect::<Result<_, _>>()
            .map(Value::Array),
        (Keep::Fields { must, fields }, Value::Object(mut from)) => {
            if must.iter().any(|m| from.get(*m).is_none_or(Value::is_null)) {
                return Err(Unexpected);
            }
            let mut kept = Map::new();
            for (name, rule) in *fields {
                match from.remove(*name) {
                    None => {}
                    // The agent's empty optional field.
                    Some(Value::Null) => {
                        kept.insert((*name).to_owned(), Value::Null);
                    }
                    Some(value) => {
                        kept.insert((*name).to_owned(), reduce(value, rule)?);
                    }
                }
            }
            Ok(Value::Object(kept))
        }
        (Keep::Each(_) | Keep::Fields { .. }, _) => Err(Unexpected),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const SECRET: &str = "made-up-token-123";

    /// A window record with a terminal in it, as the agent describes one.
    fn terminal_window() -> Value {
        let process = json!({
            "pid": 42,
            "command_name": "demo",
            "command_line": format!("demo --token {SECRET}"),
            "cwd": format!("/tmp/{SECRET}"),
        });
        json!({
            "window_id": 7,
            "title": "Demo Terminal",
            "app_id": "org.example.Terminal",
            "wm_class": null,
            "pid": 41,
            "bounds": { "x": null, "y": null, "width": 800, "height": 600 },
            "workspace": null,
            "focused": true,
            "hidden": false,
            "client_type": "wayland",
            "backend": "demo",
            "terminal": {
                "tty": "pts/1",
                "confidence": "high",
                "match_reason": "demo",
                "process_count": 1,
                "root_process": process,
                "active_process": process,
            },
        })
    }

    #[test]
    fn list_apps_keeps_names_and_drops_command_lines() {
        let raw = json!({
            "apps": [{ "name": "demo", "pid": 42, "command": format!("demo --token {SECRET}") }],
            "accessible_apps": [{
                "name": "Demo Editor", "pid": 43, "role": "application",
                "child_count": 1, "bounds": null, "object_ref": ":1.2/demo",
            }],
            "accessibility_error": null,
            "note": "demo note",
            "added_later": SECRET,
        });
        let text = for_model("list_apps", raw.to_string()).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap(),
            json!({
                "apps": [{ "name": "demo", "pid": 42 }],
                "accessible_apps": [{ "name": "Demo Editor", "pid": 43 }],
                "accessibility_error": null,
                "note": "demo note",
            })
        );
    }

    /// Every tool that returns a window drops the terminal's process details
    /// and keeps the window.
    #[test]
    fn windows_lose_their_terminal_process_details() {
        let window = terminal_window();
        let state = json!({
            "backend": "demo",
            "window_context": window,
            "accessibility_tree": [{ "role": "push button", "name": "Save" }],
            "accessibility_tree_raw_count": 1,
            "readiness": { "blockers": [] },
            "diagnostics": { "dump": SECRET },
            "message": "ok",
        });
        let changed = json!({
            "ok": true, "implemented": true, "backend": "demo",
            "window": window, "message": "done",
        });
        let results = [
            ("list_windows", json!({ "windows": [window], "note": "n" })),
            ("get_app_state", state.clone()),
            (
                "activate_window",
                json!({
                    "ok": true,
                    "focus": { "requested_window": window, "focused_window": window },
                }),
            ),
            ("move_window", changed.clone()),
            ("resize_window", changed),
            (
                "focused_window",
                json!({ "focused_window": window, "message": "ok" }),
            ),
            (
                "setup_window_targeting",
                json!({ "windows": [window], "message": "ok" }),
            ),
        ];
        for (tool, raw) in results {
            let text = for_model(tool, raw.to_string()).expect(tool);
            assert!(!text.contains(SECRET), "{tool} leaked: {text}");
            assert!(!text.contains("command"), "{tool}: {text}");
            assert!(text.contains("Demo Terminal"), "{tool} lost the window");
        }
        // The screen's own content still comes through.
        let text = for_model("get_app_state", state.to_string()).unwrap();
        assert!(text.contains("push button") && text.contains("Save"));
    }

    #[test]
    fn a_screenshot_that_comes_back_anyway_is_dropped() {
        let raw = json!({
            "accessibility_tree": [],
            "screenshot": { "data_url": "data:image/png;base64,bWFkZS11cA==", "width": 8 },
            "message": "ok",
        });
        assert_eq!(
            for_model("get_app_state", raw.to_string()),
            Ok(json!({ "accessibility_tree": [], "message": "ok" }).to_string())
        );
    }

    /// Reports from the setup tools keep the advice, not the command output.
    #[test]
    fn diagnostics_keep_only_readiness() {
        let report = json!({
            "platform": { "xauthority": SECRET },
            "input": { "ydotoold": { "ok": true, "detail": SECRET } },
            "readiness": { "can_query_windows": true, "blockers": ["demo blocker"] },
        });
        let setup = json!({
            "before": report,
            "accessibility_command": { "ok": false, "detail": SECRET },
            "after": report,
            "changed_accessibility": false,
            "message": "demo message",
        });
        for (tool, raw) in [("doctor", &report), ("setup_accessibility", &setup)] {
            let text = for_model(tool, raw.to_string()).expect(tool);
            assert!(!text.contains(SECRET), "{tool} leaked: {text}");
            assert!(text.contains("demo blocker"), "{tool}: {text}");
        }
    }

    /// A failed call has no window to report, and says why.
    #[test]
    fn a_failed_call_keeps_its_error() {
        let raw = json!({
            "ok": false, "implemented": true, "backend": "demo", "focus": null,
            "error": "demo: no such window", "permissions_hint": "demo hint",
        });
        let text = for_model("activate_window", raw.to_string()).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&text).unwrap(), raw);
    }

    #[test]
    fn unexpected_output_is_refused() {
        let command = format!("demo --token {SECRET}");
        for raw in [
            command.clone(),
            json!(command).to_string(),
            json!([{ "name": "demo", "command": command }]).to_string(),
            json!({ "processes": [command] }).to_string(),
            json!({ "apps": command, "accessible_apps": [] }).to_string(),
            json!({ "apps": null, "accessible_apps": [] }).to_string(),
            json!({ "apps": [command], "accessible_apps": [] }).to_string(),
            json!({ "apps": [{ "command": command }], "accessible_apps": [] }).to_string(),
            json!({ "apps": [{ "name": [command], "pid": 1 }], "accessible_apps": [] }).to_string(),
        ] {
            assert_eq!(
                for_model("list_apps", raw.clone()),
                Err(Unexpected),
                "{raw}"
            );
        }
    }

    #[test]
    fn other_tools_pass_through_unchanged() {
        let raw = "clicked at 10,20".to_owned();
        assert_eq!(for_model("click", raw.clone()), Ok(raw));
    }
}
