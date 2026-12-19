//! One update at a time, initiated by the user. Only AppRun knows whether it
//! can replace the current executable and restart outside the mount namespace.
mod download;

use super::*;
use std::path::PathBuf;

enum Updates {
    Native,
    Portable,
    Idle,
    Checking,
    Current,
    Available(download::Update),
    Downloading(semver::Version),
    Ready(PathBuf),
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Choice {
    Open,
    Check,
    Download,
    Restart,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Row {
    pub title: &'static str,
    pub subtitle: String,
    pub choice: Option<Choice>,
}

pub(super) struct Updater {
    pub rows: tokio::sync::watch::Sender<Option<Row>>,
    state: Updates,
    busy: bool,
}

pub(super) enum Input {
    Busy(bool),
    Pressed,
    Activate(Choice),
}

pub(super) enum Output {
    Notice(&'static str),
    Failed(anyhow::Error),
    Restart(PathBuf),
}

pub(super) enum Response {
    Checked(Result<Option<download::Update>>),
    Downloaded(Result<PathBuf>),
}
private_messages!(Input, Output, Response);

impl Updates {
    pub fn new() -> Self {
        match &crate::environment::get().appimage {
            None => Self::Native,
            Some(image) if image.update_dir.is_none() => Self::Portable,
            Some(_) => Self::Idle,
        }
    }

    pub fn row(&self, busy: bool) -> Option<Row> {
        let installed = concat!("Waterfall ", env!("CARGO_PKG_VERSION"));
        let (title, subtitle, choice) = match self {
            Self::Native => return None,
            Self::Portable => (
                tr("Open Latest Release"),
                installed.into(),
                Some(Choice::Open),
            ),
            Self::Idle => (
                tr("Check for Updates"),
                installed.into(),
                Some(Choice::Check),
            ),
            Self::Checking => (tr("Checking for Updates…"), installed.into(), None),
            Self::Current => (
                tr("Check for Updates"),
                tr("Waterfall {version} is up to date")
                    .replace("{version}", env!("CARGO_PKG_VERSION")),
                Some(Choice::Check),
            ),
            Self::Available(update) => (
                tr("Download Update"),
                format!("Waterfall {}", update.version),
                Some(Choice::Download),
            ),
            Self::Downloading(version) => (
                tr("Downloading Update…"),
                format!("Waterfall {version}"),
                None,
            ),
            Self::Ready(_) if busy => (
                tr("Restart & Update"),
                tr("Finish the current session first").into(),
                None,
            ),
            Self::Ready(_) => (
                tr("Restart & Update"),
                tr("Update ready").into(),
                Some(Choice::Restart),
            ),
            Self::Failed => (
                tr("Check for Updates"),
                tr("Update failed. Try again.").into(),
                Some(Choice::Check),
            ),
        };
        Some(Row {
            title,
            subtitle,
            choice,
        })
    }
}

// The preferences row and the optional tray are two views of one component.
// Only Desktop can approve a restart, since it owns the session lifecycle.
impl Component for Updater {
    type Init = ();
    type Input = Input;
    type Output = Output;
    type CommandOutput = Response;
    type Root = adw::ActionRow;
    type Widgets = Self::Root;

    fn init_root() -> Self::Root {
        adw::ActionRow::builder()
            .use_markup(false)
            .activatable(true)
            .visible(false)
            .build()
    }

    fn init((): (), mut root: Self::Root, sender: ComponentSender<Self>) -> ComponentParts<Self> {
        let model = Self {
            rows: tokio::sync::watch::Sender::new(None),
            state: Updates::new(),
            busy: true,
        };
        let input = sender.input_sender().clone();
        root.connect_activated(move |_| {
            let _ = input.send(Input::Pressed);
        });
        model.update_view(&mut root, sender);
        ComponentParts {
            model,
            widgets: root,
        }
    }

    fn update_view(&self, widget: &mut Self::Widgets, _: ComponentSender<Self>) {
        let Some(row) = self.state.row(self.busy) else {
            return;
        };
        if self.rows.borrow().as_ref() == Some(&row) {
            return;
        }
        widget.set_title(row.title);
        widget.set_subtitle(&row.subtitle);
        widget.set_sensitive(row.choice.is_some());
        widget.set_visible(true);
        self.rows.send_replace(Some(row));
    }

    fn update(&mut self, input: Input, sender: ComponentSender<Self>, _: &Self::Root) {
        let choice = self.rows.borrow().as_ref().and_then(|row| row.choice);
        match input {
            Input::Busy(busy) => self.busy = busy,
            // A tray click may have been queued before the menu changed.
            Input::Activate(requested) if choice != Some(requested) => {}
            Input::Pressed | Input::Activate(_) => match choice {
                Some(Choice::Open) => {
                    if let Err(error) = gio::AppInfo::launch_default_for_uri(
                        concat!(env!("CARGO_PKG_REPOSITORY"), "/releases/latest"),
                        None::<&gio::AppLaunchContext>,
                    ) {
                        let _ = sender.output(Output::Failed(error.into()));
                    }
                }
                Some(Choice::Check) => {
                    self.state = Updates::Checking;
                    sender.oneshot_command(async { Response::Checked(download::check().await) });
                }
                Some(Choice::Download) => {
                    let Updates::Available(update) = &self.state else {
                        return;
                    };
                    let update = update.clone();
                    self.state = Updates::Downloading(update.version.clone());
                    sender.oneshot_command(
                        async move { Response::Downloaded(update.download().await) },
                    );
                }
                Some(Choice::Restart) => {
                    if let Updates::Ready(path) = &self.state {
                        let _ = sender.output(Output::Restart(path.clone()));
                    }
                }
                None => {}
            },
        }
    }

    fn update_cmd(&mut self, response: Response, sender: ComponentSender<Self>, _: &Self::Root) {
        let (state, event) = match response {
            Response::Checked(Ok(Some(update))) => (
                Updates::Available(update),
                Output::Notice(tr("Update available")),
            ),
            Response::Checked(Ok(None)) => (
                Updates::Current,
                Output::Notice(tr("Waterfall is up to date")),
            ),
            Response::Downloaded(Ok(path)) => {
                (Updates::Ready(path), Output::Notice(tr("Update ready")))
            }
            Response::Checked(Err(error)) | Response::Downloaded(Err(error)) => {
                (Updates::Failed, Output::Failed(error))
            }
        };
        self.state = state;
        let _ = sender.output(event);
    }
}

impl Desktop {
    pub(super) fn restart_blocked(&self) -> bool {
        matches!(
            self.state,
            AppState::Active { .. }
                | AppState::SigningIn(_)
                | AppState::EditingProfile { .. }
                | AppState::Exiting
                | AppState::Checking
        ) || self.remote.controlled()
    }

    pub(super) fn update_event(
        &mut self,
        event: Output,
        sender: &ComponentSender<Self>,
    ) -> Result<()> {
        let title = match event {
            Output::Notice(title) => title,
            Output::Failed(error) => {
                self.record(format!("{} — {error:#}", tr("Update failed")));
                tr("Update failed. Try again.")
            }
            Output::Restart(path) => {
                // Recheck after crossing the component boundary.
                if !self.restart_blocked() {
                    std::fs::rename(&path, path.with_file_name("restart"))?;
                    self.action(Action::Quit, sender)?;
                }
                return Ok(());
            }
        };
        self.post("update", title, None, "app.settings");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_actions_follow_the_install_and_session() {
        let action = |state: Updates, busy| state.row(busy).and_then(|row| row.choice);
        assert!(Updates::Native.row(false).is_none());
        assert_eq!(action(Updates::Portable, false), Some(Choice::Open));
        assert_eq!(action(Updates::Idle, false), Some(Choice::Check));
        assert_eq!(action(Updates::Checking, false), None);
        let downloading = Updates::Downloading(semver::Version::new(0, 2, 0));
        assert_eq!(downloading.row(false).unwrap().subtitle, "Waterfall 0.2.0");
        assert_eq!(action(downloading, false), None);
        assert_eq!(action(Updates::Ready("ready".into()), true), None);
        assert_eq!(
            action(Updates::Ready("ready".into()), false),
            Some(Choice::Restart)
        );
        assert_eq!(action(Updates::Failed, false), Some(Choice::Check));
    }
}
