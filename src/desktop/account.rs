//! One sign-in action until a usable account is present. Epochs isolate late OAuth callbacks.
use super::*;
use auth::{Accounts, AuthStatus, SignInMethod, SignInProgress};

pub(super) fn label(summary: &auth::AccountSummary) -> String {
    let source = match summary.source {
        auth::AuthSource::LocalAuth(_) => tr("Waterfall sign-in"),
        auth::AuthSource::Env => tr("Environment token"),
        auth::AuthSource::AuthFile(_) | auth::AuthSource::CodexAppServer => tr("Managed by Codex"),
    };
    if summary.email.is_none() && summary.plan.is_none() {
        source.to_owned()
    } else {
        format!("{} · {source}", summary.display_label())
    }
}

pub(super) struct Account {
    accounts: Accounts,
    epoch: u64,
    watch: CancellationToken,
    phase: LoginPhase,
    chooser: Option<adw::AlertDialog>,
}

enum LoginPhase {
    Checking,
    Idle,
    Finishing,
    Expired,
    Retry,
    Pending {
        cancel: CancellationToken,
        browser: Option<String>,
        code: Option<String>,
    },
}

impl LoginPhase {
    fn prompt(&self) -> &str {
        match self {
            Self::Checking => tr("Checking Account…"),
            Self::Idle => tr("Sign In with ChatGPT"),
            Self::Expired => tr("Sign In Again"),
            Self::Finishing => tr("Stopping…"),
            Self::Retry => tr("Try Signing In Again"),
            Self::Pending {
                code: Some(code), ..
            } => code,
            Self::Pending {
                browser: Some(_), ..
            } => tr("Open Browser"),
            Self::Pending { .. } => tr("Signing In…"),
        }
    }
    fn tooltip(&self) -> &str {
        match self {
            Self::Pending { code: Some(_), .. } => {
                tr("Enter this code at auth.openai.com/codex/device. Press Esc to cancel.")
            }
            Self::Pending { .. } => tr("Continue in your browser. Press Esc to cancel."),
            _ => self.prompt(),
        }
    }
    fn actionable(&self) -> bool {
        matches!(
            self,
            Self::Idle
                | Self::Expired
                | Self::Retry
                | Self::Pending {
                    browser: Some(_),
                    ..
                }
        )
    }
}

pub(super) enum Login {
    Inspect(Accounts),
    Unavailable(anyhow::Error),
    Chosen(u64, Option<SignInMethod>),
    Click,
    Cancel,
    SignOut,
    Invalidate { stopping: bool },
}

pub(super) enum Response {
    Status(u64, AuthStatus),
    Progress(u64, SignInProgress),
    Lost(u64),
    Done(u64, Result<auth::AccountSummary>),
}

