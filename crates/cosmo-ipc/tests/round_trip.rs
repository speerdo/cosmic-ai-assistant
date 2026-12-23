//! Every message on the wire must survive `serialize → deserialize`.
//!
//! This suite exists because `Response::Confirm` did not. It was a newtype
//! variant wrapping `ConfirmOutcome`, and both enums are internally tagged on
//! `type`, so serde wrote two `type` keys into one map and the client failed
//! with ``duplicate field `type` ``. The daemon had already executed the
//! confirmed action by then — the reply, not the work, was lost, which is the
//! most confusing shape a protocol bug can take.
//!
//! Serialising alone would not have caught it: the bug is on the way back.
//! Assert the round trip, over every variant, or this recurs the next time a
//! nested enum is added.

use cosmo_ipc::*;

fn round_trip_response(response: Response) {
    let json = serde_json::to_string(&response).expect("serialize");
    let back: Response = serde_json::from_str(&json)
        .unwrap_or_else(|e| panic!("{response:?} does not round-trip: {e}\n  wire: {json}"));
    assert_eq!(
        serde_json::to_string(&back).unwrap(),
        json,
        "round trip changed the message"
    );
}

fn hold() -> PendingHold {
    PendingHold {
        token: "38e1b3fb".into(),
        action: "run_in_terminal".into(),
        parked_at_ms: 1_789_133_093_220,
    }
}

#[test]
fn every_response_variant_round_trips() {
    for response in [
        Response::Stopped {
            task: true,
            holds: 2,
        },
        Response::Said {
            result: TurnResult::Stopped {
                task: false,
                holds: 0,
            },
        },
        Response::Status(StatusInfo {
            state: State::Waiting,
            paused: false,
            version: "0.1.0".into(),
            commit: Some("0123456789abcdef0123456789abcdef01234567".into()),
            last_ai_failure: Some("Try again later.".into()),
            pending_holds: vec![hold()],
        }),
        // A build without git reports no commit.
        Response::Status(StatusInfo {
            state: State::Idle,
            paused: false,
            version: "0.1.0".into(),
            commit: None,
            last_ai_failure: None,
            pending_holds: vec![],
        }),
        Response::Doctor(DoctorReport {
            checks: vec![DoctorCheck {
                name: "lock policy".into(),
                ok: true,
                warn: true,
                detail: "no lock-state source on COSMIC".into(),
            }],
        }),
        Response::Said {
            result: TurnResult::Completed {
                reply: "done".into(),
                held: vec![hold()],
            },
        },
        Response::Said {
            result: TurnResult::ConfirmedLocally {
                token: "38e1b3fb".into(),
                summary: "ok".into(),
                continues: false,
            },
        },
        Response::Said {
            result: TurnResult::ConfirmIgnored,
        },
        Response::Said {
            result: TurnResult::Reflexed {
                action: "launch Firefox".into(),
                summary: "started Firefox".into(),
            },
        },
        Response::Said {
            result: TurnResult::ConfirmNeedsKey,
        },
        Response::Said {
            result: TurnResult::Failed {
                reason: "no key stored".into(),
            },
        },
        // The variant that regressed: a tagged enum inside a tagged enum.
        Response::Confirm {
            outcome: ConfirmOutcome::Executed {
                token: "38e1b3fb".into(),
                summary: "installed".into(),
                continues: true,
            },
        },
        Response::Confirm {
            outcome: ConfirmOutcome::Unknown,
        },
        Response::Confirm {
            outcome: ConfirmOutcome::AlreadyGone {
                reason: "rejected".into(),
            },
        },
        Response::Cancelled {
            ok: true,
            reason: None,
        },
        Response::Cancelled {
            ok: false,
            reason: Some("no pending hold with that token".into()),
        },
        Response::Toggled { paused: true },
        Response::Listening { active: true },
        Response::Voices {
            provider: "kokoro".into(),
            active: Some("af_heart".into()),
            voices: vec![
                VoiceInfo {
                    id: "bm_george".into(),
                    label: "George".into(),
                    accent: "en-GB".into(),
                    gender: Some("male".into()),
                },
                VoiceInfo {
                    id: "alloy".into(),
                    label: "alloy".into(),
                    accent: "en-US".into(),
                    gender: None,
                },
            ],
        },
        Response::VoicePreviewed {
            provider: "kokoro".into(),
            voice: "bm_george".into(),
        },
        Response::VoiceSet {
            provider: "kokoro".into(),
            voice: "bm_george".into(),
            persisted_to: "/home/u/.config/cosmo/config.ron".into(),
        },
        Response::Error {
            message: "bad request".into(),
        },
    ] {
        round_trip_response(response);
    }
}

#[test]
fn every_command_round_trips() {
    for cmd in [
        Command::Status,
        Command::Doctor,
        Command::KeyChanged {
            provider: "openai".into(),
        },
        Command::Say {
            text: "run htop".into(),
        },
        Command::Confirm {
            token: "38e1b3fb".into(),
        },
        Command::Cancel {
            token: "38e1b3fb".into(),
        },
        Command::Stop,
        Command::Toggle,
        Command::Listen,
        Command::VoiceList { provider: None },
        Command::VoiceList {
            provider: Some("openai".into()),
        },
        Command::VoicePreview {
            provider: None,
            voice: "bm_george".into(),
        },
        Command::VoiceSet {
            provider: Some("kokoro".into()),
            voice: "bm_george".into(),
        },
    ] {
        let json = serde_json::to_string(&cmd).expect("serialize");
        let back: Command = serde_json::from_str(&json)
            .unwrap_or_else(|e| panic!("{cmd:?} does not round-trip: {e}\n  wire: {json}"));
        assert_eq!(serde_json::to_string(&back).unwrap(), json);
    }
}

