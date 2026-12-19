use super::*;
impl Preferences {
    pub(super) fn agent(&self, cfg: &ConfigFile) {
        let page = self.page("agent", tr("Agent"), "system-run-symbolic");
        let g = group(&page, tr("Instructions"), "");
        for (kind, description) in [
            (Instructions::Session, tr("For the current or next session")),
            (Instructions::Default, tr("For every new session")),
        ] {
            let row = rows::navigation(&g, kind.title(), description);
            let sender = self.sender.clone();
            row.connect_activated(move |_| sender.input(Settings::EditInstructions(kind)));
        }
        let clear = adw::SwitchRow::builder()
            .title(tr("Clear Session Instructions on Disconnect"))
            .build();
        g.add(&clear);
        let sender = self.sender.clone();
        clear.connect_active_notify(move |r| {
            let _ = sender.output(SettingsEvent::ClearContext(r.is_active()));
        });
        let g = group(&page, tr("Responses"), "");
        self.field(
            &g,
            tr("Model ID (blank for default)"),
            cfg.model.as_deref().unwrap_or_default(),
            |cfg, id| {
                cfg.model = Some(id.to_owned());
                Ok(())
            },
        );
        use ReasoningEffort::{High, Low, Medium, Xlow};
        let efforts = [ReasoningEffort::None, Xlow, Low, Medium, High];
        self.choice(
            &g,
            tr("Reasoning Effort"),
            &[
                tr("None"),
                tr("Minimal"),
                tr("Low"),
                tr("Medium"),
                tr("High"),
            ],
            efforts
                .iter()
                .position(|s| *s == cfg.reasoning_effort.unwrap_or_default())
                .unwrap_or(2),
            move |c, i| c.reasoning_effort = Some(efforts[i]),
        );

        let g = group(
            &page,
            tr("External Access"),
            tr("Choose what other apps can access. Force Stop turns off control."),
        );
        for (row, which) in self.access.iter().zip([
            Permission::Observation,
            Permission::Screenshots,
            Permission::Control,
        ]) {
            g.add(row);
            let sender = self.sender.clone();
            let syncing = self.syncing.clone();
            row.connect_active_notify(move |r| {
                if !syncing.get() {
                    let _ = sender.output(SettingsEvent::Permission(which, r.is_active()));
                }
            });
        }
    }
}

#[derive(Clone, Copy)]
pub(in crate::desktop) enum Instructions {
    Session,
    Default,
}

impl Instructions {
    fn title(self) -> &'static str {
        match self {
            Self::Session => tr("Session Instructions"),
            Self::Default => tr("Default Instructions"),
        }
    }
}

impl Preferences {
    pub(super) fn close_editor(&mut self) {
        if let Some(editor) = self.editor.take()
            && editor.root().is_some()
        {
            editor.force_close();
        }
    }

    pub(super) fn edit_instructions(&mut self, kind: Instructions) {
        let (original, label, hint) = match kind {
            Instructions::Session => (
                self.transient.as_str(),
                tr("Apply"),
                tr("While sharing, applying instructions sends a message to Skydive."),
            ),
            Instructions::Default => (
                self.opts
                    .loaded_config
                    .context
                    .as_deref()
                    .unwrap_or_default(),
                tr("Save"),
                tr("These instructions apply when you start a new session."),
            ),
        };
        let header = adw::HeaderBar::builder()
            .show_start_title_buttons(false)
            .show_end_title_buttons(false)
            .build();
        let cancel = gtk::Button::with_label(tr("Cancel"));
        let apply = gtk::Button::builder()
            .label(label)
            .sensitive(false)
            .css_classes(["suggested-action"])
            .build();
        header.pack_start(&cancel);
        header.pack_end(&apply);
        let view = text_view();
        view.update_property(&[gtk::accessible::Property::Label(kind.title())]);
        view.buffer().set_text(original);
        let body = padded(12, 18);
        body.append(
            &gtk::Label::builder()
                .label(hint)
                .wrap(true)
                .xalign(0.)
                .css_classes(["dim-label"])
                .build(),
        );
        let scroll = gtk::ScrolledWindow::builder()
            .child(&view)
            .vexpand(true)
            .hscrollbar_policy(gtk::PolicyType::Never)
            .css_classes(["card"])
            .overflow(gtk::Overflow::Hidden)
            .build();
        body.append(&scroll);
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.set_content(Some(&body));
        let dialog = adw::Dialog::builder()
            .title(kind.title())
            .content_width(490)
            .content_height(350)
            .child(&toolbar)
            .focus_widget(&view)
            .build();
        let weak = dialog.downgrade();
        cancel.connect_clicked(move |_| {
            if let Some(dialog) = weak.upgrade() {
                dialog.close();
            }
        });
        let button = apply.downgrade();
        let original = original.to_owned();
        view.buffer().connect_changed(move |buffer| {
            if let Some(button) = button.upgrade() {
                button.set_sensitive(
                    buffer.text(&buffer.start_iter(), &buffer.end_iter(), false) != original,
                );
            }
        });
        let sender = self.sender.clone();
        let weak = dialog.downgrade();
        apply.connect_clicked(move |_| {
            let Some(dialog) = weak.upgrade() else { return };
            let text = contents(&view);
            match kind {
                Instructions::Session => {
                    let _ = sender.output(SettingsEvent::Context(text));
                }
                Instructions::Default => {
                    dialog.set_can_close(false);
                    dialog.set_sensitive(false);
                    sender.input(Settings::Change(
                        Box::new(move |cfg| {
                            cfg.context = optional(&text);
                            Ok(())
                        }),
                        Feedback::Instructions(dialog),
                    ));
                }
            }
        });
        dialog.present(Some(&self.prefs));
        self.editor = Some(dialog);
    }
}
