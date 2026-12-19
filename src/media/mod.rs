//! The WebRTC child sees audio settings, SDP, frames and events only.
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use crate::protocol::rtc::{MediaConfig, Signaling, WorkerEvent};
use anyhow::{Context, Result, bail, ensure};
use serde_json::json;
use tokio::{
    io::{AsyncWrite, AsyncWriteExt},
    sync::mpsc,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

use crate::{
    backend::Backend,
    failure::with_cleanup,
    frame::{
        MAX_MEDIA_PACKET_SIZE, RAW_FRAME_HEADER_LEN, REPEAT_FRAME_MAGIC, VideoFrame,
        encode_raw_header,
    },
    options::Options,
    process::Worker,
    protocol::ice::IceTracker,
    protocol::{self, Trace},
    session::{self, ControlCommand, Packet, SessionEvent},
};

async fn send<W: AsyncWrite + Unpin>(writer: &mut W, bytes: &[u8]) -> Result<()> {
    ensure!(
        (1..=MAX_MEDIA_PACKET_SIZE).contains(&bytes.len()),
        "Invalid media packet size"
    );
    writer.write_u32(bytes.len() as u32).await?;
    writer.write_all(bytes).await?;
    Ok(())
}

async fn send_frame<W: AsyncWrite + Unpin>(writer: &mut W, frame: &VideoFrame) -> Result<()> {
    let VideoFrame {
        format,
        width,
        height,
        data,
    } = frame;
    let expected = format.payload_len(*width, *height)?;
    ensure!(
        data.len() == expected,
        "Invalid raw frame payload size: got {}, expected {expected}",
        data.len()
    );
    let total = RAW_FRAME_HEADER_LEN + data.len();
    ensure!(
        (1..=MAX_MEDIA_PACKET_SIZE).contains(&total),
        "Invalid media packet size"
    );
    let header = encode_raw_header(*format, *width, *height);
    writer.write_u32(total as u32).await?;
    writer.write_all(&header).await?;
    writer.write_all(data).await?;
    Ok(())
}

async fn send_repeat<W: AsyncWrite + Unpin>(writer: &mut W) -> Result<()> {
    send(writer, &REPEAT_FRAME_MAGIC).await
}

async fn write<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut packets: mpsc::Receiver<Packet>,
    cancel: CancellationToken,
) -> Result<()> {
    let mut last_sent: Option<VideoFrame> = None;
    // The worker pipe has its own queue. Do not drain accepted input into it
    // after loss of authority, even if the session producer has already exited.
    while let Some(packet) = tokio::select! {
        biased;
        _=cancel.cancelled()=>None,
        packet=packets.recv()=>packet,
    } {
        match packet {
            Packet::Control(event) => send(&mut writer, &serde_json::to_vec(&event)?).await?,
            Packet::Frame(frame, delivered) => {
                let repeat = last_sent
                    .as_ref()
                    .is_some_and(|prev| prev.same_content(&frame));
                let mut transmitted = false;
                delivered
                    .transmit(async {
                        if repeat {
                            send_repeat(&mut writer).await?;
                        } else {
                            send_frame(&mut writer, &frame).await?;
                        }
                        transmitted = true;
                        Ok::<_, anyhow::Error>(())
                    })
                    .await?;
                if transmitted && !repeat {
                    last_sent = Some(frame);
                }
            }
        }
    }
    Ok(())
}

#[derive(Debug)]
pub(crate) struct MediaFailure(String);

impl std::fmt::Display for MediaFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for MediaFailure {}

// Decode fatal events at the pipe boundary. Queueing them would let EOF race
// the session and replace the actual diagnostic with "worker closed".
async fn next_event(
    reader: &mut tokio::io::Lines<impl tokio::io::AsyncBufRead + Unpin>,
) -> Result<Option<WorkerEvent>> {
    let Some(line) = reader
        .next_line()
        .await
        .context("Reading the media worker pipe")?
    else {
        return Ok(None);
    };
    let event: WorkerEvent =
        protocol::decode(line.as_bytes()).context("Decoding a media worker event")?;
    if let WorkerEvent::Fatal { message } = event {
        return Err(MediaFailure(message).into());
    }
    Ok(Some(event))
}

