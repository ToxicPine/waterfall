use std::{env, fs, os::unix::fs::PermissionsExt, process::Command};

use anyhow::{Context, Result};

use super::options::{Options, executable};

pub fn isolated_on(
    test: &str,
    socket: &str,
    fixture: impl Future<Output = Result<()>>,
) -> Result<()> {
    let name;
    let test = if test.contains("::") {
        test
    } else {
        name = format!("backend::dispatch_tests::{test}");
        &name
    };
    if env::var_os("WATERFALL_INPUT_FIXTURE").is_some() {
        assert_eq!(env::var("WATERFALL_INPUT_FIXTURE")?, env::var("PATH")?);
        fs::write("started", test)?;
        serve_registry()?;
        let _input_socket = std::os::unix::net::UnixDatagram::bind("ydotool.sock")?;
        let _listener = if matches!(socket, "NIRI_SOCKET" | "UMBRIEL_SOCKET") {
            use std::os::unix::net::UnixListener;
            Some(UnixListener::bind("test")?)
        } else {
            None
        };
        return tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(fixture);
    }
    let dir = tempfile::tempdir()?;
    for name in [
        "hyprctl", "niri", "umbriel", "grim", "dms", "noctalia", "wtype", "ydotool",
    ] {
        let exe = dir.path().join(name);
        fs::write(
            &exe,
            r#"#!/bin/sh
echo "${0##*/} $*" >> calls
case "$*" in
    'msg action focus-monitor-next')
        if test -f require-eof && ! test -s stopped; then exit 1; fi ;;
    'msg -j focused-output')
        if test -f fail-focus; then exit 1; fi
        if test -f focus; then exec "$CAT" focus; fi
        echo null ;;
    'msg -j outputs')
        if test -f outputs; then exec "$CAT" outputs; fi
        echo '{"DP-1":{"name":"DP-1","logical":null},"DP-2":{"name":"DP-2","logical":{"x":-2560,"y":0,"width":2560,"height":1440,"transform":"Flipped180"}}}' ;;
    'msg -j focused-window') echo '{"app_id":"editor","title":"Document"}' ;;
    'outputs --json')
        if test -f outputs; then exec "$CAT" outputs; fi
        echo '[{"name":"DP-1","enabled":false,"focused":false,"position":{"x":0,"y":0},"logical_size":{"width":0,"height":0},"transform":"normal"},{"name":"DP-2","enabled":true,"focused":true,"position":{"x":1920,"y":0},"logical_size":{"width":2560,"height":1440},"transform":"normal"}]' ;;
    'focused-window --json') echo '{"app_id":"org.xfce.mousepad","title":"Untitled"}' ;;
    'msg panel-open launcher')
        if test -f fail-noctalia; then exit 1; fi ;;
    '-c -t ppm -o DP-3 -s 0.375 -') exec "$CAT" portrait.ppm ;;
    '-c -t ppm -o DP-2 -s 0.5 -') exec "$CAT" screen.ppm ;;
    'mousemove -w -- '*) if test -f fail-scroll; then exit 1; fi ;;
    'click 0x80') if test -f fail-up; then exit 1; fi ;;
    'monitors -j')
        if test -f monitors; then exec "$CAT" monitors; fi
        echo '[{"focused":true,"name":"DP-1","width":3440,"height":1440}]' ;;
    '-j binds') echo '[{"key":"T","modmask":72,"description":"Toggle scratchpad","arg":"private"}]' ;;
    'dispatch hl.dsp.'*)
        if test -f lua-dispatch-reply; then exec "$CAT" lua-dispatch-reply; fi
        if test -f lua-dispatch; then echo ok; else echo "Invalid dispatcher"; fi ;;
    'dispatch movecursor '*|'dispatch togglespecialworkspace'|'dispatch workspace '*)
        if test -f lua-dispatch; then
            printf 'error: unexpected symbol\n\n → Note: dispatch in lua is a shorthand for hl.dispatch(...), your syntax might need to be updated.\n'
        else
            echo ok
        fi ;;
    'ipc call island status')
        if test -e empty; then echo '{"launcherInputFocused":true,"launcherResultCount":0}'
        else echo '{"launcherInputFocused":true,"launcherResultCount":1}'; fi ;;
    '-s 45 -- first') exec "$SLEEP" 5 ;;
