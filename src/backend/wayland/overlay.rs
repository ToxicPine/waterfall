//! Click-through Wayland layer-shell surfaces with empty input regions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutputTarget {
    Name(String),
    Rect {
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    },
}

use std::{
    fs::File,
    io::{ErrorKind, Write},
    os::fd::AsFd,
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, ensure};
use tiny_skia::{Color as SkiaColor, Pixmap};
use tokio::{io::unix::AsyncFd, sync::mpsc};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle,
    backend::WaylandError,
    delegate_dispatch, delegate_noop,
    globals::{GlobalList, GlobalListContents, registry_queue_init},
    protocol::{
        wl_buffer::{self, WlBuffer},
        wl_compositor::WlCompositor,
        wl_output::{self, WlOutput},
        wl_region::WlRegion,
        wl_registry,
        wl_shm::{self, WlShm},
        wl_shm_pool::WlShmPool,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::{
    wp::{
        fractional_scale::v1::client::{
            wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1,
            wp_fractional_scale_v1::{self, WpFractionalScaleV1},
        },
        viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter},
    },
    xdg::xdg_output::zv1::client::{
        zxdg_output_manager_v1::ZxdgOutputManagerV1,
        zxdg_output_v1::{self, ZxdgOutputV1},
    },
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

use crate::{
    ink::{Ink, PaintScratch, View, pixmap_to_bgra_in_place},
    protocol::Screen,
    renderer::Request,
};

#[derive(Clone, Debug)]
struct OutputInfo {
    global_name: u32,
    output: WlOutput,
    name: Option<String>,
    logical_pos: Option<(i32, i32)>,
    logical_size: Option<(u32, u32)>,
}

#[derive(Default)]
pub struct WaylandOutputs {
    outputs: Vec<OutputInfo>,
}

struct State {
    outputs: WaylandOutputs,
    dimensions: (u32, u32),
    scale_120: u32,
    resized: bool,
    closed: bool,
}

impl Default for State {
    fn default() -> Self {
        Self {
            outputs: WaylandOutputs::default(),
            dimensions: (0, 0),
            scale_120: 120,
            resized: false,
            closed: false,
        }
    }
}

impl AsMut<WaylandOutputs> for State {
    fn as_mut(&mut self) -> &mut WaylandOutputs {
        &mut self.outputs
    }
}

delegate_dispatch!(State: [WlOutput: usize] => WaylandOutputs);
delegate_dispatch!(State: [ZxdgOutputV1: usize] => WaylandOutputs);
delegate_noop!(State: ignore WlCompositor);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore WlRegion);
delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlShmPool);
delegate_noop!(State: ignore ZwlrLayerShellV1);
delegate_noop!(State: ignore ZxdgOutputManagerV1);
delegate_noop!(State: ignore WpFractionalScaleManagerV1);
delegate_noop!(State: ignore WpViewporter);
delegate_noop!(State: ignore WpViewport);

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl<D> Dispatch<WlOutput, usize, D> for WaylandOutputs
where
    D: Dispatch<WlOutput, usize> + AsMut<WaylandOutputs>,
{
    fn event(
        state: &mut D,
        _: &WlOutput,
        event: wl_output::Event,
        &idx: &usize,
        _: &Connection,
        _: &QueueHandle<D>,
    ) {
        if let wl_output::Event::Name { name } = event
            && let Some(info) = state.as_mut().outputs.get_mut(idx)
        {
            info.name = Some(name);
        }
    }
}

impl<D> Dispatch<ZxdgOutputV1, usize, D> for WaylandOutputs
where
    D: Dispatch<ZxdgOutputV1, usize> + AsMut<WaylandOutputs>,
{
    fn event(
        state: &mut D,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        &idx: &usize,
        _: &Connection,
        _: &QueueHandle<D>,
    ) {
        let Some(info) = state.as_mut().outputs.get_mut(idx) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::Name { name } => {
                if info.name.is_none() {
                    info.name = Some(name);
                }
            }
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                info.logical_pos = Some((x, y));
            }
            zxdg_output_v1::Event::LogicalSize { width, height } if width > 0 && height > 0 => {
                info.logical_size = Some((width as u32, height as u32));
            }
            _ => {}
        }
    }
}