async fn read(
    reader: &mut tokio::io::Lines<impl tokio::io::AsyncBufRead + Unpin>,
    incoming: session::Incoming,
    ice: &Arc<Mutex<IceTracker>>,
) -> Result<()> {
    while let Some(event) = next_event(reader).await? {
        match event {
            WorkerEvent::IceState { state } => ice.lock().unwrap().record_state(state),
            WorkerEvent::Offer { .. } => bail!("Unexpected second media offer"),
            _ => incoming.send(event).await?,
        }
    }
    bail!("Media worker closed unexpectedly")
}

async fn handshake(
    opts: &Options,
    backend: &Backend,
    worker: &mut Worker,
    trace: &Trace,
    ice: &Arc<Mutex<IceTracker>>,
) -> Result<crate::tasks::Journal> {
    let config = MediaConfig {
        mic: opts.mic(),
        play: opts.play_audio(),
        report_voice: opts.idle_timeout.is_some(),
        system_audio: opts.system_audio(),
        mic_device: opts.mic_device(),
        speaker_device: opts.speaker_device(),
    };
    send(worker.stdin()?, &serde_json::to_vec(&config)?).await?;
    let sdp = loop {
        let event = next_event(&mut worker.reader)
            .await
            .context("Media startup failed")?
            .context("waterfall-rtc exited before signaling")?;
        // Failed setup can flush final audio statistics before the fatal event.
        match event {
            WorkerEvent::Offer { sdp } => break sdp,
            WorkerEvent::Stats { .. } => trace.record("stats", &event),
            _ => bail!("Expected a WebRTC offer"),
        }
    };
    let (answer, journal) =
        protocol::signal(opts, backend.screen, &backend.capture, trace, &sdp).await?;
    ice.lock().unwrap().record_remote_sdp(&answer);
    send(
        worker.stdin()?,
        &serde_json::to_vec(&Signaling::Answer { sdp: answer })?,
    )
    .await?;
    Ok(journal)
}

async fn finish_worker(worker: &mut Worker, trace: &Trace, ignore_status: bool) -> Result<()> {
    drop(worker.writer.take());
    let drained = async {
        while let Some(event) = next_event(&mut worker.reader).await? {
            if matches!(event, WorkerEvent::Stats { .. }) {
                trace.record("stats", &event);
            }
        }
        Ok(())
    }
    .await;
    let exited = worker
        .child
        .wait()
        .await
        .context("Waiting for waterfall-rtc");
    let status = exited.and_then(|status| {
        ensure!(
            ignore_status || drained.is_err() || status.success(),
            "waterfall-rtc exited with {status}"
        );
        Ok(())
    });
    with_cleanup(drained, status, "Reaping waterfall-rtc")
}

