//! Keeping the conversation history valid, and truthful, when a task ends
//! before the model's answer (`docs/task-control.md`).
//!
//! The history is OpenAI-shaped whatever the wire (see [`crate::anthropic`]).
//! Its one hard rule: every `tool_call` id in an assistant message has a
//! `role: "tool"` result after it, or the provider rejects the conversation
//! on this turn and every later one.

use serde_json::{Value, json};

use crate::tool_result;

/// Why a task ended early.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interruption {
    /// The user said or ran Stop.
    Stopped,
    /// The user gave a new instruction.
    Replaced,
    /// The task deadline passed.
    TooLong,
}

impl Interruption {
    /// The assistant line that closes the cut task in the history.
    fn note(self) -> &'static str {
        match self {
            Self::Stopped => "(The user stopped me before I finished this.)",
            Self::Replaced => "(The user gave a new instruction before I finished this.)",
            Self::TooLong => "(I ran out of time and stopped before finishing this.)",
        }
    }
}

const UNKNOWN: &str = "INTERRUPTED: outcome unknown. The task was cut off while this call \
                       was running; it may or may not have taken effect.";
const NOT_RUN: &str = "NOT RUN: the task ended before this call started.";

/// The result a held call gets while it waits.
pub(crate) fn held(token: &str) -> String {
    format!("HELD: parked for local confirmation (token {token}). It has not run.")
}

/// What a held call's result reads once the user has confirmed it and until
/// it ends, so a turn taken meanwhile doesn't run it again.
pub fn confirmed_running(token: &str) -> String {
    format!(
        "The user said yes: running now (token {token}). Its outcome isn't known yet: don't \
         run it again."
    )
}

/// Rewrite the result of the held call `token` ("HELD", or confirmed and
/// running) once that changes, so a later turn isn't told something stale.
/// False if the history doesn't have it.
pub fn settle_held(history: &mut [Value], token: &str, result: &str) -> bool {
    let (waiting, running) = (held(token), confirmed_running(token));
    let entry = history.iter_mut().rev().find(|m| {
        m["role"] == "tool"
            && (m["content"] == waiting.as_str() || m["content"] == running.as_str())
    });
    match entry {
        Some(m) => {
            m["content"] = json!(result);
            true
        }
        None => false,
    }
}

/// Give every unanswered tool call a result. `running` says the first of them
/// had started, so its outcome is unknown; the others never ran.
pub fn answer_calls(history: &mut Vec<Value>, running: bool) {
    let Some(at) = history.iter().rposition(|m| {
        m["role"] == "assistant" && m["tool_calls"].as_array().is_some_and(|c| !c.is_empty())
    }) else {
        return;
    };
    // Results are recorded in call order, straight after the assistant
    // message. Count them rather than match ids, which a provider may repeat
    // or leave empty.
    let answered = results_of(history, at).count();
    let missing: Vec<String> = history[at]["tool_calls"]
        .as_array()
        .into_iter()
        .flatten()
        .skip(answered)
        .map(|call| call["id"].as_str().unwrap_or("").to_owned())
        .collect();
    let end = at + 1 + answered;
    let results = missing
        .iter()
        .enumerate()
        .map(|(i, id)| tool_result(id, if i == 0 && running { UNKNOWN } else { NOT_RUN }));
    history.splice(end..end, results);
}

/// The tool results that directly follow the message at `at`.
fn results_of(history: &[Value], at: usize) -> impl Iterator<Item = &Value> {
    history[at + 1..].iter().take_while(|m| m["role"] == "tool")
}

/// Close a task that was cut off. `before` is the history's length before the
/// turn began: if a new request never got as far as recording the user's
/// message, it is recorded here. A task carrying on after a held call has no
/// new message.
pub fn close_interrupted(
    history: &mut Vec<Value>,
    before: usize,
    user_text: Option<&str>,
    why: Interruption,
    running: bool,
) {
    if let Some(user_text) = user_text
        && history.len() <= before
    {
        history.push(json!({"role": "user", "content": user_text}));
    }
    answer_calls(history, running);
    history.push(json!({"role": "assistant", "content": why.note()}));
}

