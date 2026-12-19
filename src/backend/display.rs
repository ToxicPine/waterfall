//! Detect the current desktop once per connection, before choosing a backend.
use crate::environment::Environment;
use crate::options::executable;
use anyhow::Result;
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Compositor {
    Hyprland,
    Sway,
    Niri,
    Umbriel,
    GnomeWayland,
    KdeWayland,
    GenericWayland,
    X11,
    None,
}

impl Compositor {
    pub fn is_wayland(self) -> bool {
        matches!(
            self,
            Self::Hyprland
                | Self::Sway
                | Self::Niri
                | Self::Umbriel
                | Self::GnomeWayland
                | Self::KdeWayland
                | Self::GenericWayland
        )
    }

    pub fn uses_portal(self) -> bool {
        matches!(self, Self::GnomeWayland | Self::KdeWayland)
    }
}

#[derive(Default)]
struct DisplayEnv<'a> {
    has_swaysock: bool,
    has_hyprland_sig: bool,
    has_hyprctl: bool,
    has_niri_socket: bool,
    has_niri: bool,
    has_umbriel_socket: bool,
    has_umbriel: bool,
    has_wayland_display: bool,
    has_x11_display: bool,
    xdg_current_desktop: Option<&'a str>,
    desktop_session: Option<&'a str>,
}

fn matching_sockets(display: &std::path::Path, ipc: &std::path::Path) -> Result<bool> {
    use rustix::net::{
        AddressFamily, SocketAddrUnix, SocketFlags, SocketType, UCred, connect, socket_with,
        sockopt::socket_peercred,
    };
    use std::{
        fs,
        os::unix::fs::{FileTypeExt, MetadataExt},
        path::Path,
    };

    fn peer(path: &Path) -> Result<UCred> {
        // Setting O_NONBLOCK after connect would hang on a full listen queue.
        let fd = socket_with(
            AddressFamily::UNIX,
            SocketType::STREAM,
            SocketFlags::NONBLOCK | SocketFlags::CLOEXEC,
            None,
        )?;
        connect(&fd, &SocketAddrUnix::new(path)?)?;
        Ok(socket_peercred(&fd)?)
    }

    let a = fs::metadata(display)?;
    let b = fs::metadata(ipc)?;
    if !a.file_type().is_socket()
        || !b.file_type().is_socket()
        || (a.dev(), a.ino()) == (b.dev(), b.ino())
    {
        return Ok(false);
    }

    let a = peer(display)?;
    let b = peer(ipc)?;
    Ok(a.pid.as_raw_nonzero().get() > 0 && a.pid == b.pid && a.uid == b.uid)
}

// Socket paths are startup configuration. Peer identity is live and must
// be verified for each session, even when the compositor name hasn't changed.
fn socket_matches(env: &Environment, ipc: &std::path::Path) -> bool {
    !env.display.inherited_socket
        && env
            .display
            .wayland_path
            .as_deref()
            .is_some_and(|path| matching_sockets(path, ipc).unwrap_or(false))
}

fn umbriel_socket(env: &Environment) -> Option<std::path::PathBuf> {
    if let Some(path) = &env.display.umbriel {
        return Some(path.clone());
    }
    let display = env.display.wayland.as_deref()?;
    if display.contains('/') || env.display.inherited_socket {
        return None;
    }
    let socket = env
        .runtime_dir
        .as_ref()?
        .join(format!("umbriel-{display}.sock"));
    socket.exists().then_some(socket)
}

pub(crate) struct DisplayInfo {
    pub compositor: Compositor,
    pub niri_socket: Option<bool>,
    pub umbriel_socket: Option<bool>,
}

pub(crate) fn current_compositor() -> Compositor {
    display_info().compositor
}

pub(crate) fn display_info() -> DisplayInfo {
    let env = crate::environment::get();
    let display = &env.display;
    let niri_socket = display
        .niri
        .as_deref()
        .map(|path| socket_matches(env, path));
    let umbriel_socket = umbriel_socket(env).map(|path| socket_matches(env, &path));
    let compositor = detect_compositor(DisplayEnv {
        has_swaysock: display.sway,
        has_hyprland_sig: display.hyprland,
        has_hyprctl: executable("hyprctl").is_some(),
        has_niri_socket: niri_socket == Some(true),
        has_niri: executable("niri").is_some(),
        has_umbriel_socket: umbriel_socket == Some(true),
        has_umbriel: executable("umbriel").is_some(),
        has_wayland_display: display.wayland.is_some(),
        has_x11_display: display.x11.is_some(),
        xdg_current_desktop: display.desktop.as_deref(),
        desktop_session: display.session.as_deref(),
    });
    DisplayInfo {
        compositor,
        niri_socket,
        umbriel_socket,
    }
}

fn desktop_matches(value: Option<&str>, needle: &str) -> bool {
    value.is_some_and(|raw| {
        raw.split(':').any(|part| {
            let trimmed = part.trim();
            trimmed.eq_ignore_ascii_case(needle)
                || trimmed
                    .to_ascii_lowercase()
                    .starts_with(&needle.to_ascii_lowercase())
        })
    })
}

fn detect_compositor(env: DisplayEnv<'_>) -> Compositor {
    let desktop = |name| {
        desktop_matches(env.xdg_current_desktop, name) || desktop_matches(env.desktop_session, name)
    };
    if env.has_swaysock {
        Compositor::Sway
    } else if env.has_hyprland_sig && env.has_hyprctl {
        Compositor::Hyprland
    } else if env.has_wayland_display && env.has_niri_socket && env.has_niri {
        Compositor::Niri
    } else if env.has_wayland_display && env.has_umbriel_socket && env.has_umbriel {
        Compositor::Umbriel
    } else if env.has_wayland_display {
        if desktop("gnome") {
            Compositor::GnomeWayland
        } else if desktop("kde") || desktop("plasma") {
            Compositor::KdeWayland
        } else {
            Compositor::GenericWayland
        }
    } else if env.has_x11_display {
        Compositor::X11
    } else {
        Compositor::None
    }
}

#[cfg(test)]
mod tests;
