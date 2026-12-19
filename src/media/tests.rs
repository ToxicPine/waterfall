use super::*;
use crate::{protocol::OfferRejected, protocol::ice::IceState};
#[tokio::test]
async fn worker_exit_preserves_the_fatal_diagnostic() {
    use tokio::io::AsyncBufReadExt;
    let output = b"{\"kind\":\"fatal\",\"message\":\"Audio negotiation failed\"}\n";
    let opts = Options::default();
    let capture = crate::backend::Capture::new(crate::backend::capture::Source::Unavailable(
        Default::default(),
    ));
    let (_, _rx, peer) = session::pair(&opts, &Trace::default(), &capture);
    let ice = Arc::new(Mutex::new(IceTracker::default()));
    let error = read(&mut output.as_slice().lines(), peer.incoming, &ice)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "Audio negotiation failed");
}

#[tokio::test]
async fn writer_frames_raw_and_control_repeats_identical_and_ignores_dropped_obsolete() -> Result<()>
{
    use crate::frame::{IncomingPacket, RawFrameRef, RawPixelFormat, classify_packet};

    let opts = Options::default();
    let trace = Trace::default();
    let backend = Backend::fixture();
    let capture = backend.capture.clone();
    let (session, _events, peer) = session::pair(&opts, &trace, &capture);

    let (tx, rx) = mpsc::channel(8);
    let mut wire = Vec::new();

    let frame_a = VideoFrame::rgb24(4, 2, vec![11u8; 4 * 2 * 3])?;
    let frame_b = VideoFrame::rgb24(4, 2, vec![99u8; 4 * 2 * 3])?;

    // 1. JSON control event
    tx.send(Packet::Control(protocol::rtc::Control::Mic {
        enabled: false,
    }))
    .await?;
    // 2. First raw RGB24 frame -> full header + pixels
    let (d1, w1) = session.test_delivery(0);
    tx.send(Packet::Frame(frame_a.clone(), d1)).await?;
    // 3. Identical consecutive raw frame -> compact 4-byte Repeat packet
    let (d2, w2) = session.test_delivery(0);
    tx.send(Packet::Frame(frame_a.clone(), d2)).await?;
    // 4. Obsolete changed frame (stale display epoch) -> skipped without updating last_sent
    let (d3, w3) = session.test_delivery(99);
    tx.send(Packet::Frame(frame_b.clone(), d3)).await?;
    // 5. Same as frame_a again -> STILL Repeat because frame_b was never written!
    let (d4, w4) = session.test_delivery(0);
    tx.send(Packet::Frame(frame_a, d4)).await?;
    // 6. Real changed frame -> full header + new pixels
    let (d5, w5) = session.test_delivery(0);
    tx.send(Packet::Frame(frame_b, d5)).await?;
    drop(tx);
    drop(peer);

    write(&mut wire, rx, CancellationToken::new()).await?;
    for wait in [w1, w2, w3, w4, w5] {
        wait.await?;
    }

    // Parse all length-prefixed packets back out of `wire`.
    let mut cursor = wire.as_slice();
    let mut packets = Vec::new();
    while !cursor.is_empty() {
        let len = u32::from_be_bytes(cursor[..4].try_into().unwrap()) as usize;
        cursor = &cursor[4..];
        packets.push(&cursor[..len]);
        cursor = &cursor[len..];
    }
    assert_eq!(packets.len(), 5);
    assert!(matches!(
        classify_packet(packets[0])?,
        IncomingPacket::Json(_)
    ));
    assert_eq!(
        classify_packet(packets[1])?,
        IncomingPacket::Raw(RawFrameRef {
            format: RawPixelFormat::Rgb24,
            width: 4,
            height: 2,
            data: &[11u8; 24],
        })
    );
    assert_eq!(classify_packet(packets[2])?, IncomingPacket::Repeat);
    assert_eq!(classify_packet(packets[3])?, IncomingPacket::Repeat);
    assert_eq!(
        classify_packet(packets[4])?,
        IncomingPacket::Raw(RawFrameRef {
            format: RawPixelFormat::Rgb24,
            width: 4,
            height: 2,
            data: &[99u8; 24],
        })
    );
    Ok(())
}

#[tokio::test]
async fn worker_ice_state_updates_tracker_silently_without_forwarding_logs() {
    use tokio::io::AsyncBufReadExt;

    let output = concat!(
        "{\"kind\":\"ice_state\",\"state\":\"checking\"}\n",
        "{\"kind\":\"ice_state\",\"state\":\"connected\"}\n",
    );
    let opts = Options::default();
    let capture = crate::backend::Capture::new(crate::backend::capture::Source::Unavailable(
        Default::default(),
    ));
    let (_, mut rx, peer) = session::pair(&opts, &Trace::default(), &capture);
    let ice = Arc::new(Mutex::new(IceTracker::default()));
    ice.lock().unwrap().record_remote_sdp(concat!(
        "a=candidate:1 1 udp 2130706431 198.51.100.10 54321 typ host\r\n",
        "a=candidate:2 1 tcp 1518280447 198.51.100.10 443 typ host tcptype passive\r\n",
    ));

    let err = read(&mut output.as_bytes().lines(), peer.incoming, &ice)
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "Media worker closed unexpectedly");
    assert_eq!(ice.lock().unwrap().state(), IceState::Connected);
    assert!(ice.lock().unwrap().ever_connected());
    assert!(
        rx.try_recv().is_err(),
        "ice_state must not forward noise events to session"
    );
}

#[test]
fn cleanup_keeps_the_signaling_status_and_both_causes() {
    let original = OfferRejected(reqwest::StatusCode::FORBIDDEN);
    let err = with_cleanup(
        Err::<(), _>(original.into()),
        Err(anyhow::anyhow!("portal closed")),
        "Releasing input",
    )
    .unwrap_err();
    assert_eq!(err.downcast_ref::<OfferRejected>().unwrap().0, 403);
    let detail = format!("{err:#}");
    assert!(detail.contains("portal closed") && detail.contains("403"));
}

#[tokio::test]
async fn writer_preserves_the_cause_when_the_worker_stops_reading() -> Result<()> {
    let (output, input) = tokio::io::duplex(128);
    drop(input);
    let (tx, rx) = mpsc::channel(1);
    tx.send(Packet::Control(protocol::rtc::Control::Mic {
        enabled: false,
    }))
    .await?;
    drop(tx);
    let error = write(output, rx, CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(
        crate::failure::io_kind(&error),
        Some(std::io::ErrorKind::BrokenPipe)
    );
    Ok(())
}

#[tokio::test]
async fn cancellation_discards_already_queued_media_input() -> Result<()> {
    let (tx, rx) = mpsc::channel(1);
    let event = protocol::text_event("never send", crate::control::SubmissionId::new());
    tx.send(Packet::Control(protocol::rtc::Control::DcSend { event }))
        .await?;
    let cancel = CancellationToken::new();
    cancel.cancel();
    let mut wire = vec![];
    write(&mut wire, rx, cancel).await?;
    assert!(wire.is_empty());
    Ok(())
}
