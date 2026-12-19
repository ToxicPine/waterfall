use super::*;
use serde_json::Value;

#[test]
fn account_loss_requires_a_structured_authentication_signal() {
    fn authentication_lost(kind: &str, fields: &Value) -> bool {
        let mut event = fields.clone();
        event["type"] = json!(kind);
        event["client_event_id"] = json!("evt_1");
        event["delivery"] = json!("inference_transport");
        match serde_json::from_value(event).unwrap() {
            RemoteEvent::Closed(status) | RemoteEvent::Error(status) => {
                status.authentication_lost()
            }
            _ => false,
        }
    }
    assert!(authentication_lost(
        "session.closed",
        &json!({"reason":"token_expired"})
    ));
    assert!(authentication_lost(
        "error",
        &json!({"error":{"code":"unauthorized"}})
    ));
    assert!(!authentication_lost(
        "session.closed",
        &json!({"reason":"timeout"})
    ));
    assert!(!authentication_lost(
        "error",
        &json!({"message":"invalid_token"})
    ));
    assert!(!authentication_lost(
        "input.accepted",
        &json!({"code":"unauthorized"})
    ));
}

use crate::backend::capture::Source;
use crate::protocol::ice::IceState;
pub(super) fn clicks(backend: &Backend) -> usize {
    backend
        .recorded()
        .iter()
        .filter(|c| c["type"] == "computer.click")
        .count()
}
impl Session<'_> {
    pub(super) async fn drive(
        self,
        backend: &mut Backend,
        events: mpsc::Receiver<StampedPacket>,
    ) -> Result<()> {
        let (_control, rx) = mpsc::channel(1);
        self.run(backend, events, rx).await
    }
}

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

async fn receive(peer: &Peer, event: Value) -> Result<()> {
    peer.incoming
        .send(WorkerEvent::DcRecv {
            raw: event.to_string(),
        })
        .await?;
    Ok(())
}

#[tokio::test]
async fn only_unique_ready_commands_receive_ordered_results() -> Result<()> {
    let opts = Options::default();
    let trace = Trace::default();
    let mut backend = Backend::fixture();
    backend.renderer = None;
    backend.screen.ink = false;
    let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
    let driver = async {
        receive(&peer, json!({"type":"session.created"})).await?;
        let Packet::Frame(frame, sent) = peer.outgoing.recv().await.unwrap() else {
            panic!()
        };
        assert_eq!(frame.format, crate::frame::RawPixelFormat::Rgb24);
        sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
        let click = json!({"op":"ready","command_id":"b","command":{"type":"computer.click","x":310,"y":360}});
        receive(&peer,json!({"type":"computer.commands","updates":[
                {"op":"begin","command_id":"a","command":{"type":"computer.ink"}},
                {"op":"delta","command_id":"a"},
                {"op":"ready","command_id":"a","command":{"type":"computer.ink","tool":"text1","points":[[16,16]],"text":"test"}},
                click,click
            ]})).await?;
        loop {
            match peer.outgoing.recv().await.context("No acknowledgment")? {
                Packet::Frame(_, sent) => {
                    sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                }
                Packet::Control(reply) => {
                    let reply = json!(reply);
                    assert_eq!(reply["kind"], "dc_send");
                    let ack = &reply["event"];
                    assert_eq!(ack["type"], "computer.command.results");
                    let results = ack["results"].as_array().unwrap();
                    assert_eq!(results.len(), 2);
                    assert_eq!(results[0]["command_id"], "a");
                    assert_eq!(results[0]["code"], "execution_failed");
                    assert!(results[0]["timestamp"].is_u64());
                    assert_eq!(results[1]["command_id"], "b");
                    assert_eq!(results[1]["status"], "succeeded");
                    break;
                }
            }
        }
        peer.incoming.send(WorkerEvent::DcClosed).await?;
        Ok::<(), anyhow::Error>(())
    };
    timeout(Duration::from_secs(5), async {
        tokio::try_join!(session.drive(&mut backend, events), driver)
    })
    .await??;
    assert_eq!(clicks(&backend), 1);
    Ok(())
}

use crate::backend::{
    display::Compositor,
    wayland::monitor::{DisplayTarget, Monitor},
};

fn display(epoch: u64, name: &str) -> DisplayTarget {
    let mut monitor = Monitor::default_for(Compositor::Niri);
    monitor.output = Some(name.into());
    DisplayTarget {
        epoch,
        monitor: Arc::new(monitor),
    }
}

#[tokio::test]
async fn queued_and_in_flight_frames_cannot_authorize_a_new_target() -> Result<()> {
    let opts = Options::default();
    let trace = Trace::default();
    let (switch, target) = watch::channel(Some(display(1, "A")));
    let mut capture = Capture::new(Source::Wayland(target));
    let (session, _, _) = pair(&opts, &trace, &capture);
    let frame = |epoch| {
        let (completed, wait) = oneshot::channel();
        (
            Delivery {
                epoch,
                completed,
                freshness: session.freshness.clone(),
            },
            wait,
        )
    };
    let snapshot = capture.wait_target().await?;
    let (queued, completed) = frame(snapshot.epoch());
    frame(1)
        .0
        .transmit(async {
            switch.send_replace(Some(display(2, "B")));
            Ok::<_, anyhow::Error>(())
        })
        .await?;
    assert_eq!(session.freshness.fresh_epoch(), None);
    frame(2)
        .0
        .transmit(async { Ok::<_, anyhow::Error>(()) })
        .await?;
    queued
        .transmit(async { anyhow::bail!("obsolete JPEG was sent") })
        .await?;
    completed.await?;
    assert_eq!(session.freshness.fresh_epoch(), Some(2));
    let (dropped, wait) = frame(2);
    drop(dropped);
    assert!(wait.await.is_err());
    drop(switch);
    assert_eq!(session.freshness.fresh_epoch(), None);
    assert!(capture.wait_target().await.is_err());
    Ok(())
}

#[tokio::test]
async fn ingress_precedes_channel_capacity_and_requires_unexpired_delivery() -> Result<()> {
    let opts = Options::default();
    let trace = Trace::default();
    let (switch, target) = watch::channel(Some(display(1, "A")));
    let (session, mut events, peer) = pair(&opts, &trace, &Capture::new(Source::Wayland(target)));
    session.freshness.record_delivery(1);
    while peer.incoming.send.capacity() > 0 {
        peer.incoming.send(WorkerEvent::DcOpen).await?;
    }
    let pending = peer.incoming.send(WorkerEvent::DcOpen);
    tokio::pin!(pending);
    assert!(futures_util::poll!(&mut pending).is_pending());
    switch.send_replace(Some(display(2, "B")));
    session.freshness.record_delivery(2);
    events.recv().await.unwrap();
    pending.await?;
    while let Ok(stamped) = events.try_recv() {
        assert_eq!(stamped.ingress, Some(1));
    }
    *session.freshness.delivered.lock().unwrap() = Some((
        2,
        Instant::now() - session.freshness.max_age - Duration::from_millis(1),
    ));
    assert!(session.freshness.authorize(Some(2)).is_err());
    peer.incoming.send(WorkerEvent::DcOpen).await?;
    assert_eq!(events.recv().await.unwrap().ingress, None);
    Ok(())
}

