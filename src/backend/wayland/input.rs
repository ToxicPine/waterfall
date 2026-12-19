use std::{collections::BTreeSet, process::Stdio, sync::Arc, time::Duration};

use anyhow::{Context, Result, anyhow, bail, ensure};
use serde_json::{Value, json};
use tokio::{
    process::Child,
    sync::watch,
    time::{Instant, sleep, timeout},
};

use super::{portal::PortalInput, route::Route};
use crate::backend::{
    capture::{Capture, Source},
    display::Compositor,
    input::InputDevice,
    keys,
    wayland::monitor::{DisplayTarget, Monitor},
};
use crate::{
    cursor::Cursor,
    failure::with_cleanup,
    options::{executable, ydotool_socket},
    process::{Worker, command, output, run},
};

fn hyprctl_dispatch_succeeded(output: &str) -> bool {
    output.trim().eq_ignore_ascii_case("ok")
}

async fn dbus_call_unit(
    destination: &str,
    path: &str,
    interface: &str,
    method: &str,
) -> Result<()> {
    timeout(Duration::from_millis(1500), async {
        let conn = ashpd::zbus::Connection::session()
            .await
            .context("Connecting to session D-Bus")?;
        conn.call_method(Some(destination), path, Some(interface), method, &())
            .await
            .with_context(|| format!("Calling {destination}.{method}"))?;
        Ok::<(), anyhow::Error>(())
    })
    .await
    .context("D-Bus call timed out")?
}

async fn dbus_call_bool(
    destination: &str,
    path: &str,
    interface: &str,
    method: &str,
    arg: bool,
) -> Result<()> {
    timeout(Duration::from_millis(1500), async {
        let conn = ashpd::zbus::Connection::session()
            .await
            .context("Connecting to session D-Bus")?;
        conn.call_method(Some(destination), path, Some(interface), method, &(arg,))
            .await
            .with_context(|| format!("Calling {destination}.{method}"))?;
        Ok::<(), anyhow::Error>(())
    })
    .await
    .context("D-Bus call timed out")?
}

const UNCONFIRMED: &str = "Wayland input release was not confirmed";

#[derive(PartialEq)]
enum HyprlandInput {
    Undecided,
    Virtual,
    Ydotool,
}

enum WaylandDevices {
    Idle,
    Running {
        worker: Box<Worker>,
        // Cancellation can leave a partial request or an unread acknowledgement.
        dirty: bool,
        may_hold_input: bool,
    },
    Unconfirmed,
}

async fn stop_confirmed(worker: &mut Worker) -> Result<()> {
    drop(worker.writer.take());
    let status = match timeout(Duration::from_secs(1), worker.child.wait()).await {
        Ok(status) => status.context("Waiting for Wayland worker")?,
        Err(_) => {
            worker
                .child
                .kill()
                .await
                .context("Stopping stalled Wayland worker")?;
            bail!("Wayland worker timed out during shutdown");
        }
    };
    // Exit 2 reports a command failure after a successful release round trip.
    ensure!(
        matches!(status.code(), Some(0 | 2)),
        "Wayland worker exited with {status}"
    );
    Ok(())
}

pub(crate) struct WaylandInput {
    monitor: Arc<Monitor>,
    capture: watch::Sender<Option<DisplayTarget>>,
    cursor: Cursor,
    devices: WaylandDevices,
    hyprland_input: HyprlandInput,
    pub(in crate::backend) portal: Option<PortalInput>,
    route: Route,
    ydotool_socket: Option<std::path::PathBuf>,
    launcher: Option<Child>,
    dms: bool,
    legacy_dispatch: bool,
    buttons: BTreeSet<String>,
    held_keys: BTreeSet<u32>,
    pub(in crate::backend) modifiers: Vec<String>,
    pending_keys: Vec<u32>,
}

impl WaylandInput {
    #[cfg(test)]
    pub fn new(monitor: Monitor, portal: Option<PortalInput>) -> (Self, Capture) {
        let route = match monitor.compositor {
            Compositor::Hyprland => Route::Hyprland,
            Compositor::Sway | Compositor::Niri | Compositor::Umbriel => Route::VirtualDevices,
            Compositor::GnomeWayland | Compositor::KdeWayland => Route::Portal,
            _ => Route::Ydotool,
        };
        Self::for_route(route, monitor, portal)
    }

