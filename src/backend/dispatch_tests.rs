//! Exercise real subprocess dispatch without changing the test runner's environment.
use crate::input_fixture;
use input_fixture::{isolated_on, linux_options, wayland_packets, wayland_worker};
use std::{fs, time::Duration};

use crate::protocol::rtc::WorkerEvent;
use crate::{
    backend::{Backend, Capture},
    protocol::Trace,
    session::{self, Packet},
};
use anyhow::Result;
use serde_json::json;
use tokio::time::timeout;

fn isolated(test: &str, fixture: impl Future<Output = Result<()>>) -> Result<()> {
    isolated_on(test, "HYPRLAND_INSTANCE_SIGNATURE", fixture)
}

#[test]
fn reads_shortcuts_only_when_requested() -> Result<()> {
    isolated("reads_shortcuts_only_when_requested", async {
        let mut opts = linux_options();
        let desktop = Backend::open(&opts).await?;
        let session = desktop
            .screen
            .prepare_session(&opts, &desktop.capture)
            .await?;
        assert!(!json!(session).to_string().contains("Toggle scratchpad"));
        assert!(!fs::read_to_string("calls")?.contains("binds"));
        opts.share_shortcuts = true;
        let preview = json!(
            desktop
                .screen
                .prepare_session(&opts, &desktop.capture)
                .await?
        )
        .to_string();
        assert!(preview.contains("cmd+option+t = Toggle scratchpad"));
        assert!(!preview.contains("private"));
        assert!(fs::read_to_string("calls")?.ends_with("hyprctl -j binds\n"));
        Ok(())
    })
}

#[test]
fn wayland_hold_requires_a_ready_worker() -> Result<()> {
    isolated_on("wayland_hold_requires_a_ready_worker", "SWAYSOCK", async {
        wayland_worker()?;
        fs::write("fail-start", "")?;
        let error = Backend::open(&linux_options())
            .await
            .err()
            .expect("worker unavailable");
        assert!(error.is::<super::ControlUnavailable>());
        fs::remove_file("fail-start")?;
        let mut desktop = Backend::open(&linux_options()).await?;
        let hold = json!({"type":"computer.hold","key":"ctrl"});
        desktop.execute(&hold).await?;
        assert_eq!(desktop.modifiers(), ["ctrl"]);
        desktop.reset().await?;
        Ok(())
    })
}

#[test]
fn wayland_worker_exit_clears_acknowledged_modifiers_on_recovery() -> Result<()> {
    isolated_on(
        "wayland_worker_exit_clears_acknowledged_modifiers_on_recovery",
        "NIRI_SOCKET",
        async {
            wayland_worker()?;
            let mut desktop = Backend::open(&linux_options()).await?;
            fs::write("exit-after-ok", "")?;
            desktop
                .execute(&json!({"type":"computer.hold","key":"ctrl"}))
                .await?;
            assert!(
                desktop
                    .execute(&json!({"type":"computer.hold","key":"shift"}))
                    .await
                    .is_err()
            );
            assert!(desktop.modifiers().is_empty());
            fs::remove_file("exit-after-ok")?;
            desktop
                .execute(&json!({"type":"computer.scroll","delta_y":-80}))
                .await?;
            desktop.reset().await?;
            assert_eq!(
                fs::read_to_string("output")?,
                "--output DP-2\n--output DP-2\n"
            );
            assert_eq!(
                wayland_packets()?,
                [
                    json!({"op":"modifiers","mods":4}),
                    json!({"op":"move","x":640,"y":360,"width":1280,"height":720,"transform":"Flipped180"}),
                    json!({"op":"scroll","dx":0,"dy":2}),
                ]
            );
            Ok(())
        },
    )
}

#[test]
fn wayland_failed_release_drops_worker_and_release_all_clears_state() -> Result<()> {
    isolated_on(
        "wayland_failed_release_drops_worker_and_release_all_clears_state",
        "SWAYSOCK",
        async {
            wayland_worker()?;
            let mut desktop = Backend::open(&linux_options()).await?;
            desktop
                .execute(&json!({"type":"computer.hold","key":"ctrl"}))
                .await?;
            fs::write("reject", "")?;
            let error = desktop
                .execute(&json!({"type":"computer.release","key":"ctrl"}))
                .await
                .unwrap_err();
            assert!(format!("{error:#}").contains("input denied"), "{error:#}");
            assert!(desktop.modifiers().is_empty());
            assert!(
                desktop
                    .execute(&json!({"type":"computer.release"}))
                    .await
                    .is_err()
            );
            assert!(desktop.modifiers().is_empty());
            fs::remove_file("reject")?;
            desktop
                .execute(&json!({"type":"computer.press","key":"l"}))
                .await?;
            desktop.reset().await?;
            assert_eq!(fs::read_to_string("output")?.lines().count(), 3);
            assert_eq!(
                wayland_packets()?.last(),
                Some(&json!({"op":"press","code":38,"mods":0}))
            );
            Ok(())
        },
    )
}

#[test]
fn niri_anchors_only_pointer_starts_and_scroll_at_the_stream_cursor() -> Result<()> {
    isolated_on(
        "niri_anchors_only_pointer_starts_and_scroll_at_the_stream_cursor",
        "NIRI_SOCKET",
        async {
            wayland_worker()?;
            let mut desktop = Backend::open(&linux_options()).await?;
            for cmd in [
                json!({"type":"computer.click"}),
                json!({"type":"computer.drag"}),
                json!({"type":"computer.release","button":"left"}),
                json!({"type":"computer.hold","button":"left"}),
                json!({"type":"computer.scroll","y":-80}),
            ] {
                desktop.execute(&cmd).await?;
            }
            desktop.reset().await?;
            let anchor = json!({"op":"move","x":640,"y":360,"width":1280,"height":720,"transform":"Flipped180"});
            let down = json!({"op":"button","code":272,"down":true});
            let up = json!({"op":"button","code":272,"down":false});
            let scroll = json!({"op":"scroll","dx":0,"dy":2});
            assert_eq!(
                wayland_packets()?,
                [
                    &anchor, &down, &up, &anchor, &down, &up, &anchor, &down, &anchor, &scroll, &up
                ]
                .map(Clone::clone)
            );
            assert_eq!(fs::read_to_string("stopped")?, "eof\n");
            Ok(())
        },
    )
}