impl Dispatch<WpFractionalScaleV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event
            && scale > 0
            && state.scale_120 != scale
        {
            state.scale_120 = scale;
            state.resized = true;
        }
    }
}

impl Dispatch<WlBuffer, ()> for State {
    fn event(
        _: &mut Self,
        buffer: &WlBuffer,
        event: wl_buffer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            buffer.destroy();
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for State {
    fn event(
        state: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure {
                serial,
                width,
                height,
            } => {
                layer.ack_configure(serial);
                state.resized |= state.dimensions != (width, height);
                state.dimensions = (width, height);
            }
            zwlr_layer_surface_v1::Event::Closed => state.closed = true,
            _ => {}
        }
    }
}

pub(crate) fn scaled_buffer_size(logical_w: u32, logical_h: u32, scale_120: u32) -> (u32, u32) {
    if scale_120 == 0 || scale_120 == 120 {
        return (logical_w, logical_h);
    }
    let scale = f64::from(scale_120) / 120.0;
    let w = (f64::from(logical_w) * scale).round().max(1.0) as u32;
    let h = (f64::from(logical_h) * scale).round().max(1.0) as u32;
    (w, h)
}

type OutputSummary<'a> = (Option<&'a str>, Option<(i32, i32)>, Option<(u32, u32)>);

fn select_output_index(outputs: &[OutputSummary<'_>], target: &OutputTarget) -> Option<usize> {
    match target {
        OutputTarget::Name(name) => outputs
            .iter()
            .position(|(n, _, _)| n.is_some_and(|candidate| candidate == name)),
        OutputTarget::Rect {
            x,
            y,
            width,
            height,
        } => outputs
            .iter()
            .position(|(_, pos, size)| *pos == Some((*x, *y)) && *size == Some((*width, *height)))
            .or_else(|| {
                outputs
                    .iter()
                    .position(|(_, _, size)| *size == Some((*width, *height)))
            }),
    }
}

impl WaylandOutputs {
    pub fn discover<D>(globals: &GlobalList, queue: &mut EventQueue<D>, state: &mut D) -> Result<()>
    where
        D: Dispatch<WlOutput, usize>
            + Dispatch<ZxdgOutputV1, usize>
            + Dispatch<ZxdgOutputManagerV1, ()>
            + AsMut<Self>
            + 'static,
    {
        let q = queue.handle();
        let outputs = &mut state.as_mut().outputs;
        let xdg_output_mgr: Option<ZxdgOutputManagerV1> = globals.bind(&q, 1..=3, ()).ok();
        let mut xdg_outputs = Vec::new();
        globals.contents().with_list(|list| {
            for g in list.iter().filter(|g| g.interface == "wl_output") {
                let version = g.version.min(4);
                let idx = outputs.len();
                let wl_out: WlOutput = globals.registry().bind(g.name, version, &q, idx);
                if let Some(mgr) = &xdg_output_mgr {
                    xdg_outputs.push(mgr.get_xdg_output(&wl_out, &q, idx));
                }
                outputs.push(OutputInfo {
                    global_name: g.name,
                    output: wl_out,
                    name: None,
                    logical_pos: None,
                    logical_size: None,
                });
            }
        });
        queue.roundtrip(state)?;
        for xdg in xdg_outputs {
            xdg.destroy();
        }
        Ok(())
    }

    fn find(&self, target: &OutputTarget) -> Option<&OutputInfo> {
        let summary: Vec<_> = self
            .outputs
            .iter()
            .map(|o| (o.name.as_deref(), o.logical_pos, o.logical_size))
            .collect();
        select_output_index(&summary, target).map(|idx| &self.outputs[idx])
    }

    pub fn named(&self, name: &str) -> Result<(&WlOutput, u32)> {
        self.find(&OutputTarget::Name(name.to_owned()))
            .map(|info| (&info.output, info.global_name))
            .with_context(|| format!("Output {name} missing from Wayland registry"))
    }
}

const FRAME_INTERVAL: Duration = Duration::from_millis(25);

pub struct Overlay {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    layer: ZwlrLayerSurfaceV1,
    surface: WlSurface,
    viewport: Option<WpViewport>,
    fractional: Option<WpFractionalScaleV1>,
    shm: WlShm,
    ink: Ink,
    visible: bool,
    view: Option<View>,
    next_frame: Option<Instant>,
    scratch: Option<FrameScratch>,
}

pub(super) fn capabilities() -> Result<super::route::Capabilities> {
    let conn = super::connect()?;
    let (globals, _) = registry_queue_init::<State>(&conn)?;
    Ok(globals
        .contents()
        .with_list(super::route::Capabilities::from_globals))
}

fn next_animation_deadline(previous: Option<Instant>, now: Instant, end: Instant) -> Instant {
    let step = match previous {
        Some(deadline) if deadline > now => deadline.min(now + FRAME_INTERVAL),
        Some(deadline) if deadline + FRAME_INTERVAL > now => deadline + FRAME_INTERVAL,
        _ => now + FRAME_INTERVAL,
    };
    step.min(end).max(now + Duration::from_millis(1))
}

// Each wl_shm frame gets a fresh file. Leave transparent blocks sparse and
// combine adjacent ink blocks into a single write.
fn write_animated_frame(file: &File, bgra: &[u8]) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;

    const BLANK: &[u8] = &[0; 4096];
    file.set_len(bgra.len() as u64)?;
    let mut start = None;
    for (index, block) in bgra.chunks(BLANK.len()).enumerate() {
        let offset = index * BLANK.len();
        if block != &BLANK[..block.len()] {
            start.get_or_insert(offset);
        } else if let Some(from) = start.take() {
            file.write_all_at(&bgra[from..offset], from as u64)?;
        }
    }
    if let Some(from) = start {
        file.write_all_at(&bgra[from..], from as u64)?;
    }
    Ok(())
}

