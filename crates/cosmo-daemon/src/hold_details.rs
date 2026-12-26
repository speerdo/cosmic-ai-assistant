//! What a held call will do, spelled out for the user who is asked to approve
//! it (CAA-18).
//!
//! Built from the parked arguments, the ones that will run, and from nothing
//! the model says about them. The result is one line: the verb, every argument
//! the verb doesn't already show, then the command or text, which runs to the
//! end so nothing written in it can pass for another argument. Anything that
//! could disguise the line is made visible.
//!
//! It is for the screen only: never logged, spoken or added to the history.

use cosmo_ipc::HoldDetails;
use serde_json::Value;

/// Spell out what `tool` would do with `args`.
pub(crate) fn describe(tool: &str, args: &Value) -> HoldDetails {
    // The verb, and the argument that is the command or text itself.
    let (verb, main): (&str, Option<&str>) = match tool {
        "run_in_terminal" => ("Run in the terminal", Some("command")),
        "type_text" | "dictate" => ("Type", Some("text")),
        "press_key" => ("Press", Some("key")),
        "click" => ("Click", None),
        "drag" => ("Drag", None),
        "scroll" => ("Scroll", None),
        "set_value" => ("Set a value", Some("value")),
        "perform_action" => ("Perform an action", Some("action")),
        // Its result goes to the model, like any confirmed call's.
        "clipboard_get" => (
            "Read the clipboard and send what's in it to the AI provider",
            None,
        ),
        _ => (tool, None),
    };
    let mut line = visible(verb);
    let fields = args.as_object();
    let main = main.and_then(|key| Some((key, fields?.get(key)?.as_str()?)));
    let mut others: Vec<(&String, &Value)> = fields
        .into_iter()
        .flatten()
        .filter(|(key, _)| main.is_none_or(|(main, _)| main != key.as_str()))
        .collect();
    // By name: the map's own order depends on what else is in the build.
    others.sort_by_key(|(key, _)| *key);
    let others: Vec<String> = others
        .into_iter()
        // Values are JSON, and so is any name but a plain one, so neither can
        // pass for the next argument.
        .map(|(key, value)| visible(&format!("{}: {value}", name(key))))
        .collect();
    if !others.is_empty() {
        line.push_str(&format!(" ({})", others.join(", ")));
    }
    match main {
        Some((_, text)) => {
            line.push_str(": ");
            line.push_str(&visible(text));
        }
        // Not an object, so not arguments any tool takes: show it as it is.
        None if fields.is_none() && !args.is_null() => {
            line.push_str(": ");
            line.push_str(&visible(&args.to_string()));
        }
        None => {}
    }
    HoldDetails(line)
}

/// An argument's name as the line shows it: as it is if it can't be mistaken
/// for anything else, in JSON quotes otherwise.
fn name(key: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    if !key.is_empty() && key.chars().all(plain) {
        key.to_owned()
    } else {
        Value::from(key).to_string()
    }
}

/// The fewest spaces in a row that are counted rather than shown.
const SPACE_RUN: usize = 4;

/// `text` with everything that could disguise it written out in `⟨…⟩`: line
/// breaks, control characters (so terminal escape codes), characters that
/// reverse text direction, others that take no visible space, and runs of
/// spaces long enough to push what follows out of sight.
pub(crate) fn visible(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            ' ' => {
                let mut run = 1;
                while chars.next_if_eq(&' ').is_some() {
                    run += 1;
                }
                if run < SPACE_RUN {
                    out.extend(std::iter::repeat_n(' ', run));
                } else {
                    out.push_str(&format!("⟨{run} spaces⟩"));
                }
            }
            '\n' => out.push_str("⟨newline⟩"),
            '\r' => out.push_str("⟨return⟩"),
            '\t' => out.push_str("⟨tab⟩"),
            '\u{1b}' => out.push_str("⟨esc⟩"),
            c if hides(c) => out.push_str(&format!("⟨U+{:04X}⟩", u32::from(c))),
            c => out.push(c),
        }
    }
    out
}