esac
"#,
        )?;
        fs::set_permissions(exe, fs::Permissions::from_mode(0o700))?;
    }
    let child = Command::new(env::current_exe()?)
        .args(["--exact", test, "--nocapture"])
        .current_dir(dir.path())
        .env_clear()
        .env("WATERFALL_INPUT_FIXTURE", dir.path())
        .env("PATH", dir.path())
        .env("SLEEP", executable("sleep").context("missing sleep")?)
        .env("CAT", executable("cat").context("missing cat")?)
        .env(socket, "test")
        .env("WAYLAND_DISPLAY", "fixture")
        .env("XDG_RUNTIME_DIR", dir.path())
        .env("YDOTOOL_SOCKET", dir.path().join("ydotool.sock"))
        .status()?;
    assert!(child.success());
    assert_eq!(fs::read_to_string(dir.path().join("started"))?, test);
    Ok(())
}

// The isolated child runs the real registry probe. No surface or device can
// be bound. The fixture process owns the socket and exits after its single test.
fn serve_registry() -> Result<()> {
    use rustix::event::{PollFd, PollFlags, poll};
    use std::{os::unix::net::UnixListener, sync::Arc};
    use wayland_backend::server::{
        Backend, ClientId, GlobalHandler, GlobalId, Handle, ObjectData, ObjectId,
    };
    use wayland_client::Proxy;
    use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
    use wayland_protocols_wlr::{
        screencopy::v1::client::zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1,
        virtual_pointer::v1::client::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    };

    struct RegistryOnly;
    impl GlobalHandler<()> for RegistryOnly {
        fn bind(
            self: Arc<Self>,
            _: &Handle,
            _: &mut (),
            _: ClientId,
            _: GlobalId,
            _: ObjectId,
        ) -> Arc<dyn ObjectData<()>> {
            panic!("Capability discovery must never bind a Wayland device")
        }
    }

    let listener = UnixListener::bind("fixture")?;
    let mut server = Backend::<()>::new()?;
    for interface in [
        ZwlrScreencopyManagerV1::interface(),
        ZwlrVirtualPointerManagerV1::interface(),
        ZwpVirtualKeyboardManagerV1::interface(),
    ] {
        server
            .handle()
            .create_global(interface, interface.version, Arc::new(RegistryOnly));
    }
    std::thread::spawn(move || {
        loop {
            let fd = server.poll_fd();
            let mut fds = [
                PollFd::new(&listener, PollFlags::IN),
                PollFd::new(&fd, PollFlags::IN),
            ];
            poll(&mut fds, None).unwrap();
            if fds[0].revents().contains(PollFlags::IN) {
                let (client, _) = listener.accept().unwrap();
                server.handle().insert_client(client, Arc::new(())).unwrap();
            }
            server.dispatch_all_clients(&mut ()).unwrap();
            server.flush(None).unwrap();
        }
    });
    Ok(())
}

pub fn linux_options() -> Options {
    let mut opts = Options::default();
    opts.loaded_config.overlay = Some(false);
    opts
}
pub fn wayland_worker() -> Result<()> {
    fs::write(
        "waterfall-wayland",
        r#"#!/bin/sh
echo "$@" >> output
if test -n "$HYPRLAND_INSTANCE_SIGNATURE"; then echo waterfall-wayland >> calls; fi
if test -f fail-start; then exit 1; fi
if test -f block-ready; then > blocked; else echo '"ready"'; fi
while IFS= read -r packet; do
    echo "$packet" >> packets
    if test -f lose_ack; then exit 1; fi
    if test -f block-input; then > blocked; continue; fi
    if test -f reject; then echo '{"failed":"input denied"}'; continue; fi
    echo '"applied"'
    if test -f exit-after-ok; then exit 0; fi
done
echo eof >> stopped
if test -f fail-stop; then exit 1; fi
if test -f command-error; then exit 2; fi
if test -f stall; then exec "$SLEEP" 5; fi
if test -f signal; then kill -TERM $$; fi
"#,
    )?;
    fs::set_permissions("waterfall-wayland", fs::Permissions::from_mode(0o700))?;
    Ok(())
}

pub fn wayland_packets() -> Result<Vec<serde_json::Value>> {
    Ok(fs::read_to_string("packets")?
        .lines()
        .map(serde_json::from_str)
        .collect::<serde_json::Result<_>>()?)
}