#[tokio::test]
async fn switch_invalidates_same_batch_and_queued_clicks_even_after_delivery() -> Result<()> {
    let opts = Options::default();
    let trace = Trace::default();
    let mut backend = Backend::fixture();
    let first = display(1, "A");
    let (switch, target) = watch::channel(Some(first.clone()));
    backend.capture = Capture::new(Source::Wayland(target));
    let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
    let (observer, mut observed) = mpsc::unbounded_channel();
    let session = session.with_observer(observer);
    let (tx, rx) = mpsc::channel(16);
    let click = |id, x| json!({"op":"ready","command_id":id,"command":{"type":"computer.click","x":x,"y":360}});
    session.freshness.record_delivery(1);
    receive(&peer, json!({"type":"session.created"})).await?;
    receive(
        &peer,
        json!({"type":"computer.commands","updates":[
            {"op":"ready","command_id":"switch","command":{"type":"computer.wait","ms":50}},
            click("same",310)
        ]}),
    )
    .await?;
    // Keep packets in the transport queue until after A is published again.
    let drive = async {
        receive(
            &peer,
            json!({"type":"computer.commands","updates":[
                click("queued",310),
                {"op":"ready","command_id":"release","command":{"type":"computer.release"}}
            ]}),
        )
        .await?;
        receive(&peer, json!({"type":"annotations.clear"})).await?;
        switch.send_replace(Some(display(2, "B")));
        session.freshness.record_delivery(2);
        switch.send_replace(Some(DisplayTarget { epoch: 3, ..first }));
        receive(
            &peer,
            json!({"type":"computer.commands","updates":[click("early",310)]}),
        )
        .await?;
        receive(&peer, json!({"type":"annotations.clear"})).await?;

        session.freshness.record_delivery(3);
        receive(
            &peer,
            json!({"type":"computer.commands","updates":[click("new",10)]}),
        )
        .await?;
        peer.incoming.send(WorkerEvent::DcClosed).await?;
        Ok::<_, anyhow::Error>(())
    };
    tokio::try_join!(biased; session.receive(events, tx,Journal::default()), session.commands(&mut backend, rx), drive)?;
    let mut clears = 0;
    let mut ignored = 0;
    while let Ok(event) = observed.try_recv() {
        match event {
            SessionEvent::Cleared => clears += 1,
            SessionEvent::Log(message) if message.contains("Ignored annotations.clear") => {
                ignored += 1
            }
            _ => {}
        }
    }
    assert_eq!((clears, ignored), (0, 2));
    for expected in [
        vec![("switch", "succeeded"), ("same", "failed")],
        vec![("queued", "failed"), ("release", "succeeded")],
        vec![("early", "failed")],
        vec![("new", "succeeded")],
    ] {
        let Packet::Control(packet) = peer.outgoing.try_recv()? else {
            panic!()
        };
        let packet = json!(packet);
        let results = packet["event"]["results"].as_array().unwrap();
        assert_eq!(
            results
                .iter()
                .map(|r| (
                    r["command_id"].as_str().unwrap(),
                    r["status"].as_str().unwrap()
                ))
                .collect::<Vec<_>>(),
            expected
        );
    }
    assert_eq!(clicks(&backend), 1, "only the fresh click can run");
    Ok(())
}

#[tokio::test]
async fn standalone_clear_requires_a_current_niri_frame() -> Result<()> {
    let opts = Options::default();
    let trace = Trace::default();
    let mut backend = Backend::fixture();
    let (switch, target) = watch::channel(Some(display(1, "A")));
    backend.capture = Capture::new(Source::Wayland(target));
    let (renderer, mut applied) = Renderer::recording();
    backend.renderer = Some(renderer);
    for epoch in [1, 2] {
        let (session, events, peer) = pair(&opts, &trace, &backend.capture);
        session.freshness.record_delivery(epoch);
        receive(&peer, json!({"type":"session.created"})).await?;
        receive(&peer, json!({"type":"annotations.clear"})).await?;
        peer.incoming.send(WorkerEvent::DcClosed).await?;
        if epoch == 1 {
            switch.send_replace(Some(display(2, "B")));
            session.freshness.record_delivery(2);
        }
        let (tx, rx) = mpsc::channel(1);
        session.receive(events, tx, Journal::default()).await?;
        session.commands(&mut backend, rx).await?;
        assert_eq!(
            applied.try_recv().ok(),
            (epoch == 2).then(|| json!({"type":"annotations.clear"}))
        );
    }
    Ok(())
}

#[tokio::test]
async fn standalone_clear_survives_a_failed_fixed_display_capture() -> Result<()> {
    let opts = Options::default();
    let trace = Trace::default();
    let mut backend = Backend::fixture();
    let attempts = Arc::new(AtomicUsize::new(0));
    backend.capture = Capture::new(Source::Unavailable(attempts.clone()));
    let (session, events, peer) = pair(&opts, &trace, &backend.capture);
    let (observer, mut observed) = mpsc::unbounded_channel();
    let session = session.with_observer(observer);
    session.freshness.record_delivery(0);
    assert!(futures_util::poll!(Box::pin(session.frames())).is_pending());
    assert_eq!(attempts.load(Ordering::Relaxed), 1);
    assert_eq!(session.freshness.fresh_epoch(), None);

    receive(&peer, json!({"type":"session.created"})).await?;
    receive(&peer, json!({"type":"annotations.clear"})).await?;
    peer.incoming.send(WorkerEvent::DcClosed).await?;
    let (tx, rx) = mpsc::channel(1);
    session.receive(events, tx, Journal::default()).await?;
    session.commands(&mut backend, rx).await?;
    assert!(
        std::iter::from_fn(|| observed.try_recv().ok())
            .any(|event| matches!(event, SessionEvent::Cleared))
    );
    Ok(())
}