/// Inputs for a single presentation. The compositor may resize between frames.
#[derive(Clone, Copy)]
struct FrameSpec {
    size: (u32, u32),
    visible: bool,
    view: Option<View>,
}

/// Retain buffers only while animating. Neither the frame nor the masked
/// layer is authoritative after it has been copied into shared memory.
struct FrameScratch {
    pixels: Pixmap,
    layers: PaintScratch,
}

fn render_frame(
    ink: &Ink,
    spec: FrameSpec,
    scratch: &mut Option<FrameScratch>,
    previous_deadline: Option<Instant>,
    now: Instant,
) -> Result<(File, Option<Instant>)> {
    let FrameSpec {
        size: (width, height),
        visible,
        view,
    } = spec;
    let mut file = match &crate::environment::get().runtime_dir {
        Some(dir) => tempfile::tempfile_in(dir)?,
        None => tempfile::tempfile_in(&crate::environment::get().temp_dir)?,
    };
    if visible && !ink.is_empty() {
        let mut frame = match scratch.take() {
            Some(mut frame) if frame.pixels.width() == width && frame.pixels.height() == height => {
                frame.pixels.fill(SkiaColor::TRANSPARENT);
                frame
            }
            _ => FrameScratch {
                pixels: Pixmap::new(width, height).context("Failed to allocate overlay buffer")?,
                layers: PaintScratch::default(),
            },
        };
        let next_frame = ink
            .paint_at(&mut frame.pixels, view, now, &mut frame.layers)?
            .map(|end| next_animation_deadline(previous_deadline, now, end));
        pixmap_to_bgra_in_place(&mut frame.pixels);
        if next_frame.is_some() {
            write_animated_frame(&file, frame.pixels.data())?;
            *scratch = Some(frame);
        } else {
            file.write_all(frame.pixels.data())?;
        }
        Ok((file, next_frame))
    } else {
        *scratch = None;
        // A fresh file reads as transparent ARGB without painting or copying pixels.
        file.set_len(u64::from(width) * u64::from(height) * 4)?;
        Ok((file, None))
    }
}

