//! Permission-scoped capture and input through the XDG desktop portals.
//!
//! Uses `org.freedesktop.portal.ScreenCast` + PipeWire for continuous capture,
//! combined with `org.freedesktop.portal.RemoteDesktop` + `libei` (`reis`)
//! (with D-Bus `Notify*` fallback) for input.

mod capture;
mod eis;
mod video;
use self::eis::{EisClient, EisCommand};
use crate::{
    backend::{ControlUnavailable, capture::scale_screen},
    config::default_state_dir,
    cursor::Cursor,
    options::PortalInputMode,
    protocol::Screen,
};
use anyhow::{Context, Result, ensure};
use ashpd::desktop::{
    PersistMode, Session,
    remote_desktop::{
        Axis as PortalAxis, ConnectToEISOptions, DeviceType, KeyState as PortalKeyState,
        RemoteDesktop, SelectDevicesOptions, StartOptions,
    },
    screencast::{
        CursorMode, OpenPipeWireRemoteOptions, Screencast, SelectSourcesOptions, SourceType,
    },
};
pub use capture::PortalCapture;
use std::{
    collections::BTreeSet,
    fs,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{runtime::Handle, time::timeout};
use xkbcommon::xkb;

const REMOTE_DESKTOP_TOKEN_FILE: &str = "portal-remote-desktop.token";

fn load_restore_token_from(dir: &std::path::Path) -> Result<Option<String>> {
    match fs::read_to_string(dir.join(REMOTE_DESKTOP_TOKEN_FILE)) {
        Ok(text) => Ok((!text.trim().is_empty()).then(|| text.trim().to_owned())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).context("Reading desktop portal restore token"),
    }
}

fn save_restore_token_to(dir: &std::path::Path, token: Option<&str>) -> Result<()> {
    let path = dir.join(REMOTE_DESKTOP_TOKEN_FILE);
    if let Some(token) = token.map(str::trim).filter(|token| !token.is_empty()) {
        return crate::config::write_atomic(&path, token);
    }
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            Err(e).context("Removing desktop portal restore token")
        }
        _ => Ok(()),
    }
}

// An unreadable cache must not prevent a fresh interactive permission request.
fn load_restore_token() -> Option<String> {
    load_restore_token_from(&default_state_dir()?).unwrap_or_else(|error|{
        tracing::warn!(io_kind=?crate::failure::io_kind(&error),"Cannot read desktop portal restore token");
        None
    })
}

fn save_restore_token(token: Option<&str>) {
    if let Some(dir) = default_state_dir()
        && let Err(error) = save_restore_token_to(&dir, token)
    {
        tracing::warn!(io_kind=?crate::failure::io_kind(&error), removing=token.is_none(),"Cannot update desktop portal restore token");
    }
}

struct SessionCloser {
    session: Mutex<Option<Arc<Session<RemoteDesktop>>>>,
    runtime: Handle,
}

impl SessionCloser {
    async fn close(&self) -> Result<()> {
        let session = self.session.lock().unwrap().take();
        if let Some(session) = session {
            session
                .close()
                .await
                .context("Closing desktop portal session")?;
        }
        Ok(())
    }
}

pub(crate) fn error_kind(error: &ashpd::Error) -> &'static str {
    match error {
        ashpd::Error::Zbus(_) => "dbus",
        ashpd::Error::PortalNotFound(_) => "portal_missing",
        ashpd::Error::RequiresVersion(_, _) => "portal_version",
        ashpd::Error::NoResponse => "portal_no_response",
        ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled) => "portal_cancelled",
        ashpd::Error::Response(_) => "portal_response",
        ashpd::Error::IO(_) => "io",
        _ => "portal",
    }
}

impl Drop for SessionCloser {
    fn drop(&mut self) {
        if let Some(session) = self.session.lock().unwrap().take() {
            self.runtime.spawn(async move {
                if let Err(error) = session.close().await {
                    tracing::warn!(
                        kind = error_kind(&error),
                        "Could not close desktop portal session"
                    );
                }
            });
        }
    }
}

