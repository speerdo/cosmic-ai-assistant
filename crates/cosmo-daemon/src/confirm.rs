//! What a held call was held against, and whether that's still so just before
//! it runs (`docs/confirm-continue.md`).
//!
//! Everything here fails closed: what can't be read can't be compared, and a
//! call that can't be compared doesn't run.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cosmo_focus::control::{Placement, Window, WindowService, app_id_matches};
use cosmo_reason::tools::ToolHost;
use cosmo_tools::terminal::{Pane, Terminal};
use futures::future::BoxFuture;
use serde_json::{Map, Value};
use tokio::time::Instant;

/// The desktop as the daemon reads it for these checks.
pub trait Surroundings: Send + Sync {
    /// The window with keyboard focus, as the compositor says.
    fn focused(&self) -> BoxFuture<'_, Result<Option<Window>, String>>;
    /// Cosmo's terminal pane; `None` before its session exists.
    fn pane(&self) -> BoxFuture<'_, Result<Option<Pane>, String>>;
    /// What's on the clipboard.
    fn clipboard(&self) -> BoxFuture<'_, Result<String, String>>;
}

/// The real desktop.
pub struct Desktop {
    windows: Arc<Mutex<Option<WindowService>>>,
    terminal: Terminal,
}

impl Desktop {
    /// `session` is the tmux session the terminal tools use.
    pub fn new(session: &str) -> Self {
        Self {
            windows: Arc::default(),
            terminal: Terminal::new(session),
        }
    }
}

impl Surroundings for Desktop {
    fn focused(&self) -> BoxFuture<'_, Result<Option<Window>, String>> {
        let windows = Arc::clone(&self.windows);
        Box::pin(async move {
            tokio::task::spawn_blocking(move || {
                let mut service = windows.lock().unwrap();
                if !service.as_ref().is_some_and(WindowService::is_alive) {
                    *service = Some(WindowService::start().map_err(|e| e.to_string())?);
                }
                let snapshot = service
                    .as_ref()
                    .expect("just started")
                    .snapshot()
                    .map_err(|e| e.to_string())?;
                Ok(snapshot.focused().map(|i| snapshot.windows[i].clone()))
            })
            .await
            .map_err(|e| e.to_string())?
        })
    }

    fn pane(&self) -> BoxFuture<'_, Result<Option<Pane>, String>> {
        Box::pin(async { self.terminal.pane().await.map_err(|e| e.to_string()) })
    }

    fn clipboard(&self) -> BoxFuture<'_, Result<String, String>> {
        Box::pin(async {
            cosmo_tools::clipboard::get()
                .await
                .map_err(|e| e.to_string())
        })
    }
}

/// What kind of thing a held call acts on.
#[derive(Debug, PartialEq)]
enum Kind {
    Terminal,
    Clipboard,
    /// The window its arguments name.
    Named,
    /// The focused window; `pointer` when a place on screen matters too.
    Focused {
        pointer: bool,
    },
}

/// Arguments by which the desktop agent picks a window.
const SELECTORS: &[&str] = &[
    "window_id",
    "pid",
    "app_id",
    "wm_class",
    "title",
    "window_title",
];
/// Ways of picking a terminal that the window list can't answer.
const TERMINAL_SELECTORS: &[&str] = &["tty", "terminal_pid", "terminal_command", "terminal_cwd"];
/// The agent tools that take those arguments.
const AGENT_INPUT: &[&str] = &[
    "click",
    "drag",
    "type_text",
    "press_key",
    "set_value",
    "perform_action",
    "scroll",
    "activate_window",
    "move_window",
    "resize_window",
];

fn set<'a>(args: &'a Value, names: &'a [&str]) -> impl Iterator<Item = &'a str> + 'a {
    names
        .iter()
        .copied()
        .filter(|n| args.get(n).is_some_and(|v| !v.is_null()))
}

fn kind(tool: &str, args: &Value) -> Kind {
    match tool {
        "run_in_terminal" => Kind::Terminal,
        "clipboard_get" => Kind::Clipboard,
        t if AGENT_INPUT.contains(&t)
            && set(args, SELECTORS)
                .chain(set(args, TERMINAL_SELECTORS))
                .next()
                .is_some() =>
        {
            Kind::Named
        }
        _ => Kind::Focused {
            pointer: matches!(tool, "click" | "drag" | "scroll"),
        },
    }
}

/// A window as far as a held call depends on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Seen {
    identifier: String,
    pub app_id: String,
    title: String,
    /// Empty unless the call points at a place in the window.
    placement: Vec<Placement>,
}

