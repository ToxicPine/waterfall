//! Credential-free WebRTC worker. Stdin carries length-prefixed JSON,
//! raw RGB24/I420 frames, or repeat-frame markers; stdout emits one JSON event
//! per line. The parent owns signaling and input.

mod audio;
mod video;

use std::io::{self, Read, Write};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
#[cfg(test)]
use serde_json::{Value, json};
use tokio::time;
use video::{FrameEncoder, MediaPacket};
use waterfall::frame::MAX_MEDIA_PACKET_SIZE;
use waterfall::protocol::ice::{IceState, IceTracker};
use waterfall::protocol::rtc::{Control, Signaling, WorkerEvent};
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MIME_TYPE_H264, MIME_TYPE_OPUS, MediaEngine};
use webrtc::api::{API, APIBuilder, setting_engine::SettingEngine};
use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;
use webrtc::ice_transport::ice_connection_state::RTCIceConnectionState;
use webrtc::interceptor::registry::Registry;
use webrtc::media::Sample;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtp_transceiver::RTCRtpTransceiverInit;
use webrtc::rtp_transceiver::rtp_codec::{
    RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType,
};
use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;

fn send(value: WorkerEvent) {
    let mut pipe = io::stdout().lock();
    let result = serde_json::to_writer(&mut pipe, &value)
        .map_err(io::Error::from)
        .and_then(|()| writeln!(pipe));
    if let Err(error) = result {
        // The control pipe may already be closed while audio callbacks drain.
        static REPORT: std::sync::Once = std::sync::Once::new();
        REPORT.call_once(|| tracing::error!(io_kind=?error.kind(), "Writing a media event failed"));
    }
}

fn log(message: impl AsRef<str>) {
    send(WorkerEvent::Log {
        message: message.as_ref().into(),
    });
}

fn emit_after_offer_with<T>(offer_sent: &AtomicBool, event: T, emit: impl FnOnce(T)) {
    if offer_sent.load(Ordering::Acquire) {
        emit(event);
    }
}

fn emit_after_offer(offer_sent: &AtomicBool, event: WorkerEvent) {
    emit_after_offer_with(offer_sent, event, send);
}

fn map_ice_state(state: RTCIceConnectionState) -> Option<IceState> {
    match state {
        RTCIceConnectionState::New => Some(IceState::New),
        RTCIceConnectionState::Checking => Some(IceState::Checking),
        RTCIceConnectionState::Connected => Some(IceState::Connected),
        RTCIceConnectionState::Completed => Some(IceState::Completed),
        RTCIceConnectionState::Disconnected => Some(IceState::Disconnected),
        RTCIceConnectionState::Failed => Some(IceState::Failed),
        RTCIceConnectionState::Closed => Some(IceState::Closed),
        RTCIceConnectionState::Unspecified => None,
    }
}

fn ice_state_events(tracker: &mut IceTracker, state: IceState) -> Vec<WorkerEvent> {
    let mut events = vec![WorkerEvent::IceState { state }];
    if let Some(diagnostic) = tracker.update_state(state) {
        events.push(WorkerEvent::Log {
            message: diagnostic,
        });
    }
    events
}

fn read_message(reader: &mut impl Read) -> Result<Option<Vec<u8>>> {
    let mut header = [0; 4];
    if reader.read(&mut header[..1])? == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut header[1..])?;
    let len = u32::from_be_bytes(header) as usize;
    ensure!(
        (1..=MAX_MEDIA_PACKET_SIZE).contains(&len),
        "invalid input size"
    );
    let mut payload = vec![0; len];
    reader.read_exact(&mut payload)?;
    Ok(Some(payload))
}

async fn add_track(
    pc: &RTCPeerConnection,
    codec: RTCRtpCodecCapability,
    id: &str,
    direction: RTCRtpTransceiverDirection,
) -> Result<Arc<TrackLocalStaticSample>> {
    let track = Arc::new(TrackLocalStaticSample::new(
        codec,
        id.to_owned(),
        if id == "system-audio" {
            "waterfall-system"
        } else {
            "waterfall"
        }
        .into(),
    ));
    let tx = pc
        .add_transceiver_from_track(
            track.clone(),
            Some(RTCRtpTransceiverInit {
                direction,
                send_encodings: vec![],
            }),
        )
        .await?;
    let sender = tx.sender().await;
    tokio::spawn(async move { while sender.read_rtcp().await.is_ok() {} });
    Ok(track)
}