pub(crate) fn map_cursor_to_logical(
    cursor: Cursor,
    screen: Screen,
    logical_size: (u32, u32),
) -> (f64, f64) {
    let sw = f64::from(screen.width.max(1));
    let sh = f64::from(screen.height.max(1));
    let lw = f64::from(logical_size.0.max(1));
    let lh = f64::from(logical_size.1.max(1));
    (
        (((f64::from(cursor.x) + 0.5) / sw) * lw).clamp(0.0, (lw - 1.0).max(0.0)),
        (((f64::from(cursor.y) + 0.5) / sh) * lh).clamp(0.0, (lh - 1.0).max(0.0)),
    )
}

struct DbusPortalInput {
    proxy: RemoteDesktop,
    session: Arc<Session<RemoteDesktop>>,
    node_id: u32,
    logical_size: (u32, u32),
    held: BTreeSet<PortalControl>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum PortalControl {
    Button(u32),
    Key(u32),
    Symbol(i32),
}

impl PortalControl {
    async fn notify(
        self,
        proxy: &RemoteDesktop,
        session: &Session<RemoteDesktop>,
        down: bool,
    ) -> Result<()> {
        let state = if down {
            PortalKeyState::Pressed
        } else {
            PortalKeyState::Released
        };
        match self {
            PortalControl::Button(code) => proxy
                .notify_pointer_button(session, code as i32, state, Default::default())
                .await
                .context("Portal button failed")?,
            PortalControl::Key(code) => proxy
                .notify_keyboard_keycode(session, code as i32, state, Default::default())
                .await
                .context("Portal keycode failed")?,
            PortalControl::Symbol(raw) => proxy
                .notify_keyboard_keysym(session, raw, state, Default::default())
                .await
                .context("Portal keysym failed")?,
        }
        Ok(())
    }
}

impl DbusPortalInput {
    async fn edge(&mut self, control: PortalControl, down: bool) -> Result<()> {
        track_edge(
            &mut self.held,
            control,
            down,
            control.notify(&self.proxy, &self.session, down),
        )
        .await
    }

    async fn tap(&mut self, key: PortalControl, mods: &[u32]) -> Result<()> {
        let Self {
            held,
            proxy,
            session,
            ..
        } = self;
        send_chord(held, key, mods, |control, down| {
            control.notify(proxy, session, down)
        })
        .await
    }
}

async fn track_edge(
    held: &mut BTreeSet<PortalControl>,
    control: PortalControl,
    down: bool,
    notify: impl Future<Output = Result<()>>,
) -> Result<()> {
    // The compositor may process a press even if the caller drops the future.
    if down {
        held.insert(control);
    }
    notify.await?;
    if !down {
        held.remove(&control);
    }
    Ok(())
}

async fn send_chord<F: Future<Output = Result<()>>>(
    held: &mut BTreeSet<PortalControl>,
    key: PortalControl,
    mods: &[u32],
    mut notify: impl FnMut(PortalControl, bool) -> F,
) -> Result<()> {
    let mut attempted = Vec::new();
    let mut result = Ok(());
    for control in mods.iter().copied().map(PortalControl::Key).chain([key]) {
        if held.contains(&control) {
            continue;
        }
        attempted.push(control);
        result = track_edge(held, control, true, notify(control, true)).await;
        if result.is_err() {
            break;
        }
    }
    for control in attempted.into_iter().rev() {
        result = crate::failure::with_cleanup(
            result,
            track_edge(held, control, false, notify(control, false)).await,
            "Releasing portal key",
        );
    }
    result
}

#[cfg(test)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum FakePortalEvent {
    Move { x: u32, y: u32 },
    Button { code: u32, down: bool },
    Scroll { dx: i32, dy: i32 },
    KeyCode { code: u32, down: bool },
    PressChord { code: u32, mods: Vec<u32> },
    TypeText(String),
    ReleaseAll,
}

enum PortalInputTransport {
    Eis(EisClient),
    Dbus(DbusPortalInput),
    #[cfg(test)]
    Fake(Arc<Mutex<Vec<FakePortalEvent>>>),
}

pub struct PortalInput {
    transport: PortalInputTransport,
    _session: Option<Arc<SessionCloser>>,
}

impl PortalInput {
    #[cfg(test)]
    pub(crate) fn fake(log: Arc<Mutex<Vec<FakePortalEvent>>>) -> Self {
        Self {
            transport: PortalInputTransport::Fake(log),
            _session: None,
        }
    }

