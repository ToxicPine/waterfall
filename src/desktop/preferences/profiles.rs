use super::*;
impl Preferences {
    pub(super) fn profiles_page(&self) {
        let page = self.page("account", tr("Account"), "avatar-default-symbolic");
        let g = group(&page, "", "");
        g.add(&self.account);

        action(&g, tr("Sign In with ChatGPT…"), "signin");
        g.add(&self.signout);
        let g = group(
            &page,
            tr("Profiles"),
            tr(
                "Default can use your Codex sign-in. Adding a profile switches to it and requires a separate sign-in.",
            ),
        );
        g.add(&self.profiles);
        self.populate_profiles();
    }
    pub(super) fn populate_profiles(&self) {
        while let Some(child) = self.profiles.first_child() {
            self.profiles.remove(&child);
        }
        let accounts = self.opts.accounts.clone();
        let mut labels = vec![tr("Default")];
        labels.extend(accounts.profiles.iter().map(|p| p.name.as_str()));
        let list = gtk::ListBox::builder()
            .selection_mode(gtk::SelectionMode::None)
            .css_classes(["boxed-list"])
            .build();
        self.profiles.append(&list);
        let row = adw::ComboRow::builder()
            .title(tr("Active Profile"))
            .model(&gtk::StringList::new(&labels))
            .build();
        let selected = accounts
            .profiles
            .iter()
            .position(|p| Some(p) == accounts.current.as_ref())
            .map_or(0, |i| i + 1);
        row.set_selected(selected as u32);
        list.append(&row);

        let sender = self.sender.clone();
        row.connect_selected_notify(move |r| {
            if r.selected() == selected as u32 {
                return;
            }
            let profile = r
                .selected()
                .checked_sub(1)
                .and_then(|i| accounts.profiles.get(i as usize))
                .cloned();
            let _ = sender.output(SettingsEvent::EditProfile(AccountEdit::Select(profile)));
        });
        let name = adw::EntryRow::builder()
            .title(tr("New Profile Name"))
            .show_apply_button(true)
            .build();
        list.append(&name);
        let sender = self.sender.clone();
        name.connect_apply(move |row| {
            if let Some(name) = optional(&row.text()) {
                let _ = sender.output(SettingsEvent::EditProfile(AccountEdit::Add(name)));
            }
        });
        if selected > 0 {
            let remove = adw::ButtonRow::builder()
                .title(tr("Remove Profile…"))
                .css_classes(["destructive-action"])
                .build();
            list.append(&remove);
            let sender = self.sender.clone();
            let prefs = self.prefs.downgrade();
            remove.connect_activated(move |_| {
                let Some(prefs) = prefs.upgrade() else { return };
                let dialog = adw::AlertDialog::new(
                    Some(tr("Remove This Profile?")),
                    Some(tr(
                        "This deletes its saved Waterfall sign-in on this device.",
                    )),
                );
                dialog.add_response("cancel", tr("Cancel"));
                dialog.add_response("remove", tr("Remove"));
                dialog.set_response_appearance("remove", adw::ResponseAppearance::Destructive);
                dialog.set_close_response("cancel");
                let sender = sender.clone();
                dialog.connect_response(Some("remove"), move |_, _| {
                    let _ = sender.output(SettingsEvent::EditProfile(AccountEdit::RemoveCurrent));
                });
                dialog.present(Some(&prefs));
            });
        }
    }
}
