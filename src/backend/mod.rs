//! Capture runs independently of the serial input queue, including during long drags.
pub(crate) mod capture;
#[cfg(test)]
mod dispatch_tests;
pub(crate) mod display;
mod input;
mod keys;
mod pixels;
pub mod wayland;
pub(crate) mod x11;

pub use x11::list as list_x11_displays;

use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde_json::Value;
use tokio::time::sleep;

use crate::{
    ink::{Tone, is_drawing},
    options::Options,
    protocol::Screen,
    renderer::{Renderer, StatusKind},
};
pub use capture::Capture;
#[cfg(test)]
use capture::Source;
use display::{Compositor, current_compositor};
use wayland::WaylandInput;
#[cfg(test)]
use wayland::monitor::Monitor;
pub use wayland::monitor::OutputTransform;
use x11::X11Input;

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub(crate) enum ControlUnavailable {
    Permission,
    Input,
}

impl std::fmt::Display for ControlUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Permission => "Desktop control requires pointer and keyboard access",
            Self::Input => "Desktop input unavailable",
        })
    }
}
impl std::error::Error for ControlUnavailable {}

enum Input {
    #[cfg(test)]
    Recorded(Vec<Value>),
    Wayland(Box<WaylandInput>),
    X11(Box<X11Input>),
}

// Only the selected driver constructs these resources. Capture and input
// share the same display selection for the lifetime of a session.
type Opened = (Screen, Capture, Option<Renderer>, Input);

pub struct Backend {
    pub screen: Screen,
    pub capture: Capture,
    pub renderer: Option<Renderer>,
    input: Input,
}

impl Backend {
    /// Non-interactive readiness check. Never create an input device, capture
    /// a frame or request a grant until the user actually starts a session.
    pub(crate) async fn check_support() -> Result<()> {
        tokio::time::timeout(Duration::from_secs(4), async {
            match current_compositor() {
                Compositor::None => bail!("No desktop display is available"),
                Compositor::X11 => x11::check_support().await,
                compositor => wayland::check_support(compositor).await,
            }
        })
        .await
        .context("Checking desktop support timed out")?
    }

    pub async fn open(opts: &Options) -> Result<Self> {
        let (mut screen, capture, renderer, input) = match current_compositor() {
            Compositor::None => {
                bail!("Wayland display required, or set DISPLAY for X11")
            }
            Compositor::X11 => x11::open(opts).await.context("Opening the X11 desktop")?,
            compositor => wayland::open(opts, compositor)
                .await
                .context("Opening the Wayland desktop")?,
        };
        screen.ink = renderer.is_some();

        Ok(Self {
            screen,
            capture,
            renderer,
            input,
        })
    }

