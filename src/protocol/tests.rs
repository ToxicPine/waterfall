use super::*;

use serde_json::Value;
use std::os::unix::fs::PermissionsExt;

#[test]
fn niri_lists_enabled_displays_and_only_advertises_spotlight() -> Result<()> {
    let screen = Screen {
        width: 1280,
        height: 720,
        ink: true,
    };
    let opts = Options::default();
    let displays = niri_displays("HDMI-A-1", vec!["DP-1".into(), "HDMI-A-1".into()])?;
    let session = json!(screen.session_with_bindings(&opts, "", Some(&displays), false));
    let context = session["context"].as_str().unwrap();
    assert!(context.contains("Displays: DP-1, HDMI-A-1 (active)."));
    assert!(context.contains("hotkey spotlight"));
    assert!(!context.contains("space_left") && !context.contains("space_right"));
    assert_eq!(niri_displays("DP-1", vec!["DP-1".into()])?, "");
    assert!(niri_displays("unknown", vec!["DP-1".into()]).is_err());
    Ok(())
}

#[test]
fn shortcuts_require_linux_and_explicit_consent() {
    let screen = Screen {
        width: 1280,
        height: 720,
        ink: true,
    };
    let bindings = "cmd+shift+enter = Open terminal\n";
    for share in [true, false] {
        let mut opts = Options::default();
        opts.share_shortcuts = share;
        opts.loaded_config.context = Some("Keep replies brief.".into());
        let session = json!(screen.session_with_bindings(&opts, bindings, None, false));
        let context = session["context"].as_str().unwrap();
        assert_eq!(context.contains(bindings), share);
        assert!(context.contains("Keep replies brief."));
    }
}

#[test]
fn label_hint_requires_x11_replies_and_ink() {
    let opts = Options::default();
    let hint = |ink, replies| {
        let screen = Screen {
            width: 1280,
            height: 720,
            ink,
        };
        json!(screen.session_with_bindings(&opts, "", None, replies))["context"]
            .as_str()
            .unwrap()
            .contains("@label ")
    };
    assert!(!hint(true, false));
    assert!(hint(true, true));
    assert!(!hint(false, true));
}

#[test]
fn fresh_offer_omits_the_snapshot_field() {
    let screen = Screen {
        width: 1280,
        height: 720,
        ink: true,
    };
    let mut session = screen.session_with_bindings(&Options::default(), "", None, false);
    session.state_snapshot = crate::tasks::Journal::default().snapshot_for_offer();
    assert!(json!(session).get("state_snapshot").is_none());
}

#[test]
fn model_selection_is_optional_and_independent_of_reasoning() {
    let screen = Screen {
        width: 1280,
        height: 720,
        ink: true,
    };
    let mut opts = Options::default();
    let default = screen.session(&opts);
    assert!(default.get("model").is_none());
    opts.loaded_config.model = Some("test-model:2".into());
    let selected = screen.session(&opts);
    assert_eq!(selected["model"], "test-model:2");
    assert_eq!(selected["computer"], default["computer"]);
    opts.loaded_config.model = Some(String::new());
    assert_eq!(screen.session(&opts), default);
}

#[test]
fn negotiate_drawing_only_with_a_renderer() {
    let mut screen = Screen {
        width: 1280,
        height: 720,
        ink: true,
    };
    let opts = Options::default();
    let session = screen.session(&opts);
    assert_eq!(
        session["computer"]["drawing"]["supported"],
        json!(["ink", "annotations.clear"])
    );
    assert_eq!(session["computer"]["command_extensions"], json!(["hangup"]));
    assert!(session.get("input").is_none());
    let context = session["context"].as_str().unwrap();
    assert!(context.contains("controlling") && context.contains("hotkey spotlight"));
    screen.ink = false;
    assert!(screen.session(&opts)["computer"].get("drawing").is_none());
}

#[test]
fn trace_is_private_and_appends() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("trace");
    for direction in ["start", "end"] {
        Trace::open(Some(&path))?.record(direction, &json!({}));
    }

    assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
    let data = std::fs::read_to_string(path)?;
    let events = data
        .lines()
        .map(serde_json::from_str::<Value>)
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(events[0]["dir"], "start");
    assert_eq!(events[1]["dir"], "end");
    Ok(())
}

#[test]
fn failure_details_stay_local() {
    let start = std::time::Instant::now();
    let result = result("a", start, false);
    let mut item = json!(result);
    assert!(
        item.as_object_mut()
            .unwrap()
            .remove("timestamp")
            .unwrap()
            .is_u64()
    );
    assert_eq!(
        item,
        json!({"command_id":"a","status":"failed","code":"execution_failed"})
    );
    let ack = json!(acknowledgment(vec![result], &[]));
    assert_eq!(ack["type"], "computer.command.results");
    let text = json!(text_event("hello", crate::control::SubmissionId::new()));
    assert!(text["event_id"].as_str().unwrap().starts_with("evt_"));
    assert_ne!(text["event_id"], ack["event_id"]);
}

