use super::*;
use crate::{backend::Backend, input_fixture::*};
use std::{fs, sync::Mutex};

#[test]
fn hyprland_retries_failed_button_release_on_reset() -> Result<()> {
    isolated_on(
        "backend::wayland::input::display_tests::hyprland_retries_failed_button_release_on_reset",
        "HYPRLAND_INSTANCE_SIGNATURE",
        async {
            let mut desktop = Backend::open(&linux_options()).await?;
            assert_eq!(desktop.capture.current_epoch(), Some(0));
            desktop.execute(&json!({"type":"computer.drag"})).await?;
            fs::write("fail-up", "")?;
            assert!(desktop.reset().await.is_err());
            assert!(desktop.reset().await.is_err());
            fs::remove_file("fail-up")?;
            desktop.reset().await?;
            desktop
                .execute(&json!({"type":"computer.move","x":41,"y":67}))
                .await?;
            desktop.reset().await?;
            assert!(fs::read_to_string("calls")?.ends_with(concat!(
                "ydotool click 0x40\n",
                "ydotool click 0x80\n",
                "ydotool click 0x80\n",
                "ydotool click 0x80\n",
                "hyprctl dispatch hl.dsp.cursor.move({x=82,y=134})\n",
                "hyprctl dispatch movecursor 82 134\n",
            )));
            Ok(())
        },
    )
}

#[test]
fn portal_control_is_scoped_to_both_devices() -> Result<()> {
    isolated_on(
        "backend::wayland::input::display_tests::portal_control_is_scoped_to_both_devices",
        "WATERFALL_PORTAL_TEST",
        async {
            use super::super::portal::FakePortalEvent;
            for compositor in [Compositor::GnomeWayland, Compositor::KdeWayland] {
                let (mut blocked, _) = WaylandInput::new(Monitor::default_for(compositor), None);
                assert!(
                    blocked
                        .prepare()
                        .await
                        .unwrap_err()
                        .is::<crate::backend::ControlUnavailable>()
                );
                assert!(blocked.ydotool(&["click", "0x40"]).await.is_err());
                let events = Arc::new(Mutex::new(Vec::new()));
                let portal = PortalInput::fake(events.clone());
                let (mut input, _) =
                    WaylandInput::new(Monitor::default_for(compositor), Some(portal));
                input.prepare().await?;
                input
                    .execute("computer.click", &json!({"x":120,"y":240}))
                    .await?;
                input
                    .execute("computer.text", &json!({"text":"hi"}))
                    .await?;
                input.reset().await?;
                let recorded = events.lock().unwrap();
                assert!(recorded.contains(&FakePortalEvent::Move { x: 120, y: 240 }));
                assert!(recorded.contains(&FakePortalEvent::TypeText("hi".into())));
                assert!(recorded.contains(&FakePortalEvent::ReleaseAll));
            }
            assert!(!std::path::Path::new("calls").exists());
            Ok(())
        },
    )
}

#[test]
fn generic_wayland_without_portal_preserves_ydotool_and_wtype() -> Result<()> {
    isolated_on(
        "backend::wayland::input::display_tests::generic_wayland_without_portal_preserves_ydotool_and_wtype",
        "WATERFALL_GENERIC_WAYLAND_TEST",
        async {
            let (mut linux, _) =
                WaylandInput::new(Monitor::default_for(Compositor::GenericWayland), None);
            assert!(!linux.portal_scoped() && linux.ydotool_available());
            linux
                .execute("computer.move", &json!({"x": 40, "y": 60}))
                .await?;
            linux.execute("computer.click", &json!({})).await?;
            linux
                .execute("computer.text", &json!({"text": "generic"}))
                .await?;
            linux.reset().await?;
            assert_eq!(
                fs::read_to_string("calls")?,
                concat!(
                    "ydotool mousemove --absolute -x 40 -y 60\n",
                    "ydotool click 0x40\n",
                    "ydotool click 0x80\n",
                    "wtype -s 45 -- generic\n",
                )
            );
            Ok(())
        },
    )
}