    pub(super) fn for_route(
        route: Route,
        monitor: Monitor,
        portal: Option<PortalInput>,
    ) -> (Self, Capture) {
        // Portal sessions must never fall back to global input.
        let route =
            if monitor.portal.is_some() || portal.is_some() || monitor.compositor.uses_portal() {
                Route::Portal
            } else {
                route
            };
        let monitor = Arc::new(monitor);
        let ydotool_socket = if matches!(route, Route::Ydotool | Route::Hyprland)
            && executable("ydotool").is_some()
        {
            ydotool_socket()
        } else {
            None
        };
        let epoch =
            u64::from(route == Route::VirtualDevices && monitor.compositor == Compositor::Niri);
        let (send, receive) = watch::channel(Some(DisplayTarget {
            epoch,
            monitor: monitor.clone(),
        }));
        let linux = Self {
            capture: send,
            cursor: Cursor::center(monitor.screen),
            monitor,
            devices: WaylandDevices::Idle,
            hyprland_input: HyprlandInput::Undecided,
            portal,
            route,
            ydotool_socket,
            launcher: None,
            dms: false,
            legacy_dispatch: false,
            buttons: BTreeSet::new(),
            held_keys: BTreeSet::new(),
            modifiers: vec![],
            pending_keys: vec![],
        };
        (linux, Capture::new(Source::Wayland(receive)))
    }

    fn requires_virtual_input(&self) -> bool {
        self.route == Route::VirtualDevices
    }

    pub(super) async fn prepare(&mut self) -> Result<()> {
        self.check_input()?;
        match self.route {
            Route::Portal => Ok(()),
            Route::VirtualDevices => self.start_devices().await,
            Route::Hyprland if !self.ydotool_available() => self
                .start_devices()
                .await
                .context("Hyprland requires waterfall-wayland or ydotoold"),
            Route::Hyprland => {
                self.use_virtual_input().await;
                Ok(())
            }
            Route::Ydotool if !self.ydotool_available() => {
                Err(Self::generic_wayland_unavailable_error())
            }
            Route::Ydotool => Ok(()),
        }
    }

    pub(in crate::backend) fn check_input(&self) -> Result<()> {
        if self.portal_scoped() {
            ensure!(
                self.portal.as_ref().is_some_and(|input| !input.is_closed()),
                crate::backend::ControlUnavailable::Input
            );
        }
        ensure!(
            !matches!(self.devices, WaylandDevices::Unconfirmed),
            UNCONFIRMED
        );
        Ok(())
    }

    pub(in crate::backend) fn has_holds(&self) -> bool {
        !self.buttons.is_empty() || !self.held_keys.is_empty() || !self.modifiers.is_empty()
    }

    fn dirty(&self) -> bool {
        matches!(self.devices, WaylandDevices::Running { dirty: true, .. })
    }

    fn niri(&self) -> bool {
        self.requires_virtual_input() && self.monitor.compositor == Compositor::Niri
    }
    fn hyprland(&self) -> bool {
        self.route == Route::Hyprland
    }
    fn umbriel(&self) -> bool {
        self.requires_virtual_input() && self.monitor.compositor == Compositor::Umbriel
    }
    fn gnome(&self) -> bool {
        self.monitor.compositor == Compositor::GnomeWayland
    }
    fn kde(&self) -> bool {
        self.monitor.compositor == Compositor::KdeWayland
    }
    fn uses_ydotool(&self) -> bool {
        self.route == Route::Ydotool
    }

    fn portal_scoped(&self) -> bool {
        self.route == Route::Portal
    }

    fn portal_input(&mut self) -> Result<&mut PortalInput> {
        self.portal
            .as_mut()
            .context(crate::backend::ControlUnavailable::Input)
    }

    fn ydotool_available(&self) -> bool {
        self.ydotool_socket.is_some()
    }

    fn generic_wayland_unavailable_error() -> anyhow::Error {
        anyhow!(
            "Wayland input on this compositor requires ydotool with a running ydotoold daemon \
             (start ydotoold or set YDOTOOL_SOCKET), or run under X11 (enigo), Sway, Niri, Hyprland, or Umbriel"
        )
    }

    // Keep the intended output across cancelled repairs, even while capture is suspended.
    async fn stop_devices(&mut self) -> Result<()> {
        self.check_input()?;
        let held = self.has_holds();
        let scoped = self.requires_virtual_input();
        let WaylandDevices::Running {
            worker,
            dirty,
            may_hold_input,
        } = &mut self.devices
        else {
            return Ok(());
        };
        *dirty = true;
        let result = stop_confirmed(worker).await;
        if result.is_err() && scoped && (*may_hold_input || held) {
            self.devices = WaylandDevices::Unconfirmed;
            if self.niri() {
                self.capture.send_replace(None);
            }
            return result.context(UNCONFIRMED);
        }
        self.devices = WaylandDevices::Idle;
        // A helper used only for Super shortcuts cannot release ydotool holds.
        if self.hyprland_input != HyprlandInput::Ydotool {
            self.buttons.clear();
            self.held_keys.clear();
            self.modifiers.clear();
        }
        result
    }

