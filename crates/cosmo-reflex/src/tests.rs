//! The matcher against the user's own commands (phase-3 bench,
//! `scripts/bench-commands.txt`) and what the models actually heard.

use crate::apps::test_index;
use crate::{Intent, Matcher, MediaCommand, THRESHOLD};

fn matcher() -> Matcher {
    Matcher::new(test_index())
}

/// The intent, if matched at or above the threshold.
fn acted(text: &str) -> Option<Intent> {
    matcher()
        .match_text(text)
        .filter(|m| m.confidence >= THRESHOLD)
        .map(|m| m.intent)
}

fn app(text: &str) -> Option<(bool, String)> {
    match acted(text)? {
        Intent::Launch(a) => Some((true, a.name)),
        Intent::Focus(a) => Some((false, a.name)),
        other => panic!("`{text}` → {other:?}, expected an app verb"),
    }
}

#[test]
fn the_reflex_lines_of_the_users_command_list() {
    assert_eq!(app("Open Firefox"), Some((true, "Firefox".into())));
    assert_eq!(app("Launch Spotify"), Some((true, "Spotify".into())));
    assert_eq!(app("Open Thunderbird"), Some((true, "Thunderbird".into())));
    assert_eq!(app("Start VSCodium"), Some((true, "VSCodium".into())));
    assert_eq!(app("Open KeePassXC"), Some((true, "KeePassXC".into())));
    assert_eq!(app("Launch LibreWolf"), Some((true, "LibreWolf".into())));
    assert_eq!(app("Open DBeaver"), Some((true, "DBeaver CE".into())));
    assert_eq!(
        app("Open the COSMIC terminal"),
        Some((true, "COSMIC Terminal".into()))
    );
    assert_eq!(app("Focus Discord"), Some((false, "Discord".into())));
    for said in [
        "Open up a new terminal",
        "Open a new terminal",
        "Open up the terminal",
    ] {
        assert_eq!(app(said), Some((true, "COSMIC Terminal".into())), "{said}");
    }

    assert_eq!(acted("Pause"), Some(Intent::Media(MediaCommand::Pause)));
    assert_eq!(acted("Next track"), Some(Intent::Media(MediaCommand::Next)));
    assert_eq!(
        acted("Previous song"),
        Some(Intent::Media(MediaCommand::Previous))
    );
    assert_eq!(acted("Maximize this window"), Some(Intent::Maximize));
    assert_eq!(
        acted("Switch to workspace two"),
        Some(Intent::SwitchWorkspace(2))
    );
    assert_eq!(
        acted("Move this window to workspace three"),
        Some(Intent::MoveToWorkspace(3))
    );
}

/// What the eight model pairings actually wrote for those lines (findings
/// §6e): formatting, split words, homophones.
#[test]
fn what_the_models_heard_still_matches() {
    assert_eq!(app("Open Thunder Bird"), Some((true, "Thunderbird".into())));
    assert_eq!(app("Start VS Codium"), Some((true, "VSCodium".into())));
    assert_eq!(app("start vs codium"), Some((true, "VSCodium".into())));
    assert_eq!(app("Open D Beaver"), Some((true, "DBeaver CE".into())));
    assert_eq!(app("Launch Libra Wolf"), Some((true, "LibreWolf".into())));
    assert_eq!(app("open key pass x c"), Some((true, "KeePassXC".into())));
    assert_eq!(
        acted("Switch to Work Space Two."),
        Some(Intent::SwitchWorkspace(2))
    );
    assert_eq!(
        acted("Move this window to Work Space Three."),
        Some(Intent::MoveToWorkspace(3))
    );
    assert_eq!(
        acted("move this window to work space three"),
        Some(Intent::MoveToWorkspace(3))
    );
}

/// Where reflex must *not* act: the line goes to reasoning instead.
#[test]
fn everything_else_escalates() {
    for text in [
        // The user's non-reflex lines: not safe verbs, or not verbs at all.
        "Close this window",
        "Open Blender and move it to workspace four",
        "Restart PipeWire, then play something on Spotify",
        "Find the PDF I downloaded yesterday and open it in the document viewer",
        "Remind me in twenty minutes to check the build",
        "Take a screenshot of this window and save it to my desktop",
        // Confirmations are the gate's, never reflex's.
        "Yes",
        "Cancel",
        // Hallucinated hotwords (findings §6e): not a clean app verb.
        "Zoom Zoom.",
        "Claude LibreWolf.",
        // Open *what*? Nothing named.
        "Open",
        "Open the",
        // Unknown app.
        "Open Photoshop",
        // "stop" alone is too many things.
        "Stop",
    ] {
        assert_eq!(acted(text), None, "`{text}` must escalate");
    }
}

#[test]
fn filler_and_politeness_are_ignored() {
    assert_eq!(
        app("Could you open Firefox for me please"),
        Some((true, "Firefox".into()))
    );
    assert_eq!(
        app("Hey cosmo, launch Spotify."),
        Some((true, "Spotify".into()))
    );
    assert_eq!(
        acted("pause the music"),
        Some(Intent::Media(MediaCommand::Pause))
    );
    assert_eq!(
        acted("Skip this song"),
        Some(Intent::Media(MediaCommand::Next))
    );
}

