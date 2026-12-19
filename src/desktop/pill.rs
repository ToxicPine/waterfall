//! Compact controls for a signed-in account.
use super::*;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Pill {
    pub phase: Phase,
    pub mic: Option<bool>,
    pub listening: bool,
    pub attached: bool,
}
// Stable page names are independent of translations (two phases can
// legitimately have the same display name in a particular language).
enum Status {
    Blocked,
    Ready,
    Listening,
    Connecting,
    Sharing,
    Stopping,
}
impl Status {
    fn page(&self) -> (&'static str, &'static str) {
        match self {
            Self::Blocked => ("blocked", tr("No Access")),
            Self::Ready => ("ready", tr("Ready")),
            Self::Listening => ("listening", tr("Listening Locally")),
            Self::Connecting => ("connecting", tr("Connecting…")),
            Self::Sharing => ("sharing", tr("Sharing")),
            Self::Stopping => ("stopping", tr("Stopping…")),
        }
    }
}
impl Pill {
    pub(super) fn from_state(state: &AppState, mic: bool, listening: bool, attached: bool) -> Self {
        let mic = match state.run() {
            None => Some(mic),
            Some(run) if run.phase == SessionPhase::Live => run.mic,
            _ => None,
        };
        Self {
            phase: state.phase(),
            mic,
            listening,
            attached,
        }
    }
    fn status(&self) -> Status {
        match self.phase {
            Phase::Blocked => Status::Blocked,
            Phase::Idle if self.listening => Status::Listening,
            Phase::Idle => Status::Ready,
            Phase::Connecting => Status::Connecting,
            Phase::Live => Status::Sharing,
            Phase::Stopping => Status::Stopping,
        }
    }
    fn primary_label(&self) -> &'static str {
        match self.phase {
            Phase::Blocked => tr("Retry Desktop Access"),
            Phase::Idle => tr("Connect"),
            Phase::Connecting => tr("Cancel Connection"),
            Phase::Live => tr("Stop Sharing"),
            Phase::Stopping => tr("Stopping…"),
        }
    }
    fn toggle_tip(&self) -> &'static str {
        match self.phase {
            Phase::Blocked => {
                tr("Retry desktop access and connect · Requires pointer and keyboard")
            }
            Phase::Idle => {
                tr("Connect (Ctrl+Shift+Space) · Shares your screen and enables control")
            }
            Phase::Connecting => tr("Cancel Connection · Force Stop (Esc Esc)"),
            Phase::Live => tr("Stop Sharing (Ctrl+Shift+Space) · Force Stop (Esc Esc)"),
            Phase::Stopping => tr("Stopping…"),
        }
    }
    fn mic_tip(&self) -> &'static str {
        match self.phase {
            Phase::Connecting => return tr("Connecting…"),
            Phase::Stopping => return tr("Stopping…"),
            _ => {}
        }
        match self.mic {
            None => tr("Microphone unavailable · Enable in Preferences and reconnect"),
            Some(true) => tr("Mute Microphone (Ctrl+M)"),
            Some(false) => tr("Unmute Microphone (Ctrl+M)"),
        }
    }
}

#[relm4::component(pub(super))]
impl SimpleComponent for Pill {
    type Init = Self;
    type Input = Self;
    type Output = Action;
    view! {
        gtk::Box {
            add_css_class: "pill-row",
            set_spacing: 5,
            gtk::Button {
                #[watch]
                set_icon_name: if model.phase == Phase::Blocked {
                    "view-refresh-symbolic"
                } else if model.phase == Phase::Idle {
                    "media-playback-start-symbolic"
                } else {
                    "media-playback-stop-symbolic"
                },
                #[watch]
                set_sensitive: model.phase != Phase::Stopping,
                #[watch]
                set_tooltip_text: Some(model.toggle_tip()),
                #[watch]
                update_property: &[gtk::accessible::Property::Label(model.primary_label())],
                #[watch]
                set_css_classes: &["circular", match model.phase {
                    Phase::Blocked => "flat",
                    Phase::Idle => "suggested-action",
                    _ => "destructive-action",
                }],
                connect_clicked[sender] => move |_| { let _ = sender.output(Action::Primary); },
            },
            #[local_ref]
            status -> gtk::Stack {
                set_hexpand: true,
                set_cursor_from_name: Some("grab"),
                #[watch]
                set_visible_child_name: model.status().page().0,
                #[watch]
                set_css_classes: if model.attached {&["accent"]} else {&[]},
                #[watch]
                set_tooltip_text: Some(if model.attached {tr("External client connected")} else {model.status().page().1}),
            },
            gtk::Button {
                set_css_classes: &["circular", "flat"],
                #[watch]
                set_icon_name: if model.mic == Some(true) {
                    "microphone-sensitivity-high-symbolic"
                } else {
                    "microphone-disabled-symbolic"
                },
                #[watch]
                set_tooltip_text: Some(model.mic_tip()),
                #[watch]
                update_property: &[gtk::accessible::Property::Label(match model.mic {
                    Some(true) => tr("Mute Microphone"),
                    Some(false) => tr("Unmute Microphone"),
                    None => tr("Microphone"),
                })],
                #[watch]
                set_sensitive: model.mic.is_some(),
                connect_clicked[sender] => move |_| { let _ = sender.output(Action::Mute); },
            },
            gtk::Button {
                set_css_classes: &["circular", "flat"],
                set_icon_name: "emblem-system-symbolic",
                set_tooltip_text: Some(tr("Preferences (Ctrl+,)")),
                update_property: &[gtk::accessible::Property::Label(tr("Preferences"))],
                connect_clicked[sender] => move |_| { let _ = sender.output(Action::Settings); },
            },
            gtk::Button {
                set_css_classes: &["circular", "flat"],
                set_icon_name: "window-close-symbolic",
                update_property: &[gtk::accessible::Property::Label(tr("Hide Controls"))],
                #[watch]
                set_tooltip_text: Some(if model.phase == Phase::Live {
                    tr("Hide Controls (Ctrl+W) · Sharing continues")
                } else {
                    tr("Hide Controls (Ctrl+W)")
                }),
                connect_clicked[sender] => move |_| { let _ = sender.output(Action::Dismiss); },
            }
        }
    }
    fn init(model: Self, root: Self::Root, sender: ComponentSender<Self>) -> ComponentParts<Self> {
        let status = crossfade();
        for phase in [
            Status::Blocked,
            Status::Ready,
            Status::Listening,
            Status::Connecting,
            Status::Sharing,
            Status::Stopping,
        ] {
            let (name, title) = phase.page();
            let label = gtk::Label::builder()
                .label(title)
                .can_target(false)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .max_width_chars(1)
                .css_classes(["heading"])
                .build();
            status.add_named(&label, Some(name));
        }
        let status = &status;
        let widgets = view_output!();
        ComponentParts { model, widgets }
    }
    fn update(&mut self, next: Self, _: ComponentSender<Self>) {
        *self = next;
    }
}

#[test]
fn live_status_is_independent_of_microphone_state() {
    for mic in [Some(true), Some(false), None] {
        let pill = Pill {
            phase: Phase::Live,
            mic,
            listening: false,
            attached: false,
        };
        assert!(matches!(pill.status(), Status::Sharing));
    }
}