#[tokio::test]
async fn only_consecutive_capture_failures_disconnect() -> Result<()> {
    let opts = Options::default();
    let trace = Trace::default();
    let (requests, mut frames_rx) = mpsc::unbounded_channel();
    let capture = Capture::new(Source::Frames(requests));
    let (session, _, mut peer) = pair(&opts, &trace, &capture);
    session.freshness.record_delivery(0);
    let mut frames = std::pin::pin!(session.frames());
    let plain = image::RgbImage::new(640, 360);
    for attempt in 1..=5 {
        let Some(reply) = (tokio::select! {
            result = &mut frames => panic!("early exit: {result:?}"),
            request = frames_rx.recv() => request,
        }) else {
            panic!()
        };
        if attempt == 2 {
            reply.send(Ok(plain.clone())).unwrap();
            let Some(Packet::Frame(_, delivery)) = (tokio::select! {
                result = &mut frames => panic!("early exit: {result:?}"),
                frame = peer.outgoing.recv() => frame,
            }) else {
                panic!("expected frame")
            };
            delivery
                .transmit(async { Ok::<_, anyhow::Error>(()) })
                .await?;
            continue;
        }
        reply
            .send(Err(anyhow::anyhow!("capture {attempt}")))
            .unwrap();
        if attempt < 5 {
            assert!(futures_util::poll!(&mut frames).is_pending());
            assert!(session.freshness.fresh_epoch().is_none());
        }
    }
    let error = timeout(Duration::from_secs(1), frames).await?.unwrap_err();
    assert_eq!(
        error.to_string(),
        "Screen capture failed three times, disconnecting"
    );
    assert_eq!(error.root_cause().to_string(), "capture 5");
    Ok(())
}

#[tokio::test]
async fn three_failed_captures_end_the_session_without_a_placeholder() -> Result<()> {
    let opts = Options::default();
    let trace = Trace::default();
    let mut backend = Backend::fixture();
    let attempts = Arc::new(AtomicUsize::new(0));
    backend.capture = Capture::new(Source::Unavailable(attempts.clone()));
    let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
    let error = session.drive(&mut backend, events).await.unwrap_err();
    assert!(error.to_string().contains("capture failed"));
    assert_eq!(attempts.load(Ordering::Relaxed), 3);
    assert!(peer.outgoing.recv().await.is_none());
    Ok(())
}

#[tokio::test]
async fn disconnect_interrupts_an_in_flight_batch() -> Result<()> {
    let opts = Options::default();
    let trace = Trace::default();
    let mut backend = Backend::fixture();
    let (session, events, peer) = pair(&opts, &trace, &backend.capture);
    session.freshness.record_delivery(0);
    receive(&peer, json!({"type":"session.created"})).await?;
    receive(
        &peer,
        json!({"type":"computer.commands","updates":[
            {"op":"ready","command_id":"wait","command":{"type":"computer.sleep","seconds":2}},
            {"op":"ready","command_id":"click","command":{"type":"computer.click","x":310,"y":360}}
        ]}),
    )
    .await?;
    let disconnect = async {
        sleep(Duration::from_millis(50)).await;
        peer.incoming.send(WorkerEvent::DcClosed).await?;
        Ok::<(), anyhow::Error>(())
    };
    timeout(Duration::from_secs(1), async {
        tokio::try_join!(session.drive(&mut backend, events), disconnect)
    })
    .await??;
    assert_eq!(clicks(&backend), 0);
    Ok(())
}

#[tokio::test]
async fn idle_timeout_disconnects_with_frames_still_flowing() -> Result<()> {
    let mut opts = Options::default();
    opts.idle_timeout = Some(1);
    assert!(opts.limit().is_none());
    let trace = Trace::default();
    let mut backend = Backend::fixture();
    let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
    let (tx, mut logs) = mpsc::unbounded_channel();
    let session = session.with_observer(tx);
    let driver = async {
        receive(&peer, json!({"type":"session.created"})).await?;
        let mut frames = 0;
        while let Some(packet) = peer.outgoing.recv().await {
            if let Packet::Frame(_, sent) = packet {
                sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                frames += 1;
            }
        }
        assert!(frames > 0);
        Ok::<(), anyhow::Error>(())
    };
    let start = Instant::now();
    timeout(Duration::from_secs(4), async {
        tokio::try_join!(session.drive(&mut backend, events), driver)
    })
    .await??;
    assert!(start.elapsed() >= Duration::from_secs(1));
    assert!(
        std::iter::from_fn(|| logs.try_recv().ok()).any(|ev| matches!(
            ev,
            SessionEvent::Status { text, tone: Tone::Info } if text.contains("inactivity")
        ))
    );
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn idle_timeout_restarts_only_for_session_activity() -> Result<()> {
    let mut opts = Options::default();
    opts.idle_timeout = Some(180);
    let trace = Trace::default();
    let mut backend = Backend::fixture();
    let (session, events, peer) = pair(&opts, &trace, &backend.capture);
    let (commands, work) = mpsc::channel(8);
    let (ctrl_tx, ctrl_rx) = mpsc::channel(8);
    let renderer = backend.renderer.clone();

    let run = async {
        tokio::select! {
            result = session.receive(events, commands,Journal::default()) => result,
            result = session.control(ctrl_rx, renderer) => result,
            result = session.commands(&mut backend, work) => result,
            result = session.idle_disconnect() => result,
        }
    };
    tokio::pin!(run);
    // Waiting for a connection must not eat into the first idle period.
    assert!(timeout(Duration::from_secs(200), &mut run).await.is_err());
    let pause = Duration::from_secs(179);
    receive(&peer, json!({"type":"session.created"})).await?;
    assert!(timeout(pause, &mut run).await.is_err());
    // An action can span multiple idle periods. Count from its completion.
    session.set_working(true);
    session.touch();
    assert!(timeout(Duration::from_secs(400), &mut run).await.is_err());
    session.set_working(false);
    assert!(timeout(pause, &mut run).await.is_err());
    peer.incoming.send(WorkerEvent::VoiceActivity).await?;
    assert!(timeout(pause, &mut run).await.is_err());
    ctrl_tx.send(ControlCommand::Mic(false)).await?;
    assert!(timeout(pause, &mut run).await.is_err());
    ctrl_tx
        .send(ControlCommand::Submit(Submission::text("Hello")?))
        .await?;
    assert!(timeout(pause, &mut run).await.is_err());
    receive(
        &peer,
        json!({"type":"computer.commands","updates":[
            {"op":"begin","command_id":"a","command":{"type":"computer.move"}}
        ]}),
    )
    .await?;
    assert!(timeout(pause, &mut run).await.is_err());
    receive(
        &peer,
        json!({"type":"computer.commands","updates":[{"op":"delta","command_id":"a"}]}),
    )
    .await?;
    assert!(timeout(pause, &mut run).await.is_err());
    receive(
        &peer,
        json!({"type":"computer.commands","updates":[
            {"op":"ready","command_id":"a","command":{"type":"computer.move","x":10,"y":20}}
        ]}),
    )
    .await?;
    assert!(timeout(pause, &mut run).await.is_err());
    receive(&peer, json!({"type":"computer.safety.started"})).await?;
    assert!(timeout(pause, &mut run).await.is_err());
    receive(
        &peer,
        json!({"type":"computer.safety.finished","outcome":"allowed"}),
    )
    .await?;
    assert!(timeout(pause, &mut run).await.is_err());
    receive(&peer, json!({"type":"computer.confirm.cancel"})).await?;
    assert!(timeout(pause, &mut run).await.is_err());
    peer.incoming
        .send(WorkerEvent::Stats {
            done: false,
            audio_tx: 123,
            audio_rx: 0,
            rx_peak: 0,
            tx_peak: 0,
            rx_samples: 0,
        })
        .await?;
    peer.incoming
        .send(WorkerEvent::MicLevel { level: 0.2 })
        .await?;
    receive(&peer, json!({"type":"telemetry.frame"})).await?;
    receive(
        &peer,
        json!({"type":"computer.commands","updates":[
            {"op":"begin","command_id":"b","command":{"type":"computer.wait"}},
            {"op":"delta","command_id":"b"},
            {"op":"ready","command_id":"b","command":{"type":"computer.wait","ms":10}}
        ]}),
    )
    .await?;
    timeout(Duration::from_secs(2), &mut run).await??;

    Ok(())
}

#[tokio::test]
async fn control_channel_injects_framed_session_context_updates_after_ready() -> Result<()> {
    let opts = Options::default();
    let trace = Trace::default();
    let mut backend = Backend::fixture();
    let (ctrl_tx, ctrl_rx) = mpsc::channel(8);
    let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);

    // Queue a context update before session.created to confirm it waits for readiness.
    ctrl_tx
        .send(ControlCommand::Submit(Submission::context(
            "Ask before submitting forms.",
        )?))
        .await?;

    let driver = async {
        receive(&peer, json!({"type":"session.created"})).await?;
        let first = loop {
            match peer.outgoing.recv().await.context("No context update")? {
                Packet::Frame(_, sent) => {
                    sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                }
                Packet::Control(msg) => break json!(msg),
            }
        };
        assert_eq!(first["kind"], "dc_send");
        assert_eq!(first["event"]["type"], "input.text.append");
        assert!(
            first["event"]["event_id"]
                .as_str()
                .unwrap()
                .starts_with("evt_")
        );
        assert_eq!(
            first["event"]["text"],
            "[Updated session context — apply for the rest of this session]:\nAsk before submitting forms."
        );

        ctrl_tx
            .send(ControlCommand::Submit(Submission::context("   ")?))
            .await?;
        let cleared = loop {
            match peer.outgoing.recv().await.context("No cleared update")? {
                Packet::Frame(_, sent) => {
                    sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
                }
                Packet::Control(msg) => break json!(msg),
            }
        };
        assert_eq!(cleared["kind"], "dc_send");
        assert_eq!(cleared["event"]["type"], "input.text.append");
        assert_ne!(cleared["event"]["event_id"], first["event"]["event_id"]);
        assert!(
            cleared["event"]["text"]
                .as_str()
                .unwrap()
                .contains("cleared — no extra session notes")
        );

        ctrl_tx.send(ControlCommand::Disconnect).await?;
        Ok::<(), anyhow::Error>(())
    };

    timeout(Duration::from_secs(5), async {
        tokio::try_join!(session.run(&mut backend, events, ctrl_rx), driver)
    })
    .await??;

    Ok(())
}