/// A window as the desktop agent lists it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Listed {
    window_id: Value,
    app_id: Value,
    title: Value,
    bounds: Value,
}

/// What a held call would act on, at one moment.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Target {
    Terminal(Option<Pane>),
    Focused(Seen),
    Named(Vec<Listed>),
    /// A hash of the clipboard: enough to see it change, nothing to read.
    Clipboard(u64),
}

/// Read what `tool` with `args` would act on. An error says why it can't be
/// told.
pub(crate) async fn observe(
    tool: &str,
    args: &Value,
    surroundings: &dyn Surroundings,
    tools: Option<&dyn ToolHost>,
) -> Result<Target, String> {
    match kind(tool, args) {
        Kind::Terminal => Ok(Target::Terminal(surroundings.pane().await?)),
        Kind::Clipboard => {
            let mut hasher = DefaultHasher::new();
            surroundings.clipboard().await?.hash(&mut hasher);
            Ok(Target::Clipboard(hasher.finish()))
        }
        Kind::Focused { pointer } => {
            let window = surroundings.focused().await?.ok_or("no window has focus")?;
            if window.identifier.is_empty() {
                return Err("the compositor doesn't say which window is which".into());
            }
            Ok(Target::Focused(Seen {
                identifier: window.identifier,
                app_id: window.app_id,
                title: window.title,
                placement: if pointer {
                    window.placement
                } else {
                    Vec::new()
                },
            }))
        }
        Kind::Named => {
            if set(args, TERMINAL_SELECTORS).next().is_some() {
                return Err("it picks a terminal in a way Cosmo can't check".into());
            }
            let tools = tools.ok_or("the desktop agent isn't connected")?;
            let listed = tools
                .execute("list_windows", Value::Object(Map::new()))
                .await;
            let pointer = matches!(tool, "click" | "drag" | "scroll");
            let named = named(&listed, args, pointer).ok_or("the window list can't be read")?;
            if named.is_empty() {
                return Err("no window matches the one it names".into());
            }
            Ok(Target::Named(named))
        }
    }
}

/// The entries of `list_windows` output that `args` could mean. Matching is
/// generous on purpose: more windows compared is a stricter check.
fn named(listed: &str, args: &Value, pointer: bool) -> Option<Vec<Listed>> {
    let listed: Value = serde_json::from_str(listed).ok()?;
    let text = |v: &Value| v.as_str().unwrap_or_default().to_lowercase();
    let matches = |window: &Value| {
        if let Some(id) = args.get("window_id").filter(|v| !v.is_null()) {
            // The agent takes an id written as a number or as a string.
            return window["window_id"].to_string().trim_matches('"')
                == id.to_string().trim_matches('"');
        }
        set(args, SELECTORS).all(|name| match name {
            "pid" => window["pid"] == args["pid"],
            "app_id" => app_id_matches(&text(&args["app_id"]), &text(&window["app_id"])),
            "wm_class" => text(&window["wm_class"]) == text(&args["wm_class"]),
            _ => text(&window["title"]).contains(&text(&args[name])),
        })
    };
    Some(
        listed["windows"]
            .as_array()?
            .iter()
            .filter(|w| matches(w))
            .map(|w| Listed {
                window_id: w["window_id"].clone(),
                app_id: w["app_id"].clone(),
                title: w["title"].clone(),
                bounds: if pointer {
                    w["bounds"].clone()
                } else {
                    Value::Null
                },
            })
            .collect(),
    )
}

/// Why `now` isn't what the call was held against, in words that name nothing
/// on the screen: they also go into the history.
pub(crate) fn changed(held: &Target, now: &Target) -> Option<&'static str> {
    if held == now {
        return None;
    }
    Some(match (held, now) {
        (Target::Terminal(_), _) => "Cosmo's terminal isn't as it was",
        (Target::Focused(a), Target::Focused(b)) if a.identifier != b.identifier => {
            "a different window has focus"
        }
        (Target::Focused(a), Target::Focused(b)) if a.title != b.title || a.app_id != b.app_id => {
            "the window's title changed"
        }
        (Target::Focused(_), _) => "the window moved or changed size",
        (Target::Named(_), _) => "the window it names changed",
        (Target::Clipboard(_), _) => "the clipboard changed",
    })
}