    // Own only the signal source so revocation can interrupt a long-running command.
    pub(in crate::backend) fn disconnected(
        &mut self,
    ) -> futures_util::future::BoxFuture<'static, anyhow::Error> {
        use futures_util::StreamExt;
        match &mut self.transport {
            PortalInputTransport::Eis(eis) => Box::pin(eis.disconnected()),
            PortalInputTransport::Dbus(input) => {
                let session = input.session.clone();
                Box::pin(async move {
                    match session.receive_closed().await {
                        Ok(mut closed) => {
                            closed.next().await;
                            ControlUnavailable::Input.into()
                        }
                        Err(error) => anyhow::Error::from(error)
                            .context("Watching desktop portal session")
                            .context(ControlUnavailable::Input),
                    }
                })
            }
            #[cfg(test)]
            PortalInputTransport::Fake(_) => Box::pin(std::future::pending()),
        }
    }

    pub(super) fn is_closed(&self) -> bool {
        matches!(&self.transport, PortalInputTransport::Eis(eis) if eis.is_closed())
    }

    pub fn backend_label(&self) -> &'static str {
        match self.transport {
            PortalInputTransport::Eis(_) => "EIS (libei)",
            PortalInputTransport::Dbus(_) => "RemoteDesktop D-Bus",
            #[cfg(test)]
            PortalInputTransport::Fake(_) => "Fake portal",
        }
    }

    pub async fn move_to(&mut self, cursor: Cursor, screen: Screen) -> Result<()> {
        match &mut self.transport {
            PortalInputTransport::Eis(eis) => {
                eis.call(|reply| EisCommand::MoveAbsolute {
                    cursor,
                    screen,
                    reply,
                })
                .await
            }
            PortalInputTransport::Dbus(dbus) => {
                let (x, y) = map_cursor_to_logical(cursor, screen, dbus.logical_size);
                dbus.proxy
                    .notify_pointer_motion_absolute(
                        &dbus.session,
                        dbus.node_id,
                        x,
                        y,
                        Default::default(),
                    )
                    .await
                    .context("Portal pointer move failed")
            }
            #[cfg(test)]
            PortalInputTransport::Fake(log) => {
                log.lock().unwrap().push(FakePortalEvent::Move {
                    x: cursor.x,
                    y: cursor.y,
                });
                Ok(())
            }
        }
    }

    pub async fn button(&mut self, code: u32, down: bool) -> Result<()> {
        match &mut self.transport {
            PortalInputTransport::Eis(eis) => {
                eis.call(|reply| EisCommand::Button { code, down, reply })
                    .await
            }
            PortalInputTransport::Dbus(dbus) => dbus.edge(PortalControl::Button(code), down).await,
            #[cfg(test)]
            PortalInputTransport::Fake(log) => {
                log.lock()
                    .unwrap()
                    .push(FakePortalEvent::Button { code, down });
                Ok(())
            }
        }
    }

    pub async fn scroll(&mut self, dx: i32, dy: i32) -> Result<()> {
        match &mut self.transport {
            PortalInputTransport::Eis(eis) => {
                eis.call(|reply| EisCommand::Scroll { dx, dy, reply }).await
            }
            PortalInputTransport::Dbus(dbus) => {
                if dy != 0 {
                    dbus.proxy
                        .notify_pointer_axis_discrete(
                            &dbus.session,
                            PortalAxis::Vertical,
                            -dy,
                            Default::default(),
                        )
                        .await
                        .context("Portal vertical scroll failed")?;
                }
                if dx != 0 {
                    dbus.proxy
                        .notify_pointer_axis_discrete(
                            &dbus.session,
                            PortalAxis::Horizontal,
                            -dx,
                            Default::default(),
                        )
                        .await
                        .context("Portal horizontal scroll failed")?;
                }
                Ok(())
            }
            #[cfg(test)]
            PortalInputTransport::Fake(log) => {
                log.lock().unwrap().push(FakePortalEvent::Scroll { dx, dy });
                Ok(())
            }
        }
    }

    pub async fn key_code(&mut self, code: u32, down: bool) -> Result<()> {
        match &mut self.transport {
            PortalInputTransport::Eis(eis) => {
                eis.call(|reply| EisCommand::KeyCode { code, down, reply })
                    .await
            }
            PortalInputTransport::Dbus(dbus) => dbus.edge(PortalControl::Key(code), down).await,
            #[cfg(test)]
            PortalInputTransport::Fake(log) => {
                log.lock()
                    .unwrap()
                    .push(FakePortalEvent::KeyCode { code, down });
                Ok(())
            }
        }
    }

    pub async fn press_chord(
        &mut self,
        code: u32,
        mods: &[u32],
        letter: Option<char>,
    ) -> Result<()> {
        match &mut self.transport {
            PortalInputTransport::Eis(eis) => {
                let mods = mods.to_vec();
                eis.call(|reply| EisCommand::PressChord {
                    code,
                    mods,
                    letter,
                    reply,
                })
                .await
            }
            PortalInputTransport::Dbus(dbus) => dbus.tap(PortalControl::Key(code), mods).await,
            #[cfg(test)]
            PortalInputTransport::Fake(log) => {
                log.lock().unwrap().push(FakePortalEvent::PressChord {
                    code,
                    mods: mods.to_vec(),
                });
                Ok(())
            }
        }
    }

    pub async fn type_text(&mut self, text: &str) -> Result<()> {
        match &mut self.transport {
            PortalInputTransport::Eis(eis) => {
                let text = text.to_owned();
                eis.call(|reply| EisCommand::TypeText { text, reply }).await
            }
            PortalInputTransport::Dbus(dbus) => {
                for ch in text.chars() {
                    let sym = xkb::Keysym::from_char(ch);
                    ensure!(
                        sym != xkb::Keysym::NoSymbol,
                        "Unsupported character for portal typing: {ch:?}"
                    );
                    dbus.tap(PortalControl::Symbol(sym.raw() as i32), &[])
                        .await?;
                }
                Ok(())
            }
            #[cfg(test)]
            PortalInputTransport::Fake(log) => {
                log.lock()
                    .unwrap()
                    .push(FakePortalEvent::TypeText(text.to_owned()));
                Ok(())
            }
        }
    }

    pub async fn release_all(&mut self) -> Result<()> {
        match &mut self.transport {
            PortalInputTransport::Eis(eis) => {
                eis.call(|reply| EisCommand::ReleaseAll { reply }).await
            }
            PortalInputTransport::Dbus(dbus) => {
                let mut result = Ok(());
                for control in dbus.held.clone() {
                    result = crate::failure::with_cleanup(
                        result,
                        dbus.edge(control, false).await,
                        "Releasing portal input",
                    );
                }
                result
            }
            #[cfg(test)]
            PortalInputTransport::Fake(log) => {
                log.lock().unwrap().push(FakePortalEvent::ReleaseAll);
                Ok(())
            }
        }
    }
}