#[tokio::test]
async fn control_channel_toggles_overlay_visibility_and_reports_errors() -> Result<()> {
    use crate::renderer::Request;
    let opts = Options::default();
    let trace = Trace::default();
    let backend = Backend::fixture();
    let (session, _events, _peer) = pair(&opts, &trace, &backend.capture);
    let (obs_tx, mut obs_rx) = mpsc::unbounded_channel();
    let session = session.with_observer(obs_tx);

    // Supported renderer toggles visibility cleanly without disconnecting.
    let (renderer, mut requests) = Renderer::channel();
    let (ctrl_tx, ctrl_rx) = mpsc::channel(4);
    ctrl_tx
        .send(ControlCommand::SetOverlayVisible(false))
        .await?;
    ctrl_tx
        .send(ControlCommand::SetOverlayVisible(true))
        .await?;
    ctrl_tx.send(ControlCommand::Disconnect).await?;
    let control = session.control(ctrl_rx, Some(renderer));
    let replies = async {
        let mut seen = Vec::new();
        while let Some(request) = requests.recv().await {
            let Request::Visible(visible, reply) = request else {
                panic!("Unexpected renderer request");
            };
            seen.push(visible);
            reply.send(Ok(())).unwrap();
        }
        seen
    };
    let (res, seen) = tokio::join!(control, replies);
    res?;
    assert_eq!(seen, [false, true]);
    assert!(matches!(
        obs_rx.try_recv()?,
        SessionEvent::OverlayVisible(false)
    ));
    assert!(matches!(
        obs_rx.try_recv()?,
        SessionEvent::Status { text, .. } if text == "Overlay ink hidden"
    ));
    assert!(matches!(
        obs_rx.try_recv()?,
        SessionEvent::OverlayVisible(true)
    ));
    assert!(matches!(
        obs_rx.try_recv()?,
        SessionEvent::Status { text, .. } if text == "Overlay ink shown"
    ));
    assert!(obs_rx.try_recv().is_err());

    let (ctrl_tx, ctrl_rx) = mpsc::channel(2);
    ctrl_tx
        .send(ControlCommand::SetOverlayVisible(false))
        .await?;
    ctrl_tx.send(ControlCommand::Disconnect).await?;
    session.control(ctrl_rx, None).await?;
    assert!(matches!(
        obs_rx.try_recv()?,
        SessionEvent::OverlayVisible(true)
    ));
    assert!(matches!(
        obs_rx.try_recv()?,
        SessionEvent::Failure(error) if error.root_cause().to_string().contains("No desktop overlay available")
    ));
    Ok(())
}