/// What the task that began at `before` got done, for the user: the tools
/// that finished, and those that didn't (cut off, not started, refused or
/// failed). Tool names only: results can hold anything.
pub fn progress(history: &[Value], before: usize) -> (Vec<String>, Vec<String>) {
    let task = history.get(before..).unwrap_or_default();
    let mut done = Vec::new();
    let mut not_done = Vec::new();
    for (at, message) in task.iter().enumerate() {
        let Some(calls) = message["tool_calls"].as_array() else {
            continue;
        };
        // Each response's calls against its own results, by position: ids
        // may repeat between rounds, or be empty.
        let mut results = results_of(task, at);
        for call in calls {
            let name = call["function"]["name"].as_str().unwrap_or("a tool");
            let result = results
                .next()
                .and_then(|m| m["content"].as_str())
                .unwrap_or(NOT_RUN);
            let finished = ![
                "INTERRUPTED",
                "NOT RUN",
                "DENIED",
                "HELD",
                "ERROR",
                "tool error",
            ]
            .iter()
            .any(|p| result.starts_with(p));
            let list = if finished { &mut done } else { &mut not_done };
            list.push(name.to_owned());
        }
    }
    (done, not_done)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn calls(ids: &[&str]) -> Value {
        json!({"role": "assistant", "content": "", "tool_calls": ids.iter().map(|id| json!({
            "id": id, "type": "function",
            "function": {"name": format!("tool_{id}"), "arguments": "{}"},
        })).collect::<Vec<_>>()})
    }

    /// Every call id has exactly one result.
    fn assert_answered(history: &[Value]) {
        for call in history
            .iter()
            .filter_map(|m| m["tool_calls"].as_array())
            .flatten()
        {
            let n = history
                .iter()
                .filter(|m| m["role"] == "tool" && m["tool_call_id"] == call["id"])
                .count();
            assert_eq!(n, 1, "{call} in {history:?}");
        }
    }

    #[test]
    fn a_cut_task_keeps_what_finished_and_marks_the_rest() {
        let mut h = vec![
            json!({"role": "user", "content": "do three things"}),
            calls(&["a", "b", "c"]),
            tool_result("a", "done"),
        ];
        close_interrupted(
            &mut h,
            0,
            Some("do three things"),
            Interruption::Stopped,
            true,
        );
        assert_answered(&h);
        assert_eq!(h[2]["content"], "done");
        assert_eq!(h[3]["content"], UNKNOWN);
        assert_eq!(h[4]["content"], NOT_RUN);
        assert_eq!(h[5]["role"], "assistant");
        assert_eq!(h.len(), 6, "the user's message isn't repeated");
        assert_eq!(
            progress(&h, 0),
            (
                vec!["tool_a".to_owned()],
                vec!["tool_b".to_owned(), "tool_c".to_owned()]
            )
        );
    }

    #[test]
    fn repeated_or_empty_ids_are_matched_by_position() {
        for id in ["a", ""] {
            let mut h = vec![
                json!({"role": "user", "content": "go"}),
                calls(&[id]),
                tool_result(id, "done"),
                calls(&[id, id, id]),
                tool_result(id, "ERROR: no"),
            ];
            close_interrupted(&mut h, 0, Some("go"), Interruption::Stopped, true);
            let results: Vec<&str> = h[4..7]
                .iter()
                .filter_map(|m| m["content"].as_str())
                .collect();
            assert_eq!(results, ["ERROR: no", UNKNOWN, NOT_RUN], "{h:?}");
            let (done, not_done) = progress(&h, 0);
            assert_eq!((done.len(), not_done.len()), (1, 3), "{h:?}");
        }
    }

    #[test]
    fn nothing_started_means_nothing_unknown() {
        let mut h = vec![json!({"role": "user", "content": "go"}), calls(&["a"])];
        close_interrupted(&mut h, 0, Some("go"), Interruption::Replaced, false);
        assert_answered(&h);
        assert_eq!(h[2]["content"], NOT_RUN);
    }

    #[test]
    fn a_task_cut_before_it_began_still_records_the_request() {
        let mut h = vec![json!({"role": "assistant", "content": "earlier"})];
        close_interrupted(&mut h, 1, Some("open files"), Interruption::Stopped, false);
        assert_eq!(h[1]["content"], "open files");
        assert_eq!(h[2]["content"], Interruption::Stopped.note());
    }

    #[test]
    fn a_settled_hold_no_longer_reads_as_waiting() {
        let mut h = vec![calls(&["a"]), tool_result("a", &held("1234abcd"))];
        assert!(!settle_held(&mut h, "ffffffff", "x"), "another token");
        let running = confirmed_running("1234abcd");
        assert!(settle_held(&mut h, "1234abcd", &running));
        assert_eq!(h[1]["content"], running.as_str());
        assert!(settle_held(&mut h, "1234abcd", "NOT RUN: cancelled."));
        assert_eq!(h[1]["content"], "NOT RUN: cancelled.");
    }

    /// Anthropic's wire takes the repaired history too: each `tool_use` has
    /// its `tool_result`, and the roles alternate.
    #[test]
    fn a_repaired_history_translates_to_alternating_messages() {
        let mut h = vec![json!({"role": "user", "content": "go"}), calls(&["a", "b"])];
        close_interrupted(&mut h, 0, Some("go"), Interruption::Stopped, true);
        h.push(json!({"role": "user", "content": "something else"}));
        let body = crate::anthropic::request("m", "s", &h, &[], false);
        let messages = body["messages"].as_array().unwrap();
        let roles: Vec<&str> = messages.iter().filter_map(|m| m["role"].as_str()).collect();
        assert_eq!(roles, ["user", "assistant", "user", "assistant", "user"]);
        let ids = |m: &Value, key: &str| -> Vec<String> {
            m["content"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|b| b[key].as_str().map(str::to_owned))
                .collect()
        };
        assert_eq!(ids(&messages[1], "id"), ["a", "b"]);
        assert_eq!(ids(&messages[2], "tool_use_id"), ["a", "b"]);
    }
}
