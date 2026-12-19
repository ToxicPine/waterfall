//! Relm4 routes typed messages to one owner of the session lifecycle.
// Relm4 traces messages through Debug. Keep credentials, drafts and configuration
// out of traces at both ends of each component channel.
macro_rules! private_messages {
    ($($ty:ty),+ $(,)?) => {$(
        impl std::fmt::Debug for $ty {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_tuple(stringify!($ty)).field(&std::mem::discriminant(self)).finish()
            }
        }
    )+};
}

mod account;
mod actions;
mod composer;
mod i18n;
mod notifications;
#[cfg(test)]
mod offline;
mod pill;
mod preferences;
mod remote;
mod session;
mod state;
mod tray;
#[cfg(feature = "appimage")]
mod updates;
mod view;
mod wake;

use crate::control::{
    Phase, Reason,
    authority::{Permission, Permissions},
    bus,
};
use i18n::tr;

use crate::{
    APP_ID,
    auth::{self, AuthStatus},
    config::{CommandCorner, ConfigFile},
    options::Options,
    session::{ConfirmRequest, ControlCommand, SessionEvent, Submission},
    wake::{WakeEvent, WakeHandle},
};
use account::{Account, AccountEvent, Login};
use actions::Action;
use adw::prelude::*;
use anyhow::{Context, Result, ensure};
use composer::{Composer, Edit};
use gtk::{gdk, gio, glib};
use pill::Pill;
use preferences::{Preferences, Settings, SettingsEvent};
use relm4::prelude::*;
use session::{ActiveSession, SessionPhase};
use state::AppState;
use std::{
    cell::Cell,
    rc::Rc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
use view::{
    DesktopWidgets, apply_appearance, contents, crossfade, output_label, padded, scroll, text_view,
    window,
};

enum Msg {
    #[cfg(feature = "appimage")]
    Update(updates::Output),
    Remote(bus::Input),
    Snapshot(u64, Result<String>),
    Action(Action),
    Submit(u64, Result<Submission>),
    Account(AccountEvent),
    DesktopChecked(u64, AuthStatus, Result<()>),
    Settings(SettingsEvent),
    ProfileEdited(Result<auth::Accounts>),
    Event(u64, SessionEvent),
    Finished(u64, Result<()>),
    Wake(u64, WakeEvent),
    Failed(&'static str, anyhow::Error),
    Diagnostics(u64, Result<Box<crate::diagnostics::ProbeReport>>),
    Escape(Instant),
    Expire(Instant),
    Answer(u64, String, bool),
}
private_messages!(Msg);

struct Desktop {
    #[cfg(feature = "appimage")]
    updates: Controller<updates::Updater>,
    remote: remote::Remote,
    app: gtk::Application,
    window: gtk::ApplicationWindow,
    account: Controller<Account>,
    pill: Controller<Pill>,
    composer: Controller<Composer>,
    settings: AsyncController<Preferences>,
    alert: Option<(String, adw::AlertDialog)>,
    opts: Options,
    state: AppState,
    auto_connect: bool,
    serial: u64,
    account_epoch: u64,
    mic: bool,
    context: Option<String>,
    clear_context: bool,
    escape: Option<Instant>,
    wake: Option<WakeHandle>,
    wake_epoch: u64,
    listening: bool,
}

fn configure(opts: &mut Options) -> Result<()> {
    opts.load_config().context(tr("Reading preferences"))?;
    opts.accounts = auth::Accounts::load(opts.account.as_deref(), false)
        .context(tr("Reading account profiles"))?;
    Ok(())
}

pub fn run(mut opts: Options, environment: Result<()>) -> Result<()> {
    tracing_subscriber::fmt()
        .json()
        .with_writer(std::io::stderr)
        .with_env_filter("waterfall=warn,waterfall::desktop=info,waterfall::backend=info")
        .try_init()
        .map_err(anyhow::Error::from_boxed)
        .context("Initializing structured logging")
        .inspect_err(|_| eprintln!("waterfall: could not initialize structured logging"))?;
    glib::set_application_name("Waterfall");
    i18n::initialize();
    if let Err(error) = environment.and_then(|_| configure(&mut opts)) {
        notifications::startup_failed(&error);
        return Err(error);
    }
    let app = adw::Application::builder().application_id(APP_ID).build();
    if opts.allow_multiple {
        app.set_flags(gio::ApplicationFlags::NON_UNIQUE);
    }
    RelmApp::from_app(app)
        .with_args(vec!["waterfall".into()])
        .visible_on_activate(false)
        .run::<Desktop>(opts);
    Ok(())
}

impl Component for Desktop {
    type CommandOutput = Msg;
    type Init = Options;
    type Input = Msg;
    type Output = ();
    type Widgets = DesktopWidgets;
    type Root = gtk::ApplicationWindow;
    fn init_root() -> Self::Root {
        gtk::Window::set_default_icon_name(APP_ID);
        window("Waterfall")
    }
    fn init(
        opts: Options,
        window: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        apply_appearance(&opts);
        let app = relm4::main_application();
        let input = sender.input_sender();
        let state = AppState::Checking;
        let mic = opts.mic();
        let account = Account::builder()
            .launch(opts.accounts.clone())
            .forward(input, Msg::Account);
        let pill = Pill::builder()
            .launch(Pill::from_state(&state, mic, false, false))
            .forward(input, Msg::Action);
        let composer = Composer::builder()
            .launch(())
            .forward(input, |(id, text)| Msg::Submit(id, text));
        #[cfg(feature = "appimage")]
        let updates = updates::Updater::builder()
            .launch(())
            .forward(input, Msg::Update);
        let settings = Preferences::builder()
            .launch(preferences::Init {
                opts: opts.clone(),
                #[cfg(feature = "appimage")]
                updates: updates.widget().clone(),
            })
            .forward(input, Msg::Settings);
        let remote = if opts.allow_multiple {
            remote::Remote::default()
        } else {
            remote::Remote::open(&app, &sender).unwrap_or_else(|e| {
                sender.input(Msg::Failed(tr("External access unavailable"), e));
                remote::Remote::default()
            })
        };
        settings.emit(remote.settings());
        let model = Self {
            #[cfg(feature = "appimage")]
            updates,
            remote,
            app,
            window,
            account,
            pill,
            composer,
            settings,
            alert: None,
            state,
            auto_connect: opts.loaded_config.auto_connect.unwrap_or(false),
            mic,
            context: opts.session_context().map(str::to_owned),
            opts,
            serial: 0,
            account_epoch: 0,
            clear_context: false,
            escape: None,
            wake: None,
            wake_epoch: 0,
            listening: false,
        };
        if !model.opts.allow_multiple {
            model.start_tray(&sender);
        }
        let mut widgets = DesktopWidgets::new(&model, &sender);
        #[cfg(test)]
        offline::switches(&model.app, &model.settings);
        model.update_view(&mut widgets, sender);
        model.window.present();
        ComponentParts { model, widgets }
    }
    fn update_cmd(&mut self, msg: Msg, sender: ComponentSender<Self>, root: &Self::Root) {
        self.update(msg, sender, root);
    }
    fn update(&mut self, msg: Msg, sender: ComponentSender<Self>, _: &Self::Root) {
        #[cfg(feature = "appimage")]
        let was_blocked = self.restart_blocked();
        let previous = self.account_watch();
        if let Err(e) = self.handle(msg, &sender) {
            self.fail(tr("Request failed"), e);
        }
        // Start polling only after the desktop accepts an account or finishes
        // cleanup. A change of identity also replaces the monitor's binding.
        let next = self.account_watch();
        if previous != next {
            self.account.emit(match next {
                Some((watching, _)) => Login::Watch(watching, self.opts.accounts.clone()),
                None => Login::StopWatching,
            });
        }
        self.remote.changed(&self.state, None);
        #[cfg(feature = "appimage")]
        {
            let blocked = self.restart_blocked();
            if blocked != was_blocked {
                self.updates.emit(updates::Input::Busy(blocked));
            }
        }
    }
    fn update_view(&self, widgets: &mut Self::Widgets, _: ComponentSender<Self>) {
        widgets.sync(self);
    }
    fn shutdown(&mut self, _: &mut Self::Widgets, _: relm4::Sender<()>) {
        if let Some(run) = self.state.run() {
            run.cancel.cancel();
        }
        self.app.withdraw_notification("unsent");
        #[cfg(feature = "appimage")]
        self.app.withdraw_notification("update");
        self.remote.shutdown();
        if let Some(wake) = self.wake.take() {
            relm4::spawn(wake.stop());
        }
    }
}

impl Desktop {
    fn handle(&mut self, msg: Msg, sender: &ComponentSender<Self>) -> Result<()> {
        // A queued Enter must never start a session or cross a reconnect.
        if let Msg::Submit(id, _) = &msg
            && (!self.state.owns(*id) || !self.state.allows(Action::Command))
        {
            self.composer.emit(Edit::Ended(*id));
            return Ok(());
        }
        if self.remote.controlled()
            && matches!(
                msg,
                Msg::Submit(..)
                    | Msg::Settings(SettingsEvent::Context(_))
                    | Msg::Settings(SettingsEvent::EditProfile(_))
                    | Msg::Account(AccountEvent::SigningIn)
                    | Msg::Action(
                        Action::Mute
                            | Action::Toggle
                            | Action::Primary
                            | Action::SignOut
                            | Action::Command
                            | Action::Quit
                    )
            )
        {
            let active = self.state.run().is_some();
            self.take_over();
            if active
                && matches!(
                    msg,
                    Msg::Submit(..) | Msg::Settings(SettingsEvent::Context(_))
                )
            {
                self.notice(tr("External control ended. Submit again when ready."));
                return Ok(());
            }
            if active
                && matches!(
                    msg,
                    Msg::Action(Action::Toggle | Action::Primary | Action::Mute)
                )
            {
                return Ok(());
            }
        }
        match msg {
            #[cfg(feature = "appimage")]
            Msg::Update(event) => self.update_event(event, sender)?,
            Msg::Remote(input) => self.remote_input(input, sender)?,
            Msg::Settings(event) => self.settings_event(event, sender)?,
            Msg::DesktopChecked(epoch, status, support)
                if epoch == self.account_epoch && matches!(self.state, AppState::Checking) =>
            {
                self.account_status(status, support, sender)?;
            }
            Msg::Account(event) => self.account_event(event, sender)?,

            Msg::Snapshot(id, result) => self.remote.snapshot_ready(id, result),
            Msg::Action(action) if self.state.allows(action) => self.action(action, sender)?,
            Msg::Submit(id, input) => {
                let input = input.context(tr("Enter a request of up to 8,192 bytes"))?;
                self.send(ControlCommand::Submit(input))?;
                self.composer.emit(Edit::Sent(id));
            }
            Msg::ProfileEdited(result) => {
                let AppState::EditingProfile { access, blocked } = self.state else {
                    return Ok(());
                };
                match result {
                    Ok(accounts) => {
                        self.opts.accounts = accounts.clone();
                        self.state = AppState::Checking;
                        self.clear_account(sender);
                        self.account.emit(Login::Inspect(accounts));
                    }
                    Err(error) => {
                        self.state = if blocked {
                            AppState::Blocked(access)
                        } else {
                            AppState::Ready(access)
                        };
                        self.fail(tr("Profile not changed"), error);
                    }
                }
                self.settings
                    .emit(Settings::Profiles(self.opts.accounts.clone()));
            }
            Msg::Event(id, event) if self.state.owns(id) => self.event(event, sender),
            Msg::Finished(id, result) if self.state.finish(id) => {
                if result.as_ref().is_err_and(session::requires_sign_in) {
                    self.lose_access(sender);
                }
                if result
                    .as_ref()
                    .is_err_and(|e| e.is::<crate::backend::ControlUnavailable>())
                    && let AppState::Ready(access) = self.state
                {
                    self.state = AppState::Blocked(access);
                    self.restart_wake(sender);
                }
                self.composer.emit(Edit::Ended(id));
                self.finished(result);
            }
            Msg::Wake(epoch, event) if epoch == self.wake_epoch => {
                self.wake_event(event, sender)?
            }
            Msg::Failed(stage, error) => self.fail(stage, error),
            Msg::Diagnostics(epoch, _)
                if epoch != self.account_epoch || !self.state.signed_in() => {}
            Msg::Diagnostics(_, Ok(report)) => {
                self.settings.emit(Settings::Diagnostics(Some(report)))
            }
            Msg::Diagnostics(_, Err(e)) => {
                self.settings.emit(Settings::Diagnostics(None));
                self.fail(tr("Diagnostics failed"), e);
            }
            Msg::Answer(id, command_id, approved)
                if id == self.serial
                    && self
                        .alert
                        .as_ref()
                        .is_some_and(|(current, _)| current == &command_id) =>
            {
                self.alert = None;
                if let Err(error) = self.send(ControlCommand::ConfirmResponse {
                    command_id,
                    approved,
                }) {
                    // The dialog has closed. Never keep a session running with an unanswered prompt.
                    self.stop(true);
                    return Err(error).context(tr("Could not deliver the confirmation"));
                }
            }
            Msg::Escape(now) if self.state.signed_in() || self.state.run().is_some() => {
                if double_escape(self.escape.replace(now), now) {
                    self.clear_escape();
                    self.interrupt(Reason::ForceStop)?;
                } else {
                    self.post(
                        "escape",
                        tr("Press Esc again to stop immediately"),
                        None,
                        "app.show",
                    );
                    let input = sender.input_sender().clone();
                    glib::timeout_add_local_once(Duration::from_millis(810), move || {
                        let _ = input.send(Msg::Expire(now));
                    });
                }
            }
            Msg::Escape(_) => self.account.emit(Login::Cancel),
            Msg::Expire(at) if self.escape == Some(at) => {
                self.clear_escape();
                self.dismiss_auxiliary();
            }
            _ => {}
        }
        Ok(())
    }
    fn account_watch(&self) -> Option<(account::Watching, u64)> {
        self.state
            .watching()
            .map(|watching| (watching, self.account_epoch))
    }

    fn account_status(
        &mut self,
        status: AuthStatus,
        support: Result<()>,
        sender: &ComponentSender<Self>,
    ) -> Result<()> {
        let was_signed_in = self.state.signed_in();
        if let AuthStatus::Unavailable(error) = &status {
            crate::failure::report("checking account", Some(self.serial), error);
            if self.state.account_changed(&status) {
                self.auto_connect = false;
                if was_signed_in {
                    self.clear_account(sender);
                }
                self.app.withdraw_notification("failure");
                self.post(
                    "account",
                    tr("Couldn’t check your account"),
                    Some(tr(
                        "Retrying automatically. You can also sign in with ChatGPT.",
                    )),
                    "app.show",
                );
            }
            return Ok(());
        }
        let usable = status.usable();
        let changed =
            was_signed_in && usable.is_none_or(|s| !self.opts.accounts.matches_identity(s));
        if changed && self.state.run().is_some() {
            self.lose_access(sender);
            return Ok(());
        }
        if !self.state.account_changed(&status) {
            return Ok(());
        }
        if let Err(error) = support
            && let AppState::Ready(access) = self.state
        {
            self.state = AppState::Blocked(access);
            self.auto_connect = false;
            self.fail(tr("Desktop control unavailable"), error);
        }
        if self.state.signed_in() && !was_signed_in {
            self.app.withdraw_notification("account");
        } else if !self.state.signed_in()
            && (was_signed_in || status.summary().is_some_and(|s| s.expired))
        {
            self.sign_in_notice();
        } else if matches!(status, AuthStatus::SignedOut) {
            self.app.withdraw_notification("account");
        }
        if changed {
            self.clear_account(sender);
        } else {
            self.restart_wake(sender);
        }
        if let Some(summary) = usable {
            self.opts.accounts.bind(summary);
            self.settings.emit(Settings::Account(
                account::label(summary),
                summary.can_sign_out,
            ));
        }
        if self.state.signed_in() && std::mem::take(&mut self.auto_connect) {
            self.start(sender)?;
        }
        Ok(())
    }
    fn account_event(&mut self, event: AccountEvent, sender: &ComponentSender<Self>) -> Result<()> {
        match event {
            AccountEvent::Status(status) => {
                if matches!(
                    self.state,
                    AppState::Checking
                        | AppState::SignedOut
                        | AppState::Unavailable
                        | AppState::SigningIn(_)
                ) && status.usable().is_some()
                {
                    self.state = AppState::Checking;
                    let epoch = self.account_epoch;
                    sender.oneshot_command(async move {
                        Msg::DesktopChecked(epoch, status, session::check_support().await)
                    });
                } else {
                    self.account_status(status, Ok(()), sender)?;
                }
            }
            AccountEvent::SigningIn => {
                let switching = self.state.signed_in();
                if self.state.begin_sign_in() {
                    if switching {
                        self.clear_account(sender);
                    } else {
                        self.restart_wake(sender);
                    }
                }
            }
            AccountEvent::Cancelled if self.state.abort_sign_in() => {
                // Never re-read credentials that the server already rejected.
                match self.state {
                    AppState::RequiresSignIn => self.account.emit(Login::Expired),
                    AppState::SignedOut => self
                        .account
                        .emit(Login::Inspect(self.opts.accounts.clone())),
                    _ => {}
                }
            }
            AccountEvent::SignedOut if self.state.lose_access() => {
                self.clear_account(sender);
            }
            AccountEvent::DeviceInstructions => self.notice(tr(
                "Enter the code shown in Waterfall at auth.openai.com/codex/device",
            )),
            AccountEvent::AccessLost => self.lose_access(sender),
            AccountEvent::SignInFailed(error) if self.state.abort_sign_in() => {
                self.fail(tr("Sign-in failed"), error);
            }
            AccountEvent::Failed(stage, error) => self.fail(stage, error),
            AccountEvent::Cancelled | AccountEvent::SignInFailed(_) | AccountEvent::SignedOut => {}
        }
        Ok(())
    }

    fn settings_event(
        &mut self,
        event: SettingsEvent,
        sender: &ComponentSender<Self>,
    ) -> Result<()> {
        match event {
            SettingsEvent::Permission(which, on) => self.permission(which, on)?,
            SettingsEvent::EditProfile(edit) => {
                let Some(access) = self.state.idle_access() else {
                    return Ok(());
                };
                self.state = AppState::EditingProfile {
                    access,
                    blocked: self.state.blocked(),
                };
                let accounts = self.opts.accounts.clone();
                sender.oneshot_command(async move {
                    let result = relm4::spawn_blocking(move || accounts.edit(edit))
                        .await
                        .context(tr("Editing account profiles"))
                        .and_then(|v| v);
                    Msg::ProfileEdited(result)
                });
            }
            SettingsEvent::Saved(cfg) => self.apply(*cfg, sender)?,
            SettingsEvent::Context(text) => {
                if !self.state.signed_in() {
                    return Ok(());
                }
                let instructions =
                    Submission::context(&text).context(tr("Session instructions are too long"))?;
                if self.state.run().is_some() {
                    self.send(ControlCommand::Submit(instructions))?;
                }
                self.settings.emit(Settings::ContextSaved(text.clone()));
                self.context = Some(text);
            }
            SettingsEvent::ClearContext(enabled) => self.clear_context = enabled,
            SettingsEvent::Notice(text) => self.notice(text),
            SettingsEvent::Failed(stage, error) => self.fail(stage, error),
        }
        Ok(())
    }

    fn lose_access(&mut self, sender: &ComponentSender<Self>) {
        if !self.state.lose_access() {
            return;
        }
        tracing::warn!(session = self.serial, "account access lost");
        self.sign_in_notice();
        self.clear_account(sender);
        self.account.emit(if self.state.run().is_some() {
            Login::Stopping
        } else {
            Login::Expired
        });
    }

    fn take_over(&mut self) {
        if let Err(e) = self.interrupt(Reason::LocalTakeover) {
            self.fail(tr("Saving external access"), e);
        }
    }
    fn clear_account(&mut self, sender: &ComponentSender<Self>) {
        self.account_epoch += 1;
        self.auto_connect = false;
        self.remote.clear_account();
        self.take_over();
        self.stop(true);
        self.restart_wake(sender);
        let had_focus =
            Preferences::active(self.settings.widget()) || self.composer.widget().is_active();
        self.composer.emit(Edit::Reset);
        if self.settings.widget().root().is_some() {
            self.settings.widget().close();
        }
        if had_focus {
            self.window.present();
        }
        self.context = None;
        self.settings.emit(Settings::ResetAccount);
    }
    fn dismiss_auxiliary(&self) {
        if self.composer.widget().is_active() {
            self.composer.emit(Edit::Hide);
        } else if Preferences::active(self.settings.widget()) {
            self.settings.widget().close();
        }
    }
    fn apply(&mut self, cfg: ConfigFile, sender: &ComponentSender<Self>) -> Result<()> {
        let old = self.opts.clone();
        self.opts.loaded_config.clone_from(&cfg);
        apply_appearance(&self.opts);
        if old.mic() != self.opts.mic() || old.loaded_config.mic != cfg.mic {
            self.mic = self.opts.mic();
        }
        if old.wake_config() != self.opts.wake_config()
            || old.mic_device() != self.opts.mic_device()
        {
            self.restart_wake(sender);
        }
        self.publish_shortcuts();
        tracing::info!("preferences saved");
        if self
            .state
            .run()
            .is_some_and(|r| r.phase == SessionPhase::Live)
            && old.typewriter_enabled() != self.opts.typewriter_enabled()
        {
            self.send(ControlCommand::Typewriter(self.opts.typewriter_enabled()))?;
        }
        Ok(())
    }
    fn record(&self, text: String) {
        self.settings.emit(Settings::Record(text));
    }
    fn close_confirmation(&mut self) {
        if let Some((_, dialog)) = self.alert.take() {
            dialog.force_close();
        }
    }
    fn confirm(&mut self, request: Option<ConfirmRequest>, sender: &ComponentSender<Self>) {
        self.close_confirmation();
        let Some(req) = request else { return };
        self.window.present();
        let alert = adw::AlertDialog::new(
            Some(tr("Allow Skydive to Continue?")),
            Some(&format!(
                "{}\n{}",
                req.title,
                req.detail.unwrap_or_default()
            )),
        );
        alert.add_response("deny", tr("Deny"));
        alert.add_response("allow", tr("Allow"));
        alert.set_close_response("deny");
        alert.set_default_response(Some("deny"));
        let id = self.serial;
        let command = req.command_id;
        self.alert = Some((command.clone(), alert.clone()));
        let input = sender.input_sender().clone();
        alert.connect_response(None, move |_, response| {
            let _ = input.send(Msg::Answer(id, command.clone(), response == "allow"));
        });
        alert.present(Some(&self.window));
    }
}
fn double_escape(previous: Option<Instant>, now: Instant) -> bool {
    previous.is_some_and(|t| now.saturating_duration_since(t) <= Duration::from_millis(800))
}
fn submits(key: gdk::Key, mods: gdk::ModifierType) -> bool {
    matches!(key, gdk::Key::Return | gdk::Key::KP_Enter)
        && !mods.intersects(
            gdk::ModifierType::SHIFT_MASK
                | gdk::ModifierType::CONTROL_MASK
                | gdk::ModifierType::ALT_MASK
                | gdk::ModifierType::SUPER_MASK,
        )
}

#[cfg(test)]
mod tests;
