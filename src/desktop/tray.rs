//! StatusNotifierItem is optional. All callbacks go through the same Relm4
//! queue as the controls, including Quit's session cleanup.
use super::*;
use ksni::{MenuItem, TrayMethods, menu::StandardItem};

struct Tray {
    input: relm4::Sender<Msg>,
}

impl Tray {
    fn action(label: &'static str, action: Action) -> MenuItem<Self> {
        StandardItem {
            label: label.into(),
            activate: Box::new(move |tray: &mut Self| {
                let _ = tray.input.send(Msg::Action(action));
            }),
            ..Default::default()
        }
        .into()
    }
}

impl ksni::Tray for Tray {
    fn id(&self) -> String {
        APP_ID.into()
    }
    fn title(&self) -> String {
        "Waterfall".into()
    }
    fn icon_name(&self) -> String {
        format!("{APP_ID}-symbolic")
    }

    // Pixel-only hosts cannot recolor an SVG. Use the logo’s alpha mask.
    fn icon_pixmap(&self) -> Vec<ksni::Icon> {
        static ICON: std::sync::LazyLock<ksni::Icon> = std::sync::LazyLock::new(|| {
            let image = image::load_from_memory(include_bytes!(
                "../../packaging/share/icons/hicolor/256x256/apps/io.github.ToxicPine.Waterfall.png"
            ))
            .expect("bundled Waterfall icon");
            let mut data = image.thumbnail(48, 48).into_rgba8().into_raw();
            for pixel in data.as_chunks_mut::<4>().0 {
                *pixel = [pixel[3], 255, 255, 255]; // network-order ARGB
            }
            ksni::Icon {
                width: 48,
                height: 48,
                data,
            }
        });
        vec![ICON.clone()]
    }

    fn activate(&mut self, _: i32, _: i32) {
        let _ = self.input.send(Msg::Action(Action::Show));
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        vec![
            Self::action(tr("Show Controls"), Action::Show),
            MenuItem::Separator,
            Self::action(tr("Quit Waterfall"), Action::Quit),
        ]
    }
}

impl Desktop {
    pub(super) fn start_tray(&self, sender: &ComponentSender<Self>) {
        let tray = Tray {
            input: sender.input_sender().clone(),
        };
        sender.command(move |_, shutdown| async move {
            // A watcher can appear later (e.g. when AppIndicator is enabled).
            let Ok(handle) = tray.assume_sni_available(true).spawn().await else {
                return;
            };
            shutdown.wait().await;
            handle.shutdown().await;
        });
    }
}
