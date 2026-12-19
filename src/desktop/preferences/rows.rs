use super::*;

pub(super) type EditConfig = Box<dyn FnOnce(&mut ConfigFile) -> Result<()>>;

// Each changed row stays insensitive until the component has persisted it.
// Reverting a rejected selection therefore cannot enqueue another edit.
pub(in crate::desktop) enum Feedback {
    Switch(adw::SwitchRow),
    Choice(adw::ComboRow, u32),
    Field(adw::EntryRow),
    Instructions(adw::Dialog),
}

impl Feedback {
    pub(super) fn complete(self, ok: bool) {
        match self {
            Self::Switch(row) => {
                if !ok {
                    row.set_active(!row.is_active());
                }
                row.set_sensitive(true);
            }
            Self::Choice(row, previous) => {
                if !ok {
                    row.set_selected(previous);
                }
                row.set_sensitive(true);
            }
            Self::Field(row) => {
                if ok {
                    row.remove_css_class("error");
                } else {
                    row.add_css_class("error");
                }
                row.set_sensitive(true);
            }
            Self::Instructions(dialog) => {
                dialog.set_can_close(true);
                dialog.set_sensitive(true);
                if ok {
                    dialog.close();
                }
            }
        }
    }
}

pub(super) fn group(
    page: &adw::PreferencesPage,
    title: &str,
    description: &str,
) -> adw::PreferencesGroup {
    let g = adw::PreferencesGroup::builder()
        .title(title)
        .description(description)
        .build();
    page.add(&g);
    g
}
pub(super) fn action(g: &adw::PreferencesGroup, title: &str, name: &str) {
    g.add(
        &adw::ButtonRow::builder()
            .title(title)
            .action_name(format!("app.{name}"))
            .build(),
    );
}

pub(super) fn navigation(
    group: &adw::PreferencesGroup,
    title: &str,
    subtitle: &str,
) -> adw::ActionRow {
    let row = adw::ActionRow::builder()
        .title(title)
        .subtitle(subtitle)
        .activatable(true)
        .build();
    row.add_suffix(&gtk::Image::from_icon_name("go-next-symbolic"));
    group.add(&row);
    row
}

fn entry(g: &adw::PreferencesGroup, title: &str, value: &str) -> adw::EntryRow {
    let row = adw::EntryRow::builder().title(title).build();
    row.set_text(value);
    g.add(&row);
    row
}
fn combo(
    g: &adw::PreferencesGroup,
    title: &str,
    labels: &[&str],
    selected: usize,
) -> adw::ComboRow {
    let model = gtk::StringList::new(labels);
    let row = adw::ComboRow::builder()
        .title(title)
        .model(&model)
        .selected(selected as u32)
        .build();
    g.add(&row);
    row
}
pub(super) fn optional(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

impl Preferences {
    pub(super) fn subpage(&self, title: &str) -> adw::ToolbarView {
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&adw::HeaderBar::new());
        self.prefs
            .push_subpage(&adw::NavigationPage::new(&toolbar, title));
        toolbar
    }

    pub(super) fn page(&self, name: &str, title: &str, icon: &str) -> adw::PreferencesPage {
        let page = adw::PreferencesPage::builder()
            .name(name)
            .title(title)
            .icon_name(icon)
            .build();
        self.prefs.add(&page);
        page
    }

    pub(super) fn switch(
        &self,
        group: &adw::PreferencesGroup,
        title: &str,
        value: bool,
        set: impl Fn(&mut ConfigFile, bool) + Clone + 'static,
    ) -> adw::SwitchRow {
        let row = adw::SwitchRow::builder().title(title).active(value).build();
        group.add(&row);
        let sender = self.sender.clone();
        row.connect_active_notify(move |row| {
            if !row.is_sensitive() {
                return;
            }
            row.set_sensitive(false);
            let (set, value) = (set.clone(), row.is_active());
            sender.input(Settings::Change(
                Box::new(move |cfg| {
                    set(cfg, value);
                    Ok(())
                }),
                Feedback::Switch(row.clone()),
            ));
        });
        row
    }

    pub(super) fn field(
        &self,
        group: &adw::PreferencesGroup,
        title: &str,
        value: &str,
        set: impl Fn(&mut ConfigFile, &str) -> Result<()> + Clone + 'static,
    ) {
        let row = entry(group, title, value);
        row.set_show_apply_button(true);
        let sender = self.sender.clone();
        row.connect_apply(move |row| {
            row.set_sensitive(false);
            let (set, value) = (set.clone(), row.text());
            sender.input(Settings::Change(
                Box::new(move |cfg| set(cfg, value.trim())),
                Feedback::Field(row.clone()),
            ));
        });
    }

    pub(super) fn choice(
        &self,
        group: &adw::PreferencesGroup,
        title: &str,
        labels: &[&str],
        index: usize,
        set: impl Fn(&mut ConfigFile, usize) + Clone + 'static,
    ) -> adw::ComboRow {
        let row = combo(group, title, labels, index);
        let sender = self.sender.clone();
        let selected = Cell::new(index as u32);
        row.connect_selected_notify(move |row| {
            let previous = selected.replace(row.selected());
            if !row.is_sensitive() || previous == row.selected() {
                return;
            }
            row.set_sensitive(false);
            let (set, value) = (set.clone(), row.selected() as usize);
            sender.input(Settings::Change(
                Box::new(move |cfg| {
                    set(cfg, value);
                    Ok(())
                }),
                Feedback::Choice(row.clone(), previous),
            ));
        });
        row
    }
}