    pub(crate) fn control_lost(
        &mut self,
    ) -> futures_util::future::BoxFuture<'static, anyhow::Error> {
        if let Input::Wayland(wayland) = &mut self.input
            && let Some(portal) = &mut wayland.portal
        {
            return portal.disconnected();
        }
        Box::pin(std::future::pending())
    }

    pub(crate) fn check_input(&self) -> Result<()> {
        if let Input::Wayland(wayland) = &self.input {
            wayland.check_input()?;
        }
        Ok(())
    }

    pub fn modifiers(&self) -> &[String] {
        match &self.input {
            Input::Wayland(wayland) => &wayland.modifiers,
            Input::X11(input) => &input.modifiers,
            #[cfg(test)]
            Input::Recorded(_) => &[],
        }
    }

    pub async fn status(&self, text: &str, tone: Tone) {
        self.display_status(text, StatusKind::Message(tone)).await;
    }

    pub(crate) async fn display_status(&self, text: &str, kind: StatusKind) {
        if let Some(renderer) = &self.renderer
            && let Err(e) = renderer.display_status(text, kind).await
        {
            crate::failure::report("updating overlay status", None, &e);
        }
    }

    #[cfg(test)]
    pub(crate) fn fixture() -> Self {
        Self {
            screen: Screen {
                width: 640,
                height: 360,
                ink: true,
            },
            capture: Capture::new(Source::Solid),
            renderer: Some(Renderer::recording().0),
            input: Input::Recorded(Vec::new()),
        }
    }

    #[cfg(test)]
    pub(crate) fn recorded(&self) -> &[Value] {
        let Input::Recorded(events) = &self.input else {
            panic!("expected input recorder")
        };
        events
    }

    pub async fn execute(&mut self, cmd: &Value) -> Result<()> {
        self.check_input()?;
        let kind = cmd["type"].as_str().context("Missing command type")?;
        if is_drawing(kind) {
            return self
                .renderer
                .as_ref()
                .context("Overlay unavailable")?
                .apply(cmd)
                .await;
        }
        match kind {
            "computer.stop" | "computer.hangup" => return Ok(()),
            "computer.wait" | "computer.sleep" => {
                let seconds = cmd["duration"]
                    .as_f64()
                    .or_else(|| cmd["seconds"].as_f64())
                    .unwrap_or_else(|| {
                        cmd["ms"].as_f64().unwrap_or(if kind == "computer.sleep" {
                            100.0
                        } else {
                            250.0
                        }) / 1000.0
                    });
                sleep(Duration::from_secs_f64(seconds.clamp(0.0, 2.0))).await;
                return Ok(());
            }
            "computer.confirm" => bail!("Human confirmation required"),
            "computer.confirm.cancel" => {
                self.status("", Tone::Info).await;
                return Ok(());
            }
            _ => {}
        }
        match &mut self.input {
            #[cfg(test)]
            Input::Recorded(events) => {
                anyhow::ensure!(kind.starts_with("computer."), "Unsupported input command");
                events.push(cmd.clone())
            }
            Input::Wayland(wayland) => wayland.execute(kind, cmd).await?,
            Input::X11(input) => input.execute(kind, cmd).await?,
        }
        Ok(())
    }

    pub async fn reset(&mut self) -> Result<()> {
        let input = match &mut self.input {
            Input::Wayland(wayland) => wayland.reset().await,
            Input::X11(input) => input.reset().await,
            #[cfg(test)]
            Input::Recorded(_) => Ok(()),
        };
        // A destroyed overlay has already disappeared. A live renderer that
        // cannot clear its ink must report that failure to the session owner.
        if let Some(renderer) = &self.renderer
            && !renderer.is_closed()
        {
            crate::failure::with_cleanup(input, renderer.reset().await, "Clearing the overlay")
        } else {
            input
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn wayland_backends_construct_lazily_without_touching_host() -> Result<()> {
        for compositor in [
            Compositor::GnomeWayland,
            Compositor::KdeWayland,
            Compositor::GenericWayland,
        ] {
            let monitor = Monitor::default_for(compositor);
            let screen = monitor.screen;
            let (wayland, capture) = WaylandInput::new(monitor, None);
            let backend = Backend {
                screen,
                capture,
                renderer: None,
                input: Input::Wayland(Box::new(wayland)),
            };
            assert!(backend.modifiers().is_empty());
        }
        Ok(())
    }

    #[tokio::test]
    async fn live_overlay_reset_reports_its_error() -> Result<()> {
        let mut backend = Backend::fixture();
        let (renderer, mut requests) = Renderer::channel();
        backend.renderer = Some(renderer);
        let respond = async {
            let Some(crate::renderer::Request::Reset(reply)) = requests.recv().await else {
                panic!("missing overlay reset")
            };
            reply
                .send(Err(
                    std::io::Error::from(std::io::ErrorKind::BrokenPipe).into()
                ))
                .unwrap();
        };
        let (reset, ()) = tokio::join!(backend.reset(), respond);
        assert_eq!(
            crate::failure::io_kind(&reset.unwrap_err()),
            Some(std::io::ErrorKind::BrokenPipe)
        );
        Ok(())
    }

    #[tokio::test]
    async fn reset_succeeds_when_overlay_channel_is_closed() -> Result<()> {
        let monitor = Monitor::default_for(Compositor::Niri);
        let screen = monitor.screen;
        let (wayland, capture) = WaylandInput::new(monitor, None);
        let (renderer, requests) = Renderer::channel();
        drop(requests);
        assert!(renderer.is_closed());
        let mut backend = Backend {
            screen,
            capture,
            renderer: Some(renderer),
            input: Input::Wayland(Box::new(wayland)),
        };
        backend.reset().await?;
        Ok(())
    }

    #[tokio::test]
    async fn missing_portal_blocks_all_actions_but_allows_reset() -> Result<()> {
        for compositor in [Compositor::GnomeWayland, Compositor::KdeWayland] {
            let monitor = Monitor::default_for(compositor);
            let screen = monitor.screen;
            let (wayland, capture) = WaylandInput::new(monitor, None);
            let (renderer, mut applied) = Renderer::recording();
            let mut backend = Backend {
                screen,
                capture,
                renderer: Some(renderer.clone()),
                input: Input::Wayland(Box::new(wayland)),
            };

            for cmd in [
                json!({"type":"computer.ink","tool":"text1","text":"blocked","points":["100,100"]}),
                json!({"type": "computer.click", "x": 100, "y": 100}),
                json!({"type": "computer.text", "text": "blocked"}),
                json!({"type": "computer.hotkey", "name": "spotlight"}),
            ] {
                let err = backend.execute(&cmd).await.unwrap_err();
                assert!(err.is::<ControlUnavailable>(), "{cmd}: {err:#}");
            }

            backend.reset().await?;
            assert!(applied.try_recv().is_err());
        }
        Ok(())
    }
}