#[test]
fn cancelled_wayland_requests_close_stdin_before_reuse_or_reset() -> Result<()> {
    isolated_on(
        "cancelled_wayland_requests_close_stdin_before_reuse_or_reset",
        "SWAYSOCK",
        async {
            wayland_worker()?;
            let mut desktop = Backend::open(&linux_options()).await?;
            let ctrl = json!({"type":"computer.hold","key":"ctrl"});
            let left = json!({"type":"computer.hold","button":"left"});
            let press = json!({"type":"computer.press","key":"l"});

            // Stop the worker started by the connection check. Cancel its replacement during setup.
            desktop.reset().await?;
            fs::write("block-ready", "")?;
            cancel_blocked(&mut desktop, &ctrl).await?;
            desktop.reset().await?;
            assert_eq!(fs::read_to_string("stopped")?, "eof\n".repeat(2));
            fs::remove_file("block-ready")?;

            for reset in [false, true] {
                desktop.execute(&ctrl).await?;
                desktop.execute(&left).await?;
                fs::write("block-input", "")?;
                cancel_blocked(&mut desktop, &press).await?;
                fs::remove_file("block-input")?;
                if !reset {
                    fs::write("command-error", "")?;
                    desktop.execute(&press).await?;
                    fs::remove_file("command-error")?;
                }
                desktop.reset().await?;
                assert!(desktop.modifiers().is_empty());
            }
            assert_eq!(fs::read_to_string("stopped")?, "eof\n".repeat(5));
            assert_eq!(fs::read_to_string("output")?.lines().count(), 5);
            let held = json!({"op":"modifiers","mods":4});
            let down = json!({"op":"button","down":true,"code":272});
            let chord = json!({"op":"press","code":38,"mods":4});
            let plain = json!({"op":"press","code":38,"mods":0});
            assert_eq!(
                wayland_packets()?,
                [&held, &down, &chord, &plain, &held, &down, &chord].map(Clone::clone)
            );
            Ok(())
        },
    )
}

async fn cancel_blocked(desktop: &mut Backend, cmd: &serde_json::Value) -> Result<()> {
    tokio::select! {
        result = desktop.execute(cmd) => anyhow::bail!("request finished before cancellation: {result:?}"),
        () = async {
            while !std::path::Path::new("blocked").exists() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        } => Ok(fs::remove_file("blocked")?),
    }
}

#[test]
fn cancelled_button_without_ack_can_still_latch_unconfirmed() -> Result<()> {
    isolated_on(
        "cancelled_button_without_ack_can_still_latch_unconfirmed",
        "SWAYSOCK",
        async {
            wayland_worker()?;
            let mut desktop = Backend::open(&linux_options()).await?;
            fs::write("block-input", "")?;
            let down = json!({"type":"computer.hold","button":"left"});
            cancel_blocked(&mut desktop, &down).await?;
            fs::write("fail-stop", "")?;
            let reason = "Wayland input release was not confirmed";
            assert_eq!(desktop.reset().await.unwrap_err().to_string(), reason);
            assert_eq!(
                desktop.execute(&down).await.unwrap_err().to_string(),
                reason
            );
            assert_eq!(wayland_packets()?.len(), 1);
            Ok(())
        },
    )
}

#[test]
fn unconfirmed_sway_release_reports_held_modifiers_before_session_exit() -> Result<()> {
    isolated_on(
        "unconfirmed_sway_release_reports_held_modifiers_before_session_exit",
        "SWAYSOCK",
        async {
            wayland_worker()?;
            let opts = linux_options();
            let mut desktop = Backend::open(&opts).await?;
            desktop.capture = Capture::new(super::Source::Solid);
            desktop
                .execute(&json!({"type":"computer.hold","key":"ctrl"}))
                .await?;
            fs::write("reject", "")?;
            fs::write("fail-stop", "")?;
            let trace = Trace::default();
            let (_tx, controls) = tokio::sync::mpsc::channel(1);
            let (session, events, mut peer) = session::pair(&opts, &trace, &desktop.capture);
            let driver = async {
                let event = |e: serde_json::Value| WorkerEvent::DcRecv { raw: e.to_string() };
                peer.incoming
                    .send(event(json!({"type":"session.created"})))
                    .await?;
                let Packet::Frame(_, delivery) = peer.outgoing.recv().await.unwrap() else {
                    panic!()
                };
                delivery
                    .transmit(async { Ok::<_, anyhow::Error>(()) })
                    .await?;
                peer.incoming
                    .send(event(json!({"type":"computer.commands","updates":[{
                        "op":"ready","command_id":"release","command":{"type":"computer.release"}
                    }]})))
                    .await?;
                let mut results = Vec::new();
                while let Some(packet) = peer.outgoing.recv().await {
                    if let Packet::Control(message) = packet {
                        let message = json!(message);
                        results.push(message["event"].clone());
                    }
                }
                Ok::<_, anyhow::Error>(results)
            };
            let (result, replies) = timeout(Duration::from_secs(5), async {
                tokio::join!(session.run(&mut desktop, events, controls), driver)
            })
            .await?;
            let error = result.unwrap_err();
            assert_eq!(error.to_string(), "Wayland input release was not confirmed");
            assert!(error.is::<super::ControlUnavailable>());
            assert!(format!("{error:#}").contains("input denied"), "{error:#}");
            let replies = replies?;
            assert_eq!(replies.len(), 1);
            assert_eq!(replies[0]["type"], "computer.command.results");
            assert_eq!(replies[0]["held_modifiers"], json!(["ctrl"]));
            assert_eq!(replies[0]["results"][0]["status"], "failed");
            Ok(())
        },
    )
}

