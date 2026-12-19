use super::*;
use std::env;
#[test]
fn niri_requires_distinct_live_sockets_from_the_same_process() -> Result<()> {
    use std::{
        os::unix::{fs::symlink, net::UnixListener},
        process::Command,
    };

    if let Ok(desktop) = env::var("WATERFALL_SOCKET_TEST") {
        let _display = UnixListener::bind("display")?;
        let _ipc = matches!(desktop.as_str(), "niri" | "inherited")
            .then(|| UnixListener::bind("ipc"))
            .transpose()?;
        let expected = match desktop.as_str() {
            "GNOME" => Compositor::GnomeWayland,
            "KDE" => Compositor::KdeWayland,
            "inherited" => Compositor::GenericWayland,
            _ => Compositor::Niri,
        };
        assert_eq!(current_compositor(), expected);
        return Ok(());
    }

    for desktop in ["niri", "GNOME", "KDE", "inherited"] {
        let dir = tempfile::tempdir()?;
        let exe = env::current_exe()?;
        symlink(&exe, dir.path().join("niri"))?;
        let mut child = Command::new(exe);
        child
            .args(["--exact", std::thread::current().name().unwrap()])
            .current_dir(dir.path())
            .env_clear()
            .env("WATERFALL_SOCKET_TEST", desktop)
            .env("PATH", dir.path())
            .env("XDG_CURRENT_DESKTOP", desktop)
            .env("NIRI_SOCKET", "ipc")
            .env("WAYLAND_DISPLAY", dir.path().join("display"));
        if desktop == "inherited" {
            child.env("WAYLAND_SOCKET", "3");
        }
        let _ipc = matches!(desktop, "GNOME" | "KDE")
            .then(|| UnixListener::bind(dir.path().join("ipc")))
            .transpose()?;
        assert!(child.status()?.success());
    }
    Ok(())
}

#[tokio::test]
async fn niri_rejects_dead_aliased_and_backlogged_sockets() -> Result<()> {
    use std::os::unix::net::{UnixListener, UnixStream};
    let dir = tempfile::tempdir()?;
    let display = dir.path().join("display");
    let ipc = dir.path().join("ipc");
    let _display = UnixListener::bind(&display)?;
    std::fs::hard_link(&display, &ipc)?;
    assert!(!matching_sockets(&display, &ipc)?);
    let dead = dir.path().join("dead");
    // A parallel fork can keep a dropped listener connectable until exec.
    tokio::net::UnixSocket::new_stream()?.bind(&dead)?;
    assert!(matching_sockets(&display, &dead).is_err());
    let full = dir.path().join("full");
    let socket = tokio::net::UnixSocket::new_stream()?;
    socket.bind(&full)?;
    let _listener = socket.listen(0)?;
    let _pending = UnixStream::connect(&full)?;
    assert!(matching_sockets(&display, &full).is_err());
    Ok(())
}