async fn run(
    pc: &RTCPeerConnection,
    opus: RTCRtpCodecCapability,
    h264: RTCRtpCodecCapability,
    sound: &mut audio::Audio,
) -> Result<()> {
    let audio = sound.add_tracks(pc, opus).await?;
    let video = add_track(pc, h264, "screen", RTCRtpTransceiverDirection::Sendonly).await?;
    let dc = pc
        .create_data_channel(
            "",
            Some(RTCDataChannelInit {
                negotiated: Some(waterfall::protocol::DATA_CHANNEL_ID),
                ordered: Some(true),
                ..Default::default()
            }),
        )
        .await?;
    dc.on_open(Box::new(|| {
        Box::pin(async {
            send(WorkerEvent::DcOpen);
        })
    }));
    dc.on_close(Box::new(|| {
        Box::pin(async {
            send(WorkerEvent::DcClosed);
        })
    }));
    dc.on_message(Box::new(|msg| {
        Box::pin(async move {
            match std::str::from_utf8(&msg.data) {
                Ok(raw) => send(WorkerEvent::DcRecv {
                    raw: raw.to_owned(),
                }),
                Err(_) => log("[RTC] Ignored non-UTF8 data channel message"),
            }
        })
    }));
    dc.on_error(Box::new(|err| {
        Box::pin(async move {
            log(format!("[RTC] Channel error: {err}"));
        })
    }));
    let offer_sent = Arc::new(AtomicBool::new(false));
    let ice = Arc::new(Mutex::new(IceTracker::default()));
    let offer_sent_for_pc = Arc::clone(&offer_sent);
    pc.on_peer_connection_state_change(Box::new(move |state| {
        let offer_sent = Arc::clone(&offer_sent_for_pc);
        Box::pin(async move {
            emit_after_offer(
                &offer_sent,
                WorkerEvent::Log {
                    message: format!("[RTC] {state}"),
                },
            );
            if state == RTCPeerConnectionState::Failed {
                emit_after_offer(&offer_sent, WorkerEvent::DcClosed);
            }
        })
    }));

    let mut gathering = pc.gathering_complete_promise().await;
    pc.set_local_description(pc.create_offer(None).await?)
        .await?;
    time::timeout(Duration::from_secs(5), gathering.recv()).await?;
    let offer = pc
        .local_description()
        .await
        .context("missing local offer")?;
    send(WorkerEvent::Offer { sdp: offer.sdp });
    offer_sent.store(true, Ordering::Release);
    let mut reader = io::stdin().lock();
    // The parent closes stdin if signaling fails or the user cancels.
    let Some(answer) = read_message(&mut reader)? else {
        return Ok(());
    };
    let Signaling::Answer { sdp } =
        waterfall::protocol::decode(&answer).context("Decoding the signaling answer")?;
    ice.lock().unwrap().record_remote_sdp(&sdp);
    let answer =
        RTCSessionDescription::answer(sdp).map_err(|_| anyhow::anyhow!("Invalid SDP answer"))?;

    let audio = sound
        .negotiate(audio, &answer)
        .context("Audio negotiation failed")?;
    let ice_for_cb = Arc::clone(&ice);
    let offer_sent_for_ice = Arc::clone(&offer_sent);
    pc.on_ice_connection_state_change(Box::new(move |state| {
        let ice = Arc::clone(&ice_for_cb);
        let offer_sent = Arc::clone(&offer_sent_for_ice);
        Box::pin(async move {
            if let Some(ice_state) = map_ice_state(state) {
                let events = ice_state_events(&mut ice.lock().unwrap(), ice_state);
                for event in events {
                    emit_after_offer(&offer_sent, event);
                }
            }
        })
    }));
    pc.set_remote_description(answer).await?;

    let mut encoder = FrameEncoder::new()?;
    let mut previous = Instant::now();
    let mut last_report = previous;
    let mut frames = 0u64;
    sound.start(audio, dc.clone());
    while let Some(packet) = read_message(&mut reader)? {
        match MediaPacket::parse(packet)? {
            MediaPacket::Video(update) => {
                encoder.ingest(update)?;
                // RTP can start as soon as DTLS is ready, independently of the SCTP handshake.
                if pc.connection_state() != RTCPeerConnectionState::Connected {
                    continue;
                }
                if dc.ready_state() == RTCDataChannelState::Connecting
                    && last_report.elapsed() > Duration::from_secs(1)
                {
                    last_report = Instant::now();
                    log(format!(
                        "[RTC] Waiting for data channel, SCTP {}",
                        pc.sctp().state()
                    ));
                }
                let data = encoder.encode_current()?;
                let now = Instant::now();
                let duration =
                    (now - previous).clamp(Duration::from_millis(1), Duration::from_millis(250));
                previous = now;
                if !data.is_empty() {
                    video
                        .write_sample(&Sample {
                            data,
                            duration,
                            ..Default::default()
                        })
                        .await?;
                    frames += 1;
                    if frames == 1 || frames.is_multiple_of(50) {
                        log(format!("[RTC] Sent {frames} H.264 frames"));
                    }
                }
            }
            MediaPacket::Control(control) => match control {
                Control::DcSend { event } => {
                    dc.send_text(serde_json::to_string(&event)?).await?;
                }
                Control::Mic { enabled } => sound.set_mic(enabled),
            },
        }
    }
    Ok(())
}