#[tokio::test]
async fn mic_level_events_notify_observer_without_trace_entries() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let trace_path = dir.path().join("trace.jsonl");
    let opts = Options::default();
    let trace = Trace::open(Some(&trace_path))?;
    let backend = Backend::fixture();
    let (session, events, peer) = pair(&opts, &trace, &backend.capture);
    let (obs_tx, mut obs_rx) = mpsc::unbounded_channel();
    let session = session.with_observer(obs_tx);

    peer.incoming
        .send(WorkerEvent::MicLevel { level: 0.42 })
        .await?;
    peer.incoming
        .send(WorkerEvent::MicLevel { level: 1.75 })
        .await?;
    peer.incoming
        .send(WorkerEvent::MicLevel { level: -0.5 })
        .await?;
    peer.incoming
        .send(WorkerEvent::MicLevel { level: 0.0 })
        .await?;
    drop(peer);

    let (cmd_tx, _cmd_rx) = mpsc::channel(1);
    session.receive(events, cmd_tx, Journal::default()).await?;

    let mut levels = Vec::new();
    while let Ok(ev) = obs_rx.try_recv() {
        if let SessionEvent::MicLevel(level) = ev {
            levels.push(level);
        }
    }
    assert_eq!(levels.len(), 4);
    assert!((levels[0] - 0.42).abs() < 1e-6);
    assert_eq!(levels[1], 1.0);
    assert_eq!(levels[2], 0.0);
    assert_eq!(levels[3], 0.0);
    assert_eq!(std::fs::read_to_string(&trace_path)?, "");
    Ok(())
}

async fn next_command_results(peer: &mut Peer) -> Result<Vec<Value>> {
    loop {
        match peer
            .outgoing
            .recv()
            .await
            .context("Peer closed before command results")?
        {
            Packet::Frame(_, sent) => {
                sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
            }
            Packet::Control(msg) if json!(msg)["event"]["type"] == "computer.command.results" => {
                let msg = json!(msg);
                return Ok(msg["event"]["results"]
                    .as_array()
                    .context("Missing results array")?
                    .clone());
            }
            Packet::Control(_) => {}
        }
    }
}

async fn next_confirm_prompt(
    obs_rx: &mut mpsc::UnboundedReceiver<SessionEvent>,
) -> Result<Option<ConfirmRequest>> {
    loop {
        if let SessionEvent::ConfirmPrompt(prompt) =
            obs_rx.recv().await.context("Observer closed")?
        {
            return Ok(prompt);
        }
    }
}

#[test]
fn confirm_request_parses_fields_fallbacks_and_deduplicates() {
    let full = ConfirmRequest::from_command(
        "c1",
        &json!({
            "type": "computer.confirm",
            "title": "  Delete   file?\n",
            "description": "Remove /tmp/note.txt\n\nCannot be undone.",
            "action": "rm"
        }),
    );
    assert_eq!(full.command_id, "c1");
    assert_eq!(full.title, "Delete file?");
    assert_eq!(
        full.detail.as_deref(),
        Some("Remove /tmp/note.txt\nCannot be undone.")
    );

    let message_fallback = ConfirmRequest::from_command(
        "c2",
        &json!({"type": "computer.confirm", "message": "Submit order?"}),
    );
    assert_eq!(message_fallback.title, "Submit order?");
    assert_eq!(message_fallback.detail, None);

    let dedup = ConfirmRequest::from_command(
        "c3",
        &json!({
            "type": "computer.confirm",
            "title": "Continue?",
            "text": "continue?",
            "reason": "Requires user consent"
        }),
    );
    assert_eq!(dedup.title, "Continue?");
    assert_eq!(dedup.detail.as_deref(), Some("Requires user consent"));

    let empty = ConfirmRequest::from_command("c4", &json!({"type": "computer.confirm"}));
    assert_eq!(empty.title, "Action confirmation requested");
    assert_eq!(empty.detail, None);

    fn confirm_cancel_target(value: &Value) -> Option<String> {
        let cancel: protocol::server::Cancel = serde_json::from_value(value.clone()).unwrap();
        cancel.target().map(str::to_owned)
    }
    assert_eq!(
        confirm_cancel_target(&json!({"type": "computer.confirm.cancel"})),
        None
    );
    assert_eq!(
        confirm_cancel_target(&json!({
            "type": "computer.confirm.cancel",
            "target_command_id": " c1 "
        }))
        .as_deref(),
        Some("c1")
    );
}

#[tokio::test]
async fn confirm_approve_and_deny_flows() -> Result<()> {
    let opts = Options::default();
    let trace = Trace::default();
    let mut backend = Backend::fixture();
    let (obs_tx, mut obs_rx) = mpsc::unbounded_channel();
    let (ctrl_tx, ctrl_rx) = mpsc::channel(16);
    let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
    let session = session.with_observer(obs_tx);

    let driver = async {
        receive(&peer, json!({"type":"session.created"})).await?;
        let Packet::Frame(_, sent) = peer.outgoing.recv().await.unwrap() else {
            panic!("expected initial frame")
        };
        sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;

        // 1. Approve flow: frames keep flowing while waiting, wrong id is ignored,
        //    and approval lets the confirm command + subsequent click succeed.
        receive(
            &peer,
            json!({"type":"computer.commands","updates":[
                {"op":"ready","command_id":"c_approve","command":{
                    "type":"computer.confirm",
                    "title":"Click green button?",
                    "description":"Proceed to step 2"
                }},
                {"op":"ready","command_id":"click_ok","command":{
                    "type":"computer.click","x":310,"y":360
                }}
            ]}),
        )
        .await?;

        let prompt = timeout(Duration::from_secs(2), next_confirm_prompt(&mut obs_rx))
            .await??
            .context("expected approve prompt")?;
        assert_eq!(prompt.command_id, "c_approve");
        assert_eq!(prompt.title, "Click green button?");
        assert_eq!(prompt.detail.as_deref(), Some("Proceed to step 2"));

        // Frames keep arriving while confirmation is pending.
        let Packet::Frame(_, sent) = timeout(Duration::from_secs(2), peer.outgoing.recv())
            .await?
            .context("expected frame while pending")?
        else {
            panic!("expected frame while waiting for confirm");
        };
        sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;

        // Wrong command_id must not resolve the prompt.
        ctrl_tx
            .send(ControlCommand::ConfirmResponse {
                command_id: "wrong_id".into(),
                approved: false,
            })
            .await?;
        ctrl_tx
            .send(ControlCommand::ConfirmResponse {
                command_id: "c_approve".into(),
                approved: true,
            })
            .await?;

        let results = timeout(Duration::from_secs(2), next_command_results(&mut peer)).await??;
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["command_id"], "c_approve");
        assert_eq!(results[0]["status"], "succeeded");
        assert!(results[0].get("code").is_none());
        assert!(results[0]["timestamp"].is_u64());
        assert_eq!(results[1]["command_id"], "click_ok");
        assert_eq!(results[1]["status"], "succeeded");

        let cleared = timeout(Duration::from_secs(2), next_confirm_prompt(&mut obs_rx)).await??;
        assert_eq!(cleared, None);

        // 2. Deny flow: confirm fails closed AND blocks trailing click in same batch.
        receive(
            &peer,
            json!({"type":"computer.commands","updates":[
                {"op":"ready","command_id":"c_deny","command":{
                    "type":"computer.confirm",
                    "title":"Click blue button?"
                }},
                {"op":"ready","command_id":"click_blocked","command":{
                    "type":"computer.click","x":970,"y":360
                }}
            ]}),
        )
        .await?;

        let prompt = timeout(Duration::from_secs(2), next_confirm_prompt(&mut obs_rx))
            .await??
            .context("expected deny prompt")?;
        assert_eq!(prompt.command_id, "c_deny");
        ctrl_tx
            .send(ControlCommand::ConfirmResponse {
                command_id: "c_deny".into(),
                approved: false,
            })
            .await?;

        let results = timeout(Duration::from_secs(2), next_command_results(&mut peer)).await??;
        assert_eq!(results.len(), 2);
        assert_eq!(results[0]["command_id"], "c_deny");
        assert_eq!(results[0]["status"], "failed");
        assert_eq!(results[0]["code"], "execution_failed");
        assert_eq!(results[1]["command_id"], "click_blocked");
        assert_eq!(results[1]["status"], "failed");
        assert_eq!(results[1]["code"], "execution_failed");

        let cleared = timeout(Duration::from_secs(2), next_confirm_prompt(&mut obs_rx)).await??;
        assert_eq!(cleared, None);

        ctrl_tx.send(ControlCommand::Disconnect).await?;
        Ok::<(), anyhow::Error>(())
    };

    timeout(Duration::from_secs(5), async {
        tokio::try_join!(session.run(&mut backend, events, ctrl_rx), driver)
    })
    .await??;
    assert_eq!(clicks(&backend), 1, "only the approved click can run");
    Ok(())
}

