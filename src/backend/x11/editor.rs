//! X11 lets a client position its own toplevel. GTK sizes the text view, then
//! each new surface layout is aligned to the work area chosen at presentation.
use crate::config::CommandCorner;
use anyhow::{Context, Result};
use gdk4_x11::{X11Monitor, X11Surface};
use gtk::{gdk, glib, prelude::*};
use std::cell::Cell;
use x11rb::{
    connection::Connection,
    protocol::xproto::{ConfigureWindowAux, ConnectionExt},
};

pub(crate) struct Anchor {
    surface: X11Surface,
    handler: Option<glib::SignalHandlerId>,
}

impl Drop for Anchor {
    fn drop(&mut self) {
        if let Some(id) = self.handler.take() {
            self.surface.disconnect(id);
        }
    }
}

impl Anchor {
    pub fn attach(surface: gdk::Surface, corner: CommandCorner) -> Result<Option<Self>> {
        let Ok(surface) = surface.downcast::<X11Surface>() else {
            // Mutter places Wayland toplevels through the Shell extension.
            return Ok(None);
        };
        let display = surface.display();
        let (conn, screen) = super::connect()?;
        let root = conn.setup().roots[screen].root;
        let pointer = conn.query_pointer(root)?.reply()?;
        let scale = surface.scale_factor();
        let x = i32::from(pointer.root_x) / scale;
        let y = i32::from(pointer.root_y) / scale;
        let monitor = display
            .monitors()
            .iter::<gdk::Monitor>()
            .flatten()
            .find(|m| m.geometry().contains_point(x, y))
            .or_else(|| display.monitor_at_surface(&surface))
            .and_downcast::<X11Monitor>()
            .context("No X11 monitor for the command editor")?;
        let area = monitor.workarea();
        let id = u32::try_from(surface.xid())?;
        let last = Cell::new(None);
        let place = move |width: i32, height: i32| -> Result<()> {
            use CommandCorner::*;
            let dx = match corner {
                BottomLeft | TopLeft => 16,
                _ => (area.width() - width - 16).max(0),
            };
            let dy = match corner {
                TopLeft | TopRight => 16,
                _ => (area.height() - height - 16).max(0),
            };
            let origin = ((area.x() + dx) * scale, (area.y() + dy) * scale);
            if last.get() != Some(origin) {
                let request = ConfigureWindowAux::new().x(origin.0).y(origin.1);
                conn.configure_window(id, &request)?.check()?;
                last.set(Some(origin));
            }
            Ok(())
        };
        display.flush();
        place(surface.width(), surface.height())?;
        let handler = surface.connect_layout(move |_, width, height| {
            if let Err(error) = place(width, height) {
                tracing::warn!(io_kind = ?crate::failure::io_kind(&error), causes = error.chain().count(), "Could not reposition the command editor");
            }
        });
        Ok(Some(Self {
            surface,
            handler: Some(handler),
        }))
    }
}
