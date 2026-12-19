//! libei input devices, key mapping and the EIS event loop.
use crate::{
    backend::{ControlUnavailable, keys},
    cursor::Cursor,
    failure::with_cleanup,
    protocol::Screen,
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use futures_util::StreamExt;
use reis::{
    ei,
    enumflags2::BitFlags,
    event::{Device as EiDevice, DeviceCapability, EiEvent, Region as ReisRegion},
};
use std::{
    collections::{BTreeSet, HashMap},
    fs,
    io::{Read, Seek, SeekFrom},
    os::{fd::OwnedFd, unix::net::UnixStream},
    thread,
    time::{Duration, Instant},
};
use tokio::{
    runtime::Handle,
    sync::{mpsc, oneshot},
    time::timeout,
};
use xkbcommon::xkb;
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct EiRegion {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
    pub mapping_id: Option<String>,
}

impl From<&ReisRegion> for EiRegion {
    fn from(r: &ReisRegion) -> Self {
        Self {
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
            mapping_id: r.mapping_id.clone(),
        }
    }
}

pub(crate) fn select_ei_region<'a>(
    regions: &'a [EiRegion],
    mapping_id: Option<&str>,
    logical_rect: Option<(i32, i32, u32, u32)>,
) -> Option<&'a EiRegion> {
    if let Some(id) = mapping_id
        && let Some(found) = regions.iter().find(|r| r.mapping_id.as_deref() == Some(id))
    {
        return Some(found);
    }
    if let Some((x, y, w, h)) = logical_rect
        && x >= 0
        && y >= 0
        && let Some(found) = regions
            .iter()
            .find(|r| r.x == x as u32 && r.y == y as u32 && r.width == w && r.height == h)
    {
        return Some(found);
    }
    regions.first()
}