#[tokio::test]
async fn confirm_cancel_in_later_and_same_batch_never_deadlocks() -> Result<()> {
    let opts = Options::default();
    let trace = Trace::default();
    let mut backend = Backend::fixture();
    let (obs_tx, mut obs_rx) = mpsc::unbounded_channel();
    let (ctrl_tx, ctrl_rx) = mpsc::channel(16);
    let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
    let session = session.with_observer(obs_tx);

    let driver = async {
        receive(&peer, json!({"type":"session.created"})).await?;
        let Packet::Frame(_, sent) = peer.outgoing.recv().await.unwrap() else {
            panic!("expected initial frame")
        };
        sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;

        // 1. Later batch computer.confirm.cancel cancels an in-flight confirm without deadlock.
        receive(
            &peer,
            json!({"type":"computer.commands","updates":[
                {"op":"ready","command_id":"c1","command":{
                    "type":"computer.confirm",
                    "title":"Pending action"
                }}
            ]}),
        )
        .await?;
        let prompt = timeout(Duration::from_secs(2), next_confirm_prompt(&mut obs_rx))
            .await??
            .context("expected c1 prompt")?;
        assert_eq!(prompt.command_id, "c1");

        // Unrelated targeted cancel must NOT cancel c1.
        receive(
            &peer,
            json!({"type":"computer.commands","updates":[
                {"op":"ready","command_id":"cancel_other","command":{
                    "type":"computer.confirm.cancel",
                    "target_command_id":"someone_else"
                }}
            ]}),
        )
        .await?;
        // Untargeted cancel in a subsequent batch MUST immediately cancel c1.
        receive(
            &peer,
            json!({"type":"computer.commands","updates":[
                {"op":"ready","command_id":"cancel_c1","command":{
                    "type":"computer.confirm.cancel"
                }}
            ]}),
        )
        .await?;

        let batch1 = timeout(Duration::from_secs(2), next_command_results(&mut peer)).await??;
        assert_eq!(batch1[0]["command_id"], "c1");
        assert_eq!(batch1[0]["status"], "failed");
        assert_eq!(batch1[0]["code"], "execution_failed");

        let cleared = timeout(Duration::from_secs(2), next_confirm_prompt(&mut obs_rx)).await??;
        assert_eq!(cleared, None);

        let batch2 = timeout(Duration::from_secs(2), next_command_results(&mut peer)).await??;
        assert_eq!(batch2[0]["command_id"], "cancel_other");
        assert_eq!(batch2[0]["status"], "succeeded");

        let batch3 = timeout(Duration::from_secs(2), next_command_results(&mut peer)).await??;
        assert_eq!(batch3[0]["command_id"], "cancel_c1");
        assert_eq!(batch3[0]["status"], "succeeded");

        // 2. Same-batch [confirm, confirm.cancel] resolves immediately without blocking.
        receive(
            &peer,
            json!({"type":"computer.commands","updates":[
                {"op":"ready","command_id":"c_same","command":{
                    "type":"computer.confirm","title":"Canceled in same batch"
                }},
                {"op":"ready","command_id":"cancel_same","command":{
                    "type":"computer.confirm.cancel"
                }}
            ]}),
        )
        .await?;
        let same_batch = timeout(Duration::from_secs(2), next_command_results(&mut peer)).await??;
        assert_eq!(same_batch.len(), 2);
        assert_eq!(same_batch[0]["command_id"], "c_same");
        assert_eq!(same_batch[0]["status"], "failed");
        assert_eq!(same_batch[1]["command_id"], "cancel_same");
        assert_eq!(same_batch[1]["status"], "succeeded");

        // 3. Same-batch [confirm.cancel, confirm] still prompts for the later confirm,
        //    and top-level computer.confirm.cancel cancels it cleanly.
        receive(
            &peer,
            json!({"type":"computer.commands","updates":[
                {"op":"ready","command_id":"cancel_prior","command":{
                    "type":"computer.confirm.cancel"
                }},
                {"op":"ready","command_id":"c_after","command":{
                    "type":"computer.confirm","title":"Follow-up prompt"
                }}
            ]}),
        )
        .await?;
        let prompt = timeout(Duration::from_secs(2), next_confirm_prompt(&mut obs_rx))
            .await??
            .context("expected c_after prompt")?;
        assert_eq!(prompt.command_id, "c_after");

        receive(&peer, json!({"type":"computer.confirm.cancel"})).await?;
        let after_batch =
            timeout(Duration::from_secs(2), next_command_results(&mut peer)).await??;
        assert_eq!(after_batch.len(), 2);
        assert_eq!(after_batch[0]["command_id"], "cancel_prior");
        assert_eq!(after_batch[0]["status"], "succeeded");
        assert_eq!(after_batch[1]["command_id"], "c_after");
        assert_eq!(after_batch[1]["status"], "failed");
        let cleared = timeout(Duration::from_secs(2), next_confirm_prompt(&mut obs_rx)).await??;
        assert_eq!(cleared, None);

        ctrl_tx.send(ControlCommand::Disconnect).await?;
        Ok::<(), anyhow::Error>(())
    };

    timeout(Duration::from_secs(5), async {
        tokio::try_join!(session.run(&mut backend, events, ctrl_rx), driver)
    })
    .await??;
    Ok(())
}