pub struct PortalOpenResult {
    pub capture: PortalCapture,
    pub input: PortalInput,
    pub logical_rect: Option<(i32, i32, u32, u32)>,
    pub dimensions: (u32, u32),
    pub screen: Screen,
}

async fn preferred_cursor_mode(screencast: &Screencast) -> CursorMode {
    match screencast.available_cursor_modes().await {
        Ok(modes) if modes.contains(CursorMode::EMBEDDED) => CursorMode::EMBEDDED,
        _ => CursorMode::HIDDEN,
    }
}

fn require_control(devices: DeviceType) -> Result<()> {
    ensure!(
        devices.contains(DeviceType::POINTER | DeviceType::KEYBOARD),
        ControlUnavailable::Permission
    );
    Ok(())
}

pub async fn open(mode: PortalInputMode) -> Result<PortalOpenResult> {
    open_with(mode, open_session).await
}

async fn open_with<T, F, Fut>(mode: PortalInputMode, mut attempt: F) -> Result<T>
where
    F: FnMut(PortalInputMode) -> Fut,
    Fut: Future<Output = Result<SessionOpen<T>>>,
{
    match attempt(mode).await? {
        SessionOpen::Ready(opened) => Ok(opened),
        SessionOpen::EisUnusable(e) => {
            // ConnectToEIS makes the session EIS-only, so D-Bus input needs a new session.
            tracing::warn!(causes=e.chain().count(),io_kind=?crate::failure::io_kind(&e),"EIS unavailable, reopening portal for D-Bus input");
            match attempt(PortalInputMode::Dbus).await.with_context(|| {
                format!("Reopening portal for D-Bus input after EIS failed ({e:#})")
            })? {
                SessionOpen::Ready(opened) => Ok(opened),
                SessionOpen::EisUnusable(e) => Err(e),
            }
        }
    }
}

