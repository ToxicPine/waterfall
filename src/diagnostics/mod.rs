//! Account, helper and desktop capability checks. Never open a capture session.
mod report;
#[cfg(test)]
mod tests;
mod usage;
use crate::{
    auth::{self, Credentials},
    backend::display::Compositor,
    options::{executable, ydotool_socket},
};
use anyhow::Result;
pub use report::*;
use std::env;
use usage::probe_endpoint;
fn display_mode_for(compositor: Compositor, xdg_session_type: Option<&str>, x11: bool) -> String {
    match compositor {
        Compositor::Niri => "Niri (Wayland)".to_owned(),
        Compositor::Sway => "Sway (Wayland)".to_owned(),
        Compositor::Hyprland => "Hyprland (Wayland)".to_owned(),
        Compositor::Umbriel => "Umbriel (Wayland)".to_owned(),
        Compositor::GnomeWayland => "GNOME (Wayland)".to_owned(),
        Compositor::KdeWayland => "KDE Plasma (Wayland)".to_owned(),
        Compositor::GenericWayland if x11 => "Wayland (generic, XWayland set)".to_owned(),
        Compositor::GenericWayland => "Wayland (generic)".to_owned(),
        Compositor::X11 => "X11".to_owned(),
        Compositor::None => {
            if let Some(kind) = xdg_session_type.filter(|v| !v.is_empty()) {
                format!("headless (XDG_SESSION_TYPE={kind})")
            } else {
                "headless (no display)".to_owned()
            }
        }
    }
}

fn missing_tool_severity(compositor: Compositor, tool: &str) -> ProbeSeverity {
    match (compositor, tool) {
        (_, "pacat") => ProbeSeverity::Warn,
        (Compositor::Hyprland, "grim" | "hyprctl") => ProbeSeverity::Warn,
        (Compositor::Sway, "grim") => ProbeSeverity::Warn,
        (Compositor::Niri, "niri") => ProbeSeverity::Warn,
        (Compositor::Umbriel, "grim" | "umbriel") => ProbeSeverity::Warn,
        _ => ProbeSeverity::Info,
    }
}