impl Overlay {
    pub fn open(
        screen: Screen,
        target: Option<&OutputTarget>,
        view: Option<View>,
        visible: bool,
        typewriter: bool,
    ) -> Result<Self> {
        let conn = super::connect()?;
        let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
        let q = queue.handle();
        let compositor: WlCompositor = globals.bind(&q, 1..=4, ())?;
        let shm: WlShm = globals.bind(&q, 1..=1, ())?;
        let shell: ZwlrLayerShellV1 = globals
            .bind(&q, 1..=4, ())
            .context("Missing wlr-layer-shell")?;
        let mut state = State::default();
        let output = if let Some(target) = target {
            WaylandOutputs::discover(&globals, &mut queue, &mut state)?;
            match target {
                OutputTarget::Name(name) => Some(state.outputs.named(name)?.0),
                OutputTarget::Rect { .. } => state.outputs.find(target).map(|info| &info.output),
            }
        } else {
            None
        };

        let surface = compositor.create_surface(&q, ());
        let region = compositor.create_region(&q, ());
        surface.set_input_region(Some(&region));
        region.destroy();

        let (viewport, fractional) = if let (Ok(vp_mgr), Ok(fs_mgr)) = (
            globals.bind::<WpViewporter, _, _>(&q, 1..=1, ()),
            globals.bind::<WpFractionalScaleManagerV1, _, _>(&q, 1..=1, ()),
        ) {
            let vp = vp_mgr.get_viewport(&surface, &q, ());
            let fs = fs_mgr.get_fractional_scale(&surface, &q, ());
            (Some(vp), Some(fs))
        } else {
            (None, None)
        };

        let layer = shell.get_layer_surface(
            &surface,
            output,
            Layer::Overlay,
            "waterfall-overlay".into(),
            &q,
            (),
        );
        layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::None);
        layer.set_size(0, 0);
        surface.commit();
        queue.roundtrip(&mut state)?;
        while !state.resized && !state.closed {
            queue.blocking_dispatch(&mut state)?;
        }
        let mut overlay = Self {
            conn,
            queue,
            state,
            layer,
            surface,
            viewport,
            fractional,
            shm,
            ink: Ink::with_typewriter(screen.width, screen.height, typewriter),
            visible,
            view,
            next_frame: None,
            scratch: None,
        };
        overlay.redraw(visible)?;
        overlay.queue.roundtrip(&mut overlay.state)?;
        ensure!(!overlay.state.closed, "Compositor rejected the overlay");
        Ok(overlay)
    }

    fn redraw_ink(&mut self) -> Result<()> {
        if self.visible {
            self.redraw(true)?;
        }
        Ok(())
    }

    fn redraw(&mut self, visible: bool) -> Result<()> {
        let (logical_w, logical_h) = self.state.dimensions;
        ensure!(
            logical_w > 0
                && logical_h > 0
                && u64::from(logical_w) * u64::from(logical_h) <= 64 * 1024 * 1024,
            "Invalid overlay dimensions"
        );
        let (buf_w, buf_h) = if let Some(viewport) = &self.viewport {
            viewport.set_destination(logical_w as i32, logical_h as i32);
            scaled_buffer_size(logical_w, logical_h, self.state.scale_120)
        } else {
            (logical_w, logical_h)
        };
        ensure!(
            buf_w > 0 && buf_h > 0 && u64::from(buf_w) * u64::from(buf_h) <= 64 * 1024 * 1024,
            "Invalid scaled overlay dimensions"
        );
        let (w, h) = (buf_w as i32, buf_h as i32);
        let (file, next_frame) = render_frame(
            &self.ink,
            FrameSpec {
                size: (buf_w, buf_h),
                visible,
                view: self.view,
            },
            &mut self.scratch,
            self.next_frame,
            Instant::now(),
        )?;
        let stride = w * 4;
        let q = self.queue.handle();
        let pool = self.shm.create_pool(file.as_fd(), stride * h, &q, ());
        let buffer = pool.create_buffer(0, w, h, stride, wl_shm::Format::Argb8888, &q, ());
        pool.destroy();
        self.surface.attach(Some(&buffer), 0, 0);
        self.surface
            .damage(0, 0, logical_w as i32, logical_h as i32);
        self.surface.commit();
        self.queue.flush()?;
        self.visible = visible;
        self.next_frame = next_frame;
        self.state.resized = false;
        Ok(())
    }

    pub async fn run(mut self, mut requests: mpsc::Receiver<Request>) -> Result<()> {
        let fd = self.conn.as_fd().try_clone_to_owned()?;
        // SAFETY: AsyncFd exclusively owns this duplicate for the entire registration.
        let socket = unsafe { AsyncFd::register(fd)? };
        loop {
            self.queue.dispatch_pending(&mut self.state)?;
            ensure!(!self.state.closed, "Overlay closed by the compositor");
            if self.state.resized {
                self.redraw(self.visible)?;
            }
            self.queue.flush()?;
            let Some(read) = self.queue.prepare_read() else {
                continue;
            };
            let next_frame = self
                .next_frame
                .filter(|_| self.visible && self.ink.typewriter_enabled());
            tokio::select! {
                _ = async { tokio::time::sleep_until(next_frame.unwrap().into()).await }, if next_frame.is_some() => {
                    drop(read);
                    self.redraw_ink()?;
                }
                ready = socket.readable() => {
                    let mut ready = ready?;
                    match read.read() {
                        // libwayland can report success on EAGAIN or consume only internal events.
                        Ok(0) if rustix::io::ioctl_fionread(socket.get_ref())? == 0 => ready.clear_ready(),
                        Ok(_) => {}
                        Err(WaylandError::Io(e)) if e.kind()==ErrorKind::WouldBlock => ready.clear_ready(),
                        Err(e) => return Err(e.into()),
                    }
                }
                request = requests.recv() => {
                    drop(read);
                    match request {
                        None=>break,
                        Some(Request::Typewriter(enabled, reply)) => {
                            self.ink.set_typewriter(enabled);
                            let result = if !enabled && self.next_frame.take().is_some() {
                                self.scratch = None;
                                self.redraw_ink()
                            } else {
                                Ok(())
                            };
                            let _ = reply.send(result);
                        }
                        Some(Request::Visible(visible,reply)) => {
                            let result = if self.visible == visible { Ok(()) } else { self.redraw(visible) };
                            let _ = reply.send(result);
                        }
                        Some(Request::Apply(cmd,reply)) => {
                            let result = self.ink.apply(&cmd).and_then(|_| self.redraw_ink());
                            let _ = reply.send(result);
                        }
                        Some(Request::Status(text,tone,reply)) => {
                            self.ink.set_status(text,tone.tone());
                            let _ = reply.send(self.redraw_ink());
                        }
                        Some(Request::Reset(reply)) => {
                            self.ink.reset();
                            self.next_frame = None;
                            self.scratch = None;
                            let was_visible = self.visible;
                            self.visible = true;
                            let result = if was_visible {
                                self.redraw(true)
                            } else {
                                Ok(())
                            };
                            let _ = reply.send(result);
                        }
                    }
                }
            }
        }
        if let Some(fs) = self.fractional.take() {
            fs.destroy();
        }
        if let Some(vp) = self.viewport.take() {
            vp.destroy();
        }
        self.layer.destroy();
        self.surface.destroy();
        self.queue.flush()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_matching_handles_name_exact_rect_and_size_fallback() {
        let outputs = [
            (Some("DP-1"), Some((0, 0)), Some((1920, 1080))),
            (Some("DP-2"), Some((1920, 0)), Some((2560, 1440))),
        ];
        assert_eq!(
            select_output_index(&outputs, &OutputTarget::Name("DP-2".into())),
            Some(1)
        );
        assert_eq!(
            select_output_index(
                &outputs,
                &OutputTarget::Rect {
                    x: 1920,
                    y: 0,
                    width: 2560,
                    height: 1440
                }
            ),
            Some(1)
        );
        assert_eq!(
            select_output_index(
                &outputs,
                &OutputTarget::Rect {
                    x: 100,
                    y: 100,
                    width: 2560,
                    height: 1440
                }
            ),
            Some(1)
        );
        assert_eq!(
            select_output_index(&outputs, &OutputTarget::Name("HDMI-1".into())),
            None
        );
    }

    #[test]
    fn fractional_scale_computes_physical_buffer_size() {
        assert_eq!(scaled_buffer_size(1920, 1080, 120), (1920, 1080));
        assert_eq!(scaled_buffer_size(1920, 1080, 150), (2400, 1350));
        assert_eq!(scaled_buffer_size(1920, 1080, 180), (2880, 1620));
        assert_eq!(scaled_buffer_size(1920, 1080, 240), (3840, 2160));
    }

    #[test]
    fn hidden_or_empty_frame_file_is_transparent() -> Result<()> {
        use std::io::{Read, Seek, SeekFrom};

        let read_all = |mut file: File| -> Result<Vec<u8>> {
            file.seek(SeekFrom::Start(0))?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            Ok(bytes)
        };

        let now = Instant::now();
        let mut scratch = None;
        let mut ink = Ink::new(64, 32);
        let (file, next) = render_frame(
            &ink,
            FrameSpec {
                size: (64, 32),
                visible: true,
                view: None,
            },
            &mut scratch,
            None,
            now,
        )?;
        assert!(next.is_none() && scratch.is_none());
        let empty = read_all(file)?;
        assert_eq!(empty.len(), 64 * 32 * 4);
        assert!(empty.iter().all(|&b| b == 0));

        ink.apply(&serde_json::json!({
            "type": "computer.ink",
            "tool": "pen",
            "color": "cyan",
            "size": 6,
            "points": ["8,8", "56,24"]
        }))?;
        let (file, next) = render_frame(
            &ink,
            FrameSpec {
                size: (64, 32),
                visible: false,
                view: None,
            },
            &mut scratch,
            None,
            now,
        )?;
        assert!(next.is_none() && scratch.is_none());
        let hidden = read_all(file)?;
        assert_eq!(hidden.len(), 64 * 32 * 4);
        assert!(hidden.iter().all(|&b| b == 0));

        let (file, next) = render_frame(
            &ink,
            FrameSpec {
                size: (64, 32),
                visible: true,
                view: None,
            },
            &mut scratch,
            None,
            now,
        )?;
        assert!(next.is_none() && scratch.is_none());
        let shown = read_all(file)?;
        assert_eq!(shown.len(), 64 * 32 * 4);
        assert!(shown.iter().any(|&b| b != 0));
        Ok(())
    }

    #[test]
    fn next_animation_deadline_paces_frames_and_clamps_to_settle() {
        let t0 = Instant::now();
        let end = t0 + Duration::from_millis(200);
        let first = next_animation_deadline(None, t0, end);
        assert_eq!(first, t0 + FRAME_INTERVAL);

        // Drift-free stepping when waking slightly after deadline.
        let second = next_animation_deadline(Some(first), first + Duration::from_millis(2), end);
        assert_eq!(second, first + FRAME_INTERVAL);

        // Long stall skips missed frames instead of bursting.
        let stalled = t0 + Duration::from_millis(120);
        assert_eq!(
            next_animation_deadline(Some(first), stalled, end),
            stalled + FRAME_INTERVAL
        );

        // Final tick clamps to exact settle instant, with a 1ms minimum floor.
        let near = end - Duration::from_millis(10);
        assert_eq!(next_animation_deadline(None, near, end), end);
        let tiny = end - Duration::from_micros(200);
        assert_eq!(
            next_animation_deadline(None, tiny, end),
            tiny + Duration::from_millis(1)
        );
    }

    #[test]
    fn sparse_animation_preserves_empty_gaps_and_partial_final_blocks() -> Result<()> {
        use std::io::Read;
        let mut frame = vec![0; 6 * 4096 + 12];
        for index in [4096, 3 * 4096 - 1, 4 * 4096, frame.len() - 1] {
            frame[index] = 0xff;
        }
        let mut file = tempfile::tempfile()?;
        write_animated_frame(&file, &frame)?;
        let mut actual = Vec::new();
        file.read_to_end(&mut actual)?;
        assert_eq!(actual, frame);
        Ok(())
    }

    #[test]
    fn typewriter_render_frame_stops_when_disabled_hidden_or_settled() -> Result<()> {
        use std::io::{Read, Seek, SeekFrom};

        let read_all = |mut file: File| -> Result<Vec<u8>> {
            file.seek(SeekFrom::Start(0))?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)?;
            Ok(bytes)
        };

        let t0 = Instant::now();
        let mut scratch = None;
        let mut ink = Ink::with_typewriter(320, 120, true);
        ink.apply_at(
            &serde_json::json!({
                "type": "computer.ink",
                "tool": "text1",
                "color": "cyan",
                "size": 24,
                "points": [[40, 20]],
                "text": "Hello typewriter"
            }),
            t0,
        )?;

        // Enabled + visible schedules a timer and reuses scratch while animating.
        let (_, active_next) = render_frame(
            &ink,
            FrameSpec {
                size: (320, 120),
                visible: true,
                view: None,
            },
            &mut scratch,
            None,
            t0,
        )?;
        assert!(active_next.is_some() && scratch.is_some());

        // Partial erasure during reveal persists across hide/show and settling.
        ink.apply_at(
            &serde_json::json!({
                "type": "computer.ink",
                "tool": "eraser",
                "size": 20,
                "points": [[60, 40]]
            }),
            t0 + Duration::from_millis(20),
        )?;

        // Hiding cancels the timer, drops scratch, and emits a fully transparent buffer.
        let (hidden_file, hidden_next) = render_frame(
            &ink,
            FrameSpec {
                size: (320, 120),
                visible: false,
                view: None,
            },
            &mut scratch,
            active_next,
            t0 + Duration::from_millis(25),
        )?;
        assert!(hidden_next.is_none() && scratch.is_none());
        assert!(read_all(hidden_file)?.iter().all(|&b| b == 0));

        // Restoring mid-reveal resumes with the erased pixel still clear.
        let (resumed_file, resumed_next) = render_frame(
            &ink,
            FrameSpec {
                size: (320, 120),
                visible: true,
                view: None,
            },
            &mut scratch,
            None,
            t0 + Duration::from_millis(40),
        )?;
        assert!(resumed_next.is_some());
        let resumed = read_all(resumed_file)?;
        let idx = (40 * 320 + 60) * 4;
        assert_eq!(resumed[idx + 3], 0);

        // Settled frame drops timer and scratch and keeps the erased pixel transparent.
        let (settled_file, settled_next) = render_frame(
            &ink,
            FrameSpec {
                size: (320, 120),
                visible: true,
                view: None,
            },
            &mut scratch,
            resumed_next,
            t0 + Duration::from_secs(5),
        )?;
        assert!(settled_next.is_none() && scratch.is_none());
        let settled = read_all(settled_file)?;
        assert_eq!(settled[idx + 3], 0);
        assert!(settled.iter().any(|&b| b != 0));
        Ok(())
    }
}
