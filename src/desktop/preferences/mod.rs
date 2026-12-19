//! The async component serializes edits, so every change builds on the
//! last successful write. Blocking disk and device I/O stays off GTK.
mod activity;
mod agent;
mod audio;
mod general;
mod profiles;
mod rows;
use super::*;
use crate::{
    auth::AccountEdit,
    config::{ConfigFile, ReasoningEffort},
    options::PortalInputMode,
};
use rows::{EditConfig, Feedback, action, group, optional};

pub(super) struct Init {
    pub opts: Options,
    #[cfg(feature = "appimage")]
    pub updates: adw::ActionRow,
}

pub(super) struct Preferences {
    #[cfg(feature = "appimage")]
    updates: adw::ActionRow,
    sender: AsyncComponentSender<Self>,
    opts: Options,
    prefs: adw::PreferencesDialog,
    devices: adw::PreferencesGroup,
    device_rows: Vec<adw::ComboRow>,
    loading_devices: bool,
    account: adw::ActionRow,
    profiles: gtk::Box,
    signout: adw::ButtonRow,
    activity: gtk::TextView,
    diagnostics: Option<adw::ToolbarView>,
    transient: String,
    editor: Option<adw::Dialog>,
    access: [adw::SwitchRow; 3],
    syncing: Rc<Cell<bool>>,
    ink: adw::ActionRow,
}

pub(super) enum Settings {
    #[cfg(test)]
    Toggle(usize),
    Access(Option<Permissions>),
    Change(EditConfig, Feedback),
    Profiles(auth::Accounts),
    EditInstructions(agent::Instructions),
    ContextSaved(String),
    Checking,
    Shortcuts,
    ResetAccount,
    Show,
    ShowActivity,
    RefreshDevices,
    Account(String, bool),
    Busy(bool),
    Ink(bool),
    Record(String),
    ClearContext,
    Diagnostics(Option<Box<crate::diagnostics::ProbeReport>>),
}