pub(crate) async fn collect(accounts: &auth::Accounts) -> ProbeReport {
    let mut sections = Vec::new();
    let mut account = AccountUsageSummary::default();

    let mut sys_checks = vec![ProbeCheck::new(
        "os/arch",
        format!("{}/{}", env::consts::OS, env::consts::ARCH),
        ProbeSeverity::Info,
    )];

    use crate::backend::wayland::route::{Capabilities, Route};
    let mut wayland_route = None;
    let compositor = {
        let startup = &crate::environment::get().display;
        let xdg_session_type = &startup.session_type;
        let xdg_current_desktop = &startup.desktop;
        let wayland_display = &startup.wayland;
        let display = &startup.x11;
        let crate::backend::display::DisplayInfo {
            compositor,
            niri_socket,
            umbriel_socket,
        } = crate::backend::display::display_info();
        let display_mode =
            display_mode_for(compositor, xdg_session_type.as_deref(), display.is_some());
        sys_checks.push(ProbeCheck::new(
            "display_mode",
            display_mode.clone(),
            if compositor == Compositor::None {
                ProbeSeverity::Error
            } else {
                ProbeSeverity::Ok
            },
        ));
        sys_checks.push(ProbeCheck::new(
            "XDG_SESSION_TYPE",
            xdg_session_type.as_deref().unwrap_or("unset"),
            ProbeSeverity::Info,
        ));
        sys_checks.push(ProbeCheck::new(
            "XDG_CURRENT_DESKTOP",
            xdg_current_desktop.as_deref().unwrap_or("unset"),
            ProbeSeverity::Info,
        ));
        sys_checks.push(ProbeCheck::new(
            "WAYLAND_DISPLAY",
            wayland_display
                .as_deref()
                .map_or_else(|| "unset".to_owned(), |v| format!("set ({v})")),
            ProbeSeverity::Info,
        ));
        sys_checks.push(ProbeCheck::new(
            "DISPLAY",
            display
                .as_deref()
                .map_or_else(|| "unset".to_owned(), |v| format!("set ({v})")),
            ProbeSeverity::Info,
        ));
        for (key, set) in [
            ("HYPRLAND_INSTANCE_SIGNATURE", startup.hyprland),
            ("SWAYSOCK", startup.sway),
        ] {
            sys_checks.push(ProbeCheck::new(
                key,
                if set { "set" } else { "unset" },
                ProbeSeverity::Info,
            ));
        }

        let (niri_text, niri_sev) = match niri_socket {
            Some(true) => ("set (matches WAYLAND_DISPLAY)", ProbeSeverity::Ok),
            Some(false) => (
                "set (different display or unreachable)",
                ProbeSeverity::Warn,
            ),
            None => ("unset", ProbeSeverity::Info),
        };
        sys_checks.push(ProbeCheck::new("NIRI_SOCKET", niri_text, niri_sev));

        let (umbriel_text, umbriel_sev) = match umbriel_socket {
            Some(true) => ("set (matches WAYLAND_DISPLAY)", ProbeSeverity::Ok),
            Some(false) => (
                "set (different display or unreachable)",
                ProbeSeverity::Warn,
            ),
            None => ("unset", ProbeSeverity::Info),
        };
        sys_checks.push(ProbeCheck::new("UMBRIEL_SOCKET", umbriel_text, umbriel_sev));

        if wayland_display.is_some() {
            let caps = Capabilities::probe().await;
            let (layer, layer_sev) = match &caps {
                Ok(caps) => match caps.layer_shell {
                    Some(v) => (format!("supported (v{v})"), ProbeSeverity::Ok),
                    None if compositor == Compositor::GnomeWayland => {
                        ("GNOME Shell extension".into(), ProbeSeverity::Info)
                    }
                    None => ("unavailable".into(), ProbeSeverity::Warn),
                },
                Err(error) => (format!("unavailable ({error:#})"), ProbeSeverity::Warn),
            };
            sys_checks.push(ProbeCheck::new("wlr-layer-shell", layer, layer_sev));
            let route = caps
                .as_ref()
                .map(|caps| caps.route(compositor))
                .unwrap_or(Route::Portal);
            wayland_route = Some(route);
            let portal_required = route == Route::Portal;
            sys_checks.push(ProbeCheck::new(
                "Wayland session",
                format!("{route:?}"),
                ProbeSeverity::Info,
            ));
            let portals = crate::backend::wayland::portal::probe_portals().await;
            let portal_sev = |status: &str| {
                if status.starts_with("available") {
                    ProbeSeverity::Ok
                } else if portal_required {
                    ProbeSeverity::Error
                } else {
                    ProbeSeverity::Info
                }
            };
            sys_checks.push(ProbeCheck::new(
                "portal ScreenCast",
                portals.screencast.clone(),
                portal_sev(&portals.screencast),
            ));
            sys_checks.push(ProbeCheck::new(
                "portal RemoteDesktop",
                portals.remote_desktop.clone(),
                portal_sev(&portals.remote_desktop),
            ));
            if display_mode == "GNOME (Wayland)" {
                let (ext, ext_sev) = match crate::backend::wayland::gnome::extension_version().await
                {
                    Ok(v) => (format!("active (v{v})"), ProbeSeverity::Ok),
                    Err(_) => (
                        "inactive (run `waterfall --install-gnome-extension`)".into(),
                        ProbeSeverity::Warn,
                    ),
                };
                sys_checks.push(ProbeCheck::new("gnome-overlay-ext", ext, ext_sev));
            }
        } else if compositor == Compositor::X11 {
            let (value, severity) = match crate::backend::Backend::check_support().await {
                Ok(()) => ("XTEST".to_string(), ProbeSeverity::Ok),
                Err(error) => (format!("{error:#}"), ProbeSeverity::Error),
            };
            sys_checks.push(ProbeCheck::new("input", value, severity));
        }
        compositor
    };

    sections.push(ProbeSection {
        title: "System & Display".into(),
        key_width: 28,
        checks: sys_checks,
    });

    let helpers: &[&str] = match wayland_route {
        Some(Route::Hyprland | Route::VirtualDevices) => &["waterfall-rtc", "waterfall-wayland"],
        _ => &["waterfall-rtc"],
    };

    let mut helper_checks = Vec::with_capacity(helpers.len());
    for name in helpers {
        match crate::process::sibling(name) {
            Ok(path) => helper_checks.push(ProbeCheck::new(
                *name,
                path.display().to_string(),
                ProbeSeverity::Ok,
            )),
            Err(e) => {
                let sev =
                    if *name == "waterfall-rtc" || wayland_route == Some(Route::VirtualDevices) {
                        ProbeSeverity::Error
                    } else {
                        ProbeSeverity::Warn
                    };

                helper_checks.push(ProbeCheck::new(*name, e.to_string(), sev));
            }
        }
    }
    sections.push(ProbeSection {
        title: "Helpers".into(),
        key_width: 16,
        checks: helper_checks,
    });

    let tools: &[&str] = &[
        "grim", "hyprctl", "niri", "umbriel", "ydotool", "wtype", "dms", "noctalia", "fuzzel",
        "pacat", "pactl", "codex",
    ];

    let mut tool_checks = Vec::with_capacity(tools.len() + 2);
    for tool in tools {
        if matches!(wayland_route, None | Some(Route::Portal))
            && !matches!(*tool, "pacat" | "pactl" | "codex")
        {
            continue;
        }
        let path = executable(tool);
        let (value, severity) = match path {
            Some(path) => (path.display().to_string(), ProbeSeverity::Ok),
            None if *tool == "codex" => ("not installed (optional)".into(), ProbeSeverity::Info),
            None => ("(missing)".into(), missing_tool_severity(compositor, tool)),
        };
        tool_checks.push(ProbeCheck::new(*tool, value, severity));
    }

    {
        let sock = ydotool_socket();
        let (value, sev) = match sock {
            Some(path) => (path.display().to_string(), ProbeSeverity::Ok),
            None => ("(none)".into(), ProbeSeverity::Info),
        };
        tool_checks.push(ProbeCheck::new("YDOTOOL_SOCKET", value, sev));
    }
    let (wake_val, wake_sev) = match &crate::environment::get().wake_model {
        Ok(files) => match files.check() {
            Ok(()) => ("Local files present".into(), ProbeSeverity::Ok),
            Err(error) => (format!("{error:#}"), ProbeSeverity::Warn),
        },
        Err(missing) => (
            missing.to_string(),
            if missing.unconfigured() {
                ProbeSeverity::Info
            } else {
                ProbeSeverity::Warn
            },
        ),
    };
    tool_checks.push(ProbeCheck::new("wake_model", wake_val, wake_sev));
    sections.push(ProbeSection {
        title: "Tools".into(),
        key_width: 16,
        checks: tool_checks,
    });

    let mut account_checks = Vec::new();
    let mut resolved_creds: Option<Credentials> = None;
    let result = auth::resolve_for(accounts).await;
    match result {
        Ok(creds) => {
            account_checks.push(ProbeCheck::new(
                "auth",
                creds.source().to_string(),
                ProbeSeverity::Ok,
            ));
            let (acct_val, acct_sev) = match creds.account_id() {
                Some(id) => (id.to_owned(), ProbeSeverity::Ok),
                None => ("(not set)".into(), ProbeSeverity::Warn),
            };
            account_checks.push(ProbeCheck::new("account_id", acct_val, acct_sev));
            match creds.client() {
                Ok(http) => {
                    for path in ["wham/usage", "tbo/primary"] {
                        account_checks
                            .push(probe_endpoint(&http, &creds, path, &mut account).await);
                    }
                }
                Err(e) => {
                    account_checks.push(ProbeCheck::new(
                        "http_client",
                        creds.redact(&format!("{e:#}")),
                        ProbeSeverity::Error,
                    ));
                }
            }
            resolved_creds = Some(creds);
        }
        Err(e) => {
            let (reason, hint) = if e.is::<auth::SignInRequired>() {
                let hint = if accounts.current.is_some() {
                    "Sign in with ChatGPT in Waterfall or run waterfall --login --account NAME."
                } else {
                    "Sign in with ChatGPT in Waterfall or run waterfall --login."
                };
                ("Sign-in required".to_owned(), hint)
            } else {
                (
                    format!("{e:#}"),
                    "Check access to your account and try again.",
                )
            };
            account_checks.push(ProbeCheck::new("auth", reason, ProbeSeverity::Error));
            account_checks.push(ProbeCheck::new(
                "hint",
                hint.to_owned(),
                ProbeSeverity::Info,
            ));
        }
    }
    sections.push(ProbeSection {
        title: "Account".into(),
        key_width: 16,
        checks: account_checks,
    });

    let mut report = ProbeReport { sections, account };
    if let Some(creds) = &resolved_creds {
        report.redact_with(creds);
    }
    if let Some(credentials) = &crate::environment::get().credentials {
        report.redact_with(credentials);
    }
    report
}

pub async fn print_report(accounts: &auth::Accounts) -> Result<()> {
    let report = collect(accounts).await;
    print!("{}", report.format_text());
    Ok(())
}