/// Whether `c` could make a line read as something it isn't.
fn hides(c: char) -> bool {
    match c {
        // The brackets the escapes are written in, so they can't be faked.
        '⟨' | '⟩' => true,
        // Drawn as nothing, though their category says otherwise. U+FE0F is
        // left alone: it's how most emoji are written.
        '\u{34f}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}' | '\u{2800}' | '\u{3164}'
        | '\u{ffa0}' => true,
        '\u{180b}'..='\u{180f}' | '\u{fe00}'..='\u{fe0e}' | '\u{e0100}'..='\u{e01ef}' => true,
        // `escape_debug` writes these three with a backslash to suit Rust.
        '\\' | '\'' | '"' => false,
        // It also writes out what isn't printable: control and format
        // characters (which include the direction ones), unusual spaces and
        // unassigned code points. After an "a", a mark that draws on the
        // character before it is left as it is, as many scripts need.
        c => format!("a{c}").escape_debug().count() > 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn said(tool: &str, args: Value) -> String {
        describe(tool, &args).0
    }

    #[test]
    fn each_kind_of_call_shows_what_it_will_do() {
        for (tool, args, line) in [
            (
                "run_in_terminal",
                json!({"command": "rm build.log"}),
                "Run in the terminal: rm build.log",
            ),
            (
                "type_text",
                json!({"text": "hello", "window_id": 7}),
                "Type (window_id: 7): hello",
            ),
            (
                "press_key",
                json!({"key": "Ctrl+W", "app_id": "org.example.Editor"}),
                "Press (app_id: \"org.example.Editor\"): Ctrl+W",
            ),
            (
                "click",
                json!({"x": 10, "y": 20, "window_id": 7}),
                "Click (window_id: 7, x: 10, y: 20)",
            ),
            (
                "set_value",
                json!({"element_index": 4, "value": "42"}),
                "Set a value (element_index: 4): 42",
            ),
            (
                "clipboard_get",
                json!({}),
                "Read the clipboard and send what's in it to the AI provider",
            ),
            (
                "example_tool",
                json!({"paths": ["a", "b"], "force": true}),
                "example_tool (force: true, paths: [\"a\",\"b\"])",
            ),
            ("example_tool", json!(null), "example_tool"),
            ("example_tool", json!(["a"]), "example_tool: [\"a\"]"),
        ] {
            assert_eq!(said(tool, args), line);
        }
    }

    #[test]
    fn a_long_command_is_kept_whole() {
        let command = format!("echo {} && rm notes.txt", "a".repeat(5000));
        let line = said("run_in_terminal", json!({"command": command}));
        assert_eq!(line, format!("Run in the terminal: {command}"));
    }

    #[test]
    fn line_breaks_and_tabs_are_written_out() {
        assert_eq!(
            said(
                "run_in_terminal",
                json!({"command": "echo safe\nrm notes.txt\r\n\tdone"})
            ),
            "Run in the terminal: echo safe⟨newline⟩rm notes.txt⟨return⟩⟨newline⟩⟨tab⟩done"
        );
    }

    #[test]
    fn terminal_escape_codes_are_written_out() {
        assert_eq!(
            said(
                "run_in_terminal",
                json!({"command": "rm notes.txt \u{1b}[2K\u{1b}[1Gls\u{7}\u{8}\u{9b}"})
            ),
            "Run in the terminal: rm notes.txt ⟨esc⟩[2K⟨esc⟩[1Gls⟨U+0007⟩⟨U+0008⟩⟨U+009B⟩"
        );
    }

    #[test]
    fn direction_reversing_and_blank_characters_are_written_out() {
        for c in [
            '\u{61c}',
            '\u{200e}',
            '\u{200f}',
            '\u{202a}',
            '\u{202b}',
            '\u{202c}',
            '\u{202d}',
            '\u{202e}',
            '\u{2066}',
            '\u{2067}',
            '\u{2068}',
            '\u{2069}', // direction
            '\u{ad}',
            '\u{a0}',
            '\u{200b}',
            '\u{2028}',
            '\u{2029}',
            '\u{3000}',
            '\u{feff}',
            '\u{e0041}',
            '\u{e0100}',
            '\u{3164}',
            '\u{2800}',
            '\u{34f}', // nothing to see
        ] {
            let line = said("type_text", json!({"text": format!("a{c}b")}));
            assert_eq!(line, format!("Type: a⟨U+{:04X}⟩b", u32::from(c)));
        }
    }

    /// Quotes and backslashes are what commands are made of, and ordinary
    /// text in any script reads as itself.
    #[test]
    fn ordinary_text_is_left_alone() {
        let command = r#"find . -name '*.log' -exec rm {} \; && echo "café, 東京, שלום, हिन्दी ❤️""#;
        assert_eq!(visible(command), command);
        assert_eq!(visible("<b>not markup</b>"), "<b>not markup</b>");
    }

    /// Padding with spaces would push the rest of a command off the card or
    /// out of a notification.
    #[test]
    fn long_runs_of_spaces_are_counted() {
        assert_eq!(visible("a   b"), "a   b");
        assert_eq!(visible("a    b"), "a⟨4 spaces⟩b");
        let command = format!("echo safe;{}rm notes.txt{}", " ".repeat(200), " ".repeat(5));
        assert_eq!(
            said("run_in_terminal", json!({"command": command})),
            "Run in the terminal: echo safe;⟨200 spaces⟩rm notes.txt⟨5 spaces⟩"
        );
        // In another argument, and in the tool's name.
        assert_eq!(
            said("odd      tool", json!({"name": "OK      x"})),
            r#"odd⟨6 spaces⟩tool (name: "OK⟨6 spaces⟩x")"#
        );
    }

    #[test]
    fn an_argument_name_cannot_fake_a_second_argument() {
        for (name, shown) in [
            ("x: 1, y", r#""x: 1, y""#),
            ("a): ls #", r#""a): ls #""#),
            (r#"a": 1, "b"#, r#""a\": 1, \"b""#),
            ("", r#""""#),
            ("é", r#""é""#),
            ("Window-id_2", "Window-id_2"),
        ] {
            let mut args = serde_json::Map::new();
            args.insert(name.into(), json!(2));
            assert_eq!(
                said("click", Value::Object(args)),
                format!("Click ({shown}: 2)")
            );
        }
    }

    /// Nothing written in an argument can pass for an escape or for another
    /// argument.
    #[test]
    fn an_argument_cannot_fake_the_layout() {
        assert_eq!(visible("⟨newline⟩"), "⟨U+27E8⟩newline⟨U+27E9⟩");
        assert_eq!(
            said("click", json!({"name": "OK\", x: 1"})),
            r#"Click (name: "OK\", x: 1")"#
        );
        // The tool's name is the model's too.
        assert_eq!(said("odd\u{202e}tool", json!({})), "odd⟨U+202E⟩tool");
    }
}