    async fn start_devices(&mut self) -> Result<()> {
        self.check_input()?;
        ensure!(
            self.requires_virtual_input() || self.hyprland(),
            "This session cannot open virtual input devices"
        );
        if matches!(self.devices, WaylandDevices::Idle) {
            let output = if self.niri() {
                Some(
                    self.monitor
                        .output
                        .as_deref()
                        .context("Missing Niri output name")?,
                )
            } else if self.umbriel() || self.hyprland() {
                self.monitor.output.as_deref()
            } else {
                None
            };
            let worker = Worker::wayland(output)?;
            self.devices = WaylandDevices::Running {
                worker: Box::new(worker),
                dirty: true,
                may_hold_input: false,
            };
            let WaylandDevices::Running { worker, dirty, .. } = &mut self.devices else {
                unreachable!()
            };
            if let Err(error) = worker.expect(super::InputReply::Ready).await {
                return with_cleanup(
                    Err(error),
                    self.stop_devices().await,
                    "Stopping Wayland input",
                );
            }
            *dirty = false;
            if self.hyprland() && self.hyprland_input == HyprlandInput::Undecided {
                self.hyprland_input = HyprlandInput::Virtual;
            }
        }
        Ok(())
    }

    async fn send_device_input(&mut self, payload: Value) -> Result<()> {
        self.start_devices().await?;
        let WaylandDevices::Running {
            worker,
            dirty,
            may_hold_input,
        } = &mut self.devices
        else {
            unreachable!()
        };
        *dirty = true;
        *may_hold_input = match payload["op"].as_str() {
            Some("move" | "scroll") => false,
            Some("button" | "key") => payload["down"] == true,
            Some("modifiers") => payload["mods"] != 0,
            _ => true,
        };
        if let Err(error) = worker.input(payload).await {
            return with_cleanup(
                Err(error),
                self.stop_devices().await,
                "Stopping Wayland input",
            );
        }
        *dirty = false;
        *may_hold_input = false;
        Ok(())
    }

    // Negotiate before sending input. Once a button might be down, switching
    // devices or replaying an unacknowledged event can leave it stuck.
    async fn use_virtual_input(&mut self) -> bool {
        if !self.hyprland() {
            return self.requires_virtual_input();
        }
        match self.hyprland_input {
            HyprlandInput::Virtual => return true,
            HyprlandInput::Ydotool => return false,
            HyprlandInput::Undecided => {}
        }
        if let Err(err) = self.start_devices().await {
            tracing::warn!(io_kind=?crate::failure::io_kind(&err),causes=err.chain().count(),"Hyprland virtual devices unavailable, using ydotool");
            self.hyprland_input = HyprlandInput::Ydotool;
            return false;
        }
        true
    }

    async fn dispatch(&mut self, expression: &str, legacy: &[&str]) -> Result<()> {
        let mut lua_error = None;
        if !self.legacy_dispatch {
            // hyprctl prints "Invalid dispatcher" (or a Lua error) and still
            // exits 0. Treat only "ok" as success so hyprlang configs fall back
            // to the legacy dispatcher while Lua configs stay on `hl.dsp.*`.
            match run("hyprctl", &["dispatch", expression]).await {
                Ok(out) if hyprctl_dispatch_succeeded(&out) => return Ok(()),
                Ok(out) if !out.is_empty() && !out.eq_ignore_ascii_case("invalid dispatcher") => {
                    lua_error = Some(out);
                }
                _ => {}
            }
        }
        let mut args = vec!["dispatch"];
        args.extend_from_slice(legacy);
        let out = run("hyprctl", &args).await?;
        if !(hyprctl_dispatch_succeeded(&out) || out.is_empty()) {
            if let Some(err) = lua_error {
                bail!("hyprctl dispatch {expression} failed: {err}");
            }
            bail!("hyprctl {} failed: {out}", args.join(" "));
        }
        self.legacy_dispatch = true;
        Ok(())
    }

    async fn ydotool(&self, args: &[&str]) -> Result<()> {
        ensure!(
            !self.requires_virtual_input(),
            "Global input is disabled for {:?}",
            self.monitor.compositor
        );
        ensure!(
            !self.portal_scoped(),
            "Global ydotool input is disabled for portal sessions"
        );
        ensure!(
            self.monitor.compositor != Compositor::None,
            "No display server detected (set WAYLAND_DISPLAY or DISPLAY)"
        );
        if self.uses_ydotool() && !self.ydotool_available() {
            return Err(Self::generic_wayland_unavailable_error());
        }
        let mut cmd = command("ydotool");
        if let Some(socket) = &self.ydotool_socket {
            cmd.env("YDOTOOL_SOCKET", socket);
        }
        let result = output(cmd.args(args), Duration::from_secs(3)).await;
        if self.hyprland_input == HyprlandInput::Ydotool {
            result.context("Hyprland input needs a working waterfall-wayland helper or ydotool with a running ydotoold")?;
        } else {
            result?;
        }
        Ok(())
    }