pub(super) enum AccountEvent {
    Status(AuthStatus),
    SigningIn,
    SignInFailed(anyhow::Error),
    DeviceInstructions,
    AccessLost,
    SignedOut,
    Failed(&'static str, anyhow::Error),
}

private_messages!(Login, Response, AccountEvent);

#[relm4::component(pub(super))]
impl Component for Account {
    type CommandOutput = Response;
    type Init = Accounts;
    type Input = Login;
    type Output = AccountEvent;
    view! {
        gtk::Box {
            add_css_class: "pill-row",
            set_spacing: 5,
            gtk::Image {
                set_size_request: (34, 34),
                set_cursor_from_name: Some("grab"),
                set_tooltip_text: Some(tr("Drag to Move")),
                set_icon_name: Some("list-drag-handle-symbolic"),
                add_css_class: "dim-label",
            },
            gtk::Button {
                set_css_classes: &["suggested-action", "pill", "login-action"],
                #[watch]
                set_sensitive: model.phase.actionable(),
                #[watch]
                set_tooltip_text: Some(model.phase.tooltip()),
                connect_clicked => Login::Click,
                gtk::Label {
                    set_hexpand: true,
                    set_max_width_chars: 1,
                    set_ellipsize: gtk::pango::EllipsizeMode::End,
                    #[watch]
                    set_label: model.phase.prompt(),
                }
            },
            gtk::Button {
                set_css_classes: &["circular", "flat"],
                set_icon_name: "window-close-symbolic",
                set_tooltip_text: Some(tr("Hide Controls (Ctrl+W)")),
                update_property: &[gtk::accessible::Property::Label(tr("Hide Controls"))],
                set_action_name: Some("app.dismiss"),
            }
        }
    }
    fn init(
        accounts: Accounts,
        root: Self::Root,
        sender: ComponentSender<Self>,
    ) -> ComponentParts<Self> {
        let model = Account {
            accounts: accounts.clone(),
            epoch: 0,
            watch: CancellationToken::new(),
            phase: LoginPhase::Checking,
            chooser: None,
        };
        let widgets = view_output!();
        sender.input(Login::Inspect(accounts));
        ComponentParts { model, widgets }
    }
    fn shutdown(&mut self, _: &mut Self::Widgets, _: relm4::Sender<AccountEvent>) {
        self.cancel();
    }
    fn update(&mut self, msg: Login, sender: ComponentSender<Self>, _: &Self::Root) {
        match msg {
            Login::Inspect(accounts) if !matches!(self.phase, LoginPhase::Pending { .. }) => {
                self.cancel();
                self.accounts = accounts.clone();
                self.phase = LoginPhase::Checking;
                let epoch = self.epoch;
                sender.oneshot_command(async move {
                    Response::Status(epoch, auth::inspect_status_for(&accounts).await)
                });
            }
            Login::Unavailable(error) => self.status(AuthStatus::Unavailable(error), &sender),
            Login::Invalidate { stopping } => {
                self.cancel();
                self.phase = if stopping {
                    LoginPhase::Finishing
                } else {
                    LoginPhase::Expired
                };
            }
            Login::Click => match &self.phase {
                LoginPhase::Pending {
                    browser: Some(url), ..
                } => {
                    if let Err(error) = auth::open_browser_url(url) {
                        let _ = sender.output(AccountEvent::Failed(
                            tr("Could not open the browser"),
                            error,
                        ));
                    }
                }
                LoginPhase::Idle | LoginPhase::Expired | LoginPhase::Retry => {
                    self.choose_method(&sender)
                }
                _ => {}
            },
            Login::Chosen(epoch, method) if epoch == self.epoch => {
                self.chooser = None;
                let Some(method) = method else { return };
                self.cancel();
                let epoch = self.epoch;
                let token = CancellationToken::new();
                self.phase = LoginPhase::Pending {
                    cancel: token.clone(),
                    browser: None,
                    code: None,
                };
                let accounts = self.accounts.clone();
                let _ = sender.output(AccountEvent::SigningIn);
                sender.command(move |tx, shutdown| {
                    shutdown
                        .register(async move {
                            let result = auth::sign_in_for(&accounts, method, token, |p| {
                                let _ = tx.send(Response::Progress(epoch, p));
                            })
                            .await;
                            let _ = tx.send(Response::Done(epoch, result));
                        })
                        .drop_on_shutdown()
                });
            }
            Login::SignOut if matches!(self.phase, LoginPhase::Idle) => {
                match auth::sign_out_for(&self.accounts) {
                    Ok(_) => {
                        self.cancel();
                        self.phase = LoginPhase::Idle;
                        let _ = sender.output(AccountEvent::SignedOut);
                    }
                    Err(e) => {
                        let _ = sender.output(AccountEvent::Failed(tr("Sign-out failed"), e));
                    }
                }
            }
            Login::Cancel if matches!(self.phase, LoginPhase::Pending { .. }) => {
                self.cancel();
                self.phase = LoginPhase::Idle;
                sender.input(Login::Inspect(self.accounts.clone()));
            }
            _ => {}
        }
    }
    fn update_cmd(&mut self, msg: Response, sender: ComponentSender<Self>, _: &Self::Root) {
        match msg {
            Response::Status(epoch, status) if epoch == self.epoch => {
                self.status(status, &sender);
            }
            Response::Progress(epoch, progress) if epoch == self.epoch => {
                let LoginPhase::Pending { browser, code, .. } = &mut self.phase else {
                    return;
                };
                // The one-time code belongs only in the focused sign-in action.
                // Never put it in a notification, where it could reach a lock screen.
                (*browser, *code) = match progress {
                    SignInProgress::Starting | SignInProgress::Exchanging => (None, None),
                    SignInProgress::BrowserPending { auth_url } => (Some(auth_url), None),
                    SignInProgress::DeviceCode {
                        user_code,
                        verification_url,
                        browser_opened,
                    } => {
                        if !browser_opened {
                            let _ = sender.output(AccountEvent::DeviceInstructions);
                        }
                        (
                            Some(verification_url),
                            Some(tr("Code {user_code}").replace("{user_code}", &user_code)),
                        )
                    }
                };
            }
            Response::Lost(epoch) if epoch == self.epoch => {
                let _ = sender.output(AccountEvent::AccessLost);
            }
            Response::Done(epoch, result) if epoch == self.epoch => match result {
                Ok(summary) => self.status(AuthStatus::SignedIn(summary), &sender),
                Err(error) => {
                    self.cancel();
                    self.phase = LoginPhase::Retry;
                    let _ = sender.output(AccountEvent::SignInFailed(error));
                }
            },
            _ => {}
        }
    }
}

impl Account {
    fn status(&mut self, status: AuthStatus, sender: &ComponentSender<Self>) {
        self.cancel();
        self.phase = LoginPhase::Idle;
        match &status {
            AuthStatus::SignedIn(summary) if summary.expired => self.phase = LoginPhase::Expired,
            AuthStatus::SignedIn(summary) => {
                self.accounts.bind(summary);
                self.monitor(sender, false);
            }
            AuthStatus::Unavailable(_) => self.monitor(sender, true),
            AuthStatus::SignedOut => {}
        }
        let _ = sender.output(AccountEvent::Status(status));
    }