#[tokio::test]
async fn confirm_timeout_and_disconnect_fail_closed() -> Result<()> {
    // 1. Timeout fails closed cleanly and clears the prompt.
    {
        let opts = Options::default();
        let trace = Trace::default();
        let mut backend = Backend::fixture();
        let (obs_tx, mut obs_rx) = mpsc::unbounded_channel();
        let (ctrl_tx, ctrl_rx) = mpsc::channel(8);
        let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
        let session = session
            .with_observer(obs_tx)
            .with_confirm_timeout(Duration::from_millis(60));

        let driver = async {
            receive(&peer, json!({"type":"session.created"})).await?;
            let Packet::Frame(_, sent) = peer.outgoing.recv().await.unwrap() else {
                panic!()
            };
            sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
            receive(
                &peer,
                json!({"type":"computer.commands","updates":[
                    {"op":"ready","command_id":"c_timeout","command":{
                        "type":"computer.confirm","title":"Will time out"
                    }}
                ]}),
            )
            .await?;
            assert!(
                timeout(Duration::from_secs(2), next_confirm_prompt(&mut obs_rx))
                    .await??
                    .is_some()
            );
            let results =
                timeout(Duration::from_secs(2), next_command_results(&mut peer)).await??;
            assert_eq!(results[0]["command_id"], "c_timeout");
            assert_eq!(results[0]["status"], "failed");
            assert_eq!(results[0]["code"], "execution_failed");
            assert_eq!(
                timeout(Duration::from_secs(2), next_confirm_prompt(&mut obs_rx)).await??,
                None
            );
            ctrl_tx.send(ControlCommand::Disconnect).await?;
            Ok::<(), anyhow::Error>(())
        };
        timeout(Duration::from_secs(5), async {
            tokio::try_join!(session.run(&mut backend, events, ctrl_rx), driver)
        })
        .await??;
    }

    // 2. Disconnect / emergency stop while pending exits promptly and clears prompt via drop guard.
    for use_dc_closed in [false, true] {
        let opts = Options::default();
        let trace = Trace::default();
        let mut backend = Backend::fixture();
        let (obs_tx, mut obs_rx) = mpsc::unbounded_channel();
        let (ctrl_tx, ctrl_rx) = mpsc::channel(8);
        let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
        let session = session.with_observer(obs_tx);

        let driver = async {
            receive(&peer, json!({"type":"session.created"})).await?;
            let Packet::Frame(_, sent) = peer.outgoing.recv().await.unwrap() else {
                panic!()
            };
            sent.transmit(async { Ok::<_, anyhow::Error>(()) }).await?;
            receive(
                &peer,
                json!({"type":"computer.commands","updates":[
                    {"op":"ready","command_id":"c_disc","command":{
                        "type":"computer.confirm","title":"Disconnect while waiting"
                    }}
                ]}),
            )
            .await?;
            assert!(
                timeout(Duration::from_secs(2), next_confirm_prompt(&mut obs_rx))
                    .await??
                    .is_some()
            );
            if use_dc_closed {
                peer.incoming.send(WorkerEvent::DcClosed).await?;
            } else {
                ctrl_tx.send(ControlCommand::Disconnect).await?;
            }
            Ok::<(), anyhow::Error>(())
        };
        timeout(Duration::from_secs(2), async {
            tokio::try_join!(session.run(&mut backend, events, ctrl_rx), driver)
        })
        .await??;

        let cleared = timeout(Duration::from_secs(1), next_confirm_prompt(&mut obs_rx)).await??;
        assert_eq!(cleared, None);
    }

    Ok(())
}
#[tokio::test]
async fn startup_timeout_surfaces_passive_tcp_diagnostic_for_native_peer() -> Result<()> {
    let opts = Options::default();
    let trace = Trace::default();
    let mut backend = Backend::fixture();
    let ice = Arc::new(Mutex::new(IceTracker::default()));
    ice.lock().unwrap().record_remote_sdp(concat!(
        "a=candidate:1 1 udp 2130706431 198.51.100.10 54321 typ host\r\n",
        "a=candidate:2 1 TCP 1518280447 198.51.100.10 443 typ host tcptype passive\r\n",
    ));

    let (session, events, peer) = pair(&opts, &trace, &backend.capture);
    let session = session
        .with_ice_tracker(Arc::clone(&ice))
        .with_startup_timeout(Duration::from_millis(40));

    let driver = async {
        peer.incoming
            .send(WorkerEvent::IceState {
                state: IceState::Checking,
            })
            .await?;
        // Keep incoming open until startup timeout expires.
        std::future::pending::<Result<()>>().await
    };

    let result = tokio::select! {
        res = session.drive(&mut backend, events) => res,
        res = driver => res,
    };
    let err = result.unwrap_err().to_string();
    assert!(err.contains("No session.created message within 8 seconds"));
    assert!(err.contains("last ICE state: checking"));
    assert!(err.contains("UDP and passive TCP"));
    assert!(err.contains("UDP only"));
    assert!(err.contains("permits UDP"));
    Ok(())
}

