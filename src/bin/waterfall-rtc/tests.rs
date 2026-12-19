use super::*;
use bytes::Bytes;
use waterfall::frame::{IncomingPacket, RawFrameRef, RawPixelFormat, classify_packet};
use waterfall::frame::{RAW_FRAME_HEADER_LEN, REPEAT_FRAME_MAGIC, VideoFrame};

use openh264::formats::YUVSource;

impl FrameEncoder {
    fn ingest_packet(&mut self, packet: Vec<u8>) -> Result<()> {
        let MediaPacket::Video(frame) = MediaPacket::parse(packet)? else {
            anyhow::bail!("expected video")
        };
        self.ingest(frame)
    }
    fn encode_packet(&mut self, packet: Vec<u8>) -> Result<Bytes> {
        self.ingest_packet(packet)?;
        self.encode_current()
    }
}

#[test]
fn raw_packet_keeps_its_payload_without_copying() -> Result<()> {
    let packet = VideoFrame::i420(4, 2, vec![0; 12])?.to_wire_bytes()?;
    let payload = packet[RAW_FRAME_HEADER_LEN..].as_ptr();
    let MediaPacket::Video(video::Update::Replace(VideoFrame { data, .. })) =
        MediaPacket::parse(packet)?
    else {
        panic!("expected a raw frame")
    };
    assert_eq!(data.as_ptr(), payload);
    Ok(())
}

