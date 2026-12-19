use super::usage::{format_endpoint_error, parse_tbo_primary, parse_wham_usage};
use super::*;
use reqwest::StatusCode;
use serde_json::json;
#[test]
fn display_mode_detection_covers_compositors_x11_and_headless() {
    for (compositor, label) in [
        (Compositor::Sway, "Sway (Wayland)"),
        (Compositor::Hyprland, "Hyprland (Wayland)"),
        (Compositor::Niri, "Niri (Wayland)"),
        (Compositor::Umbriel, "Umbriel (Wayland)"),
        (Compositor::GnomeWayland, "GNOME (Wayland)"),
        (Compositor::KdeWayland, "KDE Plasma (Wayland)"),
        (Compositor::GenericWayland, "Wayland (generic)"),
        (Compositor::X11, "X11"),
        (Compositor::None, "headless (no display)"),
    ] {
        assert_eq!(display_mode_for(compositor, None, false), label);
    }
    assert_eq!(
        display_mode_for(Compositor::GenericWayland, None, true),
        "Wayland (generic, XWayland set)"
    );
    assert_eq!(
        display_mode_for(Compositor::None, Some("tty"), false),
        "headless (XDG_SESSION_TYPE=tty)"
    );
}

#[test]
fn endpoint_error_formatting_redacts_token_and_truncates_safely() {
    let creds = Credentials::from_environment("secret-jwt-token-xyz", None).unwrap();
    let msg = format_endpoint_error(
        &creds,
        StatusCode::UNAUTHORIZED,
        "{\n  \"error\": \"invalid bearer secret-jwt-token-xyz\"\n}",
    );
    assert!(msg.starts_with("HTTP 401 Unauthorized: "));
    assert!(msg.contains("<redacted>"));
    assert!(!msg.contains("secret-jwt-token-xyz"));
    assert!(!msg.contains('\n'));

    assert_eq!(
        format_endpoint_error(&creds, StatusCode::FORBIDDEN, "   \n  "),
        "HTTP 403 Forbidden"
    );

    let long_utf8 = format!("prefix {} {}", "é".repeat(250), creds.access_token());
    let truncated = format_endpoint_error(&creds, StatusCode::BAD_GATEWAY, &long_utf8);
    assert!(truncated.ends_with("..."));
    assert!(!truncated.contains("secret-jwt-token-xyz"));
}

#[test]
fn probe_report_formats_consistently_with_cli_layout_and_counts() {
    let report = ProbeReport {
        sections: vec![
            ProbeSection {
                title: "System & Display".into(),
                key_width: 28,
                checks: vec![
                    ProbeCheck::new("os/arch", "linux/x86_64", ProbeSeverity::Info),
                    ProbeCheck::new("display_mode", "Hyprland (Wayland)", ProbeSeverity::Ok),
                ],
            },
            ProbeSection {
                title: "Helpers".into(),
                key_width: 16,
                checks: vec![ProbeCheck::new(
                    "waterfall-rtc",
                    "/usr/bin/waterfall-rtc",
                    ProbeSeverity::Ok,
                )],
            },
            ProbeSection {
                title: "Account".into(),
                key_width: 16,
                checks: vec![
                    ProbeCheck::new("auth", "missing (no auth.json)", ProbeSeverity::Error),
                    ProbeCheck::new("account_id", "(not set)", ProbeSeverity::Warn),
                ],
            },
        ],
        account: AccountUsageSummary::default(),
    };

    let text = report.format_text();
    assert_eq!(
        text,
        concat!(
            "=== Waterfall Probe (local diagnostics and account checks, no WebRTC session) ===\n",
            "[System & Display]\n",
            "  os/arch                     : linux/x86_64\n",
            "  display_mode                : Hyprland (Wayland)\n",
            "[Helpers]\n",
            "  waterfall-rtc   : /usr/bin/waterfall-rtc\n",
            "[Account]\n",
            "  auth            : missing (no auth.json)\n",
            "  account_id      : (not set)\n",
        )
    );
    assert_eq!(
        report.counts(),
        ProbeCounts {
            ok: 2,
            warn: 1,
            error: 1,
            info: 1,
        }
    );
}

