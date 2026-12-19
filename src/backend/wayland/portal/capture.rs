//! PipeWire stream negotiation, buffer ownership and frame caching.
use super::SessionCloser;
use super::video::{Frame, VideoLayout};
use crate::{
    backend::capture::{Dimensions, prepare_frame_from_rgba},
    frame::VideoFrame,
    protocol::Screen,
};
use anyhow::{Context, Result, anyhow, ensure};
use ashpd::desktop::screencast::Stream as PortalStream;
use pipewire::spa::buffer::{ChunkFlags, Data};
use pipewire::{
    channel as pw_channel,
    context::ContextRc,
    keys::{MEDIA_CATEGORY, MEDIA_ROLE, MEDIA_TYPE},
    main_loop::MainLoopRc,
    properties,
    spa::{
        param::{
            ParamType,
            format::{FormatProperties, MediaSubtype, MediaType},
            format_utils,
            video::{VideoFormat, VideoInfoRaw},
        },
        pod::{self, Pod, serialize::PodSerializer},
        utils::{Direction, Fraction, Rectangle, SpaTypes},
    },
    stream::{StreamFlags, StreamRc, StreamState},
};
use std::{
    io::Cursor as IoCursor,
    os::fd::OwnedFd,
    sync::{Arc, Condvar, Mutex},
    thread,
    time::Duration,
};
fn negotiate(param: &Pod) -> Result<VideoLayout> {
    let media = format_utils::parse_format(param).context("Parsing PipeWire media type")?;
    ensure!(
        media == (MediaType::Video, MediaSubtype::Raw),
        "Expected raw PipeWire video, received {media:?}"
    );
    let mut info = VideoInfoRaw::new();
    info.parse(param).context("Parsing PipeWire video format")?;
    VideoLayout::new(info)
}

fn copy_buffer(layout: &VideoLayout, planes: &mut [Data]) -> Result<Option<Frame>> {
    let plane = planes.first_mut().context("Missing PipeWire RGB plane")?;
    let chunk = plane.chunk();
    // Metadata-only updates are legal. A damaged buffer can also be skipped.
    if chunk.size() == 0 || chunk.flags().contains(ChunkFlags::CORRUPTED) {
        return Ok(None);
    }
    let offset = chunk.offset() as usize;
    let end = offset
        .checked_add(chunk.size() as usize)
        .context("PipeWire chunk overflow")?;
    let stride = chunk.stride();
    let bytes = plane
        .data()
        .context("PipeWire RGB plane is not mapped into CPU memory")?;
    let src = bytes
        .get(offset..end)
        .context("PipeWire chunk outside mapped buffer")?;
    layout.copy(src, stride).map(Some)
}

#[derive(Default)]
struct FrameSlot {
    latest: Option<Arc<Frame>>,
    error: Option<anyhow::Error>,
    closed: bool,
}

type SharedSlot = Arc<(Mutex<FrameSlot>, Condvar)>;

impl FrameSlot {
    // A closed or failed stream must never publish its cached last image.
    // The first observer receives the complete source chain, subsequent reads
    // still see a closed stream.
    fn wait(slot: &SharedSlot, max_wait: Duration) -> Result<Arc<Frame>> {
        let (lock, cv) = &**slot;
        let guard = lock.lock().unwrap();
        let (mut state, _) = cv
            .wait_timeout_while(guard, max_wait, |state| {
                state.latest.is_none() && !state.closed
            })
            .unwrap();
        if let Some(error) = state.error.take() {
            return Err(error.context("PipeWire capture failed"));
        }
        ensure!(!state.closed, "PipeWire capture stream closed");
        state
            .latest
            .clone()
            .context("Timed out waiting for a PipeWire frame")
    }
    fn close(slot: &SharedSlot, error: Option<anyhow::Error>) {
        let (lock, cv) = &**slot;
        let mut state = lock.lock().unwrap();
        state.closed = true;
        state.latest = None;
        if state.error.is_none() {
            state.error = error;
        }
        cv.notify_all();
    }
}

struct CachedPortalFrame {
    source: Arc<Frame>,
    target_dims: (u32, u32),

    frame: VideoFrame,
}

