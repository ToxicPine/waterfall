//! Focused command editor with bounded, wrapping content.
use super::*;
use crate::backend::x11::editor::Anchor;

pub(super) struct Composer {
    anchor: Option<Anchor>,
}
pub(super) enum Edit {
    Show(CommandCorner),
    Hide,
    Reset,
    Restore(String),
}

private_messages!(Edit);

impl Component for Composer {
    type CommandOutput = ();
    type Init = ();
    type Input = Edit;
    type Output = Result<Submission>;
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
        let buffer = field.buffer();
        keys.connect_key_pressed(move |_, key, _, mods| {
            if !submits(key, mods) {
                return glib::Propagation::Proceed;
            }
            let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), false);
            if !text.trim().is_empty() {
                let _ = sender.output(Submission::text(&text));
            }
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
            model: Self { anchor: None },
            widgets: field,
        }
    }
    fn update_with_view(
        &mut self,
        field: &mut Self::Widgets,
        msg: Edit,
        _: ComponentSender<Self>,
        window: &Self::Root,
    ) {
        match msg {
            Edit::Show(corner) => {
                window.present();
                field.grab_focus();
                self.anchor = window.surface().and_then(|surface| {
                    Anchor::attach(surface, corner).unwrap_or_else(|error| {
                        tracing::warn!(io_kind = ?crate::failure::io_kind(&error), causes = error.chain().count(), "Using window manager placement for the editor");
                        None
                    })
                });
            }
            Edit::Hide | Edit::Reset => {
                self.anchor = None;
                window.set_visible(false);
                if matches!(msg, Edit::Reset) {
                    field.buffer().set_text("");
                }
            }
            Edit::Restore(text) => {
                if field.buffer().char_count() == 0 {
                    field.buffer().set_text(&text);
                }
            }
        }
    }
}