#[test]
fn a_misheard_workspace_number_is_read_as_the_number() {
    // "Open Blender and move it to work space for" is not reflex (two
    // verbs), but the number reading itself is right.
    assert_eq!(
        acted("go to workspace for"),
        Some(Intent::SwitchWorkspace(4))
    );
    assert_eq!(
        acted("move it to workspace to"),
        Some(Intent::MoveToWorkspace(2))
    );
    assert_eq!(acted("switch to workspace"), None, "no number, no move");
}

/// Ways people ask for the music back (the user's report, 2026-10-05:
/// pausing worked, playing again didn't).
#[test]
fn every_way_of_asking_for_the_music_back() {
    let play = Some(Intent::Media(MediaCommand::Play));
    for said in [
        "play",
        "play the music",
        "play some music",
        "play my music",
        "play music again",
        "play it again",
        "play Spotify",
        "resume",
        "resume the music",
        "resume playing",
        "unpause",
        "unpause the music",
        "continue playing",
        "keep playing",
        "start the music",
        "start playing",
        "turn the music back on",
        "turn on the music",
        "turn it back on",
        "Cosmo, play the music please.",
    ] {
        assert_eq!(acted(said), play, "{said:?}");
    }
    assert_eq!(
        acted("turn the music off"),
        Some(Intent::Media(MediaCommand::Pause))
    );
    assert_eq!(
        acted("pause Spotify"),
        Some(Intent::Media(MediaCommand::Pause))
    );
    // "Start Spotify" still launches it.
    assert_eq!(app("Start Spotify"), Some((true, "Spotify".into())));
}

#[test]
fn volume_verbs() {
    use crate::VolumeCommand::*;
    let said = |t: &str| match acted(t) {
        Some(Intent::Volume(c)) => Some(c),
        _ => None,
    };
    for (t, c) in [
        ("Volume up", Up(10)),
        ("Turn the volume up.", Up(10)),
        ("Turn it up", Up(10)),
        ("Turn it up a bit", Up(5)),
        ("Turn up the volume", Up(10)),
        ("Louder", Up(10)),
        ("Make it quieter", Down(10)),
        ("Turn the volume down by 15 percent", Down(15)),
        ("Turn the volume up 5%", Up(5)),
        ("Lower the volume", Down(10)),
        ("Increase the volume by twenty", Up(20)),
        ("Set the volume to forty percent", Set(40)),
        ("Set volume to 70", Set(70)),
        ("Mute", Mute),
        ("Mute the sound", Mute),
        ("Unmute", Unmute),
        ("Turn the sound back on", Unmute),
    ] {
        assert_eq!(said(t), Some(c), "{t}");
    }
}

/// What isn't a volume command stays out of the fast path.
#[test]
fn volume_lookalikes_escalate() {
    for t in [
        "Set the volume to a hundred and fifty",
        "Turn the volume up and play some jazz",
        "What's the volume of a sphere",
        "Turn it up to eleven",
        "Set the volume to loud",
    ] {
        assert!(
            !matches!(acted(t), Some(Intent::Volume(_))),
            "`{t}` is not a volume command"
        );
    }
}

#[test]
fn the_clock_questions() {
    use crate::Ask::*;
    let asked = |t: &str| match acted(t) {
        Some(Intent::Ask(a)) => Some(a),
        _ => None,
    };
    for (t, a) in [
        ("What time is it?", Time),
        ("What time is it now", Time),
        ("What's the time", Time),
        ("Tell me the time", Time),
        ("What's the date today", Date),
        ("What day is it", Date),
        ("What's today's date", Date),
    ] {
        assert_eq!(asked(t), Some(a), "{t}");
    }
    for t in [
        "What time is it in Tokyo",
        "What time does the store close",
        "What day is Christmas this year",
        "Set a timer for ten minutes",
    ] {
        assert_eq!(asked(t), None, "`{t}` isn't a clock question");
    }
}

#[test]
fn launching_in_a_new_workspace() {
    for said in [
        "Open Firefox in a new workspace",
        "open up Firefox on a new workspace",
        "Launch Firefox in a new desktop",
    ] {
        match acted(said) {
            Some(Intent::LaunchOnNewWorkspace(a)) => assert_eq!(a.name, "Firefox", "{said}"),
            other => panic!("`{said}` → {other:?}"),
        }
    }
}

#[test]
fn stop_is_the_whole_utterance_or_nothing() {
    for said in [
        "Stop.",
        "stop stop",
        "Cancel",
        "Cancel that",
        "Hey Cosmo, stop",
        "Please cancel it",
        "OK, stop talking",
        "Cancel everything",
    ] {
        assert!(crate::is_stop(said), "{said}");
    }
    for said in [
        "",
        "please",
        "stop the music",
        "stop playing",
        "don't stop",
        "cancel my subscription",
        "stop the timer and open Firefox",
        "non-stop",
        "confirm",
    ] {
        assert!(!crate::is_stop(said), "{said}");
    }
}