impl CachedPortalFrame {
    fn matches(&self, source: &Arc<Frame>, screen: Screen) -> bool {
        Arc::ptr_eq(&self.source, source) && self.target_dims == (screen.width, screen.height)
    }
}

struct PipeWireHandle {
    slot: SharedSlot,
    cache: Arc<Mutex<Option<CachedPortalFrame>>>,
    quit: Mutex<Option<pw_channel::Sender<()>>>,
    _session: Arc<SessionCloser>,
}

impl Drop for PipeWireHandle {
    fn drop(&mut self) {
        if let Some(quit) = self.quit.lock().unwrap().take() {
            let _ = quit.send(());
        }
    }
}

#[derive(Clone)]
pub struct PortalCapture {
    inner: Arc<PipeWireHandle>,
    pub logical_rect: Option<(i32, i32, u32, u32)>,
}

impl PortalCapture {
    pub(super) fn start(
        pw_fd: OwnedFd,
        stream: &PortalStream,
        session: Arc<SessionCloser>,
    ) -> Result<Self> {
        let node_id = stream.pipe_wire_node_id();
        let logical_rect = match (stream.position(), stream.size()) {
            (Some((x, y)), Some((w, h))) if w > 0 && h > 0 => Some((x, y, w as u32, h as u32)),
            (None, Some((w, h))) if w > 0 && h > 0 => Some((0, 0, w as u32, h as u32)),
            _ => None,
        };
        let slot = Arc::new((Mutex::new(FrameSlot::default()), Condvar::new()));
        let (quit_tx, quit_rx) = pw_channel::channel::<()>();
        let slot_thread = slot.clone();

        thread::Builder::new()
            .name("pipewire-capture".into())
            .spawn(move || {
                let result = run_pipewire_loop(pw_fd, node_id, slot_thread.clone(), quit_rx);
                FrameSlot::close(&slot_thread, result.err());
            })
            .context("Failed to spawn PipeWire capture thread")?;

        Ok(Self {
            inner: Arc::new(PipeWireHandle {
                slot,
                cache: Arc::new(Mutex::new(None)),
                quit: Mutex::new(Some(quit_tx)),
                _session: session,
            }),
            logical_rect,
        })
    }

    pub async fn wait_first_frame(&self, max_wait: Duration) -> Result<(u32, u32)> {
        let slot = self.inner.slot.clone();
        tokio::task::spawn_blocking(move || Ok(FrameSlot::wait(&slot, max_wait)?.dimensions()))
            .await
            .context("Waiting for the first PipeWire frame")?
    }

    pub async fn frame(&self, screen: Screen, dimensions: Dimensions) -> Result<VideoFrame> {
        let slot = self.inner.slot.clone();
        let cache = self.inner.cache.clone();
        tokio::task::spawn_blocking(move || {
            let image = FrameSlot::wait(&slot, Duration::from_secs(3))?;
            if let Some(cached) = cache.lock().unwrap().as_ref()
                && cached.matches(&image, screen)
            {
                *dimensions.write().unwrap() = image.dimensions();
                return Ok(cached.frame.clone());
            }
            let frame = prepare_frame_from_rgba(&image.decode()?, screen, Some(dimensions))?;
            *cache.lock().unwrap() = Some(CachedPortalFrame {
                source: image,
                target_dims: (screen.width, screen.height),
                frame: frame.clone(),
            });
            Ok(frame)
        })
        .await?
    }
}