#[test]
fn compositor_detection_prioritizes_sockets_then_desktops() {
    let wayland = DisplayEnv {
        has_wayland_display: true,
        ..Default::default()
    };
    let niri = DisplayEnv {
        has_niri: true,
        has_niri_socket: true,
        ..wayland
    };
    let hypr = DisplayEnv {
        has_hyprland_sig: true,
        has_hyprctl: true,
        ..niri
    };
    assert_eq!(
        detect_compositor(DisplayEnv {
            has_swaysock: true,
            ..hypr
        }),
        Compositor::Sway
    );
    assert_eq!(detect_compositor(hypr), Compositor::Hyprland);
    assert_eq!(
        detect_compositor(DisplayEnv {
            has_wayland_display: false,
            has_x11_display: true,
            ..niri
        }),
        Compositor::X11
    );
    assert_eq!(detect_compositor(niri), Compositor::Niri);
    let umbriel = DisplayEnv {
        has_umbriel: true,
        has_umbriel_socket: true,
        ..wayland
    };
    assert_eq!(detect_compositor(umbriel), Compositor::Umbriel);
    assert_eq!(
        detect_compositor(DisplayEnv {
            has_umbriel: false,
            has_umbriel_socket: true,
            xdg_current_desktop: Some("umbriel"),
            ..wayland
        }),
        Compositor::GenericWayland
    );
    assert_eq!(
        detect_compositor(DisplayEnv {
            has_umbriel: true,
            has_umbriel_socket: false,
            xdg_current_desktop: Some("umbriel"),
            ..wayland
        }),
        Compositor::GenericWayland
    );
    for (xdg_current_desktop, desktop_session) in [(Some("niri"), None), (None, Some("Niri"))] {
        let desktop = DisplayEnv {
            xdg_current_desktop,
            desktop_session,
            has_niri: true,
            ..wayland
        };
        assert_eq!(
            detect_compositor(DisplayEnv {
                has_niri: false,
                has_niri_socket: true,
                ..desktop
            }),
            Compositor::GenericWayland
        );
        assert_eq!(
            detect_compositor(DisplayEnv {
                has_wayland_display: false,
                ..desktop
            }),
            Compositor::None
        );
        assert_eq!(detect_compositor(desktop), Compositor::GenericWayland);
    }
    for (xdg_current_desktop, desktop_session, expected) in [
        (Some("ubuntu:GNOME"), None, Compositor::GnomeWayland),
        (None, Some("gnome-wayland"), Compositor::GnomeWayland),
        (Some("KDE"), None, Compositor::KdeWayland),
        (Some("Plasma"), None, Compositor::KdeWayland),
        (None, Some("plasmawayland"), Compositor::KdeWayland),
        (None, None, Compositor::GenericWayland),
    ] {
        assert_eq!(
            detect_compositor(DisplayEnv {
                xdg_current_desktop,
                desktop_session,
                has_niri: true,
                ..wayland
            }),
            expected
        );
    }
    assert_eq!(
        detect_compositor(DisplayEnv {
            has_hyprland_sig: true,
            has_x11_display: true,
            ..wayland
        }),
        Compositor::GenericWayland
    );
    assert_eq!(
        detect_compositor(DisplayEnv {
            has_x11_display: true,
            xdg_current_desktop: Some("GNOME"),
            ..Default::default()
        }),
        Compositor::X11
    );
    assert_eq!(detect_compositor(DisplayEnv::default()), Compositor::None);
    assert!(Compositor::Niri.is_wayland());
    assert!(!Compositor::Niri.uses_portal());
    assert!(Compositor::Umbriel.is_wayland());
    assert!(!Compositor::Umbriel.uses_portal());
    assert!(Compositor::Sway.is_wayland());
    assert!(Compositor::Hyprland.is_wayland());
    assert!(Compositor::GnomeWayland.is_wayland());
    assert!(Compositor::KdeWayland.is_wayland());
    assert!(Compositor::GenericWayland.is_wayland());
    assert!(Compositor::GnomeWayland.uses_portal());
    assert!(Compositor::KdeWayland.uses_portal());
    assert!(!Compositor::Hyprland.uses_portal());
    assert!(!Compositor::X11.is_wayland());
    assert!(!Compositor::None.is_wayland());
}

#[test]
fn umbriel_requires_distinct_live_sockets_from_the_same_process() -> Result<()> {
    use std::{
        os::unix::{fs::symlink, net::UnixListener},
        process::Command,
    };

    if let Ok(mode) = env::var("WATERFALL_UMBRIEL_SOCKET_TEST") {
        let _display = UnixListener::bind("wayland-0")?;
        let _ipc = match mode.as_str() {
            "explicit" | "inherited" => Some(UnixListener::bind("ipc")?),
            "derived" => Some(UnixListener::bind("umbriel-wayland-0.sock")?),
            _ => None,
        };
        let expected = match mode.as_str() {
            "explicit" | "derived" => Compositor::Umbriel,
            _ => Compositor::GenericWayland,
        };
        assert_eq!(current_compositor(), expected);
        return Ok(());
    }

    for mode in ["explicit", "derived", "foreign", "inherited"] {
        let dir = tempfile::tempdir()?;
        let exe = env::current_exe()?;
        symlink(&exe, dir.path().join("umbriel"))?;
        let mut child = Command::new(exe);
        child
            .args(["--exact", std::thread::current().name().unwrap()])
            .current_dir(dir.path())
            .env_clear()
            .env("WATERFALL_UMBRIEL_SOCKET_TEST", mode)
            .env("PATH", dir.path())
            .env("XDG_RUNTIME_DIR", dir.path())
            .env("XDG_CURRENT_DESKTOP", "umbriel")
            .env("WAYLAND_DISPLAY", "wayland-0");
        if matches!(mode, "explicit" | "foreign" | "inherited") {
            child.env("UMBRIEL_SOCKET", dir.path().join("ipc"));
        }
        if mode == "inherited" {
            child.env("WAYLAND_SOCKET", "3");
        }
        let _foreign = (mode == "foreign")
            .then(|| UnixListener::bind(dir.path().join("ipc")))
            .transpose()?;
        assert!(child.status()?.success(), "mode {mode} failed");
    }
    Ok(())
}