enum SessionOpen<T = PortalOpenResult> {
    Ready(T),
    EisUnusable(anyhow::Error),
}

// Read advertised capabilities without opening a session or requesting
// permission. The actual grant is checked independently after Start.
async fn services() -> Result<(Screencast, RemoteDesktop)> {
    let screencast = Screencast::new()
        .await
        .context("XDG Desktop Portal ScreenCast unavailable")?;
    Ok((screencast, control_portal().await?))
}

async fn control_portal() -> Result<RemoteDesktop> {
    let remote = RemoteDesktop::new()
        .await
        .context("XDG Desktop Portal RemoteDesktop unavailable")?;
    let devices = remote
        .available_device_types()
        .await
        .context("Reading available RemoteDesktop devices")?;
    ensure!(
        devices.contains(DeviceType::POINTER | DeviceType::KEYBOARD),
        "The desktop portal does not support both pointer and keyboard input"
    );
    Ok(remote)
}

pub(super) async fn check_support() -> Result<()> {
    services().await.map(|_| ())
}

async fn open_session(mode: PortalInputMode) -> Result<SessionOpen> {
    let runtime = Handle::current();
    let (screencast, remote_desktop) = services().await.context(ControlUnavailable::Input)?;
    let cursor_mode = preferred_cursor_mode(&screencast).await;

    let session = Arc::new(
        remote_desktop
            .create_session(Default::default())
            .await
            .context("RemoteDesktop CreateSession failed")
            .context(ControlUnavailable::Input)?,
    );
    let closer = Arc::new(SessionCloser {
        session: Mutex::new(Some(session.clone())),
        runtime,
    });
    let saved_token = load_restore_token();
    remote_desktop
        .select_devices(
            &session,
            SelectDevicesOptions::default()
                .set_devices(DeviceType::KEYBOARD | DeviceType::POINTER)
                .set_persist_mode(PersistMode::ExplicitlyRevoked)
                .set_restore_token(saved_token.as_deref()),
        )
        .await
        .context("RemoteDesktop SelectDevices failed")
        .context(ControlUnavailable::Input)?
        .response()
        .context("RemoteDesktop SelectDevices rejected")
        .inspect_err(|_| save_restore_token(None))
        .context(ControlUnavailable::Permission)?;
    screencast
        .select_sources(
            &session,
            SelectSourcesOptions::default()
                .set_sources(SourceType::MONITOR)
                .set_multiple(false)
                .set_cursor_mode(cursor_mode),
        )
        .await
        .context("ScreenCast SelectSources failed")?
        .response()
        .context("ScreenCast SelectSources rejected")
        .inspect_err(|_| save_restore_token(None))
        .context(ControlUnavailable::Permission)?;

    let started = remote_desktop
        .start(&session, None, StartOptions::default())
        .await
        .context("RemoteDesktop Start failed")
        .context(ControlUnavailable::Input)?
        .response()
        .context("RemoteDesktop permission denied or cancelled")
        .inspect_err(|_| save_restore_token(None))
        .context(ControlUnavailable::Permission)?;

    if let Err(error) = require_control(started.devices()) {
        save_restore_token(None);
        return crate::failure::with_cleanup(
            Err(error),
            closer.close().await,
            "Closing incomplete desktop session",
        );
    }
    save_restore_token(started.restore_token());

    let stream = started
        .streams()
        .first()
        .context("Portal RemoteDesktop session returned no monitor stream")?
        .clone();
    let pw_fd = screencast
        .open_pipe_wire_remote(&session, OpenPipeWireRemoteOptions::default())
        .await
        .context("OpenPipeWireRemote failed")?;

    let capture = PortalCapture::start(pw_fd, &stream, closer.clone())?;
    let first_dims = capture.wait_first_frame(Duration::from_secs(5)).await?;
    let logical_rect = capture.logical_rect;
    let logical_size = logical_rect.map_or(first_dims, |(_, _, w, h)| (w, h));
    let screen = scale_screen(first_dims.0, first_dims.1)?;

    let node_id = stream.pipe_wire_node_id();
    let allow_dbus_fallback = mode == PortalInputMode::Auto;
    let transport = match mode {
        PortalInputMode::Dbus => dbus_input(remote_desktop, session, node_id, logical_size),
        PortalInputMode::Auto | PortalInputMode::Eis => match remote_desktop
            .connect_to_eis(&session, ConnectToEISOptions::default())
            .await
        {
            Ok(eis_fd) => match EisClient::connect(
                eis_fd,
                stream.mapping_id().map(ToOwned::to_owned),
                logical_rect,
            )
            .await
            {
                Ok(eis) => PortalInputTransport::Eis(eis),
                Err(e) => {
                    drop(capture);
                    let closed = closer.close().await;
                    if !allow_dbus_fallback || closed.is_err() {
                        // Never open a fallback session while the first one may still own input.
                        return crate::failure::with_cleanup(
                            Err(e
                                .context("EIS input unusable")
                                .context(ControlUnavailable::Input)),
                            closed,
                            "Closing EIS session",
                        );
                    }
                    return Ok(SessionOpen::EisUnusable(e));
                }
            },
            Err(e) if !allow_dbus_fallback => {
                drop(capture);
                return crate::failure::with_cleanup(
                    Err(e)
                        .context(
                            "ConnectToEIS unavailable. Select D-Bus in Preferences to skip EIS",
                        )
                        .context(ControlUnavailable::Input),
                    closer.close().await,
                    "Closing EIS session",
                );
            }
            Err(e) => {
                tracing::warn!(
                    kind = error_kind(&e),
                    "ConnectToEIS unavailable, using D-Bus input"
                );
                dbus_input(remote_desktop, session, node_id, logical_size)
            }
        },
    };
    let input = PortalInput {
        transport,
        _session: Some(closer),
    };
    tracing::info!(input=input.backend_label(),source=?first_dims,width=screen.width,height=screen.height,"Portal session ready");
    Ok(SessionOpen::Ready(PortalOpenResult {
        capture,
        input,
        logical_rect,
        dimensions: first_dims,
        screen,
    }))
}