    async fn send_keys(&self, sequence: impl IntoIterator<Item = (u32, bool)>) -> Result<()> {
        let seq: Vec<_> = sequence
            .into_iter()
            .map(|(k, down)| format!("{k}:{}", u8::from(down)))
            .collect();
        if seq.is_empty() {
            return Ok(());
        }
        let mut args = vec!["key"];
        args.extend(seq.iter().map(String::as_str));
        self.ydotool(&args).await
    }

    async fn ydotool_type(&self, text: &str) -> Result<()> {
        ensure!(
            text.is_ascii(),
            "ydotool can only type ASCII text; install wtype for Unicode input"
        );
        self.ydotool(&["type", "--key-delay", "1", "--", text])
            .await
    }

    async fn wait_for_launcher(&self, require_match: bool) -> Result<()> {
        let deadline = Instant::now() + Duration::from_millis(1500);
        loop {
            let data = run("dms", &["ipc", "call", "island", "status"]).await?;
            let status: Value = serde_json::from_str(&data)?;
            if status.get("launcherInputFocused").is_none() {
                // Older DMS versions don't report focus.
                sleep(Duration::from_millis(180)).await;
                return Ok(());
            }
            if status["launcherInputFocused"] == true
                && (!require_match || status["launcherResultCount"].as_u64().unwrap_or(0) > 0)
            {
                return Ok(());
            }
            ensure!(Instant::now() < deadline, "No focused launcher result");
            sleep(Duration::from_millis(50)).await;
        }
    }

    async fn open_launcher(&mut self) -> Result<()> {
        if let Some(launcher) = &mut self.launcher
            && launcher.try_wait()?.is_none()
        {
            return Ok(());
        }
        if self.gnome() {
            if dbus_call_unit(
                "org.gnome.Shell",
                "/org/gnome/Shell",
                "org.gnome.Shell",
                "FocusSearch",
            )
            .await
            .is_ok()
            {
                sleep(Duration::from_millis(180)).await;
                return Ok(());
            }
            self.press("super", &[])
                .await
                .context("Could not open GNOME Overview search")?;
            sleep(Duration::from_millis(220)).await;
            return Ok(());
        }
        if self.kde() {
            if dbus_call_unit("org.kde.krunner", "/App", "org.kde.krunner.App", "display")
                .await
                .is_ok()
            {
                sleep(Duration::from_millis(180)).await;
                return Ok(());
            }
            self.press("space", &["alt".into()])
                .await
                .context("Could not open KDE KRunner")?;
            sleep(Duration::from_millis(180)).await;
            return Ok(());
        }
        if self.portal_scoped() {
            return self.press("super", &[]).await;
        }
        if self.hyprland()
            && executable("dms").is_some()
            && run("dms", &["ipc", "call", "launcher", "open"])
                .await
                .is_ok()
        {
            self.dms = true;
            return self.wait_for_launcher(false).await;
        }
        if executable("noctalia").is_some()
            && run("noctalia", &["msg", "panel-open", "launcher"])
                .await
                .is_ok()
        {
            sleep(Duration::from_millis(180)).await;
            return Ok(());
        }
        let candidates: &[(&str, &[&str])] = &[
            (
                "fuzzel",
                &["--prompt=Open app: ", "--no-exit-on-keyboard-focus-loss"],
            ),
            ("rofi", &["-show", "drun"]),
            ("wofi", &["--show", "drun"]),
        ];
        for (program, args) in candidates {
            if executable(program).is_none() {
                continue;
            }
            let mut launcher = command(program).args(*args).stdout(Stdio::null()).spawn()?;
            if timeout(Duration::from_millis(200), launcher.wait())
                .await
                .is_err()
            {
                self.launcher = Some(launcher);
                return Ok(());
            }
        }
        if self.uses_ydotool() && self.ydotool_available() {
            return self.press("super", &[]).await;
        }
        bail!("No application launcher started")
    }