#[test]
fn session_combines_persistent_and_transient_context_without_mutating_config() {
    let screen = Screen {
        width: 1280,
        height: 720,
        ink: true,
    };
    let mut opts = Options::default();
    opts.loaded_config.context = Some("Persistent default instruction.".into());
    opts.session_context = Some("  Only inspect the active browser tab.  ".into());

    let session = screen.session(&opts);
    let context = session["context"].as_str().unwrap();
    assert!(
            context.contains(
                "Persistent default instruction.\n\nSession notes:\nOnly inspect the active browser tab."
            ),
            "unexpected combined context: {context}"
        );
    assert_eq!(
        opts.loaded_config.context.as_deref(),
        Some("Persistent default instruction.")
    );

    // Transient session context works even when no persistent/CLI context is set.
    let mut transient_only = Options::default();
    transient_only.session_context = Some("Ask before submitting.".into());
    let only_ctx = screen.session(&transient_only)["context"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(only_ctx.contains("\n\nSession notes:\nAsk before submitting."));
    assert_eq!(transient_only.loaded_config.context, None);

    // Blank transient context is omitted.
    let mut blank = Options::default();
    blank.session_context = Some("   \n\t ".into());
    let blank_ctx = screen.session(&blank)["context"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(!blank_ctx.contains("Session notes:"));
}

#[test]
fn submissions_bound_the_complete_wire_text_in_bytes() {
    use crate::session::Submission;
    let limit = "é".repeat(4096);
    assert!(Submission::text(&limit).is_ok());
    assert!(Submission::text(&(limit.clone() + "!")).is_err());
    assert!(Submission::context(&limit).is_err());
    assert!(Submission::text(" ").is_err());
    assert!(Submission::context(" ").is_ok());
}

#[test]
fn malformed_ready_update_invalidates_the_entire_batch() {
    for bad in [
        json!({"op":"ready","command_id":"two"}),
        json!({"op":"ready","command_id":"","command":{"type":"computer.press"}}),
        json!({"op":"ready","command_id":"two","command":{"type":42}}),
        json!({"op":"ready","command_id":"two","command":{"type":"computer.confirm.cancel","target_command_id":true}}),
        json!({"command_id":"two","command":{"type":"computer.hangup"}}),
    ] {
        let batch = json!({"type":"computer.commands","updates":[
            {"op":"ready","command_id":"one","command":{"type":"computer.confirm.cancel"}},bad
        ]});
        assert!(decode::<server::Event>(batch.to_string().as_bytes()).is_err());
    }
}

#[test]
fn unknown_events_are_ignored_but_unknown_safety_decisions_fail_closed() -> Result<()> {
    assert!(matches!(
        decode::<server::Event>(br#"{"type":"future.event"}"#)?,
        server::Event::Other
    ));
    for payload in [
        r#"{"type":"computer.safety.finished"}"#,
        r#"{"type":"computer.safety.finished","outcome":"private-decision"}"#,
        r#"{"type":"input.accepted","client_event_id":"bad id"}"#,
        r#"{"type":"session.created"} {}"#,
    ] {
        let Err(error) = decode::<server::Event>(payload.as_bytes()) else {
            panic!("unexpectedly decoded event")
        };
        assert!(error.is::<InvalidPayload>());
        assert!(!format!("{error:#}").contains("private-decision"));
    }
    Ok(())
}

#[test]
fn worker_packet_types_enforce_phase_and_preserve_results() -> Result<()> {
    let early = br#"{"kind":"dc_send","event":null}"#;
    assert!(decode::<rtc::Signaling>(early).is_err());
    assert!(decode::<rtc::Control>(early).is_err());
    assert!(decode::<rtc::Control>(br#"{"kind":"mic","enabled":"true"}"#).is_err());
    assert!(decode::<rtc::WorkerEvent>(br#"{"kind":"ice_state","state":"private"}"#).is_err());
    let start = std::time::Instant::now();
    let event = acknowledgment(
        vec![result("a", start, false), result("b", start, true)],
        &["cmd".into()],
    );
    let control = rtc::Control::DcSend { event };
    let bytes = serde_json::to_vec(&control)?;
    let decoded: rtc::Control = decode(&bytes)?;
    assert_eq!(json!(decoded), json!(control));
    Ok(())
}