fn dbus_input(
    proxy: RemoteDesktop,
    session: Arc<Session<RemoteDesktop>>,
    node_id: u32,
    logical_size: (u32, u32),
) -> PortalInputTransport {
    PortalInputTransport::Dbus(DbusPortalInput {
        proxy,
        session,
        node_id,
        logical_size,
        held: BTreeSet::new(),
    })
}

#[derive(Debug, Default)]
pub struct PortalProbe {
    pub screencast: String,
    pub remote_desktop: String,
}

pub async fn probe_portals() -> PortalProbe {
    let sc = match timeout(Duration::from_secs(2), Screencast::new()).await {
        Ok(Ok(proxy)) => {
            let v = proxy.version();
            let cursor = match timeout(Duration::from_secs(1), proxy.available_cursor_modes()).await
            {
                Ok(Ok(m)) if m.contains(CursorMode::EMBEDDED) => ", embedded cursor",
                _ => "",
            };
            format!("available (v{v}{cursor})")
        }
        Ok(Err(e)) => format!("unavailable ({e})"),
        Err(_) => "timed out".into(),
    };
    let rd = match timeout(Duration::from_secs(2), control_portal()).await {
        Ok(Ok(proxy)) => {
            let v = proxy.version();
            if v >= 2 {
                format!("available (v{v}, ConnectToEIS supported)")
            } else {
                format!("available (v{v}, D-Bus Notify* fallback)")
            }
        }
        Ok(Err(e)) => format!("unavailable ({e})"),
        Err(_) => "timed out".into(),
    };
    PortalProbe {
        screencast: sc,
        remote_desktop: rd,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{anyhow, bail};

    #[tokio::test]
    async fn cancelled_press_is_retained_until_release_is_acknowledged() -> Result<()> {
        let mut held = BTreeSet::new();
        let button = PortalControl::Button(272);
        {
            let mut press =
                std::pin::pin!(track_edge(&mut held, button, true, std::future::pending()));
            assert!(futures_util::poll!(&mut press).is_pending());
        }
        assert!(held.contains(&button));
        track_edge(&mut held, button, false, std::future::ready(Ok(()))).await?;
        assert!(held.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn partial_chord_releases_every_attempted_key_even_after_a_release_error() {
        use PortalControl::Key;
        use std::io::ErrorKind;
        let mut edges = Vec::new();
        let mut held = BTreeSet::from([Key(56)]);
        let result = send_chord(&mut held, Key(30), &[56, 29, 42], |key, down| {
            edges.push((key, down));
            async move {
                match (key, down) {
                    (Key(42), true) => Err(std::io::Error::from(ErrorKind::BrokenPipe).into()),
                    (Key(42), false) => bail!("release failed"),
                    _ => Ok(()),
                }
            }
        })
        .await;
        assert_eq!(held, BTreeSet::from([Key(56), Key(42)]));
        let error = result.unwrap_err();
        assert_eq!(crate::failure::io_kind(&error), Some(ErrorKind::BrokenPipe));
        assert!(format!("{error:#}").contains("release failed"));
        assert_eq!(
            edges,
            [
                (Key(29), true),
                (Key(42), true),
                (Key(42), false),
                (Key(29), false)
            ]
        );
    }

    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn restore_tokens_round_trip_with_private_mode() -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert_eq!(load_restore_token_from(dir.path())?, None);
        save_restore_token_to(dir.path(), Some("tok-12345"))?;
        assert_eq!(
            load_restore_token_from(dir.path())?.as_deref(),
            Some("tok-12345")
        );
        let mode = fs::metadata(dir.path().join(REMOTE_DESKTOP_TOKEN_FILE))?
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        save_restore_token_to(dir.path(), None)?;
        assert!(!dir.path().join(REMOTE_DESKTOP_TOKEN_FILE).exists());
        save_restore_token_to(dir.path(), None)?;
        Ok(())
    }

    #[test]
    fn restore_token_io_failure_differs_from_an_empty_cache() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let error = load_restore_token_from(file.path()).unwrap_err();
        assert_eq!(
            crate::failure::io_kind(&error),
            Some(std::io::ErrorKind::NotADirectory)
        );
        Ok(())
    }

    #[test]
    fn requires_both_devices_before_starting_capture() -> Result<()> {
        for devices in [
            DeviceType::empty(),
            DeviceType::POINTER,
            DeviceType::KEYBOARD,
        ] {
            assert_eq!(
                require_control(devices)
                    .unwrap_err()
                    .downcast::<ControlUnavailable>()
                    .unwrap(),
                ControlUnavailable::Permission
            );
        }
        require_control(DeviceType::POINTER | DeviceType::KEYBOARD)
    }

    #[tokio::test]
    async fn open_with_reopens_for_dbus_only_when_eis_is_unusable() -> Result<()> {
        let mut attempts = Vec::new();
        let reopened = open_with(PortalInputMode::Auto, |mode| {
            attempts.push(mode);
            async move {
                match mode {
                    PortalInputMode::Auto => Ok(SessionOpen::EisUnusable(anyhow!("no eis device"))),
                    PortalInputMode::Dbus => Ok(SessionOpen::Ready("dbus")),
                    PortalInputMode::Eis => unreachable!(),
                }
            }
        })
        .await?;
        assert_eq!(reopened, "dbus");
        assert_eq!(attempts, [PortalInputMode::Auto, PortalInputMode::Dbus]);

        let error = open_with(PortalInputMode::Auto, |mode| async move {
            match mode {
                PortalInputMode::Auto => {
                    Ok(SessionOpen::<()>::EisUnusable(anyhow!("no EIS keyboard")))
                }
                PortalInputMode::Dbus => Err(ControlUnavailable::Permission.into()),
                PortalInputMode::Eis => unreachable!(),
            }
        })
        .await
        .unwrap_err();
        assert_eq!(
            error.downcast_ref::<ControlUnavailable>(),
            Some(&ControlUnavailable::Permission)
        );
        assert!(format!("{error:#}").contains("no EIS keyboard"));

        let mut eis_attempts = Vec::new();
        let err = open_with(PortalInputMode::Eis, |mode| {
            eis_attempts.push(mode);
            async move { Err::<SessionOpen<&str>, _>(anyhow!("eis required")) }
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains("eis required"), "{err:#}");
        assert_eq!(eis_attempts, [PortalInputMode::Eis]);

        let mut dbus_attempts = Vec::new();
        let direct = open_with(PortalInputMode::Dbus, |mode| {
            dbus_attempts.push(mode);
            async move { Ok(SessionOpen::Ready("dbus")) }
        })
        .await?;
        assert_eq!(direct, "dbus");
        assert_eq!(dbus_attempts, [PortalInputMode::Dbus]);
        Ok(())
    }
}