    async fn key_edge(&mut self, code: u32, down: bool) -> Result<()> {
        if self.portal_scoped() {
            if self.held_keys.contains(&code) == down {
                return Ok(());
            }
            if down {
                self.held_keys.insert(code);
            }
            self.portal_input()?.key_code(code, down).await?;
            if !down {
                self.held_keys.remove(&code);
            }
            return Ok(());
        }
        if self.held_keys.contains(&code) == down {
            return Ok(());
        }
        let virtual_input = self.use_virtual_input().await;
        if down && !virtual_input {
            self.held_keys.insert(code);
        }
        if virtual_input {
            self.send_device_input(json!({"op":"key","code":code,"down":down}))
                .await?;
            if down {
                self.held_keys.insert(code);
            }
        } else {
            self.send_keys([(code, down)]).await?;
        }
        if !down {
            self.held_keys.remove(&code);
        }
        Ok(())
    }

    pub async fn execute(&mut self, kind: &str, cmd: &Value) -> Result<()> {
        self.check_input()?;
        ensure!(self.capture.borrow().is_some(), "Niri display unavailable");
        // Recover before constructing any payload from the previous modifier state.
        if self.dirty() {
            self.stop_devices().await?;
        }
        let Err(error) = self.action(kind, cmd).await else {
            return Ok(());
        };
        let error = if error.is::<ashpd::Error>()
            || self.portal.as_ref().is_some_and(PortalInput::is_closed)
        {
            error.context(crate::backend::ControlUnavailable::Input)
        } else {
            error
        };
        let result = with_cleanup(
            Err(error),
            self.release_held_inputs().await,
            "Releasing Wayland input",
        );
        with_cleanup(
            result,
            self.release_pending_keys().await,
            "Releasing pending Wayland keys",
        )
    }

    async fn release_held_inputs(&mut self) -> Result<()> {
        if self.dirty() && self.hyprland_input != HyprlandInput::Ydotool {
            return self.stop_devices().await;
        }
        let mut result = Ok(());
        for code in self.held_keys.clone() {
            if let Err(e) = self.key_edge(code, false).await {
                result = with_cleanup(result, Err(e), "Releasing held Wayland key");
            }
        }
        with_cleanup(
            result,
            self.release_buttons().await,
            "Releasing pointer buttons",
        )
    }

    async fn release_buttons(&mut self) -> Result<()> {
        let mut result = Ok(());
        for button in self.buttons.clone() {
            if !self.buttons.contains(&button) {
                break;
            }
            result = with_cleanup(
                result,
                self.button(&button, false).await,
                "Releasing Wayland button",
            );
        }
        result
    }

    pub async fn reset(&mut self) -> Result<()> {
        let held = self.release_held_inputs().await;
        let keys = self.release_pending_keys().await;
        let portal = if let Some(portal) = &mut self.portal {
            portal.release_all().await
        } else {
            Ok(())
        };
        // Releasing held inputs may already have stopped the worker and
        // latched an unconfirmed release. Do not report that failure twice.
        let stopped = if matches!(self.devices, WaylandDevices::Running { .. }) {
            self.stop_devices().await
        } else {
            Ok(())
        };
        if self.check_input().is_ok() {
            self.modifiers.clear();
        }
        if self.buttons.is_empty() {
            self.hyprland_input = HyprlandInput::Undecided;
        }
        self.dms = false;
        let mut result = with_cleanup(held, keys, "Releasing pending keys");
        result = with_cleanup(result, portal, "Releasing portal input");
        result = with_cleanup(result, stopped, "Stopping Wayland devices");
        if let Some(mut launcher) = self.launcher.take() {
            result = with_cleanup(
                result,
                launcher.kill().await.map_err(Into::into),
                "Stopping the launcher",
            );
        }
        result
    }
}

impl InputDevice for WaylandInput {
    const STRICT_POINTER: bool = false;
    fn screen(&self) -> crate::protocol::Screen {
        self.monitor.screen
    }
    fn modifiers(&self) -> &[String] {
        &self.modifiers
    }
    fn before_click(&mut self) -> Result<()> {
        self.dms = false;
        Ok(())
    }
    async fn before_text(&self) -> Result<()> {
        if self.dms {
            self.wait_for_launcher(false).await?;
        }
        Ok(())
    }
    async fn scroll(&mut self, cmd: &Value) -> Result<()> {
        self.ensure_output_cursor().await?;
        let (dx, dy) = keys::scroll(cmd);
        if self.use_virtual_input().await {
            // A negative vertical service delta scrolls down, opposite to Wayland.
            self.send_device_input(json!({"op":"scroll","dx":-dx,"dy":-dy}))
                .await?;
        } else if self.portal_scoped() {
            self.start_pointer_modifiers().await?;
            let scroll_result = self.portal_input()?.scroll(dx, dy).await;
            let release_result = self.release_pending_keys().await;
            with_cleanup(scroll_result, release_result, "Releasing scroll modifiers")?;
        } else {
            self.start_pointer_modifiers().await?;
            self.ydotool(&["mousemove", "-w", "--", &dx.to_string(), &dy.to_string()])
                .await?;
            self.release_pending_keys().await?;
        }
        Ok(())
    }
    fn pointer_target(&self, cmd: &Value) -> Result<Cursor> {
        self.cursor.resolve(cmd, self.monitor.screen, false)
    }