pub(super) enum SettingsEvent {
    Permission(Permission, bool),
    EditProfile(AccountEdit),
    Saved(Box<ConfigFile>),
    Context(String),
    ClearContext(bool),
    Notice(&'static str),
    Failed(&'static str, anyhow::Error),
}

private_messages!(Settings, SettingsEvent);

impl Preferences {
    // Keep the controls usable while Preferences is open.
    fn present(&self) {
        self.prefs.present(None::<&gtk::Widget>);
    }
    pub(super) fn active(dialog: &adw::PreferencesDialog) -> bool {
        dialog
            .root()
            .and_downcast::<gtk::Window>()
            .is_some_and(|w| w.is_active())
    }
    async fn save(&mut self, change: impl FnOnce(&mut ConfigFile) -> Result<()>) -> Result<()> {
        let next = self.opts.clone();
        let mut cfg = next.loaded_config.clone();
        change(&mut cfg)?;
        let saved = relm4::spawn_blocking(move || next.save_preferences(&cfg))
            .await
            .context(tr("Saving preferences"))??;
        self.opts.loaded_config.clone_from(&saved);
        self.emit(SettingsEvent::Saved(Box::new(saved)));
        Ok(())
    }
    fn emit(&self, msg: SettingsEvent) {
        let _ = self.sender.output(msg);
    }
    fn fail(&self, stage: &'static str, error: anyhow::Error) {
        self.emit(SettingsEvent::Failed(stage, error));
    }
    fn try_action(&self, stage: &'static str, result: Result<()>) {
        if let Err(e) = result {
            self.fail(stage, e);
        }
    }
    fn record(&self, text: &str) {
        let b = self.activity.buffer();
        b.insert(
            &mut b.start_iter(),
            &format!("{}\n", text.chars().take(4096).collect::<String>()),
        );
        if let Some(mut start) = b.iter_at_line(200) {
            b.delete(&mut start, &mut b.end_iter());
        }
    }
}
impl AsyncComponent for Preferences {
    type CommandOutput = Result<crate::audio::AudioDeviceList>;
    type Init = Init;
    type Input = Settings;
    type Output = SettingsEvent;
    type Root = adw::PreferencesDialog;
    type Widgets = ();
    fn init_root() -> Self::Root {
        adw::PreferencesDialog::builder()
            .can_close(false)
            .search_enabled(true)
            .content_width(630)
            .content_height(690)
            .build()
    }
    async fn init(
        init: Self::Init,
        prefs: Self::Root,
        sender: AsyncComponentSender<Self>,
    ) -> AsyncComponentParts<Self> {
        // Register Adwaita's standalone window before it maps so GNOME can
        // identify it even when the controls are hidden.
        prefs.connect_root_notify(|prefs| {
            if let Some(window) = prefs.root().and_downcast::<gtk::Window>() {
                window.set_application(Some(&relm4::main_application()));
            }
        });
        // The component owns its rows for the application lifetime. Keep
        // their standalone window, including navigation and search state.
        prefs.connect_close_attempt(|prefs| {
            if let Some(window) = prefs.root().and_downcast::<gtk::Window>() {
                window.set_visible(false);
            }
        });
        let activity = text_view();
        activity.set_editable(false);

        let model = Self {
            sender: sender.clone(),
            transient: init.opts.session_context().unwrap_or_default().to_owned(),
            opts: init.opts,
            #[cfg(feature = "appimage")]
            updates: init.updates,
            prefs,
            activity,
            devices: adw::PreferencesGroup::builder()
                .title(tr("Audio Devices"))
                .build(),
            device_rows: Vec::new(),
            loading_devices: false,
            account: adw::ActionRow::builder()
                .title("ChatGPT")
                .use_markup(false)
                .build(),
            profiles: padded(0, 0),
            signout: adw::ButtonRow::builder()
                .title(tr("Sign Out of Waterfall"))
                .action_name("app.signout")
                .build(),
            diagnostics: None,
            editor: None,
            syncing: Rc::default(),
            access: [
                (
                    tr("Observe Sessions"),
                    tr("Read session status, replies, and task updates."),
                ),
                (
                    tr("Take Screenshots"),
                    tr("Capture images of the screen you’re sharing."),
                ),
                (
                    tr("Control Sessions"),
                    tr("Start and stop sessions, send prompts, and mute the mic. Force Stop disables this permission."),
                ),
            ]
            .map(|(title, subtitle)| {
                adw::SwitchRow::builder()
                    .title(title)
                    .subtitle(subtitle)
                    .sensitive(false)
                    .build()
            }),
            ink: adw::ActionRow::builder()
                .title(tr("Hide Ink"))
                .action_name("app.ink")
                .activatable(true)
                .build(),
        };
        let cfg = &model.opts.loaded_config;
        model.general(cfg);
        model.profiles_page();
        model.audio(cfg);
        model.agent(cfg);
        model.activity_page();
        model.prefs.connect_visible_page_name_notify(move |prefs| {
            if prefs.visible_page_name().as_deref() == Some("audio") {
                sender.input(Settings::RefreshDevices);
            }
        });
        AsyncComponentParts { model, widgets: () }
    }

    async fn update_cmd(
        &mut self,
        result: Self::CommandOutput,
        _: AsyncComponentSender<Self>,
        _: &Self::Root,
    ) {
        self.loading_devices = false;
        match result {
            Ok(devices) => self.show_devices(devices),
            Err(error) => {
                crate::failure::report("enumerating audio devices", None, &error);
                self.record(&format!("{} — {error:#}", tr("Cannot list audio devices")));
                self.devices.set_description(Some(tr(
                    "Cannot list audio devices. Check your sound service and reopen Audio.",
                )));
            }
        }
    }

    async fn update(&mut self, msg: Settings, _: AsyncComponentSender<Self>, _: &Self::Root) {
        match msg {
            #[cfg(test)]
            Settings::Toggle(i) => self.access[i].set_active(!self.access[i].is_active()),
            Settings::Access(access) => {
                self.syncing.set(true);
                let p = access.unwrap_or_default();
                for (row, on) in self
                    .access
                    .iter()
                    .zip([p.observation, p.screenshots, p.control])
                {
                    row.set_sensitive(access.is_some());
                    row.set_active(on);
                }
                self.syncing.set(false);
            }
            Settings::Change(edit, feedback) => {
                let result = self.save(edit).await;
                let notify = matches!(feedback, Feedback::Field(_));
                feedback.complete(result.is_ok());
                if notify && result.is_ok() {
                    self.emit(SettingsEvent::Notice(tr("Saved")));
                }
                self.try_action(tr("Preferences not saved"), result);
            }
            Settings::Profiles(accounts) => {
                self.opts.accounts = accounts;
                self.populate_profiles();
            }
            Settings::ResetAccount => {
                self.transient.clear();
                self.close_editor();
                self.prefs.pop_subpage();
                self.activity.buffer().set_text("");
                self.account.set_subtitle("");
                self.diagnostics = None;
            }
            Settings::EditInstructions(kind) => self.edit_instructions(kind),
            Settings::ContextSaved(text) => {
                self.transient = text;
                self.close_editor();
            }
            Settings::Checking => self.show_diagnostics(),
            Settings::Shortcuts => self.shortcuts(),
            Settings::Show => {
                self.present();
                if self.prefs.visible_page_name().as_deref() == Some("audio") {
                    self.sender.input(Settings::RefreshDevices);
                }
            }
            Settings::ShowActivity => {
                self.prefs.pop_subpage();
                self.prefs.set_visible_page_name("activity");
                self.present();
            }
            Settings::RefreshDevices => {
                if !self.loading_devices {
                    self.loading_devices = true;
                    self.devices
                        .set_description(Some(tr("Looking for audio devices…")));
                    self.sender
                        .oneshot_command(crate::audio::enumerate_devices());
                }
            }
            Settings::Account(label, local) => {
                self.account.set_subtitle(&label);
                self.signout.set_visible(local);
            }
            Settings::Busy(busy) => self.profiles.set_sensitive(!busy),
            Settings::Ink(visible) => self.ink.set_title(if visible {
                tr("Hide Ink")
            } else {
                tr("Show Ink")
            }),
            Settings::Record(text) => self.record(&text),
            Settings::ClearContext => self.transient.clear(),
            Settings::Diagnostics(report) => self.show_results(report.as_deref()),
        }
    }
}