/// Wait up to `wait` for the window `held` was made against to have focus, and
/// to keep it for `settle`, so that passing over it doesn't count. Cosmo never
/// moves focus itself.
pub(crate) async fn wait_for_focus(
    held: &Seen,
    surroundings: &dyn Surroundings,
    wait: Duration,
    settle: Duration,
) -> Result<(), &'static str> {
    let poll = (settle / 5).clamp(Duration::from_millis(5), Duration::from_millis(100));
    let start = Instant::now();
    let mut since: Option<Instant> = None;
    loop {
        let focused = surroundings.focused().await.ok().flatten();
        if focused.is_some_and(|w| w.identifier == held.identifier) {
            if since.get_or_insert_with(Instant::now).elapsed() >= settle {
                return Ok(());
            }
        } else {
            since = None;
            if start.elapsed() >= wait {
                return Err("a different window has focus");
            }
        }
        tokio::time::sleep(poll).await;
    }
}

/// Whether the focused window is the one `held` was made against right now.
pub(crate) async fn has_focus(held: &Seen, surroundings: &dyn Surroundings) -> bool {
    surroundings
        .focused()
        .await
        .ok()
        .flatten()
        .is_some_and(|w| w.identifier == held.identifier)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn each_call_is_checked_against_what_it_acts_on() {
        for (tool, args, expected) in [
            ("run_in_terminal", json!({"command": "ls"}), Kind::Terminal),
            ("clipboard_get", json!({}), Kind::Clipboard),
            (
                "click",
                json!({"x": 1, "y": 2}),
                Kind::Focused { pointer: true },
            ),
            (
                "type_text",
                json!({"text": "a", "window_id": null}),
                Kind::Focused { pointer: false },
            ),
            (
                "type_text",
                json!({"text": "a", "window_id": 3}),
                Kind::Named,
            ),
            (
                "press_key",
                json!({"key": "a", "tty": "pts/1"}),
                Kind::Named,
            ),
            (
                "dictate",
                json!({"text": "a"}),
                Kind::Focused { pointer: false },
            ),
            ("activate_window", json!({"window_id": 3}), Kind::Named),
            ("move_window", json!({"app_id": "editor"}), Kind::Named),
            ("resize_window", json!({"title": "Notes"}), Kind::Named),
            (
                "example_tool",
                json!({"title": "x"}),
                Kind::Focused { pointer: false },
            ),
        ] {
            assert_eq!(kind(tool, &args), expected, "{tool} {args}");
        }
    }

    #[test]
    fn a_named_window_is_found_by_any_of_the_ways_of_naming_it() {
        let listed = json!({"windows": [
            {"window_id": 1, "pid": 10, "app_id": "org.example.Editor", "title": "Notes",
             "bounds": {"x": 0}},
            {"window_id": 2, "pid": 11, "app_id": "org.example.Viewer", "title": "Photos",
             "bounds": {"x": 5}},
        ]})
        .to_string();
        let ids = |args: Value| -> Vec<Value> {
            named(&listed, &args, false)
                .unwrap()
                .into_iter()
                .map(|w| w.window_id)
                .collect()
        };
        assert_eq!(ids(json!({"window_id": 2})), [json!(2)]);
        assert_eq!(ids(json!({"window_id": "2"})), [json!(2)]);
        assert_eq!(ids(json!({"app_id": "editor"})), [json!(1)]);
        assert_eq!(ids(json!({"title": "phot"})), [json!(2)]);
        assert_eq!(ids(json!({"pid": 10})), [json!(1)]);
        assert!(ids(json!({"window_id": 9})).is_empty());
        assert!(named("tool error: no", &json!({"pid": 1}), false).is_none());
        // Place and size count only for a call that points.
        let args = json!({"window_id": 1});
        assert_eq!(named(&listed, &args, false).unwrap()[0].bounds, Value::Null);
        assert_eq!(
            named(&listed, &args, true).unwrap()[0].bounds,
            json!({"x": 0})
        );
    }

    #[test]
    fn a_change_is_named_without_naming_anything_on_screen() {
        let seen = |identifier: &str, title: &str, x: i32| {
            Target::Focused(Seen {
                identifier: identifier.into(),
                app_id: "org.example.Editor".into(),
                title: title.into(),
                placement: vec![(1, x, 0, 100, 100)],
            })
        };
        let held = seen("a", "Notes", 0);
        assert_eq!(changed(&held, &held.clone()), None);
        assert_eq!(
            changed(&held, &seen("b", "Notes", 0)),
            Some("a different window has focus")
        );
        assert_eq!(
            changed(&held, &seen("a", "Other", 0)),
            Some("the window's title changed")
        );
        assert_eq!(
            changed(&held, &seen("a", "Notes", 9)),
            Some("the window moved or changed size")
        );
    }
}
