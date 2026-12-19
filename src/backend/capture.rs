//! Session capture, target selection and frame conversion.
use super::{display::Compositor, wayland::monitor::DisplayTarget};
use crate::{frame::VideoFrame, protocol::Screen};
use anyhow::{Context, Result, bail, ensure};
use image::{RgbImage, RgbaImage, imageops::FilterType};
use std::{
    sync::{Arc, RwLock},
    time::Duration,
};

pub type Dimensions = Arc<RwLock<(u32, u32)>>;
pub(crate) fn scale_screen(width: u32, height: u32) -> Result<Screen> {
    ensure!(
        (1..=65536).contains(&width) && (1..=65536).contains(&height),
        "Invalid monitor size"
    );
    let scaled_width = (f64::from(width) * 720.0 / f64::from(height)).round() as u32;
    ensure!(
        (2..=8192).contains(&scaled_width),
        "Unsupported display aspect ratio"
    );
    Ok(Screen {
        width: scaled_width.next_multiple_of(2),
        height: 720,
        ink: false,
    })
}

pub(crate) enum CaptureTarget {
    Wayland(DisplayTarget),
    Fixed,
}

impl CaptureTarget {
    pub(crate) fn epoch(&self) -> u64 {
        match self {
            Self::Wayland(target) => target.epoch,
            Self::Fixed => 0,
        }
    }
}

type Display = tokio::sync::watch::Receiver<Option<DisplayTarget>>;

#[derive(Clone)]
pub(crate) enum Source {
    #[cfg(test)]
    Unavailable(Arc<std::sync::atomic::AtomicUsize>),
    #[cfg(test)]
    Solid,
    #[cfg(test)]
    Frames(tokio::sync::mpsc::UnboundedSender<tokio::sync::oneshot::Sender<Result<RgbImage>>>),
    Wayland(Display),
    X11(Arc<super::x11::Desktop>),
}

#[derive(Clone)]
pub struct Capture {
    source: Source,
}

impl Capture {
    pub(crate) fn new(source: Source) -> Self {
        Self { source }
    }

    // A stalled WebRTC consumer may leave a button down without requesting a
    // new frame. Invalidate this session even while delivery is backpressured.

    pub(crate) async fn x11_layout_changed(&self) -> Result<()> {
        let Source::X11(desktop) = &self.source else {
            return std::future::pending().await;
        };
        loop {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let desktop = desktop.clone();
            tokio::task::spawn_blocking(move || desktop.check()).await??;
        }
    }

    pub(crate) async fn display_changed(&mut self) -> Result<()> {
        if let Source::Wayland(target) = &mut self.source {
            target.changed().await.context("Display unavailable")
        } else {
            std::future::pending().await
        }
    }

    pub(crate) fn current_epoch(&self) -> Option<u64> {
        match &self.source {
            Source::Wayland(display) if display.is_closed() => None,
            Source::Wayland(display) => display.borrow().as_ref().map(|target| target.epoch),
            _ => Some(0),
        }
    }

    pub(crate) async fn wait_target(&mut self) -> Result<CaptureTarget> {
        let Source::Wayland(display) = &mut self.source else {
            return Ok(CaptureTarget::Fixed);
        };
        let target = display
            .wait_for(Option::is_some)
            .await
            .context("Display unavailable")?
            .clone()
            .unwrap();
        ensure!(!display.is_closed(), "Display unavailable");
        Ok(CaptureTarget::Wayland(target))
    }

    pub(crate) fn is_x11(&self) -> bool {
        matches!(self.source, Source::X11(_))
    }

    pub(crate) fn layout(&self) -> Option<String> {
        match &self.source {
            Source::Wayland(target) => target.borrow().as_ref()?.monitor.describe_layout(),
            Source::X11(desktop) => Some(desktop.layout.model_context()),
            #[cfg(test)]
            _ => None,
        }
    }

    pub(crate) fn niri_output(&self) -> Result<Option<String>> {
        let Source::Wayland(target) = &self.source else {
            return Ok(None);
        };
        ensure!(!target.is_closed(), "Display unavailable");
        let current = target.borrow();
        let monitor = &current.as_ref().context("Display unavailable")?.monitor;
        Ok(monitor
            .output
            .clone()
            .filter(|_| monitor.compositor == Compositor::Niri))
    }