    async fn ensure_output_cursor(&mut self) -> Result<()> {
        if self.niri() {
            self.move_to(self.cursor).await?;
        }
        Ok(())
    }

    async fn move_to(&mut self, cursor: Cursor) -> Result<()> {
        let Cursor { x, y } = cursor;
        let (sx, sy) = self.monitor.position(cursor);
        if self.requires_virtual_input() {
            let screen = self.monitor.screen;
            self.send_device_input(json!({
                "op":"move", "x":x, "y":y, "width":screen.width, "height":screen.height,
                "transform":self.monitor.transform,
            }))
            .await?;
        } else if self.hyprland() {
            // hyprctl warps the seat cursor in layout coordinates. Button
            // events go through zwlr_virtual_pointer; Hyprland delivers those
            // at that device's last motion, not at the hyprctl position, so
            // the virtual pointer has to move too (hyprwm/Hyprland#4167).
            let virtual_ok = self.use_virtual_input().await;
            self.dispatch(
                &format!("hl.dsp.cursor.move({{x={sx},y={sy}}})"),
                &["movecursor", &sx.to_string(), &sy.to_string()],
            )
            .await?;
            if virtual_ok {
                let screen = self.monitor.screen;
                self.send_device_input(json!({
                    "op":"move", "x":x, "y":y,
                    "width":screen.width, "height":screen.height,
                    "transform":self.monitor.transform,
                }))
                .await?;
            }
        } else if self.portal_scoped() {
            let screen = self.monitor.screen;
            self.portal_input()?.move_to(cursor, screen).await?;
        } else {
            self.ydotool(&[
                "mousemove",
                "--absolute",
                "-x",
                &sx.to_string(),
                "-y",
                &sy.to_string(),
            ])
            .await?;
        }
        self.cursor = cursor;
        Ok(())
    }

    async fn button(&mut self, button: &str, down: bool) -> Result<()> {
        let code = keys::button(button)?;
        if self.portal_scoped() {
            if down {
                self.buttons.insert(button.to_owned());
            }
            self.portal_input()?.button(code, down).await?;
            if !down {
                self.buttons.remove(button);
            }
            return Ok(());
        }
        let virtual_input = self.use_virtual_input().await;
        // Track host presses before awaiting them. The worker releases unacknowledged
        // virtual presses on EOF.
        if down && !virtual_input {
            self.buttons.insert(button.to_owned());
        }
        if virtual_input {
            self.send_device_input(json!({"op":"button","code":code,"down":down}))
                .await?;
            if down {
                self.buttons.insert(button.to_owned());
            }
        } else {
            let action = if down { 0x40 } else { 0x80 };
            self.ydotool(&["click", &format!("{:#x}", action + code - 272)])
                .await?;
        }
        if !down {
            self.buttons.remove(button);
        }
        Ok(())
    }

    async fn start_pointer_modifiers(&mut self) -> Result<()> {
        if self.modifiers.is_empty() || self.use_virtual_input().await {
            return Ok(());
        }
        if self.portal_scoped() {
            let codes = keys::codes(&self.modifiers)?;
            self.pending_keys = codes.clone();
            for code in codes {
                self.portal_input()?.key_code(code, true).await?;
            }
            return Ok(());
        }
        self.pending_keys = keys::codes(&self.modifiers)?;
        self.send_keys(self.pending_keys.iter().map(|&k| (k, true)))
            .await
    }

    async fn release_pending_keys(&mut self) -> Result<()> {
        if self.pending_keys.is_empty() {
            return Ok(());
        }
        if self.portal_scoped() {
            let mut result = Ok(());
            for i in (0..self.pending_keys.len()).rev() {
                let code = self.pending_keys[i];
                let release = self.portal_input()?.key_code(code, false).await;
                if release.is_ok() {
                    self.pending_keys.remove(i);
                }
                result = with_cleanup(result, release, "Releasing portal modifier");
            }
            return result;
        }
        self.send_keys(self.pending_keys.iter().rev().map(|&k| (k, false)))
            .await?;
        self.pending_keys.clear();
        Ok(())
    }

