use super::*;

#[test]
fn hyprctl_dispatch_succeeds_only_on_ok() {
    assert!(hyprctl_dispatch_succeeded("ok"));
    assert!(hyprctl_dispatch_succeeded("OK"));
    assert!(hyprctl_dispatch_succeeded("ok\n"));
    assert!(!hyprctl_dispatch_succeeded(""));
    assert!(!hyprctl_dispatch_succeeded("Invalid dispatcher"));
    assert!(!hyprctl_dispatch_succeeded(
        "warning: Bad special workspace"
    ));
    assert!(!hyprctl_dispatch_succeeded(
        "current config provider doesn't support dispatch"
    ));
    assert!(!hyprctl_dispatch_succeeded(
        "eval is only supported with the lua config manager"
    ));
}

#[tokio::test]
async fn wayland_devices_refuse_global_ydotool() -> Result<()> {
    for compositor in [Compositor::Sway, Compositor::Niri, Compositor::Umbriel] {
        let (linux, _) = WaylandInput::new(Monitor::default_for(compositor), None);
        let err = linux.ydotool(&["--help"]).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("Global input is disabled for {compositor:?}")
        );
    }

    let (none, _) = WaylandInput::new(Monitor::default_for(Compositor::None), None);
    let err = none.ydotool(&["click", "0x40"]).await.unwrap_err();
    assert!(
        err.to_string().contains("No display server detected"),
        "{err:#}"
    );

    Ok(())
}