fn rtc_api(settings: SettingEngine) -> Result<(API, RTCRtpCodecCapability, RTCRtpCodecCapability)> {
    let mut media = MediaEngine::default();
    let opus = RTCRtpCodecCapability {
        mime_type: MIME_TYPE_OPUS.into(),
        clock_rate: 48_000,
        channels: 2,
        sdp_fmtp_line: "minptime=10;useinbandfec=1".into(),
        ..Default::default()
    };
    let h264 = RTCRtpCodecCapability {
        mime_type: MIME_TYPE_H264.into(),
        clock_rate: 90_000,
        sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
            .into(),
        ..Default::default()
    };
    for (kind, payload_type, capability) in [
        (RTPCodecType::Audio, 111, opus.clone()),
        (RTPCodecType::Video, 102, h264.clone()),
    ] {
        media.register_codec(
            RTCRtpCodecParameters {
                capability,
                payload_type,
                ..Default::default()
            },
            kind,
        )?;
    }
    let registry = register_default_interceptors(Registry::new(), &mut media)?;
    let api = APIBuilder::new()
        .with_media_engine(media)
        .with_setting_engine(settings)
        .with_interceptor_registry(registry)
        .build();
    Ok((api, opus, h264))
}

fn main() -> Result<std::process::ExitCode> {
    waterfall::environment::initialize()?;
    let result = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(3)
        .enable_all()
        .build()?
        .block_on(run_worker());
    // A protocol failure is returned to the parent, which owns user feedback.
    // Avoid also printing an unstructured copy of device or signaling details.
    if let Err(error) = result {
        send(WorkerEvent::Fatal {
            message: format!("{error:#}"),
        });
        return Ok(std::process::ExitCode::FAILURE);
    }
    Ok(std::process::ExitCode::SUCCESS)
}

async fn run_worker() -> Result<()> {
    // stdout is reserved for signaling messages.
    tracing_subscriber::fmt()
        .json()
        .with_writer(io::stderr)
        .with_env_filter("waterfall::audio=warn,waterfall_rtc=warn")
        .try_init()
        .map_err(anyhow::Error::from_boxed)
        .context("Initializing media logging")?;
    let Some(config) = read_message(&mut io::stdin().lock())? else {
        return Ok(());
    };
    let options: audio::Options =
        waterfall::protocol::decode(&config).context("Reading the media configuration")?;
    let mut sound = audio::Audio::new(&options);
    let (api, opus, h264) = rtc_api(SettingEngine::default())?;
    let pc = api.new_peer_connection(Default::default()).await?;
    sound.receive(&pc);
    let result = run(&pc, opus, h264, &mut sound).await;
    let result = waterfall::failure::with_cleanup(result, sound.finish().await, "Finishing audio");
    waterfall::failure::with_cleanup(
        result,
        pc.close().await.map_err(Into::into),
        "Closing WebRTC",
    )
}

#[cfg(test)]
mod tests;