fn run_pipewire_loop(
    pw_fd: OwnedFd,
    node_id: u32,
    slot: SharedSlot,
    quit_rx: pw_channel::Receiver<()>,
) -> Result<()> {
    pipewire::init();
    let main_loop = MainLoopRc::new(None).context("PipeWire main loop failed")?;
    let context = ContextRc::new(&main_loop, None).context("PipeWire context failed")?;
    let core = context
        .connect_fd_rc(pw_fd, None)
        .context("PipeWire connect_fd failed")?;

    let stream = StreamRc::new(
        core,
        "waterfall-capture",
        properties::properties! {
            *MEDIA_TYPE => "Video",
            *MEDIA_CATEGORY => "Capture",
            *MEDIA_ROLE => "Screen",
        },
    )
    .context("PipeWire stream creation failed")?;

    let slot_state = slot.clone();
    let slot_proc = slot.clone();
    let loop_err = main_loop.clone();
    let invalid_frame = main_loop.clone();

    let slot_format = slot.clone();
    let invalid_format = main_loop.clone();
    let _listener = stream
        .add_local_listener_with_user_data(None::<VideoLayout>)
        .state_changed(move |_, _, _, state| {
            let error = match state {
                StreamState::Error(message) => anyhow!(message),
                StreamState::Unconnected => anyhow!("PipeWire screen sharing disconnected"),
                StreamState::Paused => {
                    // Never serve a pre-pause desktop after sharing is suspended.
                    slot_state.0.lock().unwrap().latest = None;
                    return;
                }
                StreamState::Connecting | StreamState::Streaming => return,
            };
            FrameSlot::close(&slot_state, Some(error));
            loop_err.quit();
        })
        .param_changed(move |_, layout, id, param| {
            if id != ParamType::Format.as_raw() {
                return;
            }
            // Renegotiation invalidates both the layout and last frame.
            *layout = None;
            slot_format.0.lock().unwrap().latest = None;
            match param.map(negotiate).transpose() {
                Ok(next) => *layout = next,
                Err(error) => {
                    FrameSlot::close(
                        &slot_format,
                        Some(error.context("Negotiating PipeWire video")),
                    );
                    invalid_format.quit();
                }
            }
        })
        .process(move |stream, layout| {
            let Some(mut buffer) = stream.dequeue_buffer() else {
                return;
            };
            let Some(layout) = layout else { return };
            match copy_buffer(layout, buffer.datas_mut()) {
                Ok(None) => (),
                Ok(Some(image)) => {
                    let (lock, cv) = &*slot_proc;
                    let mut state = lock.lock().unwrap();
                    if !state.closed {
                        state.latest = Some(Arc::new(image));
                        cv.notify_all();
                    }
                }
                Err(error) => {
                    FrameSlot::close(&slot_proc, Some(error.context("Decoding a PipeWire frame")));
                    invalid_frame.quit();
                }
            }
        })
        .register()
        .context("PipeWire listener register failed")?;

    let obj = pod::object!(
        SpaTypes::ObjectParamFormat,
        ParamType::EnumFormat,
        pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
        pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        pod::property!(
            FormatProperties::VideoFormat,
            Choice,
            Enum,
            Id,
            VideoFormat::BGRA, // SPA enum default, followed by the full set of alternatives.
            VideoFormat::BGRA,
            VideoFormat::BGRx,
            VideoFormat::RGBA,
            VideoFormat::RGBx,
            VideoFormat::RGB,
            VideoFormat::BGR,
            VideoFormat::xRGB_210LE,
            VideoFormat::xBGR_210LE,
            VideoFormat::ARGB_210LE,
            VideoFormat::ABGR_210LE,
        ),
        pod::property!(
            FormatProperties::VideoSize,
            Choice,
            Range,
            Rectangle,
            Rectangle {
                width: 1920,
                height: 1080
            },
            Rectangle {
                width: 1,
                height: 1
            },
            Rectangle {
                width: 16384,
                height: 16384
            }
        ),
        pod::property!(
            FormatProperties::VideoFramerate,
            Choice,
            Range,
            Fraction,
            Fraction { num: 30, denom: 1 },
            Fraction { num: 0, denom: 1 },
            Fraction { num: 120, denom: 1 }
        ),
    );
    let pod_bytes = PodSerializer::serialize(IoCursor::new(Vec::new()), &pod::Value::Object(obj))
        .map_err(|e| anyhow!("PipeWire pod serialization failed: {e:?}"))?
        .0
        .into_inner();
    let mut params = [Pod::from_bytes(&pod_bytes).context("Invalid PipeWire format pod")?];

    stream
        .connect(
            Direction::Input,
            Some(node_id),
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS,
            &mut params,
        )
        .context("PipeWire stream connect failed")?;

    let loop_quit = main_loop.clone();
    let _quit_attach = quit_rx.attach(main_loop.loop_(), move |_| {
        loop_quit.quit();
    });

    main_loop.run();
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    fn layout(width: u32, height: u32, format: VideoFormat) -> VideoLayout {
        let mut info = VideoInfoRaw::new();
        info.set_size(Rectangle { width, height });
        info.set_format(format);
        VideoLayout::new(info).unwrap()
    }

    fn test_frame(width: u32, height: u32) -> Arc<Frame> {
        Arc::new(
            layout(width, height, VideoFormat::RGBA)
                .copy(&vec![42; (width * height * 4) as usize], 0)
                .unwrap(),
        )
    }

    #[test]
    fn closure_invalidates_cached_pixels_and_preserves_first_failure() {
        let slot = SharedSlot::default();
        slot.0.lock().unwrap().latest = Some(test_frame(3, 4));
        assert_eq!(
            FrameSlot::wait(&slot, Duration::ZERO).unwrap().dimensions(),
            (3, 4)
        );
        let cause = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        FrameSlot::close(&slot, Some(cause.into()));
        FrameSlot::close(&slot, None);
        let error = FrameSlot::wait(&slot, Duration::ZERO).err().unwrap();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert!(
            FrameSlot::wait(&slot, Duration::ZERO)
                .err()
                .unwrap()
                .to_string()
                .contains("closed")
        );
    }

    #[test]
    fn startup_timeout_is_distinct_from_stream_closure() {
        let slot = SharedSlot::default();
        assert!(
            FrameSlot::wait(&slot, Duration::ZERO)
                .err()
                .unwrap()
                .to_string()
                .contains("Timed out")
        );
        FrameSlot::close(&slot, None);
        assert!(
            FrameSlot::wait(&slot, Duration::ZERO)
                .err()
                .unwrap()
                .to_string()
                .contains("closed")
        );
    }

    #[test]
    fn copy_video_frame_handles_bgra_bgrx_rgb_and_padded_stride() -> Result<()> {
        // 2x2 BGRA with padded stride of 12 bytes (row_bytes = 8, 4 bytes padding)
        let mut bgra = vec![0xAA; 24];
        // Row 0: (B=10, G=20, R=30, A=255), (B=40, G=50, R=60, A=128)
        bgra[0..8].copy_from_slice(&[10, 20, 30, 255, 40, 50, 60, 128]);
        // Row 1 at offset 12: (B=70, G=80, R=90, A=64), (B=1, G=2, R=3, A=0)
        bgra[12..20].copy_from_slice(&[70, 80, 90, 64, 1, 2, 3, 0]);

        let img = layout(2, 2, VideoFormat::BGRA).copy(&bgra, 12)?.decode()?;
        assert_eq!(img.get_pixel(0, 0).0, [30, 20, 10, 255]);
        assert_eq!(img.get_pixel(1, 0).0, [60, 50, 40, 128]);
        assert_eq!(img.get_pixel(0, 1).0, [90, 80, 70, 64]);
        assert_eq!(img.get_pixel(1, 1).0, [3, 2, 1, 0]);

        let bgrx = layout(2, 2, VideoFormat::BGRx).copy(&bgra, 12)?.decode()?;
        assert_eq!(bgrx.get_pixel(1, 1).0, [3, 2, 1, 255]);

        let rgb = [11u8, 22, 33, 44, 55, 66, 0xFF, 0xFF, 77, 88, 99, 1, 2, 3];
        let rgb_img = layout(2, 2, VideoFormat::RGB).copy(&rgb, 8)?.decode()?;
        assert_eq!(rgb_img.get_pixel(0, 0).0, [11, 22, 33, 255]);
        assert_eq!(rgb_img.get_pixel(1, 1).0, [1, 2, 3, 255]);

        assert!(layout(2, 2, VideoFormat::RGBA).copy(&[0; 4], 8).is_err());
        Ok(())
    }

    #[test]
    fn cached_portal_frame_tracks_source_and_size() -> Result<()> {
        let src_a = test_frame(64, 32);
        let src_b = test_frame(64, 32);
        let screen = Screen {
            width: 64,
            height: 32,
            ink: false,
        };
        let other_screen = Screen {
            width: 32,
            height: 16,
            ink: false,
        };

        let frame = prepare_frame_from_rgba(&src_a.decode()?, screen, None)?;
        let cached = CachedPortalFrame {
            source: src_a.clone(),
            target_dims: (screen.width, screen.height),

            frame,
        };
        assert!(cached.matches(&src_a, screen));
        assert!(!cached.matches(&src_b, screen));
        assert!(!cached.matches(&src_a, other_screen));

        Ok(())
    }
}