/// The full envelope the socket actually carries, both directions.
#[test]
fn daemon_messages_round_trip() {
    let messages = vec![
        DaemonMessage::Response {
            id: 7,
            response: Response::Confirm {
                outcome: ConfirmOutcome::Executed {
                    token: "38e1b3fb".into(),
                    summary: "installed".into(),
                    continues: true,
                },
            },
        },
        DaemonMessage::Event {
            event: Event::State {
                state: State::Acting,
            },
        },
        DaemonMessage::Event {
            event: Event::AiFailure {
                reason: "Try again later.".into(),
            },
        },
        DaemonMessage::Event {
            event: Event::Held {
                token: "38e1b3fb".into(),
                action: "run_in_terminal".into(),
            },
        },
        DaemonMessage::Event {
            event: Event::HoldResolved {
                token: "38e1b3fb".into(),
                executed: true,
                summary: "ok".into(),
            },
        },
        DaemonMessage::Event {
            event: Event::VoiceCacheProgress {
                provider: "kokoro".into(),
                voice: "bm_george".into(),
                done: 2,
                total: 5,
            },
        },
        DaemonMessage::Event {
            event: Event::VoiceCacheDone {
                provider: "kokoro".into(),
                voice: "bm_george".into(),
                ok: false,
                detail: "phrase render failed: boom".into(),
            },
        },
        DaemonMessage::Event {
            event: Event::Transcript {
                text: "Open Fire".into(),
                r#final: false,
                latency_ms: None,
            },
        },
        DaemonMessage::Event {
            event: Event::Transcript {
                text: "Open Firefox.".into(),
                r#final: true,
                latency_ms: Some(62),
            },
        },
    ];
    for msg in messages {
        let json = serde_json::to_string(&msg).expect("serialize");
        let back: DaemonMessage = serde_json::from_str(&json)
            .unwrap_or_else(|e| panic!("{msg:?} does not round-trip: {e}\n  wire: {json}"));
        assert_eq!(serde_json::to_string(&back).unwrap(), json);
    }

    let req = Request {
        id: 1,
        cmd: Command::Say {
            text: "hello".into(),
        },
    };
    let json = serde_json::to_string(&req).expect("serialize");
    let _back: Request = serde_json::from_str(&json).expect("request round-trip");
}

/// NDJSON framing: no message may contain a bare newline, or the framing
/// splits one message into two.
#[test]
fn messages_are_single_line() {
    let msg = DaemonMessage::Response {
        id: 1,
        response: Response::Said {
            result: TurnResult::Failed {
                reason: "line one\nline two".into(),
            },
        },
    };
    let json = serde_json::to_string(&msg).expect("serialize");
    assert!(
        !json.contains('\n'),
        "a raw newline would break NDJSON framing: {json}"
    );
}

/// The wire name is `final`, as the spec writes it, not `r#final`.
#[test]
fn transcript_uses_the_plain_field_name() {
    let json = serde_json::to_string(&Event::Transcript {
        text: "hi".into(),
        r#final: true,
        latency_ms: None,
    })
    .unwrap();
    assert_eq!(json, r#"{"type":"transcript","text":"hi","final":true}"#);
}

/// `warn` arrived in phase 8; a report from an older daemon (no field) still
/// reads, as not a warning.
#[test]
fn doctor_check_without_warn_reads_as_no_warning() {
    let check: DoctorCheck =
        serde_json::from_str(r#"{"name":"ears","ok":true,"detail":"fine"}"#).unwrap();
    assert!(check.ok && !check.warn);
}

/// `commit` was added after the first installs. An update replaces the CLI
/// on disk while the old daemon keeps running, so a new CLI has to read an
/// old daemon's status.
#[test]
fn status_without_a_commit_still_reads() {
    let old =
        r#"{"type":"status","state":"idle","paused":false,"version":"0.1.0","pending_holds":[]}"#;
    let Response::Status(status) = serde_json::from_str(old).unwrap() else {
        panic!("not a status");
    };
    assert_eq!(status.commit, None);
    assert_eq!(status.last_ai_failure, None);
}

/// The other direction: an old client reads a new daemon's status. `Old` is
/// `StatusInfo` as it was before `commit`, inside the same tagged enum.
#[test]
fn a_client_from_before_commit_reads_a_new_status() {
    #[derive(serde::Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum OldResponse {
        Status(Old),
    }
    #[derive(serde::Deserialize)]
    struct Old {
        version: String,
        pending_holds: Vec<PendingHold>,
    }
    let new = serde_json::to_string(&Response::Status(StatusInfo {
        state: State::Idle,
        paused: false,
        version: "0.1.0".into(),
        commit: Some("0123456789abcdef0123456789abcdef01234567-dirty".into()),
        last_ai_failure: Some("Check the connection.".into()),
        pending_holds: vec![hold()],
    }))
    .unwrap();
    let OldResponse::Status(old) = serde_json::from_str(&new).unwrap();
    assert_eq!(old.version, "0.1.0");
    assert_eq!(old.pending_holds.len(), 1);
}