#[test]
fn probe_usage_parsing_and_report_redaction_never_leak_tokens() {
    let secret = "eyJhbGciOiJSUzI1NiJ9.super-secret-token-value";
    let creds = Credentials::from_environment(secret, Some("acct_123")).unwrap();
    let mut account = AccountUsageSummary::default();

    let usage_json = json!({
        "plan_type": format!("pro-{secret}"),
        "rate_limit": {
            "primary_window": { "used_percent": 87.6 },
            "limit_reached": true
        },
        "credits": { "balance": format!("$12.50 ({secret})") }
    });
    let usage_check = parse_wham_usage(&creds, &usage_json, &mut account);
    assert_eq!(usage_check.severity, ProbeSeverity::Warn);
    assert!(!usage_check.value.contains(secret));
    assert!(usage_check.value.contains("<redacted>"));
    assert_eq!(account.plan_type.as_deref(), Some("pro-<redacted>"));
    assert_eq!(account.used_percent, Some(88));
    assert_eq!(account.limit_reached, Some(true));
    assert_eq!(
        account.credits_balance.as_deref(),
        Some("$12.50 (<redacted>)")
    );
    assert_eq!(
        account.format_concise_usage().as_deref(),
        Some("plan pro-<redacted> · 88% used (limit reached) · balance $12.50 (<redacted>)")
    );

    let tbo_ok = parse_tbo_primary(
        &creds,
        &json!({"selection": {"available": true}}),
        &mut account,
    );
    assert_eq!(tbo_ok.severity, ProbeSeverity::Ok);
    assert_eq!(tbo_ok.value, "available=true");
    assert_eq!(account.skydive_available, Some(true));

    let tbo_unavailable = parse_tbo_primary(
        &creds,
        &json!({"selection": {"available": false}}),
        &mut account,
    );
    assert_eq!(tbo_unavailable.severity, ProbeSeverity::Warn);
    assert_eq!(account.skydive_available, Some(false));

    let mut report = ProbeReport {
        sections: vec![ProbeSection {
            title: "Account".into(),
            key_width: 16,
            checks: vec![
                ProbeCheck::new("auth", format!("env ({secret})"), ProbeSeverity::Ok),
                usage_check,
                tbo_unavailable,
            ],
        }],
        account,
    };
    report.redact_with(&creds);
    let formatted = report.format_text();
    assert!(!formatted.contains(secret));
    assert!(formatted.contains("env (<redacted>)"));
    for row in report.summary_rows() {
        assert!(!row.value.contains(secret));
    }
}

