//! Focused command editor with bounded, wrapping content.
use super::*;
use crate::backend::x11::editor::Anchor;

pub(super) struct Composer {
    anchor: Option<Anchor>,
    session: Option<u64>,
    unsent: Option<(String, String)>,
}
pub(super) enum Edit {
    Show(u64, CommandCorner),
    Submit,
    Sent(u64),
    Ended(u64),
    Copy(String),
    CopyMissed(String),
    Hide,
    Reset,
}

private_messages!(Edit);

impl Component for Composer {
    type CommandOutput = ();
    type Init = ();
    type Input = Edit;
    type Output = (u64, Result<Submission>);
    type Root = gtk::ApplicationWindow;
    type Widgets = gtk::TextView;
    fn init_root() -> Self::Root {
        window(tr("Waterfall Command"))
    }
    fn init(_: (), window: Self::Root, sender: ComponentSender<Self>) -> ComponentParts<Self> {
        let field = text_view();
        field.set_size_request(380, -1);
        field.update_property(&[gtk::accessible::Property::Label(tr("Command for Skydive"))]);
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.connect_key_pressed(move |_, key, _, mods| {
            if !submits(key, mods) {
                return glib::Propagation::Proceed;
            }
            sender.input(Edit::Submit);
            glib::Propagation::Stop
        });
        field.add_controller(keys);
        window.add_css_class("command");
        let viewport = scroll(&field, 40);
        viewport.set_vscrollbar_policy(gtk::PolicyType::External);
        // A TextView has no natural height inside a scroller. Measure the wrapped
        // draft with the same GTK font, growing until scrolling becomes necessary.
        let weak = field.downgrade();
        let scroller = viewport.downgrade();
        field.buffer().connect_changed(move |buffer| {
            let (Some(field), Some(view)) = (weak.upgrade(), scroller.upgrade()) else {
                return;
            };
            let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), false);
            let layout = field.create_pango_layout(Some(&text));
            layout.set_width(
                (field.width().max(380) - field.left_margin() - field.right_margin())
                    * gtk::pango::SCALE,
            );
            layout.set_wrap(gtk::pango::WrapMode::WordChar);
            let height = layout.pixel_size().1 + field.top_margin() + field.bottom_margin();
            view.set_min_content_height(height.clamp(40, 240));
            view.set_vscrollbar_policy(if height > 240 {
                gtk::PolicyType::Automatic
            } else {
                gtk::PolicyType::External
            });
        });
        window.set_child(Some(&viewport));
        ComponentParts {
            model: Self {
                anchor: None,
                session: None,
                unsent: None,
            },
            widgets: field,
        }
    }
    fn update_with_view(
        &mut self,
        field: &mut Self::Widgets,
        msg: Edit,
        sender: ComponentSender<Self>,
        window: &Self::Root,
    ) {
        match msg {
            Edit::Show(id, corner) => {
                self.session = Some(id);
                window.present();
                field.grab_focus();
                self.anchor = window.surface().and_then(|surface| {
                    Anchor::attach(surface, corner).unwrap_or_else(|error| {
                        tracing::warn!(io_kind = ?crate::failure::io_kind(&error), causes = error.chain().count(), "Using window manager placement for the editor");
                        None
                    })
                });
            }
            Edit::Submit => {
                if let Some(id) = self.session {
                    let text = contents(field);
                    if !text.trim().is_empty() {
                        let _ = sender.output((id, Submission::text(&text)));
                    }
                }
            }
            Edit::CopyMissed(id) => {
                if self.unsent.as_ref().is_some_and(|(key, _)| *key == id) {
                    notifications::unsent_prompt(&id);
                }
            }
            Edit::Copy(id) => {
                if let Some((_, text)) = self.unsent.take_if(|(key, _)| *key == id) {
                    field.clipboard().set_text(&text);
                    relm4::main_application().withdraw_notification("unsent");
                }
            }
            Edit::Sent(id) | Edit::Ended(id) if self.session != Some(id) => {}
            Edit::Hide | Edit::Reset | Edit::Sent(_) | Edit::Ended(_) => {
                self.anchor = None;
                window.set_visible(false);
                if matches!(msg, Edit::Hide) {
                    return;
                }
                if matches!(msg, Edit::Reset) {
                    self.unsent = None;
                    relm4::main_application().withdraw_notification("unsent");
                } else if matches!(msg, Edit::Ended(_)) {
                    let text = contents(field);
                    if !text.trim().is_empty() {
                        let key = uuid::Uuid::new_v4().to_string();
                        notifications::unsent_prompt(&key);
                        self.unsent = Some((key, text));
                    }
                }
                self.session = None;
                field.buffer().set_text("");
            }
        }
    }
}