    async fn hold(&mut self, key: &str, down: bool) -> Result<()> {
        let mut result = Ok(());
        let next = if !down && key.is_empty() {
            result = self.release_held_inputs().await;
            if let Some(portal) = &mut self.portal {
                result = with_cleanup(result, portal.release_all().await, "Releasing portal input");
            }
            Vec::new()
        } else {
            let Ok((_, code, _)) = keys::modifier(key) else {
                let (code, _) =
                    keys::key(key).with_context(|| format!("Unsupported held key: {key}"))?;
                return self.key_edge(code, down).await;
            };
            let mut next = self.modifiers.clone();
            next.retain(|m| !keys::modifier(m).is_ok_and(|(_, held, _)| held == code));
            if down {
                next.push(key.to_owned());
            }
            next
        };
        if self.requires_virtual_input()
            || (!self.modifiers.is_empty() || !next.is_empty()) && self.use_virtual_input().await
        {
            let mods = keys::mask(&next)?;
            if let Err(e) = self
                .send_device_input(json!({"op":"modifiers","mods":mods}))
                .await
            {
                return with_cleanup(result, Err(e), "Updating Wayland modifiers");
            }
        }
        self.modifiers = next;
        result
    }

    async fn press(&mut self, key: &str, mods: &[String]) -> Result<()> {
        if self.portal_scoped() {
            if mods.is_empty() && key.chars().count() == 1 && !key.contains(['\n', '\r', '\t']) {
                return self.type_part(key).await;
            }
            let mask = keys::mask(mods)?;
            if let Some((code, shifted)) = keys::key(key) {
                let mut mod_codes = keys::codes(mods)?;
                if shifted && mask & 1 == 0 {
                    mod_codes.push(42);
                }
                let mut chars = key.chars();
                let letter = chars.next().filter(|_| chars.next().is_none());
                return self
                    .portal_input()?
                    .press_chord(code, &mod_codes, letter)
                    .await;
            }
            if let Ok((_, code, _)) = keys::modifier(&key.to_ascii_lowercase()) {
                let mod_codes = keys::codes(mods)?;
                return self
                    .portal_input()?
                    .press_chord(code, &mod_codes, None)
                    .await;
            }
            bail!("Unsupported key for portal input: {key}");
        }
        ensure!(
            self.monitor.compositor != Compositor::None,
            "No display server detected (set WAYLAND_DISPLAY or DISPLAY)"
        );
        let lower = key.to_ascii_lowercase();
        if self.dms && matches!(lower.as_str(), "enter" | "return" | "escape" | "esc") {
            if matches!(lower.as_str(), "enter" | "return") {
                self.wait_for_launcher(true).await?;
            }
            self.dms = false;
        }
        let mask = keys::mask(mods)?;
        let super_chord = self.hyprland() && mask & keys::SUPER_MASK != 0;
        if let Some((code, shifted)) = keys::key(key) {
            // Hyprland matches physical shortcuts against its keymap. wtype
            // assigns temporary keycodes which can trigger a different binding.
            let ctrl_alt_fn = matches!(code, 59..=68 | 87 | 88) && mask & (4 | 8) == (4 | 8);
            let shortcut = !mods.is_empty() || key.len() > 1 || key == " ";
            if self.requires_virtual_input()
                || super_chord
                || self.hyprland() && (code == keys::KEY_LEFTMETA || ctrl_alt_fn)
                || shortcut && self.use_virtual_input().await
            {
                return self
                    .send_device_input(
                        json!({"op":"press","code":code,"mods":mask|u32::from(shifted)}),
                    )
                    .await;
            }
            if shortcut && self.ydotool_available() {
                let mut codes = keys::codes(mods)?;
                if shifted && mask & 1 == 0 {
                    codes.push(42);
                }
                codes.push(code);
                self.pending_keys = codes;
                self.send_keys(
                    self.pending_keys
                        .iter()
                        .map(|&k| (k, true))
                        .chain(self.pending_keys.iter().rev().map(|&k| (k, false))),
                )
                .await?;
                self.pending_keys.clear();
                return Ok(());
            }
        }
        ensure!(!super_chord, "Unsupported key in Super shortcut: {key}");
        if mods.is_empty() && key.chars().count() == 1 && !key.contains(['\n', '\r', '\t']) {
            return self.type_part(key).await;
        }
        let name = keys::wtype_key(key);
        ensure!(!name.is_empty(), "Missing key name");
        let mut args = vec!["-s", "45"];
        for m in mods {
            args.extend(["-M", keys::modifier(m)?.0]);
        }
        args.extend(["-k", &name]);
        if self.uses_ydotool() {
            if executable("wtype").is_some() && run("wtype", &args).await.is_ok() {
                return Ok(());
            }
            return Err(Self::generic_wayland_unavailable_error());
        }
        run("wtype", &args).await?;
        Ok(())
    }