#[test]
fn probe_summary_rows_cover_linux_gnome_reports() {
    let linux_report = ProbeReport {
        sections: vec![
            ProbeSection {
                title: "System & Display".into(),
                key_width: 28,
                checks: vec![
                    ProbeCheck::new("display_mode", "Hyprland (Wayland)", ProbeSeverity::Ok),
                    ProbeCheck::new("wlr-layer-shell", "supported (v4)", ProbeSeverity::Ok),
                    ProbeCheck::new("portal ScreenCast", "available (v4)", ProbeSeverity::Ok),
                    ProbeCheck::new("portal RemoteDesktop", "available (v2)", ProbeSeverity::Ok),
                ],
            },
            ProbeSection {
                title: "Helpers".into(),
                key_width: 16,
                checks: vec![
                    ProbeCheck::new("waterfall-rtc", "/bin/waterfall-rtc", ProbeSeverity::Ok),
                    ProbeCheck::new(
                        "waterfall-wayland",
                        "/bin/waterfall-wayland",
                        ProbeSeverity::Ok,
                    ),
                ],
            },
            ProbeSection {
                title: "Tools".into(),
                key_width: 16,
                checks: vec![
                    ProbeCheck::new("grim", "/bin/grim", ProbeSeverity::Ok),
                    ProbeCheck::new("pacat", "(missing)", ProbeSeverity::Warn),
                    ProbeCheck::new("dms", "(missing)", ProbeSeverity::Info),
                    ProbeCheck::new("YDOTOOL_SOCKET", "(none)", ProbeSeverity::Info),
                    ProbeCheck::new("wake_model", "Local files present", ProbeSeverity::Ok),
                ],
            },
            ProbeSection {
                title: "Account".into(),
                key_width: 16,
                checks: vec![
                    ProbeCheck::new(
                        "auth",
                        "auth.json (/home/u/.codex/auth.json)",
                        ProbeSeverity::Ok,
                    ),
                    ProbeCheck::new(
                        "wham/usage",
                        "plan=\"plus\" used=12% limit_reached=false balance=0",
                        ProbeSeverity::Ok,
                    ),
                    ProbeCheck::new("tbo/primary", "available=true", ProbeSeverity::Ok),
                ],
            },
        ],
        account: AccountUsageSummary {
            plan_type: Some("plus".into()),
            used_percent: Some(12),
            limit_reached: Some(false),
            credits_balance: Some("0".into()),
            skydive_available: Some(true),
        },
    };

    let rows = linux_report.summary_rows();
    assert!(rows.iter().any(|r| {
        r.group == "Display & Overlay"
            && r.label == "Display"
            && r.value == "Hyprland (Wayland)"
            && r.severity == ProbeSeverity::Ok
    }));
    assert!(rows.iter().any(|r| {
        r.group == "Display & Overlay"
            && r.label == "Overlay"
            && r.value == "wlr-layer-shell: supported (v4)"
    }));
    assert!(rows.iter().any(|r| {
        r.group == "Display & Overlay"
            && r.label == "Portals"
            && r.value == "ScreenCast & RemoteDesktop available"
            && r.severity == ProbeSeverity::Ok
    }));
    assert!(rows.iter().any(|r| {
        r.group == "Helpers & Tools"
            && r.label == "Helpers"
            && r.value == "waterfall-rtc, waterfall-wayland ready"
            && r.severity == ProbeSeverity::Ok
    }));
    assert!(rows.iter().any(|r| {
        r.group == "Helpers & Tools"
            && r.label == "Tools"
            && r.value == "missing pacat (1/3 detected)"
            && r.severity == ProbeSeverity::Warn
    }));
    assert!(rows.iter().any(|r| {
        r.group == "Wake model"
            && r.label == "Files"
            && r.value == "Local files present"
            && r.severity == ProbeSeverity::Ok
    }));
    assert!(rows.iter().any(|r| {
        r.group == "Auth & Account"
            && r.label == "Usage"
            && r.value == "plan plus · 12% used · balance 0"
            && r.severity == ProbeSeverity::Ok
    }));
    assert!(rows.iter().any(|r| {
        r.group == "Auth & Account"
            && r.label == "Skydive"
            && r.value == "available"
            && r.severity == ProbeSeverity::Ok
    }));

    // GNOME Wayland prefers gnome-overlay-ext for Overlay and surfaces auth hint when missing.
    let gnome_report = ProbeReport {
        sections: vec![
            ProbeSection {
                title: "System & Display".into(),
                key_width: 28,
                checks: vec![
                    ProbeCheck::new("display_mode", "GNOME (Wayland)", ProbeSeverity::Ok),
                    ProbeCheck::new(
                        "wlr-layer-shell",
                        "unavailable (unsupported)",
                        ProbeSeverity::Info,
                    ),
                    ProbeCheck::new(
                        "gnome-overlay-ext",
                        "inactive (run `waterfall --install-gnome-extension`)",
                        ProbeSeverity::Warn,
                    ),
                ],
            },
            ProbeSection {
                title: "Account".into(),
                key_width: 16,
                checks: vec![
                    ProbeCheck::new("auth", "missing (not logged in)", ProbeSeverity::Error),
                    ProbeCheck::new("hint", "Run `waterfall --login`", ProbeSeverity::Info),
                ],
            },
        ],
        account: AccountUsageSummary::default(),
    };
    let gnome_rows = gnome_report.summary_rows();
    assert!(gnome_rows.iter().any(|r| {
        r.label == "Overlay"
            && r.value.contains("GNOME extension inactive")
            && r.severity == ProbeSeverity::Warn
    }));
    assert!(
        gnome_rows
            .iter()
            .any(|r| { r.label == "Auth" && r.severity == ProbeSeverity::Error })
    );
    assert!(
        gnome_rows
            .iter()
            .any(|r| { r.label == "Hint" && r.value == "Run `waterfall --login`" })
    );
}

#[test]
fn missing_tool_severity_flags_essential_tools_only() {
    assert_eq!(
        missing_tool_severity(Compositor::Hyprland, "pacat"),
        ProbeSeverity::Warn
    );
    assert_eq!(
        missing_tool_severity(Compositor::Hyprland, "hyprctl"),
        ProbeSeverity::Warn
    );
    assert_eq!(
        missing_tool_severity(Compositor::Hyprland, "grim"),
        ProbeSeverity::Warn
    );
    assert_eq!(
        missing_tool_severity(Compositor::Sway, "grim"),
        ProbeSeverity::Warn
    );
    assert_eq!(
        missing_tool_severity(Compositor::Niri, "niri"),
        ProbeSeverity::Warn
    );
    assert_eq!(
        missing_tool_severity(Compositor::Umbriel, "umbriel"),
        ProbeSeverity::Warn
    );
    assert_eq!(
        missing_tool_severity(Compositor::Umbriel, "grim"),
        ProbeSeverity::Warn
    );
    assert_eq!(
        missing_tool_severity(Compositor::Umbriel, "noctalia"),
        ProbeSeverity::Info
    );
    assert_eq!(
        missing_tool_severity(Compositor::X11, "xdotool"),
        ProbeSeverity::Info
    );
    assert_eq!(
        missing_tool_severity(Compositor::Hyprland, "fuzzel"),
        ProbeSeverity::Info
    );
    assert_eq!(
        missing_tool_severity(Compositor::GnomeWayland, "hyprctl"),
        ProbeSeverity::Info
    );
}
