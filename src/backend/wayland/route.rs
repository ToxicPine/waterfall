//! Select capture and control together, before requesting any permissions.
use super::overlay;
use crate::{
    backend::display::Compositor,
    options::{executable, ydotool_socket},
};
use anyhow::{Context, Result};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Route {
    Portal,
    VirtualDevices,
    Hyprland,
    Ydotool,
}

#[derive(Debug, Default)]
pub(crate) struct Capabilities {
    pub layer_shell: Option<u32>,
    pub screencopy: bool,
    pub virtual_input: bool,
    grim: bool,
    ydotool: bool,
}

impl Capabilities {
    pub(super) fn from_globals(globals: &[wayland_client::globals::Global]) -> Self {
        let version = |name: &str| {
            globals
                .iter()
                .find(|g| g.interface == name)
                .map(|g| g.version)
        };
        Self {
            layer_shell: version("zwlr_layer_shell_v1"),
            screencopy: version("zwlr_screencopy_manager_v1").is_some(),
            virtual_input: version("zwlr_virtual_pointer_manager_v1").is_some()
                && version("zwp_virtual_keyboard_manager_v1").is_some()
                && executable("wtype").is_some()
                && crate::process::sibling("waterfall-wayland").is_ok(),
            grim: executable("grim").is_some(),
            ydotool: executable("ydotool").is_some() && ydotool_socket().is_some(),
        }
    }

    pub(crate) async fn probe() -> Result<Self> {
        // A stalled display server must not hold the async runtime open on exit.
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("wayland-registry".into())
            .spawn(move || {
                let _ = tx.send(overlay::capabilities());
            })?;
        tokio::time::timeout(Duration::from_secs(2), rx)
            .await
            .context("Wayland registry timed out")?
            .context("Wayland registry probe failed")?
    }

    pub(crate) fn route(&self, compositor: Compositor) -> Route {
        if !self.grim || !self.screencopy {
            return Route::Portal;
        }
        match compositor {
            Compositor::Hyprland if self.virtual_input || self.ydotool => Route::Hyprland,
            Compositor::Sway
            | Compositor::Niri
            | Compositor::Umbriel
            | Compositor::GenericWayland
                if self.virtual_input =>
            {
                Route::VirtualDevices
            }
            Compositor::GenericWayland if self.ydotool => Route::Ydotool,
            _ => Route::Portal,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn direct_sessions_need_both_capture_and_compatible_input() {
        use Compositor::*;
        let mut caps = Capabilities {
            grim: true,
            screencopy: true,
            virtual_input: true,
            ..Default::default()
        };
        for desktop in [Niri, Sway, Umbriel, GenericWayland] {
            assert_eq!(caps.route(desktop), Route::VirtualDevices);
        }
        assert_eq!(caps.route(Hyprland), Route::Hyprland);
        caps.virtual_input = false;
        assert_eq!(caps.route(GenericWayland), Route::Portal);
        caps.ydotool = true;
        for desktop in [Niri, Sway, Umbriel, GnomeWayland, KdeWayland] {
            assert_eq!(caps.route(desktop), Route::Portal);
        }
        assert_eq!(caps.route(Hyprland), Route::Hyprland);
        assert_eq!(caps.route(GenericWayland), Route::Ydotool);
        caps.screencopy = false;
        assert_eq!(caps.route(Hyprland), Route::Portal);
        caps.screencopy = true;
        caps.grim = false;
        assert_eq!(caps.route(GenericWayland), Route::Portal);
    }
}
