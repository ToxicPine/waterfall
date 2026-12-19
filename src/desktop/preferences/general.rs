use super::*;

impl Preferences {
    pub(super) fn general(&self, cfg: &ConfigFile) {
        let compositor = crate::backend::display::current_compositor();
        let page = self.page("general", tr("General"), "preferences-system-symbolic");
        let application = group(&page, tr("Application"), "");
        #[cfg(feature = "appimage")]
        application.add(&self.updates);
        action(&application, tr("Quit Waterfall"), "quit");

        use crate::options::BarTheme;
        let themes = [None, Some(BarTheme::Light), Some(BarTheme::Dark)];
        let appearance = group(&page, tr("Appearance"), "");
        self.choice(
            &appearance,
            tr("Style"),
            &[tr("System"), tr("Light"), tr("Dark")],
            themes
                .iter()
                .position(|theme| *theme == cfg.bar_theme)
                .unwrap_or(0),
            move |cfg, i| cfg.bar_theme = themes[i],
        );
        if compositor.is_wayland() {
            self.switch(
                &appearance,
                tr("Animate Ink Text"),
                self.opts.typewriter_enabled(),
                |c, v| c.typewriter = Some(v),
            )
            .set_subtitle(tr("Reveal replies in short phrases."));
        }
        let g = group(
            &page,
            tr("Sharing"),
            tr(
                "Skydive can see and control your desktop while connected. Changes take effect when you reconnect.",
            ),
        );
        self.switch(
            &g,
            tr("Connect on Launch"),
            cfg.auto_connect.unwrap_or(false),
            |c, v| c.auto_connect = Some(v),
        );
        self.switch(
            &g,
            tr("Overlay Ink"),
            cfg.overlay.unwrap_or(true),
            |c, v| c.overlay = Some(v),
        );
        if compositor.is_wayland() {
            self.field(
                &g,
                tr("Ink Text Scale (50–200%)"),
                &cfg.ink_text_scale.unwrap_or(100).to_string(),
                |c, s| {
                    c.ink_text_scale = Some(s.parse()?);
                    Ok(())
                },
            );
        }
        self.field(
            &g,
            tr("Monitor (focused, all, or output name)"),
            &cfg.monitors.clone().unwrap_or_default().to_string(),
            |c, s| {
                c.monitors = Some(s.parse()?);
                Ok(())
            },
        );
        self.field(
            &g,
            tr("Frames per Second (up to 30)"),
            &cfg.fps.unwrap_or(10.).to_string(),
            |c, s| {
                c.fps = Some(s.parse()?);
                Ok(())
            },
        );
        self.field(
            &g,
            tr("Timeout in Seconds (blank for none)"),
            &cfg.timeout.map(|v| v.to_string()).unwrap_or_default(),
            |c, s| {
                c.timeout = optional(s).map(|v| v.parse()).transpose()?;
                Ok(())
            },
        );
        if compositor.uses_portal() {
            let modes = [
                PortalInputMode::Auto,
                PortalInputMode::Eis,
                PortalInputMode::Dbus,
            ];
            self.choice(
                &g,
                tr("Portal Input"),
                &[tr("Automatic"), "EIS", "D-Bus"],
                modes
                    .iter()
                    .position(|m| *m == cfg.portal_input.unwrap_or_default())
                    .unwrap_or(0),
                move |c, i| c.portal_input = Some(modes[i]),
            );
        }
        let g = group(
            &page,
            tr("Command Editor"),
            tr("Available while sharing. Enter sends your prompt. Shift+Enter adds a new line."),
        );
        let corners = [
            CommandCorner::BottomRight,
            CommandCorner::BottomLeft,
            CommandCorner::TopRight,
            CommandCorner::TopLeft,
        ];
        self.choice(
            &g,
            tr("Editor Position"),
            &[
                tr("Bottom Right"),
                tr("Bottom Left"),
                tr("Top Right"),
                tr("Top Left"),
            ],
            corners
                .iter()
                .position(|v| *v == cfg.command_corner.unwrap_or_default())
                .unwrap_or(0),
            move |c, i| c.command_corner = Some(corners[i]),
        );
        self.choice(
            &g,
            tr("Global Command Shortcut"),
            &[
                "Super+Shift+K",
                "Super+Shift+Return",
                "Ctrl+Alt+K",
                tr("Disabled"),
            ],
            cfg.command_shortcut.unwrap_or_default() as usize,
            |c, i| c.command_shortcut = Some(crate::config::CommandShortcut::ALL[i]),
        );
        action(&g, tr("Open Command Editor"), "command");
        let sender = self.sender.clone();
        rows::navigation(&group(&page, "", ""), tr("Keyboard Shortcuts"), "")
            .connect_activated(move |_| sender.input(Settings::Shortcuts));
        let g = group(
            &page,
            tr("Live Ink"),
            tr("Available while sharing with Overlay Ink enabled."),
        );
        g.add(&self.ink);
        action(&g, tr("Clear Overlay"), "clear");
    }

    pub(super) fn shortcuts(&self) {
        let page = adw::PreferencesPage::new();
        self.subpage(tr("Keyboard Shortcuts"))
            .set_content(Some(&page));
        let g = group(
            &page,
            "",
            tr("Global shortcuts require the Waterfall GNOME Shell extension."),
        );
        for (title, local, global) in [
            (tr("Type a Command"), "Ctrl+L", ""),
            (tr("Connect or Stop"), "Ctrl+Shift+Space", "Super+Shift+G"),
            (tr("Mute or Unmute"), "Ctrl+M", "Super+Shift+M"),
            (tr("Preferences"), "Ctrl+,", "Super+Shift+Comma"),
            (tr("Show Controls"), "Ctrl+H", "Super+Shift+F"),
            (tr("Force Stop"), "Esc Esc", "Super+Shift+X"),
            (tr("Dismiss"), "Ctrl+W", ""),
            (tr("Quit"), "Ctrl+Q", ""),
        ] {
            let row = adw::ActionRow::builder().title(title).build();
            let label = gtk::Label::builder()
                .label(if global.is_empty() {
                    local.to_owned()
                } else {
                    tr("{local}  ·  Global {global}")
                        .replace("{local}", local)
                        .replace("{global}", global)
                })
                .css_classes(["dim-label"])
                .build();
            row.add_suffix(&label);
            g.add(&row);
        }
    }
}