    pub async fn jpeg(&self) -> Result<Vec<u8>> {
        self.frame().await?.jpeg()
    }

    pub(crate) async fn frame(&self) -> Result<VideoFrame> {
        let target = match &self.source {
            Source::Wayland(display) => {
                ensure!(!display.is_closed(), "Display unavailable");
                CaptureTarget::Wayland(display.borrow().clone().context("Display unavailable")?)
            }
            _ => CaptureTarget::Fixed,
        };
        self.frame_target(&target).await
    }

    pub(crate) async fn frame_target(&self, target: &CaptureTarget) -> Result<VideoFrame> {
        use Source::*;
        match &self.source {
            #[cfg(test)]
            Unavailable(attempts) => {
                attempts.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                anyhow::bail!("No display")
            }
            #[cfg(test)]
            Frames(frames) => {
                let (tx, rx) = tokio::sync::oneshot::channel();
                frames.send(tx)?;
                let image = rx.await??;
                finish_rgb_frame(image)
            }
            #[cfg(test)]
            Solid => finish_rgb_frame(RgbImage::new(640, 360)),
            Wayland(_) => {
                let CaptureTarget::Wayland(target) = target else {
                    bail!("Missing Wayland display target");
                };
                target.monitor.frame().await
            }
            X11(desktop) => desktop.frame().await,
        }
    }
}

fn rgba_to_rgb(image: &RgbaImage) -> RgbImage {
    let (width, height) = image.dimensions();
    let mut rgb = Vec::with_capacity((width as usize) * (height as usize) * 3);
    for &[r, g, b, _] in image.as_raw().as_chunks::<4>().0 {
        rgb.extend_from_slice(&[r, g, b]);
    }
    RgbImage::from_raw(width, height, rgb).expect("RGB buffer matches RGBA dimensions")
}

pub(super) fn resize_rgba_to_rgb(image: &RgbaImage, screen: Screen) -> Result<RgbImage> {
    let source = image.dimensions();
    ensure!(
        source.0 > 0
            && source.1 > 0
            && u64::from(source.0) * u64::from(source.1) <= 64 * 1024 * 1024,
        "Invalid capture dimensions"
    );
    Ok(if source == (screen.width, screen.height) {
        rgba_to_rgb(image)
    } else {
        let resized =
            image::imageops::resize(image, screen.width, screen.height, FilterType::Triangle);
        rgba_to_rgb(&resized)
    })
}

fn finish_rgb_frame(rgb: RgbImage) -> Result<VideoFrame> {
    VideoFrame::from_rgb_image(rgb)
}

pub(crate) fn prepare_frame_from_rgba(
    image: &RgbaImage,
    screen: Screen,
    dimensions: Option<Dimensions>,
) -> Result<VideoFrame> {
    let frame = finish_rgb_frame(resize_rgba_to_rgb(image, screen)?)?;
    if let Some(size) = dimensions {
        *size.write().unwrap() = image.dimensions();
    }
    Ok(frame)
}

#[cfg(test)]
pub(crate) fn encode_rgba(
    image: RgbaImage,
    screen: Screen,
    dimensions: Option<Dimensions>,
) -> Result<Vec<u8>> {
    prepare_frame_from_rgba(&image, screen, dimensions)?.jpeg()
}

pub(super) fn prepare_frame_from_ppm(
    data: Vec<u8>,
    screen: Screen,
    dimensions: Option<Dimensions>,
) -> Result<VideoFrame> {
    use image::{ImageDecoder, codecs::pnm::PnmDecoder};
    let decoder = PnmDecoder::new(std::io::Cursor::new(data)).context("Reading grim PPM header")?;
    let source = decoder.dimensions();
    ensure!(
        source.0 > 0
            && source.1 > 0
            && u64::from(source.0) * u64::from(source.1) <= 64 * 1024 * 1024,
        "Invalid capture dimensions"
    );
    let image = image::DynamicImage::from_decoder(decoder).context("Decoding grim PPM frame")?;
    let rgb = if source == (screen.width, screen.height) {
        image.into_rgb8()
    } else {
        image
            .resize_exact(screen.width, screen.height, FilterType::Triangle)
            .into_rgb8()
    };
    let frame = finish_rgb_frame(rgb)?;
    if let Some(size) = dimensions {
        *size.write().unwrap() = source;
    }
    Ok(frame)
}

#[cfg(test)]
mod tests;