#[test]
fn niri_context_describes_launcher_without_workspace_hotkeys() -> Result<()> {
    isolated_on(
        "niri_context_describes_launcher_without_workspace_hotkeys",
        "NIRI_SOCKET",
        async {
            fs::write("focus", r#"{"name":"DP-1","logical":null}"#)?;
            wayland_worker()?;
            let opts = linux_options();
            let desktop = Backend::open(&opts).await?;
            let session = desktop
                .screen
                .prepare_session(&opts, &desktop.capture)
                .await?;
            let context = session.context.as_str();
            for phrase in ["Ctrl", "hotkey spotlight"] {
                assert!(context.contains(phrase), "{context}");
            }
            assert!(!context.contains("Super"));
            assert!(!context.contains("space_left") && !context.contains("space_right"));
            assert!(!context.contains("Displays:"));
            assert_eq!(
                fs::read_to_string("calls")?,
                "niri msg -j focused-output\nniri msg -j outputs\nniri msg -j outputs\n"
            );
            Ok(())
        },
    )
}

#[test]
fn niri_focus_errors_do_not_select_another_output() -> Result<()> {
    isolated_on(
        "niri_focus_errors_do_not_select_another_output",
        "NIRI_SOCKET",
        async {
            wayland_worker()?;
            for (file, contents) in [
                ("focus", "{"),
                ("focus", "{}"),
                ("focus", r#"{"logical":null}"#),
                ("focus", r#"{"name":"","logical":null}"#),
                (
                    "focus",
                    r#"{"name":"DP-1","logical":[0,0,1920,1080,"Normal"]}"#,
                ),
                ("fail-focus", ""),
            ] {
                fs::write(file, contents)?;
                fs::write("calls", "")?;
                assert!(Backend::open(&linux_options()).await.is_err());
                assert_eq!(fs::read_to_string("calls")?, "niri msg -j focused-output\n");
                assert!(!std::path::Path::new("output").exists());
            }
            Ok(())
        },
    )
}

async fn verify_dp2_capture(capture: &Capture) -> Result<()> {
    image::RgbImage::new(1280, 720).save("screen.ppm")?;
    let frame = image::load_from_memory(&capture.jpeg().await?)?.into_rgb8();
    assert_eq!(frame.dimensions(), (1280, 720));
    assert_eq!(frame.get_pixel(640, 360).0, [0, 0, 0]);
    Ok(())
}

#[test]
fn niri_capture_and_input_share_the_enabled_output() -> Result<()> {
    isolated_on(
        "niri_capture_and_input_share_the_enabled_output",
        "NIRI_SOCKET",
        async {
            wayland_worker()?;
            let mut desktop = Backend::open(&linux_options()).await?;
            verify_dp2_capture(&desktop.capture).await?;
            for cmd in [
                json!({"type":"computer.click","x":41,"y":67}),
                json!({"type":"computer.hold","key":"ctrl"}),
                json!({"type":"computer.scroll","delta_y":-80}),
                json!({"type":"computer.press","key":"l"}),
                json!({"type":"computer.release"}),
                json!({"type":"computer.text","text":"hello"}),
                json!({"type":"computer.inspect"}),
                json!({"type":"computer.hotkey","name":"space_left"}),
                json!({"type":"computer.hotkey","name":"space_right"}),
            ] {
                desktop.execute(&cmd).await?;
            }
            desktop.reset().await?;
            assert_eq!(fs::read_to_string("output")?, "--output DP-2\n");
            let packets = wayland_packets()?;
            assert_eq!(
                packets,
                [
                    json!({"op":"move","x":41,"y":67,"width":1280,"height":720,"transform":"Flipped180"}),
                    json!({"op":"button","code":272,"down":true}),
                    json!({"op":"button","code":272,"down":false}),
                    json!({"op":"modifiers","mods":4}),
                    json!({"op":"move","x":41,"y":67,"width":1280,"height":720,"transform":"Flipped180"}),
                    json!({"op":"scroll","dx":0,"dy":2}),
                    json!({"op":"press","code":38,"mods":4}),
                    json!({"op":"modifiers","mods":0}),
                ]
            );
            assert_eq!(
                fs::read_to_string("calls")?,
                concat!(
                    "niri msg -j focused-output\n",
                    "niri msg -j outputs\n",
                    "grim -c -t ppm -o DP-2 -s 0.5 -\n",
                    "wtype -s 45 -- hello\n",
                    "niri msg -j focused-window\n",
                    "niri msg action focus-workspace-up\n",
                    "niri msg action focus-workspace-down\n",
                )
            );
            Ok(())
        },
    )
}

async fn move_after_failed_drag_motion() -> Result<()> {
    let mut desktop = Backend::open(&linux_options()).await?;
    desktop.execute(&json!({"type":"computer.drag"})).await?;
    let err = desktop
        .execute(&json!({"type":"computer.move","x":{"bogus":12}}))
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "Invalid cursor coordinate");
    desktop
        .execute(&json!({"type":"computer.move","x":41,"y":67}))
        .await?;
    desktop.reset().await
}

#[test]
fn sway_failed_move_releases_drag_before_next_move() -> Result<()> {
    isolated_on(
        "sway_failed_move_releases_drag_before_next_move",
        "SWAYSOCK",
        async {
            wayland_worker()?;
            move_after_failed_drag_motion().await?;
            assert_eq!(
                wayland_packets()?,
                [
                    json!({"op":"button","code":272,"down":true}),
                    json!({"op":"button","code":272,"down":false}),
                    json!({"op":"move","x":41,"y":67,"width":1280,"height":720,"transform":"Normal"}),
                ]
            );
            Ok(())
        },
    )
}

#[test]
fn hyprland_failed_move_releases_drag_before_next_move() -> Result<()> {
    isolated(
        "hyprland_failed_move_releases_drag_before_next_move",
        async {
            move_after_failed_drag_motion().await?;
            assert!(fs::read_to_string("calls")?.ends_with(concat!(
                "ydotool click 0x40\n",
                "ydotool click 0x80\n",
                "hyprctl dispatch hl.dsp.cursor.move({x=82,y=134})\n",
                "hyprctl dispatch movecursor 82 134\n",
            )));
            Ok(())
        },
    )
}

#[test]
fn hyprland_failed_scroll_releases_drag_before_next_move() -> Result<()> {
    isolated(
        "hyprland_failed_scroll_releases_drag_before_next_move",
        async {
            let mut desktop = Backend::open(&linux_options()).await?;
            desktop.execute(&json!({"type":"computer.drag"})).await?;
            fs::write("fail-scroll", "")?;
            assert!(
                desktop
                    .execute(&json!({"type":"computer.scroll","delta_y":-80}))
                    .await
                    .is_err()
            );
            desktop
                .execute(&json!({"type":"computer.move","x":41,"y":67}))
                .await?;
            assert!(fs::read_to_string("calls")?.ends_with(concat!(
                "ydotool click 0x40\n",
                "ydotool mousemove -w -- 0 -2\n",
                "ydotool click 0x80\n",
                "hyprctl dispatch hl.dsp.cursor.move({x=82,y=134})\n",
                "hyprctl dispatch movecursor 82 134\n",
            )));
            desktop.reset().await
        },
    )
}

#[test]
fn hyprland_release_all_clears_modifiers_even_if_button_up_fails() -> Result<()> {
    isolated(
        "hyprland_release_all_clears_modifiers_even_if_button_up_fails",
        async {
            let mut desktop = Backend::open(&linux_options()).await?;
            desktop
                .execute(&json!({"type":"computer.hold","key":"ctrl"}))
                .await?;
            desktop
                .execute(&json!({"type":"computer.hold","button":"left"}))
                .await?;
            assert_eq!(desktop.modifiers(), ["ctrl"]);
            fs::write("fail-up", "")?;
            assert!(
                desktop
                    .execute(&json!({"type":"computer.release"}))
                    .await
                    .is_err()
            );
            assert!(desktop.modifiers().is_empty());
            desktop
                .execute(&json!({"type":"computer.press","key":"w"}))
                .await?;
            assert!(fs::read_to_string("calls")?.ends_with("wtype -s 45 -- w\n"));
            fs::remove_file("fail-up")?;
            desktop.reset().await
        },
    )
}

#[test]
fn failed_super_shortcut_releases_ydotool_holds() -> Result<()> {
    isolated("failed_super_shortcut_releases_ydotool_holds", async {
        let mut desktop = Backend::open(&linux_options()).await?;
        desktop
            .execute(&json!({"type":"computer.hold","button":"left"}))
            .await?;
        desktop
            .execute(&json!({"type":"computer.hold","key":"super"}))
            .await?;
        wayland_worker()?;
        fs::write("reject", "")?;
        assert!(
            desktop
                .execute(&json!({"type":"computer.press","key":"l"}))
                .await
                .is_err()
        );
        assert_eq!(desktop.modifiers(), ["super"]);
        desktop.reset().await?;
        assert!(desktop.modifiers().is_empty());
        assert!(
            fs::read_to_string("calls")?
                .ends_with("ydotool click 0x40\nwaterfall-wayland\nydotool click 0x80\n")
        );
        Ok(())
    })
}

#[test]
fn hyprland_without_ydotoold() -> Result<()> {
    isolated("hyprland_without_ydotoold", async {
        wayland_worker()?;
        fs::remove_file("ydotool.sock")?;
        fs::write("ydotool", "#!/bin/sh\necho ydotool >> calls\nexit 2\n")?;
        let opts = linux_options();
        let mut desktop = Backend::open(&opts).await?;
        for cmd in [
            json!({"type":"computer.click","x":20,"y":30}),
            json!({"type":"computer.hold","key":"shift"}),
            json!({"type":"computer.click","button":"right"}),
            json!({"type":"computer.release"}),
            json!({"type":"computer.scroll","dy":-40}),
            json!({"type":"computer.hotkey","keys":["ctrl","l"]}),
            json!({"type":"computer.drag","button":"left"}),
        ] {
            desktop.execute(&cmd).await?;
        }
        // A cancelled drag must release its button on the same device.
        desktop.reset().await?;
        assert_eq!(
            wayland_packets()?,
            [
                json!({"op":"move","x":20,"y":30,"width":1720,"height":720,"transform":"Normal"}),
                json!({"op":"button","code":272,"down":true}),
                json!({"op":"button","code":272,"down":false}),
                json!({"op":"modifiers","mods":1}),
                json!({"op":"button","code":273,"down":true}),
                json!({"op":"button","code":273,"down":false}),
                json!({"op":"modifiers","mods":0}),
                json!({"op":"scroll","dx":0,"dy":1}),
                json!({"op":"press","code":38,"mods":4}),
                json!({"op":"button","code":272,"down":true}),
                json!({"op":"button","code":272,"down":false}),
            ]
        );
        let calls = fs::read_to_string("calls")?;
        assert!(calls.contains(concat!(
            "waterfall-wayland\n",
            "hyprctl dispatch hl.dsp.cursor.move({x=40,y=60})\n",
            "hyprctl dispatch movecursor 40 60",
        )));
        assert_eq!(fs::read_to_string("output")?, "--output DP-1\n");
        assert!(!calls.contains("ydotool"));
        Ok(())
    })
}

#[test]
fn hyprland_lua_dispatch_keeps_hl_dsp_without_legacy_fallback() -> Result<()> {
    isolated(
        "hyprland_lua_dispatch_keeps_hl_dsp_without_legacy_fallback",
        async {
            wayland_worker()?;
            fs::write("lua-dispatch", "")?;
            let mut desktop = Backend::open(&linux_options()).await?;
            for cmd in [
                json!({"type":"computer.click","x":20,"y":30}),
                json!({"type":"computer.hotkey","name":"show_desktop"}),
                json!({"type":"computer.hotkey","name":"space_left"}),
                json!({"type":"computer.hotkey","name":"space_right"}),
            ] {
                desktop.execute(&cmd).await?;
            }

            // A Lua action warning/error must surface the Lua diagnostic and keep
            // `legacy_dispatch` disabled for subsequent commands.
            fs::write("lua-dispatch-reply", "warning: Bad special workspace\n")?;
            let err = desktop
                .execute(&json!({"type":"computer.hotkey","name":"show_desktop"}))
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("warning: Bad special workspace"),
                "{err:#}"
            );
            fs::remove_file("lua-dispatch-reply")?;
            desktop
                .execute(&json!({"type":"computer.move","x":50,"y":90}))
                .await?;
            desktop.reset().await?;

            assert_eq!(fs::read_to_string("output")?, "--output DP-1\n");
            assert_eq!(
                wayland_packets()?,
                [
                    json!({"op":"move","x":20,"y":30,"width":1720,"height":720,"transform":"Normal"}),
                    json!({"op":"button","code":272,"down":true}),
                    json!({"op":"button","code":272,"down":false}),
                    json!({"op":"move","x":50,"y":90,"width":1720,"height":720,"transform":"Normal"}),
                ]
            );
            let calls = fs::read_to_string("calls")?;
            assert!(calls.contains(concat!(
                "waterfall-wayland\n",
                "hyprctl dispatch hl.dsp.cursor.move({x=40,y=60})\n",
                "hyprctl dispatch hl.dsp.workspace.toggle_special()\n",
                "hyprctl dispatch hl.dsp.focus({workspace=\"e-1\"})\n",
                "hyprctl dispatch hl.dsp.focus({workspace=\"e+1\"})\n",
            )));
            assert!(calls.ends_with("hyprctl dispatch hl.dsp.cursor.move({x=100,y=180})\n"));
            assert!(!calls.contains("movecursor"));
            assert!(!calls.contains("workspace e-1"));
            Ok(())
        },
    )
}

#[test]
fn hyprland_hyprlang_hotkeys_fall_back_once() -> Result<()> {
    isolated("hyprland_hyprlang_hotkeys_fall_back_once", async {
        let mut desktop = Backend::open(&linux_options()).await?;
        for name in ["show_desktop", "space_left", "space_right"] {
            desktop
                .execute(&json!({"type":"computer.hotkey","name":name}))
                .await?;
        }
        desktop.reset().await?;
        assert_eq!(
            fs::read_to_string("calls")?,
            concat!(
                "hyprctl monitors -j\n",
                "hyprctl dispatch hl.dsp.workspace.toggle_special()\n",
                "hyprctl dispatch togglespecialworkspace\n",
                "hyprctl dispatch workspace e-1\n",
                "hyprctl dispatch workspace e+1\n",
            )
        );
        Ok(())
    })
}

#[test]
fn hyprland_multi_monitor_scopes_virtual_pointer() -> Result<()> {
    isolated("hyprland_multi_monitor_scopes_virtual_pointer", async {
        wayland_worker()?;
        fs::write(
            "monitors",
            json!([
                {
                    "name": "DP-1",
                    "focused": false,
                    "x": -1920,
                    "y": 0,
                    "width": 1920,
                    "height": 1080,
                    "scale": 1.0,
                    "transform": 0
                },
                {
                    "name": "DP-2",
                    "focused": true,
                    "x": 0,
                    "y": 0,
                    "width": 3840,
                    "height": 2160,
                    "scale": 1.5,
                    "transform": 1
                }
            ])
            .to_string(),
        )?;

        // Focused monitor (scaled + rotated DP-2 -> logical 1440x2560, screen 406x720)
        // must bind waterfall-wayland to DP-2 so motion_absolute maps onto DP-2's logical box.
        let mut focused = Backend::open(&linux_options()).await?;
        focused
            .execute(&json!({"type":"computer.click","x":203,"y":360}))
            .await?;
        focused.reset().await?;
        assert_eq!(fs::read_to_string("output")?, "--output DP-2\n");
        assert_eq!(
            wayland_packets()?,
            [
                json!({"op":"move","x":203,"y":360,"width":406,"height":720,"transform":"Normal"}),
                json!({"op":"button","code":272,"down":true}),
                json!({"op":"button","code":272,"down":false}),
            ]
        );
        assert!(fs::read_to_string("calls")?.contains("hyprctl dispatch movecursor 720 1280\n"));

        // Explicit negative-offset monitor (DP-1 -> logical 1920x1080 at (-1920, 0), screen 1280x720)
        // must bind waterfall-wayland to DP-1 and warp hyprctl into negative x coordinates.
        fs::write("output", "")?;
        fs::write("packets", "")?;
        fs::write("calls", "")?;
        let select_opts = {
            let mut options = linux_options();
            options.loaded_config.monitors = Some("DP-1".parse()?);
            options
        };
        let mut selected = Backend::open(&select_opts).await?;
        selected
            .execute(&json!({"type":"computer.click","x":640,"y":360}))
            .await?;
        selected.reset().await?;
        assert_eq!(fs::read_to_string("output")?, "--output DP-1\n");
        assert_eq!(
            wayland_packets()?,
            [
                json!({"op":"move","x":640,"y":360,"width":1280,"height":720,"transform":"Normal"}),
                json!({"op":"button","code":272,"down":true}),
                json!({"op":"button","code":272,"down":false}),
            ]
        );
        assert!(fs::read_to_string("calls")?.contains("hyprctl dispatch movecursor -960 540\n"));

        // All displays spans the bounding box (-1920..1440, 0..2560) = 3360x2560 (screen 946x720)
        // and leaves waterfall-wayland unbound so motion_absolute maps across the full desktop.
        fs::write("output", "")?;
        fs::write("packets", "")?;
        fs::write("calls", "")?;
        let all_opts = {
            let mut options = linux_options();
            options.loaded_config.monitors = Some("all".parse()?);
            options
        };
        let mut all = Backend::open(&all_opts).await?;
        all.execute(&json!({"type":"computer.click","x":473,"y":360}))
            .await?;
        all.reset().await?;
        assert_eq!(fs::read_to_string("output")?, "\n");
        assert_eq!(
            wayland_packets()?,
            [
                json!({"op":"move","x":473,"y":360,"width":946,"height":720,"transform":"Normal"}),
                json!({"op":"button","code":272,"down":true}),
                json!({"op":"button","code":272,"down":false}),
            ]
        );
        assert!(fs::read_to_string("calls")?.contains("hyprctl dispatch movecursor -240 1280\n"));
        Ok(())
    })
}

#[test]
fn hyprland_without_ydotool_binary() -> Result<()> {
    isolated("hyprland_without_ydotool_binary", async {
        wayland_worker()?;
        fs::remove_file("ydotool")?;
        let opts = linux_options();
        let mut desktop = Backend::open(&opts).await?;
        desktop
            .execute(&json!({"type":"computer.click","button":"middle"}))
            .await?;
        desktop.reset().await?;
        assert_eq!(
            wayland_packets()?,
            [
                json!({"op":"button","code":274,"down":true}),
                json!({"op":"button","code":274,"down":false}),
            ]
        );
        Ok(())
    })
}

#[test]
fn hyprland_falls_back_only_before_input() -> Result<()> {
    isolated("hyprland_falls_back_only_before_input", async {
        let opts = linux_options();
        let click = json!({"type":"computer.click"});
        wayland_worker()?;
        fs::write(
            "waterfall-wayland",
            "#!/bin/sh\necho unavailable >> calls\nexit 1\n",
        )?;
        let mut desktop = Backend::open(&opts).await?;
        desktop.execute(&click).await?;
        desktop
            .execute(&json!({"type":"computer.hold","character":"w"}))
            .await?;
        desktop.reset().await?;
        assert_eq!(
            fs::read_to_string("calls")?,
            "hyprctl monitors -j\nunavailable\nydotool click 0x40\nydotool click 0x80\nydotool key 17:1\nydotool key 17:0\n"
        );

        // Once a press may have reached the compositor, never replay it via ydotool.
        fs::write("calls", "")?;
        wayland_worker()?;
        fs::write("lose_ack", "")?;
        // Reset allows a fresh handshake, even after using the fallback.
        assert!(desktop.execute(&click).await.is_err());
        fs::remove_file("waterfall-wayland")?;
        assert!(desktop.execute(&click).await.is_err());
        desktop.reset().await?;
        fs::remove_file("lose_ack")?;
        desktop.reset().await?;
        assert_eq!(
            wayland_packets()?,
            [json!({"op":"button","code":272,"down":true})]
        );
        assert!(!fs::read_to_string("calls")?.contains("ydotool"));
        Ok(())
    })
}

#[test]
fn hyprland_reports_missing_input_backends() -> Result<()> {
    isolated("hyprland_reports_missing_input_backends", async {
        fs::remove_file("ydotool")?;
        let opts = linux_options();
        let err = Backend::open(&opts).await.err().expect("no usable input");
        assert!(err.is::<super::ControlUnavailable>());
        // Without either direct input route the only safe fallback is the
        // desktop portal. This test bus deliberately has no portal service.
        assert!(
            format!("{err:#}").contains("ScreenCast unavailable"),
            "{err:#}"
        );
        Ok(())
    })
}

#[test]
fn hyprland_holds_character_until_release() -> Result<()> {
    isolated("hyprland_holds_character_until_release", async {
        wayland_worker()?;
        let opts = linux_options();
        let mut desktop = Backend::open(&opts).await?;
        let hold = json!({"type":"computer.hold","character":"w"});
        desktop.execute(&hold).await?;
        desktop.execute(&hold).await?;
        desktop
            .execute(&json!({"type":"computer.sleep","ms":1}))
            .await?;
        assert!(desktop.modifiers().is_empty());
        assert_eq!(
            wayland_packets()?,
            [json!({"op":"key","code":17,"down":true})]
        );
        desktop
            .execute(&json!({"type":"computer.release","character":"w"}))
            .await?;
        desktop.reset().await?;
        assert_eq!(
            wayland_packets()?,
            [
                json!({"op":"key","code":17,"down":true}),
                json!({"op":"key","code":17,"down":false}),
            ]
        );
        Ok(())
    })
}

#[test]
fn hyprland_cleans_up_held_keys() -> Result<()> {
    isolated("hyprland_cleans_up_held_keys", async {
        wayland_worker()?;
        let opts = linux_options();
        let mut desktop = Backend::open(&opts).await?;
        let hold = json!({"type":"computer.hold","key":"W"});
        desktop.execute(&hold).await?;
        desktop
            .execute(&json!({"type":"computer.hold","character":"d"}))
            .await?;
        desktop
            .execute(&json!({"type":"computer.release","character":"w"}))
            .await?;
        desktop.execute(&json!({"type":"computer.release"})).await?;
        desktop.execute(&hold).await?;
        assert!(
            desktop
                .execute(&json!({"type":"computer.hold","key":"invalid"}))
                .await
                .is_err()
        );
        desktop.execute(&hold).await?;
        desktop.reset().await?;
        assert_eq!(
            wayland_packets()?,
            [
                json!({"op":"key","code":17,"down":true}),
                json!({"op":"key","code":32,"down":true}),
                json!({"op":"key","code":17,"down":false}),
                json!({"op":"key","code":32,"down":false}),
                json!({"op":"key","code":17,"down":true}),
                json!({"op":"key","code":17,"down":false}),
                json!({"op":"key","code":17,"down":true}),
                json!({"op":"key","code":17,"down":false}),
            ]
        );
        Ok(())
    })
}

#[test]
fn hyprland_holds_arrows_separately_from_mouse_buttons() -> Result<()> {
    isolated(
        "hyprland_holds_arrows_separately_from_mouse_buttons",
        async {
            wayland_worker()?;
            let opts = linux_options();
            let mut desktop = Backend::open(&opts).await?;
            for cmd in [
                json!({"type":"computer.hold","key":"left"}),
                json!({"type":"computer.hold","key":"","character":"w"}),
                json!({"type":"computer.release","key":"","character":"w"}),
                json!({"type":"computer.hold","button":"left"}),
                json!({"type":"computer.release","button":"left"}),
                json!({"type":"computer.release","key":"left"}),
            ] {
                desktop.execute(&cmd).await?;
            }
            desktop.reset().await?;
            assert_eq!(
                wayland_packets()?,
                [
                    json!({"op":"key","code":105,"down":true}),
                    json!({"op":"key","code":17,"down":true}),
                    json!({"op":"key","code":17,"down":false}),
                    json!({"op":"button","code":272,"down":true}),
                    json!({"op":"button","code":272,"down":false}),
                    json!({"op":"key","code":105,"down":false}),
                ]
            );
            assert!(!fs::read_to_string("calls")?.contains("ydotool"));
            Ok(())
        },
    )
}

#[test]
fn hyprland_retries_failed_holds_after_worker_recovery() -> Result<()> {
    isolated(
        "hyprland_retries_failed_holds_after_worker_recovery",
        async {
            fs::remove_file("ydotool")?;
            let opts = linux_options();
            let hold = json!({"type":"computer.hold","character":"w"});
            assert!(Backend::open(&opts).await.is_err());
            wayland_worker()?;
            fs::write(
                "waterfall-wayland",
                "#!/bin/sh\necho '\"ready\"'\nread -r packet\nexit 1\n",
            )?;
            let mut desktop = Backend::open(&opts).await?;
            assert!(desktop.execute(&hold).await.is_err());
            desktop.reset().await?;
            wayland_worker()?;
            desktop.execute(&hold).await?;
            desktop.reset().await?;
            assert_eq!(
                wayland_packets()?,
                [
                    json!({"op":"key","code":17,"down":true}),
                    json!({"op":"key","code":17,"down":false}),
                ]
            );
            Ok(())
        },
    )
}

#[test]
fn hyprland_super_shortcuts_use_physical_keys() -> Result<()> {
    isolated("hyprland_super_shortcuts_use_physical_keys", async {
        wayland_worker()?;
        let opts = linux_options();
        let mut desktop = Backend::open(&opts).await?;
        for cmd in [
            json!({"type":"computer.hold","key":"cmd"}),
            json!({"type":"computer.press","character":"3"}),
            json!({"type":"computer.release","key":"command"}),
            json!({"type":"computer.hotkey","keys":["super","shift","enter"]}),
            json!({"type":"computer.hotkey","keys":["cmd","option","t"]}),
            json!({"type":"computer.hotkey","keys":["cmd","ctrl","option","f12"]}),
            json!({"type":"computer.hotkey","keys":["ctrl","alt","f1"]}),
        ] {
            desktop.execute(&cmd).await?;
        }
        assert!(desktop.modifiers().is_empty());
        desktop.reset().await?;
        assert_eq!(
            wayland_packets()?,
            [
                json!({"op":"modifiers","mods":64}),
                json!({"op":"press","mods":64,"code":4}),
                json!({"op":"modifiers","mods":0}),
                json!({"op":"press","mods":65,"code":28}),
                json!({"op":"press","mods":72,"code":20}),
                json!({"op":"press","mods":76,"code":88}),
                json!({"op":"press","mods":12,"code":59}),
            ]
        );
        assert_eq!(
            fs::read_to_string("calls")?,
            "hyprctl monitors -j\nwaterfall-wayland\n"
        );
        Ok(())
    })
}

#[test]
fn hyprland_input_and_cancellation() -> Result<()> {
    isolated("hyprland_input_and_cancellation", hyprland())
}

async fn hyprland() -> Result<()> {
    let mut desktop = Backend::open(&linux_options()).await?;
    for (x, y) in [(550, 330), (25, 40), (50, 90)] {
        desktop
            .execute(&json!({"type":"computer.move","x":{"absolute":x},"y":{"absolute":y}}))
            .await?;
    }
    let calls = fs::read_to_string("calls")?;
    assert!(calls.contains(concat!(
        "hyprctl dispatch hl.dsp.cursor.move({x=1100,y=660})\n",
        "hyprctl dispatch movecursor 1100 660\n",
    )));
    assert!(
        calls.ends_with("hyprctl dispatch movecursor 50 80\nhyprctl dispatch movecursor 100 180\n")
    );

    desktop
        .execute(&json!({"type":"computer.hotkey","name":"spotlight"}))
        .await?;
    desktop
        .execute(&json!({"type":"computer.text","text":"Mousepad"}))
        .await?;
    fs::write("empty", "")?;
    let enter = json!({"type":"computer.press","key":"enter"});
    assert!(desktop.execute(&enter).await.is_err());
    assert!(!fs::read_to_string("calls")?.contains("ydotool"));
    fs::remove_file("empty")?;
    desktop.execute(&enter).await?;
    desktop
        .execute(&json!({"type":"computer.hold","key":"ctrl"}))
        .await?;
    assert_eq!(desktop.modifiers(), ["ctrl"]);
    desktop
        .execute(&json!({"type":"computer.press","character":"l"}))
        .await?;
    desktop.execute(&json!({"type":"computer.release"})).await?;
    assert!(desktop.modifiers().is_empty());

    desktop
        .execute(&json!({"type":"computer.text","text":"echo hi\r\n\t"}))
        .await?;
    desktop
        .execute(&json!({"type":"computer.drag","button":"left"}))
        .await?;
    let paste = json!({"type":"computer.text","text":"first\nsecond"});
    assert!(
        timeout(Duration::from_millis(250), desktop.execute(&paste))
            .await
            .is_err()
    );
    desktop.reset().await?;
    let calls = fs::read_to_string("calls")?;
    assert!(calls.contains("dms ipc call launcher open\ndms ipc call island status"));
    assert!(calls.contains("ydotool key 29:1 38:1 38:0 29:0"));
    assert!(calls.contains("wtype -s 45 -- echo hi\nydotool key 28:1 28:0\nydotool key 15:1 15:0"));
    assert!(calls.ends_with("ydotool click 0x40\nwtype -s 45 -- first\nydotool click 0x80\n"));
    Ok(())
}

#[test]
fn umbriel_input_capture_hotkeys_inspect_and_noctalia_launcher() -> Result<()> {
    isolated_on(
        "umbriel_input_capture_hotkeys_inspect_and_noctalia_launcher",
        "UMBRIEL_SOCKET",
        async {
            wayland_worker()?;
            image::RgbImage::from_pixel(1280, 720, image::Rgb([12, 34, 56])).save("screen.ppm")?;

            let mut desktop = Backend::open(&linux_options()).await?;
            assert_eq!(desktop.screen.width, 1280);
            assert_eq!(desktop.screen.height, 720);

            let frame = desktop.capture.jpeg().await?;
            assert_eq!(
                image::load_from_memory(&frame)?.to_rgb8().dimensions(),
                (1280, 720)
            );

            desktop
                .execute(&json!({"type":"computer.move","x":300,"y":200}))
                .await?;
            desktop
                .execute(&json!({"type":"computer.click","button":"left"}))
                .await?;
            desktop
                .execute(&json!({"type":"computer.scroll","delta_y":-120}))
                .await?;
            desktop
                .execute(&json!({"type":"computer.hotkey","name":"space_left"}))
                .await?;
            desktop
                .execute(&json!({"type":"computer.hotkey","name":"space_right"}))
                .await?;
            desktop
                .execute(&json!({"type":"computer.hotkey","name":"show_desktop"}))
                .await?;
            desktop
                .execute(&json!({"type":"computer.hotkey","name":"spotlight"}))
                .await?;
            desktop.execute(&json!({"type":"computer.inspect"})).await?;

            fs::write("fail-noctalia", "")?;
            assert!(
                desktop
                    .execute(&json!({"type":"computer.hotkey","name":"spotlight"}))
                    .await
                    .is_err()
            );

            desktop.reset().await?;
            assert_eq!(fs::read_to_string("output")?, "--output DP-2\n");
            let packets = wayland_packets()?;
            assert_eq!(
                packets[0],
                json!({
                    "op":"move","x":300,"y":200,"width":1280,"height":720,"transform":"Normal"
                })
            );
            assert_eq!(packets[1], json!({"op":"button","code":272,"down":true}));
            assert_eq!(packets[2], json!({"op":"button","code":272,"down":false}));
            assert_eq!(packets[3], json!({"op":"scroll","dx":0,"dy":3}));

            let calls = fs::read_to_string("calls")?;
            assert!(calls.contains("umbriel outputs --json\n"), "{calls}");
            assert!(
                calls.contains("grim -c -t ppm -o DP-2 -s 0.5 -\n"),
                "{calls}"
            );
            assert!(
                calls.contains("umbriel msg workspace-previous\n"),
                "{calls}"
            );
            assert!(calls.contains("umbriel msg workspace-next\n"), "{calls}");
            assert!(
                calls.contains("umbriel msg workspace-toggle-show-desktop\n"),
                "{calls}"
            );
            assert!(
                calls.contains("noctalia msg panel-open launcher\n"),
                "{calls}"
            );
            assert!(calls.contains("umbriel focused-window --json\n"), "{calls}");
            assert!(!calls.contains("ydotool"), "{calls}");
            Ok(())
        },
    )
}