// Preflight and negotiation share a deadline. Release held input on every exit.
pub(crate) async fn run(
    opts: &Options,
    mut backend: Backend,
    trace: Trace,
    control: mpsc::Receiver<ControlCommand>,
    observer: mpsc::UnboundedSender<SessionEvent>,
    cancel: CancellationToken,
) -> Result<()> {
    let shutdown = cancel.cancelled();
    let mut lost = backend.control_lost();
    let limit = opts.limit();
    let deadline = async {
        match limit {
            Some(duration) => tokio::time::sleep(duration).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(shutdown, deadline);
    let start = async {
        backend
            .capture
            .frame()
            .await
            .context("Cannot capture the screen before connecting")?;
        Worker::media().context("Starting the media worker")
    };
    let started = tokio::select! {
        biased;
        _ = &mut shutdown => Ok(None),
        error = &mut lost => Err(error),
        _ = &mut deadline => Err(anyhow::anyhow!("Timed out checking screen capture")),
        worker = start => worker.map(Some),
    };
    let mut worker = match started {
        Ok(Some(worker)) => worker,
        other => {
            return with_cleanup(
                other.map(drop),
                backend.reset().await,
                "Restoring the desktop",
            );
        }
    };
    let ice = Arc::new(Mutex::new(IceTracker::default()));
    let (session, events, peer) = session::pair(opts, &trace, &backend.capture);
    let session = session
        .with_ice_tracker(Arc::clone(&ice))
        .with_observer(observer.clone());
    let ready = peer.ready;
    let mut writer = None;
    let result = {
        let exchange = async {
            let journal = handshake(opts, &backend, &mut worker, &trace, &ice).await?;
            let session = session.with_journal(journal);
            let stdin = worker.writer.take().context("Media input closed")?;
            let task = writer.insert(tokio::spawn(write(stdin, peer.outgoing, cancel.clone())));
            tokio::select! {
                biased;
                result = read(&mut worker.reader, peer.incoming, &ice) => result?,
                result = task => {
                    writer = None;
                    result.context("Joining media writer")?.context("Writing media packets")?;
                    bail!("Media writer ended unexpectedly");
                }
                result = session.run(&mut backend, events, control) => result?,
            }
            ensure!(
                *ready.borrow(),
                "{}",
                ice.lock()
                    .unwrap()
                    .format_startup_error("Connection closed before the session started")
            );
            Ok::<(), anyhow::Error>(())
        };
        tokio::select! {
            biased;
            _ = &mut shutdown => Ok(()),
            error = &mut lost => Err(error),
            result = exchange => result,
            _ = &mut deadline => {
                if *ready.borrow() {
                    if let Some(limit) = limit {
                        let msg = format!("Reached {}s session limit", limit.as_secs_f64());
                        let _ = observer.send(SessionEvent::Log(msg));
                    }
                    Ok(())
                } else {
                    Err(anyhow::anyhow!(
                        "{}",
                        ice.lock().unwrap()
                            .format_startup_error("Timed out before the session started")
                    ))
                }
            }
        }
    };

    // The session is ending. A later input-thread failure must be logged
    // by the thread itself instead of disappearing into an unpolled receiver.
    drop(lost);
    let cancelled = cancel.is_cancelled()
        || result
            .as_ref()
            .is_err_and(|e| e.is::<crate::backend::ControlUnavailable>());
    if cancelled {
        // Discard queued video immediately on local stop or loss of desktop access.
        if let Some(task) = writer.as_ref() {
            task.abort();
        }
        if let Err(e) = worker.child.start_kill() {
            tracing::warn!(io_kind=?e.kind(),"interrupting media worker");
        }
    }
    trace.record("end", &json!({"cancelled":cancelled}));
    let reported = result
        .as_ref()
        .is_err_and(|error| error.is::<MediaFailure>());
    let close = async {
        let finish = async {
            let drained = finish_worker(&mut worker, &trace, cancelled || reported).await;
            let written = match &mut writer {
                Some(task) => match task.await {
                    Err(e) if cancelled && e.is_cancelled() => Ok(()),
                    result => result.context("Joining media writer").and_then(|v| v),
                },
                None => Ok(()),
            };
            with_cleanup(drained, written, "Writing media packets")
        };
        match timeout(Duration::from_secs(3), finish).await {
            Ok(result) => result,
            Err(timeout) => {
                if let Some(task) = writer {
                    task.abort();
                }
                let result = Err(timeout).context("Timed out stopping waterfall-rtc");
                with_cleanup(
                    result,
                    worker.child.kill().await.map_err(Into::into),
                    "Terminating waterfall-rtc",
                )
            }
        }
    };
    let (closed, reset) = tokio::join!(close, backend.reset());
    let result = with_cleanup(result, reset, "Resetting desktop input");
    with_cleanup(result, closed, "Closing media worker")
}

#[cfg(test)]
mod tests;