    // Inspection never refreshes tokens or opens a browser. The epoch prevents
    // an old profile's in-flight lookup from invalidating its replacement.
    fn monitor(&mut self, sender: &ComponentSender<Self>, retrying: bool) {
        let epoch = self.epoch;
        let accounts = self.accounts.clone();
        let watch = self.watch.clone();
        sender.command(move |tx, shutdown| {
            shutdown
                .register(async move {
                    loop {
                        tokio::select! {
                            _ = watch.cancelled() => return,
                            _ = tokio::time::sleep(Duration::from_secs(15)) => {}
                        }
                        let status = auth::inspect_status_for(&accounts).await;
                        // Report an outage once. Recovery must recheck desktop access,
                        // even if the provider returns the very same account.
                        let response = match &status {
                            AuthStatus::Unavailable(_) if retrying => continue,
                            AuthStatus::Unavailable(_) => Response::Status(epoch, status),
                            AuthStatus::SignedIn(s) if !s.expired => {
                                if !retrying && accounts.matches_identity(s) {
                                    continue;
                                }
                                Response::Status(epoch, status)
                            }
                            _ if retrying => Response::Status(epoch, status),
                            _ => Response::Lost(epoch),
                        };
                        let _ = tx.send(response);
                        return;
                    }
                })
                .drop_on_shutdown()
        });
    }

    fn choose_method(&mut self, sender: &ComponentSender<Self>) {
        if self.chooser.is_some() {
            return;
        }
        let dialog = adw::AlertDialog::new(
            Some(tr("Sign In with ChatGPT")),
            Some(tr(
                "Sign in on this computer or use a code on another device.",
            )),
        );
        dialog.set_prefer_wide_layout(true);
        dialog.add_response("cancel", tr("Cancel"));
        dialog.add_response("device", tr("Use a Device Code"));
        dialog.add_response("browser", tr("Open Browser"));
        dialog.set_default_response(Some("browser"));
        dialog.set_close_response("cancel");
        dialog.set_response_appearance("browser", adw::ResponseAppearance::Suggested);
        let sender = sender.clone();
        let epoch = self.epoch;
        dialog.connect_response(None, move |_, response| {
            let method = match response {
                "browser" => Some(SignInMethod::Auto),
                "device" => Some(SignInMethod::DeviceCode),
                _ => None,
            };
            sender.input(Login::Chosen(epoch, method));
        });
        dialog.present(relm4::main_application().active_window().as_ref());
        self.chooser = Some(dialog);
    }

    fn cancel(&mut self) {
        if let Some(dialog) = self.chooser.take() {
            dialog.close();
        }
        self.watch.cancel();
        self.watch = CancellationToken::new();
        self.epoch += 1;
        if let LoginPhase::Pending { cancel, .. } = &self.phase {
            cancel.cancel();
        }
        self.phase = LoginPhase::Checking;
    }
}