#[tokio::test]
async fn session_created_can_arrive_before_the_local_channel_opens() -> Result<()> {
    use webrtc::data::data_channel::{Config as ChannelConfig, DataChannel};
    use webrtc::sctp::association::{Association, Config};
    use webrtc::sctp::chunk::chunk_payload_data::PayloadProtocolIdentifier;
    use webrtc::util::conn::conn_pipe::pipe;

    let config = |net_conn| Config {
        net_conn,
        max_receive_buffer_size: 0,
        max_message_size: 65536,
        mtu: 0,
        name: String::new(),
        local_port: 5000,
        remote_port: 5000,
    };
    time::timeout(Duration::from_secs(3), async {
        let (a, b) = pipe();
        let (local, remote) = tokio::try_join!(
            Association::client(config(Arc::new(a))),
            Association::server(config(Arc::new(b))),
        )?;
        let local = Arc::new(local);
        let stream = remote
            .open_stream(0, PayloadProtocolIdentifier::String)
            .await?;
        let first = Bytes::from_static(br#"{"type":"session.created"}"#);
        stream.write(&first).await?;
        // Leave the local channel unopened until the peer's first message has been acknowledged.
        while stream.buffered_amount() > 0 {
            time::sleep(Duration::from_millis(5)).await;
        }
        let cfg = ChannelConfig {
            negotiated: true,
            ..Default::default()
        };
        let dc = DataChannel::dial(&local, 0, cfg).await?;
        let mut buf = [0u8; 128];
        let (n, text) = dc.read_message(&mut buf).await?.context("early EOF")?;
        assert!(text);
        assert_eq!(&buf[..n], first.as_ref());
        assert!(
            local
                .open_stream(0, PayloadProtocolIdentifier::Binary)
                .await
                .is_err()
        );
        remote.close().await?;
        local.close().await?;
        Ok(())
    })
    .await?
}

fn framed(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

#[test]
fn framed_messages_survive_back_to_back_video_and_json() -> Result<()> {
    let rgb_wire = VideoFrame::rgb24(4, 2, vec![7u8; 4 * 2 * 3])?.to_wire_bytes()?;
    let i420_wire = VideoFrame::i420(4, 2, vec![128u8; 4 * 2 * 3 / 2])?.to_wire_bytes()?;
    let mut bytes = Vec::new();

    bytes.extend_from_slice(&framed(&rgb_wire));
    bytes.extend_from_slice(&framed(&REPEAT_FRAME_MAGIC));
    bytes.extend_from_slice(&framed(&i420_wire));
    bytes.extend_from_slice(&framed(b"{}"));

    let mut stream = bytes.as_slice();
    let m1 = read_message(&mut stream)?.unwrap();
    assert!(matches!(
        classify_packet(&m1)?,
        IncomingPacket::Raw(RawFrameRef {
            format: RawPixelFormat::Rgb24,
            width: 4,
            height: 2,
            ..
        })
    ));
    let m2 = read_message(&mut stream)?.unwrap();
    assert_eq!(classify_packet(&m2)?, IncomingPacket::Repeat);
    let m3 = read_message(&mut stream)?.unwrap();
    assert!(matches!(
        classify_packet(&m3)?,
        IncomingPacket::Raw(RawFrameRef {
            format: RawPixelFormat::I420,
            width: 4,
            height: 2,
            ..
        })
    ));
    let m4 = read_message(&mut stream)?.unwrap();
    assert_eq!(classify_packet(&m4)?, IncomingPacket::Json(b"{}"));
    assert!(read_message(&mut stream)?.is_none());

    for mut invalid in [
        &b"\x00"[..],
        b"\0\0\0\0",
        b"\xff\xff\xff\xff",
        b"\0\0\0\x03ab",
    ] {
        assert!(read_message(&mut invalid).is_err());
    }
    Ok(())
}

#[test]
fn wide_desktop_encodes_and_decodes_on_one_track() -> Result<()> {
    use image::{Rgb, RgbImage};
    let source = RgbImage::from_fn(1846, 720, |x, y| {
        if x < 405 || ((78..483).contains(&y) && x < 1126) {
            Rgb([225u8; 3])
        } else {
            Rgb([0; 3])
        }
    });
    let bytes =
        FrameEncoder::new()?.encode_packet(VideoFrame::from_rgb_image(source)?.to_wire_bytes()?)?;
    let mut decoder = openh264::decoder::Decoder::new()?;
    let picture = decoder.decode(&bytes)?.context("wide IDR frame missing")?;
    assert_eq!(picture.dimensions(), (1846, 720));
    let stride = picture.strides().0;
    assert!(picture.y()[560 * stride + 120] > 180);
    assert!(picture.y()[560 * stride + 1500] < 30);
    Ok(())
}

#[test]
fn first_h264_frame_decodes_without_prior_state() -> Result<()> {
    let mut codec = FrameEncoder::new()?;
    let rgb_packet = VideoFrame::rgb24(128, 64, vec![128u8; 128 * 64 * 3])?.to_wire_bytes()?;
    let encoded = codec.encode_packet(rgb_packet)?;
    let mut decoder = openh264::decoder::Decoder::new()?;
    let picture = decoder.decode(&encoded)?.context("missing key frame")?;
    assert_eq!(picture.dimensions(), (128, 64));
    assert!(picture.y().iter().all(|luma| (110..=145).contains(luma)));
    assert!(codec.encode_packet(b"invalid".to_vec()).is_err());
    Ok(())
}

#[test]
fn raw_rgb24_and_i420_frames_encode_with_color_fidelity() -> Result<()> {
    let mut codec = FrameEncoder::new()?;
    let mut decoder = openh264::decoder::Decoder::new()?;

    // RGB24 solid red frame: BT.601 luma ~81, U ~90, V ~239.
    let mut red_rgb = Vec::with_capacity(128 * 64 * 3);
    for _ in 0..(128 * 64) {
        red_rgb.extend_from_slice(&[255, 0, 0]);
    }
    let rgb_wire = VideoFrame::rgb24(128, 64, red_rgb)?.to_wire_bytes()?;
    let h264_rgb = codec.encode_packet(rgb_wire)?;
    let pic_rgb = decoder.decode(&h264_rgb)?.context("missing RGB picture")?;
    assert_eq!(pic_rgb.dimensions(), (128, 64));
    assert!(pic_rgb.y().iter().all(|&y| (65..=100).contains(&y)));
    assert!(pic_rgb.u().iter().all(|&u| (75..=108).contains(&u)));
    assert!(pic_rgb.v().iter().all(|&v| (220..=250).contains(&v)));
    assert_eq!(codec.conversions, 1);

    // I420 direct frame (bright green-ish Y=180, U=70, V=80): zero RGB->YUV conversion!
    let y_len = 128 * 64;
    let uv_len = y_len / 4;
    let mut i420 = Vec::with_capacity(y_len + 2 * uv_len);
    i420.resize(y_len, 180);
    i420.resize(y_len + uv_len, 70);
    i420.resize(y_len + 2 * uv_len, 80);
    let i420_wire = VideoFrame::i420(128, 64, i420)?.to_wire_bytes()?;
    let h264_i420 = codec.encode_packet(i420_wire)?;
    let pic_i420 = decoder
        .decode(&h264_i420)?
        .context("missing I420 picture")?;
    assert_eq!(pic_i420.dimensions(), (128, 64));
    assert!(pic_i420.y().iter().all(|&y| (165..=195).contains(&y)));
    assert!(pic_i420.u().iter().all(|&u| (55..=85).contains(&u)));
    assert!(pic_i420.v().iter().all(|&v| (65..=95).contains(&v)));
    assert_eq!(codec.conversions, 1);

    // Repeat of I420 frame hits cache without conversion.
    let h264_repeat = codec.encode_packet(REPEAT_FRAME_MAGIC.to_vec())?;
    assert!(!h264_repeat.is_empty());
    assert_eq!(codec.conversions, 1);
    assert_eq!(codec.cache_hits, 1);
    Ok(())
}

#[test]
fn unchanged_frames_reuse_cached_yuv_and_preserve_keyframe_cadence() -> Result<()> {
    let mut codec = FrameEncoder::new()?;
    let mut decoder = openh264::decoder::Decoder::new()?;

    // Repeat before any full frame must fail.
    assert!(codec.ingest_packet(REPEAT_FRAME_MAGIC.to_vec()).is_err());

    // Pre-connect ingest followed by Repeat after connecting converts lazily once.
    let dark_rgb = VideoFrame::rgb24(128, 64, vec![40u8; 128 * 64 * 3])?.to_wire_bytes()?;
    codec.ingest_packet(dark_rgb.clone())?;
    assert_eq!(codec.conversions, 0);
    codec.ingest_packet(REPEAT_FRAME_MAGIC.to_vec())?;
    let first = codec.encode_current()?;
    let pic = decoder.decode(&first)?.context("missing initial frame")?;
    assert!(pic.y().iter().all(|&y| (30..=65).contains(&y)));
    assert_eq!(codec.conversions, 1);
    assert_eq!(codec.cache_hits, 0);

    // Identical full RGB24 packet reuses cached YUV without reconverting.
    let dup_rgb = codec.encode_packet(dark_rgb)?;
    assert!(!dup_rgb.is_empty());
    let _ = decoder.decode(&dup_rgb)?;
    assert_eq!(codec.conversions, 1);
    assert_eq!(codec.cache_hits, 1);

    // 24 Repeat frames span intra_frame_period(20) and stay decodable (including a fresh decoder on a periodic IDR).
    let mut fresh_decoded = false;
    for _ in 0..24 {
        let encoded = codec.encode_packet(REPEAT_FRAME_MAGIC.to_vec())?;
        if !encoded.is_empty() {
            let _ = decoder.decode(&encoded)?;
            let mut late_joiner = openh264::decoder::Decoder::new()?;
            if let Ok(Some(idr)) = late_joiner.decode(&encoded) {
                assert_eq!(idr.dimensions(), (128, 64));
                fresh_decoded = true;
            }
        }
    }
    assert!(
        fresh_decoded,
        "expected a periodic IDR keyframe during static repeat cadence"
    );
    assert_eq!(codec.conversions, 1);
    assert_eq!(codec.cache_hits, 25);

    // Changing pixel content invalidates cache and encodes the new brightness.
    let bright_rgb = VideoFrame::rgb24(128, 64, vec![230u8; 128 * 64 * 3])?.to_wire_bytes()?;
    let changed = codec.encode_packet(bright_rgb)?;
    let pic = decoder.decode(&changed)?.context("missing changed frame")?;
    assert!(pic.y().iter().all(|&y| (195..=240).contains(&y)));
    assert_eq!(codec.conversions, 2);

    Ok(())
}

#[test]
fn ice_state_events_stay_silent_on_healthy_and_log_on_failure() {
    fn ice_state_events(tracker: &mut IceTracker, state: IceState) -> Vec<Value> {
        super::ice_state_events(tracker, state)
            .iter()
            .map(|v| json!(v))
            .collect()
    }
    let mut tracker = IceTracker::default();
    tracker.record_remote_sdp(concat!(
        "a=candidate:1 1 udp 2130706431 198.51.100.10 54321 typ host\r\n",
        "a=candidate:2 1 TCP 1518280447 198.51.100.10 443 typ host tcptype passive\r\n",
    ));

    for state in [
        RTCIceConnectionState::New,
        RTCIceConnectionState::Checking,
        RTCIceConnectionState::Connected,
        RTCIceConnectionState::Completed,
        RTCIceConnectionState::Closed,
    ] {
        let mapped = map_ice_state(state).unwrap();
        let events = ice_state_events(&mut tracker, mapped);
        assert_eq!(
            events,
            vec![json!({"kind": "ice_state", "state": mapped.as_str()})],
            "healthy state {state} must emit only silent ice_state"
        );
    }
    assert_eq!(map_ice_state(RTCIceConnectionState::Unspecified), None);

    // Failure after a prior Connected state logs concisely without a passive-TCP hint.
    let post_connect_fail = ice_state_events(&mut tracker, IceState::Failed);
    assert_eq!(
        post_connect_fail,
        vec![
            json!({"kind": "ice_state", "state": "failed"}),
            json!({"kind": "log", "message": "[RTC] ICE failed"}),
        ]
    );

    // Failure before ever connecting logs the passive-TCP hint.
    let mut failing = IceTracker::default();
    failing.record_remote_sdp(concat!(
        "a=candidate:1 1 udp 2130706431 198.51.100.10 54321 typ host\r\n",
        "a=candidate:2 1 tcp 1518280447 198.51.100.10 443 typ host tcptype passive\r\n",
    ));
    assert_eq!(
        ice_state_events(&mut failing, IceState::Checking),
        vec![json!({"kind": "ice_state", "state": "checking"})]
    );
    let failed = ice_state_events(&mut failing, IceState::Failed);
    assert_eq!(failed.len(), 2);
    assert_eq!(failed[0], json!({"kind": "ice_state", "state": "failed"}));
    assert_eq!(failed[1]["kind"], "log");
    let msg = failed[1]["message"].as_str().unwrap();
    assert!(msg.starts_with("[RTC] ICE failed"));
    assert!(msg.contains("UDP only"));
    assert!(msg.contains("permits UDP"));
}

#[tokio::test]
async fn offer_first_framing_suppresses_callbacks_until_offer_is_emitted() -> Result<()> {
    let emitted = Arc::new(Mutex::new(Vec::<Value>::new()));
    let offer_sent = Arc::new(AtomicBool::new(false));
    let (api, _, h264) = rtc_api(SettingEngine::default())?;
    let pc = api.new_peer_connection(Default::default()).await?;
    let _video = add_track(&pc, h264, "screen", RTCRtpTransceiverDirection::Sendonly).await?;

    let emitted_cb = Arc::clone(&emitted);
    let offer_sent_cb = Arc::clone(&offer_sent);
    pc.on_peer_connection_state_change(Box::new(move |state| {
        let emitted = Arc::clone(&emitted_cb);
        let offer_sent = Arc::clone(&offer_sent_cb);
        Box::pin(async move {
            emit_after_offer_with(
                &offer_sent,
                json!({"kind": "log", "message": format!("[RTC] {state}")}),
                |v| emitted.lock().unwrap().push(v),
            );
        })
    }));

    // Even if a pre-offer callback fires before offer is sent, nothing is emitted.
    emit_after_offer_with(
        &offer_sent,
        json!({"kind": "log", "message": "[RTC] early"}),
        |v| emitted.lock().unwrap().push(v),
    );
    assert!(emitted.lock().unwrap().is_empty());

    let mut gathering = pc.gathering_complete_promise().await;
    pc.set_local_description(pc.create_offer(None).await?)
        .await?;
    let _ = time::timeout(Duration::from_secs(5), gathering.recv()).await;
    let offer = pc
        .local_description()
        .await
        .context("missing local offer")?;

    emitted
        .lock()
        .unwrap()
        .push(json!({"kind": "offer", "sdp": offer.sdp}));
    offer_sent.store(true, Ordering::Release);

    // Post-offer ICE state events are allowed through after the offer line.
    let mut tracker = IceTracker::default();
    for event in ice_state_events(&mut tracker, IceState::Checking) {
        emit_after_offer_with(&offer_sent, event, |v| {
            emitted.lock().unwrap().push(json!(v))
        });
    }

    pc.close().await?;

    let lines = emitted.lock().unwrap();
    assert_eq!(lines[0]["kind"], "offer");
    assert!(lines[1..].iter().any(|v| v["kind"] == "ice_state"));
    Ok(())
}