    async fn hotkey(&mut self, cmd: &Value) -> Result<()> {
        if let Some(name) = cmd["name"].as_str() {
            return match name.to_ascii_lowercase().as_str() {
                "spotlight" | "spotlight_window" => self.open_launcher().await,
                "show_desktop" if self.hyprland() => {
                    self.dispatch(
                        "hl.dsp.workspace.toggle_special()",
                        &["togglespecialworkspace"],
                    )
                    .await
                }
                "show_desktop" if self.umbriel() => {
                    run("umbriel", &["msg", "workspace-toggle-show-desktop"]).await?;
                    Ok(())
                }
                "show_desktop" if self.gnome() => self.press("d", &["super".into()]).await,
                "show_desktop" if self.kde() => {
                    if dbus_call_bool("org.kde.KWin", "/KWin", "org.kde.KWin", "showDesktop", true)
                        .await
                        .is_ok()
                    {
                        return Ok(());
                    }
                    self.press("d", &["super".into()]).await
                }
                key @ ("space_left" | "space_right") if self.hyprland() => {
                    let target = if key == "space_left" { "e-1" } else { "e+1" };
                    self.dispatch(
                        &format!("hl.dsp.focus({{workspace=\"{target}\"}})"),
                        &["workspace", target],
                    )
                    .await
                }
                key @ ("space_left" | "space_right") if self.niri() => {
                    let action = if key == "space_left" {
                        "focus-workspace-up"
                    } else {
                        "focus-workspace-down"
                    };
                    run("niri", &["msg", "action", action]).await?;
                    Ok(())
                }
                key @ ("space_left" | "space_right") if self.umbriel() => {
                    let action = if key == "space_left" {
                        "workspace-previous"
                    } else {
                        "workspace-next"
                    };
                    run("umbriel", &["msg", action]).await?;
                    Ok(())
                }
                key @ ("space_left" | "space_right") if self.gnome() => {
                    let arrow = if key == "space_left" { "left" } else { "right" };
                    self.press(arrow, &["super".into(), "alt".into()]).await
                }
                key @ ("space_left" | "space_right") if self.kde() => {
                    let method = if key == "space_left" {
                        "previousDesktop"
                    } else {
                        "nextDesktop"
                    };
                    if dbus_call_unit("org.kde.KWin", "/KWin", "org.kde.KWin", method)
                        .await
                        .is_ok()
                    {
                        return Ok(());
                    }
                    let arrow = if key == "space_left" { "left" } else { "right" };
                    self.press(arrow, &["ctrl".into(), "super".into()]).await
                }
                _ => bail!("Unsupported hotkey: {name}"),
            };
        }
        let keys: Vec<String> = serde_json::from_value(cmd["keys"].clone())?;
        let (key, mods) = keys.split_last().context("Empty hotkey")?;
        self.press(key, mods).await
    }

    async fn type_part(&mut self, text: &str) -> Result<()> {
        if self.portal_scoped() {
            return self.portal_input()?.type_text(text).await;
        }
        ensure!(
            self.monitor.compositor != Compositor::None,
            "No display server detected (set WAYLAND_DISPLAY or DISPLAY)"
        );
        if self.uses_ydotool() {
            if executable("wtype").is_some()
                && run("wtype", &["-s", "45", "--", text]).await.is_ok()
            {
                return Ok(());
            }
            if self.ydotool_available() {
                return self.ydotool_type(text).await;
            }
            return Err(Self::generic_wayland_unavailable_error());
        }
        if self.requires_virtual_input() || executable("wtype").is_some() {
            run("wtype", &["-s", "45", "--", text]).await?;
        } else {
            self.ydotool_type(text).await?;
        }
        Ok(())
    }

    async fn inspect(&self) -> String {
        let (w, h) = *self.monitor.dimensions.read().unwrap();
        let screen = self.monitor.screen;
        let mut description = format!("display={w}x{h}; stream={}x{}", screen.width, screen.height);
        if self.portal_scoped() {
            return description;
        }
        let (window, class) = match self.monitor.compositor {
            Compositor::Hyprland => (run("hyprctl", &["activewindow", "-j"]).await, "class"),
            Compositor::Niri => (
                run("niri", &["msg", "-j", "focused-window"]).await,
                "app_id",
            ),
            Compositor::Umbriel => (
                run("umbriel", &["focused-window", "--json"]).await,
                "app_id",
            ),
            _ => return description,
        };
        if let Ok(data) = window
            && let Ok(win) = serde_json::from_str::<Value>(&data)
            && win.is_object()
        {
            description.push_str(&format!(
                "; active_class={}; active_title={}",
                win[class], win["title"]
            ));
        }
        description
    }
}
#[cfg(test)]
mod display_tests;

#[cfg(test)]
mod tests;