#[tokio::test]
async fn startup_timeout_after_ice_connected_omits_tcp_hint_and_healthy_session_stays_silent()
-> Result<()> {
    let udp_and_tcp = concat!(
        "a=candidate:1 1 udp 2130706431 198.51.100.10 54321 typ host\r\n",
        "a=candidate:2 1 tcp 1518280447 198.51.100.10 443 typ host tcptype passive\r\n",
    );

    // 1. Timeout when ICE already connected -> reports state without TCP workaround hint.
    let opts = Options::default();
    let trace = Trace::default();
    let mut backend = Backend::fixture();
    let ice = Arc::new(Mutex::new(IceTracker::default()));
    ice.lock().unwrap().record_remote_sdp(udp_and_tcp);
    let (session, events, peer) = pair(&opts, &trace, &backend.capture);
    let session = session
        .with_ice_tracker(Arc::clone(&ice))
        .with_startup_timeout(Duration::from_millis(40));

    let result = tokio::select! {
        res = session.drive(&mut backend, events) => res,
        res = async {
            peer.incoming
                .send(WorkerEvent::IceState{state:IceState::Checking})
                .await?;
            peer.incoming
                .send(WorkerEvent::IceState{state:IceState::Connected})
                .await?;
            std::future::pending::<Result<()>>().await
        } => res,
    };
    let err = result.unwrap_err().to_string();
    assert!(err.contains("last ICE state: connected"));
    assert!(!err.contains("UDP only"));

    // 2. Healthy connection with passive TCP candidates emits zero ICE warnings.
    let mut backend = Backend::fixture();
    let ice = Arc::new(Mutex::new(IceTracker::default()));
    ice.lock().unwrap().record_remote_sdp(udp_and_tcp);
    let (observer_tx, mut observer_rx) = mpsc::unbounded_channel();
    let (session, events, peer) = pair(&opts, &trace, &backend.capture);
    let session = session
        .with_observer(observer_tx)
        .with_ice_tracker(Arc::clone(&ice))
        .with_startup_timeout(Duration::from_secs(2));

    let driver = async {
        peer.incoming
            .send(WorkerEvent::IceState {
                state: IceState::Checking,
            })
            .await?;
        peer.incoming
            .send(WorkerEvent::IceState {
                state: IceState::Connected,
            })
            .await?;
        receive(&peer, json!({"type": "session.created"})).await?;
        peer.incoming.send(WorkerEvent::DcClosed).await?;
        Ok::<(), anyhow::Error>(())
    };
    tokio::try_join!(session.drive(&mut backend, events), driver)?;

    let mut logs = Vec::new();
    while let Ok(ev) = observer_rx.try_recv() {
        if let SessionEvent::Log(msg) = ev {
            logs.push(msg);
        }
    }
    assert!(
        logs.iter()
            .all(|msg| !msg.contains("ICE") && !msg.contains("TCP")),
        "healthy session must not emit ICE diagnostics: {logs:?}"
    );
    Ok(())
}

#[tokio::test]
async fn remote_authentication_loss_reaches_the_account_state_machine() -> Result<()> {
    for event in [
        json!({"type":"session.closed", "reason":"token_expired"}),
        json!({"type":"error", "error":{"code":"unauthorized"}}),
    ] {
        let opts = Options::default();
        let trace = Trace::default();
        let mut backend = Backend::fixture();
        let (session, events, peer) = pair(&opts, &trace, &backend.capture);
        receive(&peer, json!({"type":"session.created"})).await?;
        receive(&peer, event).await?;
        let error = session.drive(&mut backend, events).await.unwrap_err();
        assert!(error.is::<crate::auth::SignInRequired>(), "{error:#}");
    }
    Ok(())
}

#[tokio::test]
async fn failed_overlay_clear_keeps_its_cause_and_accepts_another_command() -> Result<()> {
    use crate::renderer::Request;
    let opts = Options::default();
    let trace = Trace::default();
    let backend = Backend::fixture();
    let (session, _events, _peer) = pair(&opts, &trace, &backend.capture);
    let (observer, mut notifications) = mpsc::unbounded_channel();
    let session = session.with_observer(observer);
    let (renderer, mut requests) = Renderer::channel();
    let (tx, rx) = mpsc::channel(3);
    tx.send(ControlCommand::ClearOverlay).await?;
    tx.send(ControlCommand::ClearOverlay).await?;
    tx.send(ControlCommand::Disconnect).await?;
    let replies = async {
        for result in [
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe).into()),
            Ok(()),
        ] {
            let Some(Request::Apply(_, reply)) = requests.recv().await else {
                panic!("missing clear request");
            };
            reply.send(Ok(())).unwrap();
            let Some(Request::Status(_, _, reply)) = requests.recv().await else {
                panic!("missing status reset");
            };
            reply.send(result).unwrap();
        }
    };
    let (control, ()) = tokio::join!(session.control(rx, Some(renderer)), replies);
    control?;
    let SessionEvent::Failure(error) = notifications.try_recv()? else {
        panic!("clear failed without notifying the desktop");
    };
    assert_eq!(
        crate::failure::io_kind(&error),
        Some(std::io::ErrorKind::BrokenPipe)
    );
    assert!(matches!(notifications.try_recv()?, SessionEvent::Cleared));
    assert!(notifications.try_recv().is_err());
    Ok(())
}

#[tokio::test]
async fn delayed_repeated_receipts_do_not_complete_work() -> Result<()> {
    let opts = Options::default();
    let trace = Trace::default();
    let backend = Backend::fixture();
    let (session, events, mut peer) = pair(&opts, &trace, &backend.capture);
    let (tx, mut observed) = mpsc::unbounded_channel();
    let session = session.with_observer(tx);
    receive(&peer, json!({"type":"session.created"})).await?;
    let id = SubmissionId::new();
    for submission in [id.clone(), SubmissionId::new()] {
        session
            .event(protocol::text_event("request", submission))
            .await?;
    }
    let Packet::Control(Control::DcSend { event }) = peer.outgoing.recv().await.unwrap() else {
        panic!()
    };
    for event_id in ["unrelated", event.id(), event.id()] {
        receive(&peer,json!({"type":"input.accepted","delivery":"inference_transport","client_event_id":event_id,"submission_id":id})).await?;
    }
    peer.incoming.send(WorkerEvent::DcClosed).await?;
    let (send, _rx) = mpsc::channel(1);
    session.receive(events, send, Journal::default()).await?;
    let mut accepted = vec![];
    while let Ok(event) = observed.try_recv() {
        match event {
            SessionEvent::Observed(Event::Accepted { submission_id }) => {
                accepted.push(submission_id)
            }
            SessionEvent::Tasks { tasks, .. } => assert!(tasks.is_empty()),
            SessionEvent::Observed(_) => panic!("Unexpected lifecycle event"),
            _ => {}
        }
    }
    assert_eq!(accepted, [id]);
    assert_eq!(session.pending.lock().unwrap().len(), 1);
    Ok(())
}

#[tokio::test]
async fn service_errors_are_distinct_from_regular_close_and_do_not_echo_payloads() -> Result<()> {
    for (event, failed) in [
        (
            json!({"type":"session.closed","reason":"user_requested"}),
            false,
        ),
        (
            json!({"type":"session.closed","reason":"private_error"}),
            true,
        ),
        (
            json!({"type":"session.closed","code":"private_error"}),
            true,
        ),
        (
            json!({"type":"session.closed","error":{"code":"private"}}),
            true,
        ),
        (json!({"type":"session.error","message":"private"}), true),
    ] {
        let opts = Options::default();
        let trace = Trace::default();
        let mut backend = Backend::fixture();
        let (session, events, peer) = pair(&opts, &trace, &backend.capture);
        receive(&peer, json!({"type":"session.created"})).await?;
        receive(&peer, event).await?;
        let outcome = session.drive(&mut backend, events).await;
        if failed {
            let error = outcome.unwrap_err();
            assert!(error.is::<protocol::server::ServiceFailure>());
            assert!(!format!("{error:?}").contains("private"));
        } else {
            outcome?;
        }
    }
    Ok(())
}
