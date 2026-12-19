use super::*;

impl Preferences {
    pub(super) fn activity_page(&self) {
        let page = self.page("activity", tr("Activity"), "document-open-recent-symbolic");
        let g = group(&page, "", "");
        rows::navigation(
            &g,
            tr("Run Diagnostics"),
            tr("Check desktop services and sign-in without sharing your screen"),
        )
        .set_action_name(Some("app.diagnose"));
        let g = group(
            &page,
            tr("Recent Activity"),
            tr("Kept in memory. May contain private session details."),
        );
        self.activity
            .update_property(&[gtk::accessible::Property::Label(tr("Recent Activity"))]);
        self.activity.set_cursor_visible(false);
        let history = scroll(&self.activity, 160);
        let card = gtk::Overlay::builder()
            .child(&history)
            .css_classes(["card", "activity-log"])
            .overflow(gtk::Overflow::Hidden)
            .build();
        let empty = gtk::Label::builder()
            .label(tr("No recent activity"))
            .css_classes(["dim-label"])
            .can_target(false)
            .build();
        let clear = adw::ButtonRow::builder()
            .title(tr("Clear Activity"))
            .build();
        let buffer = self.activity.buffer();
        let log = padded(12, 0);
        let actions = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        actions.append(&clear);
        card.add_overlay(&empty);
        log.append(&card);
        log.append(&actions);
        g.add(&log);
        clear.connect_activated(move |_| buffer.set_text(""));
        let actions = actions.downgrade();
        let update = move |buffer: &gtk::TextBuffer| {
            empty.set_visible(buffer.char_count() == 0);
            if let Some(actions) = actions.upgrade() {
                actions.set_visible(buffer.char_count() != 0);
            }
        };
        update(&self.activity.buffer());
        self.activity.buffer().connect_changed(update);
    }

    pub(super) fn show_diagnostics(&mut self) {
        let toolbar = self.subpage(tr("Diagnostics"));
        let status = adw::StatusPage::builder()
            .title(tr("Running Diagnostics…"))
            .paintable(&adw::SpinnerPaintable::new(Some(&toolbar)))
            .build();
        toolbar.set_content(Some(&status));
        self.diagnostics = Some(toolbar);
    }

    pub(super) fn show_results(&mut self, report: Option<&crate::diagnostics::ProbeReport>) {
        use crate::diagnostics::ProbeSeverity;
        let Some(toolbar) = self.diagnostics.take() else {
            return;
        };
        let Some(report) = report else {
            toolbar.set_content(Some(
                &adw::StatusPage::builder()
                    .title(tr("Diagnostics failed"))
                    .icon_name("dialog-warning-symbolic")
                    .description(tr("See Recent Activity for details."))
                    .build(),
            ));
            return;
        };
        let page = adw::PreferencesPage::new();
        let mut previous = "";
        let mut section = adw::PreferencesGroup::new();
        for check in report.summary_rows() {
            if previous != check.group {
                let (title, hint) = match check.group {
                    "Display & Overlay" => (tr("Desktop"), ""),
                    "Helpers & Tools" => (tr("System Tools"), ""),
                    "Wake model" => (tr("Wake Words"), ""),
                    "Auth & Account" => (
                        tr("Account"),
                        tr("Only a live connection confirms Skydive access."),
                    ),
                    other => (other, ""),
                };
                section = group(&page, title, hint);
                previous = check.group;
            }
            let label = match check.label {
                "Display" => tr("Display"),
                "Input" => tr("Desktop Control"),
                "Overlay" => tr("Overlay"),
                "Portals" => tr("Desktop Portals"),
                "Audio" => tr("Audio"),
                "Helpers" => tr("Media and Input"),
                "Tools" => tr("Tools"),
                "Files" => tr("Model Files"),
                "Auth" => tr("Sign-In"),
                "Hint" => tr("Suggestion"),
                "HTTP client" => tr("HTTP Client"),
                "Usage" => tr("Usage"),
                "Skydive" => tr("Skydive Availability"),
                other => other,
            };
            let row = adw::ActionRow::builder()
                .use_markup(false)
                .title(label)
                .subtitle(check.value)
                .build();
            let issue = match check.severity {
                ProbeSeverity::Error => Some(("dialog-error-symbolic", "error", tr("Error"))),
                ProbeSeverity::Warn => Some(("dialog-warning-symbolic", "warning", tr("Warning"))),
                _ => None,
            };
            if let Some((icon, class, hint)) = issue {
                let image = gtk::Image::from_icon_name(icon);
                image.add_css_class(class);
                image.set_tooltip_text(Some(hint));
                row.add_suffix(&image);
            }
            section.add(&row);
        }
        let details = adw::ExpanderRow::builder().title(tr("Full Report")).build();
        let text = output_label();
        text.add_css_class("monospace");
        text.add_css_class("caption");
        text.set_label(&report.format_text());
        let body = padded(0, 16);
        body.append(&text);
        details.add_row(&body);
        group(&page, "", "").add(&details);
        toolbar.set_content(Some(&page));
    }
}