pub(crate) fn map_cursor_to_region(
    cursor: Cursor,
    screen: Screen,
    region: &EiRegion,
) -> (f32, f32) {
    let sw = f64::from(screen.width.max(1));
    let sh = f64::from(screen.height.max(1));
    let rw = f64::from(region.width.max(1));
    let rh = f64::from(region.height.max(1));
    let local_x = (((f64::from(cursor.x) + 0.5) / sw) * rw).clamp(0.0, (rw - 1.0).max(0.0));
    let local_y = (((f64::from(cursor.y) + 0.5) / sh) * rh).clamp(0.0, (rh - 1.0).max(0.0));
    (
        region.x as f32 + local_x as f32,
        region.y as f32 + local_y as f32,
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct KeyStroke {
    pub evdev_code: u32,
    pub shift: bool,
    pub altgr: bool,
}

pub(crate) struct KeymapLookup {
    shift_evdev: u32,
    altgr_evdev: Option<u32>,
    chars: HashMap<u32, KeyStroke>,
}

impl KeymapLookup {
    pub(crate) fn from_xkb_string(source: &str) -> Result<Self> {
        let context = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_string(
            &context,
            source.to_owned(),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .context("Failed to compile EIS XKB keymap")?;
        Ok(Self::from_keymap(&keymap))
    }

    fn from_keymap(keymap: &xkb::Keymap) -> Self {
        let min = keymap.min_keycode().raw();
        let max = keymap.max_keycode().raw();
        let mut shift_evdev = 42u32;
        let mut altgr_evdev = None;
        let mut chars = HashMap::new();

        for raw in min..=max {
            let Some(evdev) = raw.checked_sub(8) else {
                continue;
            };
            let kc = xkb::Keycode::new(raw);
            let syms0 = keymap.key_get_syms_by_level(kc, 0, 0);
            if syms0.contains(&xkb::Keysym::Shift_L) {
                shift_evdev = evdev;
            }
            if syms0.contains(&xkb::Keysym::ISO_Level3_Shift) {
                altgr_evdev = Some(evdev);
            }
        }

        // Prefer lower levels first (unshifted -> Shift -> AltGr -> Shift+AltGr)
        for level in 0..4u32 {
            let shift = (level & 1) != 0;
            let altgr = (level & 2) != 0;
            if altgr && altgr_evdev.is_none() {
                continue;
            }
            for raw in min..=max {
                let Some(evdev) = raw.checked_sub(8) else {
                    continue;
                };
                let kc = xkb::Keycode::new(raw);
                for sym in keymap.key_get_syms_by_level(kc, 0, level) {
                    chars.entry(sym.raw()).or_insert(KeyStroke {
                        evdev_code: evdev,
                        shift,
                        altgr,
                    });
                }
            }
        }

        Self {
            shift_evdev,
            altgr_evdev,
            chars,
        }
    }

    /// Letters follow the active layout, so `ctrl+a` stays Ctrl+A on AZERTY or Dvorak. Layouts
    /// without Latin letters keep the US position, which is what applications match there.
    pub(crate) fn chord_code(&self, letter: Option<char>, us_code: u32) -> u32 {
        letter
            .filter(char::is_ascii_alphabetic)
            .and_then(|c| self.lookup_char(c.to_ascii_lowercase()))
            .filter(|stroke| !stroke.altgr)
            .map_or(us_code, |stroke| stroke.evdev_code)
    }

    pub(crate) fn lookup_char(&self, ch: char) -> Option<KeyStroke> {
        let sym = xkb::Keysym::from_char(ch);
        if sym == xkb::Keysym::NoSymbol {
            return None;
        }
        self.chars.get(&sym.raw()).copied()
    }
}

fn read_keymap_fd(fd: &OwnedFd, size: u32) -> Result<String> {
    let dup = fd.try_clone()?;
    let mut file = fs::File::from(dup);
    file.seek(SeekFrom::Start(0))
        .context("Seeking EIS keymap")?;
    let mut buf = vec![0u8; size as usize];
    file.read_exact(&mut buf)?;
    while buf.last() == Some(&0) {
        buf.pop();
    }
    String::from_utf8(buf).context("EIS keymap is not valid UTF-8")
}

pub(super) enum EisCommand {
    MoveAbsolute {
        cursor: Cursor,
        screen: Screen,
        reply: oneshot::Sender<Result<()>>,
    },
    Button {
        code: u32,
        down: bool,
        reply: oneshot::Sender<Result<()>>,
    },
    Scroll {
        dx: i32,
        dy: i32,
        reply: oneshot::Sender<Result<()>>,
    },
    KeyCode {
        code: u32,
        down: bool,
        reply: oneshot::Sender<Result<()>>,
    },
    PressChord {
        code: u32,
        mods: Vec<u32>,
        letter: Option<char>,
        reply: oneshot::Sender<Result<()>>,
    },
    TypeText {
        text: String,
        reply: oneshot::Sender<Result<()>>,
    },
    ReleaseAll {
        reply: oneshot::Sender<Result<()>>,
    },
}

struct EisDeviceSlot {
    device: EiDevice,
    resumed: bool,
}

impl EisDeviceSlot {
    // One EIS device may back several slots, so emulation state is tracked per device.
    fn ensure_emulating(
        &self,
        emulating: &mut Vec<EiDevice>,
        conn: &reis::event::Connection,
        sequence: &mut u32,
    ) -> Result<()> {
        ensure!(self.resumed, "EIS device is paused by compositor");
        if !emulating.contains(&self.device) {
            emulating.push(self.device.clone());
            *sequence = sequence.wrapping_add(1);
            self.device
                .device()
                .start_emulating(conn.serial(), *sequence);
        }
        Ok(())
    }
}

struct EisActor {
    connection: reis::event::Connection,
    epoch: Instant,
    sequence: u32,
    mapping_id: Option<String>,
    logical_rect: Option<(i32, i32, u32, u32)>,
    pointer_abs: Option<EisDeviceSlot>,
    button: Option<EisDeviceSlot>,
    scroll: Option<EisDeviceSlot>,
    keyboard: Option<EisDeviceSlot>,
    emulating: Vec<EiDevice>,
    keymap: Option<KeymapLookup>,
    held_buttons: BTreeSet<u32>,
    held_keys: BTreeSet<u32>,
}

fn eis_capabilities() -> BitFlags<DeviceCapability> {
    DeviceCapability::PointerAbsolute
        | DeviceCapability::Button
        | DeviceCapability::Scroll
        | DeviceCapability::Keyboard
}

fn missing_eis_devices(pointer_ready: bool, keyboard_ready: bool) -> Vec<&'static str> {
    let mut missing = Vec::new();
    if !pointer_ready {
        missing.push("pointer");
    }
    if !keyboard_ready {
        missing.push("keyboard");
    }
    missing
}

// A failed flush can leave a press queued. Release every attempted key,
// including the one that failed, without disturbing an existing hold.
fn tap_keys(
    codes: impl IntoIterator<Item = u32>,
    mut edge: impl FnMut(u32, bool) -> Result<()>,
) -> Result<()> {
    let mut pressed = Vec::new();
    let mut result = Ok(());
    for code in codes {
        if pressed.contains(&code) {
            continue;
        }
        pressed.push(code);
        result = edge(code, true);
        if result.is_err() {
            break;
        }
    }
    for code in pressed.into_iter().rev() {
        result = with_cleanup(result, edge(code, false), "Releasing EIS key");
    }
    result
}

impl EisActor {
    fn timestamp_us(&self) -> u64 {
        self.epoch.elapsed().as_micros() as u64
    }

    fn pointer_ready(&self) -> bool {
        self.pointer_abs.as_ref().is_some_and(|d| d.resumed)
            && self.button.as_ref().is_some_and(|d| d.resumed)
    }

    fn keyboard_ready(&self) -> bool {
        self.keyboard.as_ref().is_some_and(|d| d.resumed)
    }

    fn is_ready(&self) -> bool {
        self.pointer_ready() && self.keyboard_ready()
    }

    fn handle_event(&mut self, event: EiEvent) -> Result<bool> {
        match event {
            EiEvent::Disconnected(disconnected) => {
                tracing::warn!(reason=?disconnected.reason,"EIS server disconnected");
                return Ok(false);
            }
            EiEvent::SeatAdded(added) => {
                added.seat.bind_capabilities(eis_capabilities());
                self.connection.flush().context("Binding EIS devices")?;
            }
            EiEvent::DeviceAdded(added) => {
                let dev = added.device;
                if dev.interface::<ei::PointerAbsolute>().is_some() {
                    self.pointer_abs = Some(EisDeviceSlot {
                        device: dev.clone(),
                        resumed: false,
                    });
                }
                if dev.interface::<ei::Button>().is_some() {
                    self.button = Some(EisDeviceSlot {
                        device: dev.clone(),
                        resumed: false,
                    });
                }
                if dev.interface::<ei::Scroll>().is_some() {
                    self.scroll = Some(EisDeviceSlot {
                        device: dev.clone(),
                        resumed: false,
                    });
                }
                if dev.interface::<ei::Keyboard>().is_some() {
                    self.keymap = dev
                        .keymap()
                        .map(|km| {
                            let src =
                                read_keymap_fd(&km.fd, km.size).context("Reading EIS keymap")?;
                            KeymapLookup::from_xkb_string(&src).context("Parsing EIS keymap")
                        })
                        .transpose()?;
                    self.keyboard = Some(EisDeviceSlot {
                        device: dev,
                        resumed: false,
                    });
                }
            }
            EiEvent::DeviceResumed(resumed) => {
                for slot in [
                    &mut self.pointer_abs,
                    &mut self.button,
                    &mut self.scroll,
                    &mut self.keyboard,
                ]
                .into_iter()
                .flatten()
                {
                    if slot.device == resumed.device {
                        slot.resumed = true;
                    }
                }
            }
            EiEvent::DevicePaused(paused) => {
                self.emulating.retain(|d| d != &paused.device);
                for slot in [
                    &mut self.pointer_abs,
                    &mut self.button,
                    &mut self.scroll,
                    &mut self.keyboard,
                ]
                .into_iter()
                .flatten()
                {
                    if slot.device == paused.device {
                        slot.resumed = false;
                    }
                }
            }
            EiEvent::DeviceRemoved(removed) => {
                self.emulating.retain(|d| d != &removed.device);
                for slot in [
                    &mut self.pointer_abs,
                    &mut self.button,
                    &mut self.scroll,
                    &mut self.keyboard,
                ] {
                    if slot.as_ref().is_some_and(|s| s.device == removed.device) {
                        *slot = None;
                    }
                }
            }
            _ => {}
        }
        Ok(true)
    }

    fn send_key(&mut self, code: u32, down: bool) -> Result<()> {
        let ts = self.timestamp_us();
        let slot = self
            .keyboard
            .as_mut()
            .context("EIS keyboard device unavailable")?;
        slot.ensure_emulating(&mut self.emulating, &self.connection, &mut self.sequence)?;
        let kb = slot
            .device
            .interface::<ei::Keyboard>()
            .context("EIS keyboard interface missing")?;
        let state = if down {
            ei::keyboard::KeyState::Press
        } else {
            ei::keyboard::KeyState::Released
        };
        if down {
            self.held_keys.insert(code);
        }
        kb.key(code, state);
        slot.device.device().frame(self.connection.serial(), ts);
        self.connection
            .flush()
            .context("EIS flush failed")
            .context(ControlUnavailable::Input)?;
        if !down {
            self.held_keys.remove(&code);
        }
        Ok(())
    }

    fn send_button(&mut self, code: u32, down: bool) -> Result<()> {
        let ts = self.timestamp_us();
        let slot = self
            .button
            .as_mut()
            .context("EIS button device unavailable")?;
        slot.ensure_emulating(&mut self.emulating, &self.connection, &mut self.sequence)?;
        let btn = slot
            .device
            .interface::<ei::Button>()
            .context("EIS button interface missing")?;
        let state = if down {
            ei::button::ButtonState::Press
        } else {
            ei::button::ButtonState::Released
        };
        if down {
            self.held_buttons.insert(code);
        }
        btn.button(code, state);
        slot.device.device().frame(self.connection.serial(), ts);
        self.connection
            .flush()
            .context("EIS flush failed")
            .context(ControlUnavailable::Input)?;
        if !down {
            self.held_buttons.remove(&code);
        }
        Ok(())
    }

    fn tap(&mut self, code: u32, mods: impl IntoIterator<Item = u32>) -> Result<()> {
        let codes: Vec<_> = mods
            .into_iter()
            .chain([code])
            .filter(|k| !self.held_keys.contains(k))
            .collect();
        tap_keys(codes, |key, down| self.send_key(key, down))
    }

    fn release_all(&mut self) -> Result<()> {
        let mut result = Ok(());
        for code in self.held_buttons.clone() {
            result = with_cleanup(
                result,
                self.send_button(code, false),
                "Releasing EIS button",
            );
        }
        for code in self.held_keys.clone() {
            result = with_cleanup(result, self.send_key(code, false), "Releasing EIS key");
        }
        result
    }

    fn handle_command(&mut self, cmd: EisCommand) {
        match cmd {
            EisCommand::MoveAbsolute {
                cursor,
                screen,
                reply,
            } => {
                let res = (|| -> Result<()> {
                    let ts = self.timestamp_us();
                    let slot = self
                        .pointer_abs
                        .as_mut()
                        .context("EIS absolute pointer device unavailable")?;
                    slot.ensure_emulating(
                        &mut self.emulating,
                        &self.connection,
                        &mut self.sequence,
                    )?;
                    let regions: Vec<EiRegion> =
                        slot.device.regions().iter().map(EiRegion::from).collect();
                    let fallback = self.logical_rect.map(|(x, y, w, h)| EiRegion {
                        x: x.max(0) as u32,
                        y: y.max(0) as u32,
                        width: w,
                        height: h,
                        mapping_id: None,
                    });
                    let region =
                        select_ei_region(&regions, self.mapping_id.as_deref(), self.logical_rect)
                            .or(fallback.as_ref())
                            .context("EIS pointer device reported no coordinate region")?;
                    let (x, y) = map_cursor_to_region(cursor, screen, region);
                    let ptr = slot
                        .device
                        .interface::<ei::PointerAbsolute>()
                        .context("EIS pointer_absolute interface missing")?;
                    ptr.motion_absolute(x, y);
                    slot.device.device().frame(self.connection.serial(), ts);
                    self.connection
                        .flush()
                        .context("EIS flush failed")
                        .context(ControlUnavailable::Input)?;
                    Ok(())
                })();
                let _ = reply.send(res);
            }
            EisCommand::Button { code, down, reply } => {
                let _ = reply.send(self.send_button(code, down));
            }
            EisCommand::Scroll { dx, dy, reply } => {
                let res = (|| -> Result<()> {
                    if dx == 0 && dy == 0 {
                        return Ok(());
                    }
                    let ts = self.timestamp_us();
                    let slot = self
                        .scroll
                        .as_mut()
                        .context("EIS scroll device unavailable")?;
                    slot.ensure_emulating(
                        &mut self.emulating,
                        &self.connection,
                        &mut self.sequence,
                    )?;
                    let scroll = slot
                        .device
                        .interface::<ei::Scroll>()
                        .context("EIS scroll interface missing")?;
                    // EIS uses 120 units per wheel detent; positive Y scrolls down (opposite to Skydive).
                    scroll.scroll_discrete(-dx * 120, -dy * 120);
                    slot.device.device().frame(self.connection.serial(), ts);
                    self.connection
                        .flush()
                        .context("EIS flush failed")
                        .context(ControlUnavailable::Input)?;
                    Ok(())
                })();
                let _ = reply.send(res);
            }
            EisCommand::KeyCode { code, down, reply } => {
                let _ = reply.send(self.send_key(code, down));
            }
            EisCommand::PressChord {
                code,
                mods,
                letter,
                reply,
            } => {
                let code = self
                    .keymap
                    .as_ref()
                    .map_or(code, |km| km.chord_code(letter, code));
                let _ = reply.send(self.tap(code, mods));
            }
            EisCommand::TypeText { text, reply } => {
                let res = (|| -> Result<()> {
                    for ch in text.chars() {
                        if reply.is_closed() {
                            break;
                        }
                        let stroke = if let Some(km) = &self.keymap {
                            km.lookup_char(ch)
                        } else {
                            None
                        };
                        let (evdev, shift_mod, altgr_mod) = if let Some(stroke) = stroke {
                            let shift_code = self.keymap.as_ref().map_or(42, |k| k.shift_evdev);
                            let altgr_code = self.keymap.as_ref().and_then(|k| k.altgr_evdev);
                            (
                                stroke.evdev_code,
                                stroke.shift.then_some(shift_code),
                                stroke.altgr.then_some(altgr_code).flatten(),
                            )
                        } else {
                            let s = ch.to_string();
                            let (code, shifted) = keys::key(&s)
                                .with_context(|| format!("Character not in EIS keymap: {ch:?}"))?;
                            (code, shifted.then_some(42), None)
                        };
                        self.tap(evdev, altgr_mod.into_iter().chain(shift_mod))?;
                    }
                    Ok(())
                })();
                let _ = reply.send(res);
            }
            EisCommand::ReleaseAll { reply } => {
                let _ = reply.send(self.release_all());
            }
        }
    }

    fn shutdown(&mut self) -> Result<()> {
        let released = self.release_all();
        for device in self.emulating.drain(..) {
            device.device().stop_emulating(self.connection.serial());
        }
        with_cleanup(
            released,
            self.connection.flush().map_err(Into::into),
            "Ending EIS emulation",
        )
    }
}

async fn run_eis_actor(
    eis_fd: OwnedFd,
    mapping_id: Option<String>,
    logical_rect: Option<(i32, i32, u32, u32)>,
    mut rx: mpsc::Receiver<EisCommand>,
    ready_tx: oneshot::Sender<Result<()>>,
    ended: oneshot::Sender<anyhow::Error>,
) {
    let init = async {
        let stream = UnixStream::from(eis_fd);
        stream.set_nonblocking(true)?;
        let context = ei::Context::new(stream).context("Failed to create EIS context")?;
        let (connection, mut events) = timeout(
            Duration::from_secs(3),
            context.handshake_tokio("waterfall", ei::handshake::ContextType::Sender),
        )
        .await
        .context("EIS handshake timed out")?
        .context("EIS handshake failed")?;

        let mut actor = EisActor {
            connection,
            epoch: Instant::now(),
            sequence: 0,
            mapping_id,
            logical_rect,
            pointer_abs: None,
            button: None,
            scroll: None,
            keyboard: None,
            emulating: Vec::new(),
            keymap: None,
            held_buttons: BTreeSet::new(),
            held_keys: BTreeSet::new(),
        };

        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        while !actor.is_ready() {
            let Ok(next) = tokio::time::timeout_at(deadline, events.next()).await else {
                break;
            };
            match next {
                Some(Ok(ev)) => {
                    if !actor.handle_event(ev)? {
                        bail!("EIS server disconnected during device discovery");
                    }
                }
                Some(Err(e)) => bail!("EIS protocol error: {e}"),
                None => bail!("EIS connection closed during device discovery"),
            }
        }
        let missing = missing_eis_devices(actor.pointer_ready(), actor.keyboard_ready());
        ensure!(
            missing.is_empty(),
            "EIS server advertised no usable {} device(s)",
            missing.join(" or ")
        );
        Ok::<_, anyhow::Error>((actor, events))
    }
    .await;

    let (mut actor, mut events) = match init {
        Ok(pair) => {
            let _ = ready_tx.send(Ok(()));
            pair
        }
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };

    let outcome = loop {
        tokio::select! {
            ev = events.next() => {
                let ev = match ev {
                    Some(Ok(ev)) => ev,
                    Some(Err(e)) => break Err(anyhow::Error::from(e).context("Reading EIS events")),
                    None => break Err(anyhow!("EIS event stream ended")),
                };
                match actor.handle_event(ev) {
                    Ok(true) if actor.is_ready() => {}
                    Ok(true) => break Err(anyhow!("EIS pointer or keyboard no longer available")),
                    Ok(false) => break Err(anyhow!("EIS server disconnected")),
                    Err(error) => break Err(error.context("Handling EIS device event")),
                }
            }
            cmd = rx.recv() => match cmd {
                Some(cmd) => actor.handle_command(cmd),
                None => break Ok(()),
            }
        }
    };
    if let Err(error) = with_cleanup(outcome, actor.shutdown(), "Stopping EIS input")
        && let Err(error) = ended.send(error)
    {
        crate::failure::report("stopping EIS input", None, &error);
    }
}

pub(super) struct EisClient {
    tx: mpsc::Sender<EisCommand>,
    ended: Option<oneshot::Receiver<anyhow::Error>>,
}

impl EisClient {
    pub(super) fn disconnected(&mut self) -> impl Future<Output = anyhow::Error> + use<> {
        let ended = self.ended.take();
        async move {
            match ended {
                Some(rx) => rx.await.unwrap_or_else(|error| {
                    anyhow::Error::from(error).context("EIS input thread terminated")
                }),
                None => anyhow!("EIS session already monitored"),
            }
            .context(ControlUnavailable::Input)
        }
    }

    pub(super) fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
    pub(super) async fn connect(
        eis_fd: OwnedFd,
        mapping_id: Option<String>,
        logical_rect: Option<(i32, i32, u32, u32)>,
    ) -> Result<Self> {
        let (tx, rx) = mpsc::channel::<EisCommand>(32);
        let (ready_tx, ready_rx) = oneshot::channel();
        let (ended, exit) = oneshot::channel();
        let runtime = Handle::current();
        thread::Builder::new()
            .name("eis-input".into())
            .spawn(move || {
                runtime.block_on(run_eis_actor(
                    eis_fd,
                    mapping_id,
                    logical_rect,
                    rx,
                    ready_tx,
                    ended,
                ));
            })
            .context("Failed to spawn EIS input thread")?;

        timeout(Duration::from_secs(6), ready_rx)
            .await
            .context("EIS startup timed out")?
            .context("EIS thread exited before handshake")??;
        Ok(Self {
            tx,
            ended: Some(exit),
        })
    }

    pub(super) async fn call<F>(&self, build: F) -> Result<()>
    where
        F: FnOnce(oneshot::Sender<Result<()>>) -> EisCommand,
    {
        let (reply, wait) = oneshot::channel();
        self.tx
            .send(build(reply))
            .await
            .map_err(|_| anyhow!("EIS input actor closed"))
            .context(ControlUnavailable::Input)?;
        timeout(Duration::from_secs(3), wait)
            .await
            .context("EIS input timed out")
            .context(ControlUnavailable::Input)?
            .context("EIS input dropped reply")
            .context(ControlUnavailable::Input)?
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn select_ei_region_prefers_mapping_id_then_logical_rect_and_maps_coordinates() {
        let regions = vec![
            EiRegion {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                mapping_id: Some("left".into()),
            },
            EiRegion {
                x: 1920,
                y: 0,
                width: 2560,
                height: 1440,
                mapping_id: Some("right".into()),
            },
        ];
        assert_eq!(
            select_ei_region(&regions, Some("right"), Some((0, 0, 1920, 1080))),
            Some(&regions[1])
        );
        assert_eq!(
            select_ei_region(&regions, Some("unknown"), Some((1920, 0, 2560, 1440))),
            Some(&regions[1])
        );
        assert_eq!(select_ei_region(&regions, None, None), Some(&regions[0]));

        let screen = Screen {
            width: 1280,
            height: 720,
            ink: false,
        };
        let (x, y) = map_cursor_to_region(Cursor { x: 640, y: 360 }, screen, &regions[1]);
        assert!((x - (1920.0 + 1281.0)).abs() <= 2.0, "got x={x}");
        assert!((y - 721.0).abs() <= 2.0, "got y={y}");
    }

    #[test]
    fn xkb_keymap_lookup_maps_shifted_and_unshifted_us_characters() -> Result<()> {
        let map = KeymapLookup::from_xkb_string(
            r#"xkb_keymap {
                xkb_keycodes { include "evdev+aliases(qwerty)" };
                xkb_types { include "complete" };
                xkb_compatibility { include "complete" };
                xkb_symbols { include "pc+us+inet(evdev)" };
            };"#,
        )?;
        let a = map.lookup_char('a').context("missing 'a'")?;
        assert_eq!(a.evdev_code, 30);
        assert!(!a.shift);

        let upper_a = map.lookup_char('A').context("missing 'A'")?;
        assert_eq!(upper_a.evdev_code, 30);
        assert!(upper_a.shift);

        let bang = map.lookup_char('!').context("missing '!'")?;
        assert_eq!(bang.evdev_code, 2);
        assert!(bang.shift);
        Ok(())
    }

    fn layout(symbols: &str) -> Result<KeymapLookup> {
        KeymapLookup::from_xkb_string(&format!(
            r#"xkb_keymap {{
                xkb_keycodes {{ include "evdev+aliases(qwerty)" }};
                xkb_types {{ include "complete" }};
                xkb_compatibility {{ include "complete" }};
                xkb_symbols {{ include "{symbols}" }};
            }};"#
        ))
    }

    #[test]
    fn chord_letters_follow_the_active_layout() -> Result<()> {
        const KEY_A: u32 = 30;
        const KEY_Q: u32 = 16;
        const KEY_C: u32 = 46;
        const KEY_I: u32 = 23;
        const KEY_1: u32 = 2;

        let azerty = layout("pc+fr")?;
        assert_eq!(azerty.chord_code(Some('a'), KEY_A), KEY_Q);
        assert_eq!(azerty.chord_code(Some('Q'), KEY_Q), KEY_A);
        assert_eq!(azerty.chord_code(None, KEY_1), KEY_1);

        let dvorak = layout("pc+us(dvorak)")?;
        assert_eq!(dvorak.chord_code(Some('c'), KEY_C), KEY_I);

        let russian = layout("pc+ru")?;
        assert_eq!(russian.chord_code(Some('c'), KEY_C), KEY_C);
        Ok(())
    }

    #[test]
    fn failed_chord_releases_all_attempted_keys_and_keeps_both_errors() {
        let mut sent = vec![];
        let err = tap_keys([42, 42, 56, 30], |code, down| {
            sent.push((code, down));
            match (code, down) {
                (56, true) => bail!("press failed"),
                (56, false) => bail!("release failed"),
                _ => Ok(()),
            }
        })
        .unwrap_err();
        assert_eq!(sent, [(42, true), (56, true), (56, false), (42, false)]);
        assert_eq!(err.root_cause().to_string(), "press failed");
        assert!(format!("{err:#}").contains("release failed"));
        assert!(
            tap_keys([42, 30], |_, down| {
                ensure!(down, "release failed");
                Ok(())
            })
            .is_err()
        );
    }

    #[tokio::test]
    async fn losing_the_input_actor_wakes_an_idle_session() {
        let (tx, rx) = mpsc::channel(1);
        let (ended, exit) = oneshot::channel();
        let mut client = EisClient {
            tx,
            ended: Some(exit),
        };
        let mut lost = Box::pin(client.disconnected());
        assert!(futures_util::poll!(&mut lost).is_pending());
        ended
            .send(anyhow::Error::from(std::io::Error::from(
                std::io::ErrorKind::BrokenPipe,
            )))
            .unwrap();
        drop(rx);
        assert!(client.is_closed());
        let error = lost.await;
        assert!(error.is::<ControlUnavailable>());
        assert_eq!(
            crate::failure::io_kind(&error),
            Some(std::io::ErrorKind::BrokenPipe)
        );
    }

    #[test]
    fn requires_both_device_groups() {
        assert!(missing_eis_devices(true, true).is_empty());
        assert_eq!(missing_eis_devices(false, false).len(), 2);
        assert_eq!(missing_eis_devices(true, false).len(), 1);
        assert_eq!(missing_eis_devices(false, true).len(), 1);
    }
}
