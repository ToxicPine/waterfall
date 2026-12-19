//! Keep transient feedback off the control surface. Only static, localized
//! copy can reach the shell. Detailed causes stay in the in-memory activity log.
use super::*;

// Run a single GIO activation so the notification is delivered before exit.
// A configuration failure must never initialize the account or session workers.
pub(super) fn startup_failed(error: &anyhow::Error) {
    crate::failure::report("startup", None, error);
    let app = gio::Application::new(Some(APP_ID), gio::ApplicationFlags::NON_UNIQUE);
    app.connect_activate(|app| {
        if app.dbus_connection().is_none() {
            return;
        }
        let notification = gio::Notification::new(tr("Startup failed"));
        notification.set_body(Some(tr("Check your configuration and restart Waterfall")));
        app.send_notification(Some("startup"), &notification);
    });
    app.run_with_args(&["waterfall"]);
}

pub(super) fn unsent_prompt(key: &str) {
    let notification = gio::Notification::new(tr("Sharing ended. Prompt not sent."));
    let target = key.to_variant();
    notification.set_default_action_and_target_value("app.copy-prompt", Some(&target));
    notification.add_button_with_target_value(tr("Copy prompt"), "app.copy-prompt", Some(&target));
    relm4::main_application().send_notification(Some("unsent"), &notification);
}

impl Desktop {
    pub(super) fn post(
        &self,
        id: &str,
        title: &'static str,
        body: Option<&'static str>,
        action: &str,
    ) {
        let notification = gio::Notification::new(title);
        if let Some(body) = body {
            notification.set_body(Some(body));
        }
        notification.set_default_action(action);
        self.app.send_notification(Some(id), &notification);
    }

    pub(super) fn notice(&self, title: &'static str) {
        self.post("status", title, None, "app.show");
    }

    pub(super) fn sign_in_notice(&self) {
        self.app.withdraw_notification("failure");
        self.post(
            "account",
            tr("Sign-in expired"),
            Some(tr("Sign in again to continue")),
            "app.show",
        );
    }

    pub(super) fn clear_escape(&mut self) {
        if self.escape.take().is_some() {
            self.app.withdraw_notification("escape");
        }
    }

    pub(super) fn fail(&self, stage: &'static str, error: anyhow::Error) {
        let permission = matches!(
            error.downcast_ref::<crate::backend::ControlUnavailable>(),
            Some(crate::backend::ControlUnavailable::Permission)
        );
        let guidance = match crate::failure::status(&error) {
            Some(401) => tr("Sign in again to continue"),
            Some(403) if self.state.signed_in() => tr("Skydive denied this request (HTTP 403)."),
            Some(429) => tr("Usage limit reached. Try again later"),
            Some(500..=599) => tr("Skydive is unavailable. Try again later"),
            _ if permission
                && crate::backend::display::current_compositor()
                    == crate::backend::display::Compositor::GnomeWayland =>
            {
                tr("Retry, turn on “Allow Remote Interaction”, then click Share.")
            }
            _ if permission => tr("Retry and allow mouse and keyboard access."),
            _ if self.state.signed_in() => tr("View recent activity for details"),
            _ => tr("Open Waterfall to try again"),
        };
        crate::failure::report(stage, Some(self.serial), &error);
        // Detailed diagnostics are local to this window. Never copy a parser's
        // source excerpt or the environment credential into the activity list.
        let detail = if error.is::<toml::de::Error>() {
            error.to_string()
        } else {
            format!("{error:#}")
        };
        let detail = match &crate::environment::get().credentials {
            Some(credentials) => credentials.redact(&detail),
            None => detail,
        };
        self.record(format!("{stage} — {detail}"));
        let action = if self.state.signed_in() && !permission {
            "app.details"
        } else {
            "app.show"
        };
        self.post("failure", stage, Some(guidance), action);
    }
}
