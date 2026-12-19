//! StatusNotifierItem is optional. All callbacks go through the same Relm4
//! queue as the controls, including Quit's session cleanup.
use super::*;
use ksni::{MenuItem, TrayMethods, menu::StandardItem};
use std::path::PathBuf;

struct Tray {
    input: relm4::Sender<Msg>,
    icon_dir: Option<PathBuf>,
    #[cfg(feature = "appimage")]
    update_input: relm4::Sender<updates::Input>,
    #[cfg(feature = "appimage")]
    update: Option<updates::Row>,
}

impl Tray {
    // A running GNOME Shell can still see only the previous installation's
    // color icon. Let AppIndicator look up the symbolic SVG in this build.
    fn icon_dir() -> Option<PathBuf> {
        #[cfg(feature = "appimage")]
        if let Some(image) = &crate::environment::get().appimage {
            return Some(image.root.clone());
        }

        let exe = std::env::current_exe().ok()?;
        let dir = exe
            .parent()?
            .parent()?
            .join("share/icons/hicolor/scalable/apps");
        dir.join(format!("{APP_ID}-symbolic.svg"))
            .is_file()
            .then_some(dir)
    }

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

    fn icon_theme_path(&self) -> String {
        self.icon_dir
            .as_deref()
            .and_then(|dir| dir.to_str())
            .unwrap_or_default()
            .to_owned()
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
        let mut items = vec![Self::action(tr("Show Controls"), Action::Show)];
        #[cfg(feature = "appimage")]
        if let Some(row) = &self.update {
            let choice = row.choice;
            items.push(
                StandardItem {
                    label: row.title.into(),
                    enabled: choice.is_some(),
                    activate: Box::new(move |tray: &mut Self| {
                        if let Some(choice) = choice {
                            let _ = tray.update_input.send(updates::Input::Activate(choice));
                        }
                    }),
                    ..Default::default()
                }
                .into(),
            );
        }
        items.push(MenuItem::Separator);
        items.push(Self::action(tr("Quit Waterfall"), Action::Quit));
        items
    }
}

impl Desktop {
    pub(super) fn start_tray(&self, sender: &ComponentSender<Self>) {
        #[cfg(feature = "appimage")]
        let mut rows = self.updates.model().rows.subscribe();
        let tray = Tray {
            icon_dir: Tray::icon_dir(),
            #[cfg(feature = "appimage")]
            update: rows.borrow_and_update().clone(),
            #[cfg(feature = "appimage")]
            update_input: self.updates.sender().clone(),
            input: sender.input_sender().clone(),
        };
        sender.command(move |_, shutdown| async move {
            // A watcher can appear later (e.g. when AppIndicator is enabled).
            let Ok(handle) = tray.assume_sni_available(true).spawn().await else {
                return;
            };
            #[cfg(not(feature = "appimage"))]
            shutdown.wait().await;
            #[cfg(feature = "appimage")]
            shutdown
                .register(async {
                    while rows.changed().await.is_ok() {
                        let update = rows.borrow_and_update().clone();
                        if handle.update(|tray| tray.update = update).await.is_none() {
                            break;
                        }
                    }
                })
                .drop_on_shutdown()
                .await;
            handle.shutdown().await;
        });
    }
}
