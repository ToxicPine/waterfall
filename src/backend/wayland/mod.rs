//! Wayland sessions use desktop portals or compositor-scoped devices.
pub(crate) mod bindings;
mod capture;
mod frame;
pub mod gnome;
mod input;
pub(crate) mod monitor;
pub(crate) mod overlay;
pub(crate) mod portal;
pub(crate) mod route;
use route::{Capabilities, Route};

use monitor::Monitor;
use overlay::OutputTarget;

use super::{Input, Opened, display::Compositor};
use crate::{options::Options, renderer::Renderer};
use anyhow::{Context, Result};
pub(super) use input::WaylandInput;

/// One response per virtual input command, plus the initial readiness signal.
#[derive(Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputReply {
    Ready,
    Applied,
    Failed(String),
}

/// Open a fresh connection for an independent event queue. The inherited
/// WAYLAND_SOCKET, if any, belongs to the toolkit and cannot be reused.
pub fn connect() -> Result<wayland_client::Connection> {
    let socket = crate::environment::get()
        .display
        .wayland_path
        .as_deref()
        .context("Wayland display required. Check WAYLAND_DISPLAY and XDG_RUNTIME_DIR")?;
    let stream = std::os::unix::net::UnixStream::connect(socket)
        .context("Opening the Wayland display socket")?;
    wayland_client::Connection::from_socket(stream).context("Connecting to the Wayland display")
}

async fn select_route(compositor: Compositor) -> Result<Route> {
    if compositor.uses_portal() {
        return Ok(Route::Portal);
    }
    let caps = Capabilities::probe()
        .await
        .context("Inspecting Wayland protocols")?;
    tracing::debug!(?caps, "Detected Wayland capabilities");
    Ok(caps.route(compositor))
}

pub(super) async fn check_support(compositor: Compositor) -> Result<()> {
    if select_route(compositor).await? == Route::Portal {
        portal::check_support().await?;
    }
    Ok(())
}

pub(super) async fn open(opts: &Options, compositor: Compositor) -> Result<Opened> {
    let monitors = opts.monitors();
    if !monitors.is_primary_or_focused()
        && !matches!(compositor, Compositor::Hyprland | Compositor::Umbriel)
    {
        tracing::warn!(
            ?compositor,
            "Sharing one output, monitor selection unavailable"
        );
    }
    let route = select_route(compositor)
        .await
        .context(super::ControlUnavailable::Input)?;
    tracing::info!(?compositor, ?route, "Selected Wayland session");
    let (monitor, portal_input) = if route == Route::Portal {
        anyhow::ensure!(
            monitors.is_primary_or_focused()
                || !matches!(compositor, Compositor::Hyprland | Compositor::Umbriel),
            "The requested output selection needs direct Wayland capture and input. Check grim and compositor protocols, or choose the focused display"
        );
        let opened = portal::open(opts.portal_input()).await?;
        (
            Monitor::from_portal(compositor, &opened),
            Some(opened.input),
        )
    } else {
        (Monitor::detect_with(compositor, &monitors).await?, None)
    };
    let renderer = if opts.overlay() {
        match open_overlay(&monitor, opts).await {
            Ok(renderer) => Some(renderer),
            Err(error) => {
                tracing::warn!(?compositor, io_kind = ?crate::failure::io_kind(&error), causes = error.chain().count(), "Ink overlay unavailable");
                None
            }
        }
    } else {
        None
    };
    let screen = monitor.screen;
    let (mut input, capture) = WaylandInput::for_route(route, monitor, portal_input);
    input
        .prepare()
        .await
        .context(crate::backend::ControlUnavailable::Input)?;
    Ok((screen, capture, renderer, Input::Wayland(Box::new(input))))
}

async fn open_overlay(monitor: &Monitor, opts: &Options) -> Result<Renderer> {
    let scale = opts.loaded_config.ink_text_scale.unwrap_or(100);
    let make_ink = || {
        crate::ink::Ink::with_typewriter(
            monitor.screen.width,
            monitor.screen.height,
            opts.typewriter_enabled(),
        )
        .with_text_scale(scale)
    };
    if monitor.compositor == Compositor::GnomeWayland {
        return Renderer::gnome_dbus(make_ink(), monitor.logical_rect)
            .await
            .context("Check that the Waterfall GNOME Shell extension is enabled");
    }
    if !monitor.outputs.is_empty() {
        return Renderer::wayland_outputs(monitor.views(), make_ink).await;
    }
    let target = if let Some(name) = &monitor.output {
        Some(OutputTarget::Name(name.clone()))
    } else {
        monitor
            .logical_rect
            .map(|(x, y, width, height)| OutputTarget::Rect {
                x,
                y,
                width,
                height,
            })
    };
    Renderer::wayland(make_ink(), target).await
}
