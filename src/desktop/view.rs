//! The parent owns the page stack and the state last sent to its children.
use super::*;

pub(super) struct DesktopWidgets {
    pages: gtk::Stack,
    meter: gtk::LevelBar,
    actions: Vec<(Action, gio::SimpleAction)>,
    last: Option<Presentation>,
}

#[derive(Clone, Copy, PartialEq)]
struct Presentation {
    page: &'static str,
    pill: Pill,
    access: Option<state::Access>,
    ink: Option<bool>,
}

impl Presentation {
    fn new(model: &Desktop) -> Self {
        let state = &model.state;
        let page = if state.signed_in() {
            "controls"
        } else if state.shows_login() {
            "account"
        } else {
            "inactive"
        };
        Self {
            page,
            pill: Pill::from_state(state, model.mic, model.listening, model.remote.attached()),
            access: state.idle_access(),
            ink: state.live_ink(),
        }
    }
}

impl DesktopWidgets {
    pub fn new(model: &Desktop, sender: &ComponentSender<Desktop>) -> Self {
        let meter = gtk::LevelBar::for_interval(0., 1.);
        meter.set_margin_start(50);
        meter.set_margin_end(136);
        meter.set_valign(gtk::Align::End);
        meter.set_margin_bottom(5);
        meter.set_can_target(false);
        let controls = gtk::Overlay::new();
        controls.set_child(Some(model.pill.widget()));
        controls.add_overlay(&meter);
        let pages = crossfade();
        pages.set_width_request(320);
        pages.add_named(model.account.widget(), Some("account"));
        pages.add_named(&controls, Some("controls"));
        let busy = gtk::Spinner::builder()
            .spinning(true)
            .valign(gtk::Align::Center)
            .build();
        pages.add_named(&busy, Some("inactive"));
        // One native move surface spans both rows, including padding and gaps.
        // GTK gives interactive descendants (the buttons) their own gestures.
        let handle = gtk::WindowHandle::new();
        handle.set_child(Some(&pages));
        model.window.set_child(Some(&handle));
        relm4::set_global_css(include_str!("style.css"));
        model.window.add_css_class("waterfall");
        Self {
            pages,
            meter,
            actions: model.bind(sender),
            last: None,
        }
    }

    pub fn sync(&mut self, model: &Desktop) {
        let next = Presentation::new(model);
        if let Some(run) = model.state.run()
            && run.phase == SessionPhase::Live
            && run.mic == Some(true)
        {
            self.meter.set_value(run.level);
        }

        // A child's model can lag behind its input queue. Compare with the last
        // message sent so a rapid A → B → A transition always delivers both updates.
        let previous = self.last.replace(next);
        if previous == Some(next) {
            return;
        }
        if previous.is_none_or(|old| old.page != next.page) {
            self.pages.set_visible_child_name(next.page);
        }
        if previous.is_none_or(|old| old.pill != next.pill) {
            self.meter
                .set_visible(next.pill.phase == Phase::Live && next.pill.mic == Some(true));
            model.pill.emit(next.pill);
        }
        if previous.is_none_or(|old| old.access.is_some() != next.access.is_some()) {
            model.settings.emit(Settings::Busy(next.access.is_none()));
        }
        if previous.is_none_or(|old| old.ink != next.ink) {
            model.settings.emit(Settings::Ink(next.ink.unwrap_or(true)));
        }
        for (action, handle) in &self.actions {
            handle.set_enabled(model.state.allows(*action));
        }
    }
}

pub(super) fn apply_appearance(opts: &Options) {
    use crate::options::BarTheme;
    let scheme = match opts.loaded_config.bar_theme {
        None => adw::ColorScheme::Default,
        Some(BarTheme::Light) => adw::ColorScheme::ForceLight,
        Some(BarTheme::Dark) => adw::ColorScheme::ForceDark,
    };
    adw::StyleManager::default().set_color_scheme(scheme);
}
pub(super) fn text_view() -> gtk::TextView {
    gtk::TextView::builder()
        .wrap_mode(gtk::WrapMode::WordChar)
        .accepts_tab(false)
        .top_margin(10)
        .bottom_margin(10)
        .left_margin(12)
        .right_margin(12)
        .build()
}
pub(super) fn contents(view: &gtk::TextView) -> String {
    let b = view.buffer();
    b.text(&b.start_iter(), &b.end_iter(), false).to_string()
}
pub(super) fn scroll(view: &gtk::TextView, height: i32) -> gtk::ScrolledWindow {
    gtk::ScrolledWindow::builder()
        .min_content_height(height)
        .max_content_height(240)
        .propagate_natural_height(true)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .child(view)
        .build()
}
pub(super) fn window(title: &str) -> gtk::ApplicationWindow {
    gtk::ApplicationWindow::builder()
        .application(&relm4::main_application())
        .default_width(1)
        .default_height(1)
        .title(title)
        .icon_name(APP_ID)
        .hide_on_close(true)
        .resizable(false)
        .decorated(false)
        .build()
}
// GTK honors gtk-enable-animations, including GNOME’s reduced motion setting.
pub(super) fn crossfade() -> gtk::Stack {
    gtk::Stack::builder()
        .transition_type(gtk::StackTransitionType::Crossfade)
        .transition_duration(140)
        .build()
}

pub(super) fn padded(spacing: i32, pad: i32) -> gtk::Box {
    gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(spacing)
        .margin_top(pad)
        .margin_bottom(pad)
        .margin_start(pad)
        .margin_end(pad)
        .build()
}

pub(super) fn output_label() -> gtk::Label {
    gtk::Label::builder()
        .wrap(true)
        .wrap_mode(gtk::pango::WrapMode::WordChar)
        .selectable(true)
        .xalign(0.)
        .build()
}
