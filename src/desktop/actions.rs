//! Window shortcuts and application actions, including GNOME Shell integration.
use super::*;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Action {
    Toggle,
    Primary,
    Mute,
    Command,
    Settings,
    Dismiss,
    Stop,
    Quit,
    Show,
    Details,
    Ink,
    Clear,
    Diagnose,
    SignIn,
    SignOut,
}
const ACTIONS: &[(Action, &str, &str)] = &[
    (Action::Toggle, "toggle", "<Control><Shift>space"),
    (Action::Mute, "mute", "<Control>m"),
    (Action::Command, "command", "<Control>l"),
    (Action::Settings, "settings", "<Control>comma"),
    (Action::Dismiss, "dismiss", "<Control>w"),
    (Action::Quit, "quit", "<Control>q"),
    (Action::Stop, "stop", "<Control><Shift>Escape"),
    (Action::Show, "show", "<Control>h"),
    (Action::Details, "details", ""),
    (Action::Ink, "ink", ""),
    (Action::Clear, "clear", ""),
    (Action::Diagnose, "diagnose", ""),
    (Action::SignIn, "signin", ""),
    (Action::SignOut, "signout", ""),
];

impl Desktop {
    pub(super) fn bind(&self, sender: &ComponentSender<Self>) -> Vec<(Action, gio::SimpleAction)> {
        let shortcuts = gtk::ShortcutController::new();
        shortcuts.set_scope(gtk::ShortcutScope::Managed);
        let mut actions = Vec::with_capacity(ACTIONS.len());
        for &(action, name, key) in ACTIONS {
            let a = gio::SimpleAction::new(name, None);
            let input = sender.input_sender().clone();
            a.connect_activate(move |_, _| {
                let _ = input.send(Msg::Action(action));
            });
            self.app.add_action(&a);
            actions.push((action, a));
            if !key.is_empty() {
                let action_name = format!("app.{name}");
                self.app.set_accels_for_action(&action_name, &[key]);
                // Standalone AdwDialogs use a GtkWindow, which doesn't
                // install GtkApplicationWindow's accelerator controller.
                shortcuts.add_shortcut(gtk::Shortcut::new(
                    gtk::ShortcutTrigger::parse_string(key),
                    Some(gtk::NamedAction::new(&action_name)),
                ));
            }
        }
        // Only an opaque identifier crosses the notification bus.
        let copy = gio::SimpleAction::new("copy-prompt", Some(glib::VariantTy::STRING));
        let composer = self.composer.sender().clone();
        let controls = self.window.downgrade();
        copy.connect_activate(move |_, value| {
            let (Some(controls), Some(id)) =
                (controls.upgrade(), value.and_then(glib::Variant::str))
            else {
                return;
            };
            // Wayland requires keyboard focus to claim the clipboard. A shell
            // notification can be activated while another app has focus.
            if controls.is_active() || !crate::backend::display::current_compositor().is_wayland() {
                let _ = composer.send(Edit::Copy(id.into()));
                return;
            }
            let pending = Rc::new(Cell::new(Some(id.to_owned())));
            let focus = pending.clone();
            let sender = composer.clone();
            let signal = controls.connect_is_active_notify(move |window| {
                if window.is_active()
                    && let Some(id) = focus.take()
                {
                    let _ = sender.send(Edit::Copy(id));
                }
            });
            controls.present();
            let sender = composer.clone();
            glib::timeout_add_local_once(Duration::from_secs(2), move || {
                controls.disconnect(signal);
                if let Some(id) = pending.take() {
                    let _ = sender.send(Edit::CopyMissed(id));
                }
            });
        });
        self.app.add_action(&copy);
        self.settings.widget().add_controller(shortcuts);
        // GTK exports each application window under /window/<id> on Wayland.
        let ids = (self.window.id(), self.composer.widget().id()).to_variant();
        let windows = gio::SimpleAction::new_stateful("window-ids", None, &ids);
        windows.connect_change_state(|_, _| {});
        self.app.add_action(&windows);
        self.publish_shortcuts();
        let input = sender.input_sender().clone();
        self.app.connect_activate(move |_| {
            let _ = input.send(Msg::Action(Action::Show));
        });
        let input = sender.input_sender().clone();
        self.window.connect_close_request(move |_| {
            let _ = input.send(Msg::Action(Action::Dismiss));
            glib::Propagation::Stop
        });
        for window in [
            self.window.upcast_ref::<gtk::Widget>(),
            self.composer.widget().upcast_ref(),
            self.settings.widget().upcast_ref(),
        ] {
            let keys = gtk::EventControllerKey::new();
            keys.set_propagation_phase(gtk::PropagationPhase::Capture);
            let down = Rc::new(Cell::new(false));
            let released = down.clone();
            keys.connect_key_released(move |_, k, _, _| {
                if k == gdk::Key::Escape {
                    released.set(false)
                }
            });
            let input = sender.input_sender().clone();
            keys.connect_key_pressed(move |_, key, _, _| {
                if key != gdk::Key::Escape {
                    return glib::Propagation::Proceed;
                }
                if !down.replace(true) {
                    let _ = input.send(Msg::Escape(Instant::now()));
                }
                glib::Propagation::Stop
            });
            window.add_controller(keys);
        }
        actions
    }
    pub(super) fn publish_shortcuts(&self) {
        let cfg = &self.opts.loaded_config;
        let corner = match cfg.command_corner.unwrap_or_default() {
            CommandCorner::BottomRight => "bottom-right",
            CommandCorner::BottomLeft => "bottom-left",
            CommandCorner::TopRight => "top-right",
            CommandCorner::TopLeft => "top-left",
        };
        for (name, value) in [
            ("corner", corner),
            (
                "command-key",
                cfg.command_shortcut.unwrap_or_default().accelerator(),
            ),
        ] {
            if let Some(action) = self
                .app
                .lookup_action(name)
                .and_downcast::<gio::SimpleAction>()
            {
                action.set_state(&value.to_variant());
            } else {
                let action = gio::SimpleAction::new_stateful(name, None, &value.to_variant());
                action.connect_change_state(|_, _| {});
                self.app.add_action(&action);
            }
        }
    }
    pub(super) fn action(&mut self, action: Action, sender: &ComponentSender<Self>) -> Result<()> {
        use Action::*;
        match action {
            Primary if self.state.blocked() => {
                if let AppState::Blocked(access) = self.state {
                    self.state = AppState::Ready(access);
                    self.start(sender)?;
                    self.restart_wake(sender);
                }
            }
            Primary | Toggle if self.state.run().is_some() => self.stop(false),
            Primary | Toggle => self.start(sender)?,
            Stop => self.interrupt(Reason::ForceStop)?,
            Mute => {
                if let Some(run) = self.state.run_mut() {
                    let on = run
                        .mic
                        .context(tr("Enable the microphone in Preferences and reconnect"))?;
                    ensure!(
                        run.phase == SessionPhase::Live,
                        tr("Wait for a live connection")
                    );
                    if let Err(e) = run.send(ControlCommand::Mic(!on)) {
                        if on {
                            self.stop(true);
                        }
                        return Err(e);
                    }
                    run.mic = Some(!on);
                    run.level = 0.;
                    tracing::info!(session = self.serial, muted = on, "microphone changed");
                } else {
                    self.mic = !self.mic;
                }
            }
            Command => self.composer.emit(Edit::Show(
                self.serial,
                self.opts.loaded_config.command_corner.unwrap_or_default(),
            )),
            Settings => self.settings.emit(preferences::Settings::Show),
            Details => self.settings.emit(preferences::Settings::ShowActivity),
            Show => {
                let was_hidden = !self.window.is_visible();
                self.app.withdraw_notification("visibility");
                self.window.present();
                if was_hidden && matches!(self.state, AppState::SignedOut) {
                    self.account
                        .emit(Login::Inspect(self.opts.accounts.clone()));
                }
            }
            Dismiss
                if Preferences::active(self.settings.widget())
                    || self.composer.widget().is_active() =>
            {
                self.dismiss_auxiliary()
            }
            Dismiss => {
                self.window.set_visible(false);
                if self.state.run().is_some() || self.wake.is_some() {
                    self.post(
                        "visibility",
                        tr("Controls hidden"),
                        Some(tr("Click to show controls again.")),
                        "app.show",
                    );
                }
            }
            Quit => {
                self.state.request_quit();
                if self.state.run().is_some() {
                    self.stop(true);
                } else {
                    self.app.quit();
                }
            }
            Clear => self.send(ControlCommand::ClearOverlay)?,
            Ink => {
                if let Some(visible) = self.state.live_ink() {
                    self.send(ControlCommand::SetOverlayVisible(!visible))?;
                }
            }
            SignIn => self.account.emit(Login::Click),
            SignOut => self.account.emit(Login::SignOut),
            Diagnose => {
                self.settings.emit(preferences::Settings::Checking);
                let epoch = self.account_epoch;
                let accounts = self.opts.accounts.clone();
                sender.oneshot_command(async move {
                    let job = relm4::spawn(async move {
                        Box::new(crate::diagnostics::collect(&accounts).await)
                    });
                    Msg::Diagnostics(epoch, job.await.context(tr("Diagnostic task terminated")))
                });
            }
        }
        Ok(())
    }
}
