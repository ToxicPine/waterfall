//! GLib expands regional variants and respects the desktop's language order.
use gettext::Catalog;
use std::sync::LazyLock;

const CATALOGS: &[(&str, &[u8])] = include!(concat!(env!("OUT_DIR"), "/catalogs.rs"));

fn select<'a>(languages: impl IntoIterator<Item = &'a str>) -> Catalog {
    for language in languages {
        if matches!(language, "C" | "en") {
            break;
        }
        if let Some((_, bytes)) = CATALOGS.iter().find(|(id, _)| *id == language) {
            match Catalog::parse(*bytes) {
                Ok(catalog) => return catalog,
                Err(error) => tracing::error!(language, ?error, "cannot load translation"),
            }
        }
    }
    Catalog::empty()
}

static CATALOG: LazyLock<Catalog> =
    LazyLock::new(|| select(gtk::glib::language_names().iter().map(|s| s.as_str())));

pub(super) fn initialize() {
    LazyLock::force(&CATALOG);
}

pub(super) fn tr(message: &'static str) -> &'static str {
    CATALOG.gettext(message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_order_and_missing_messages_fall_back_to_the_source() {
        let de = select(["de_AT", "de", "C"]);
        assert_eq!(de.gettext("Ready"), "Bereit");
        assert_eq!(de.gettext("Missing"), "Missing");
        assert_eq!(select(["en", "de"]).gettext("Ready"), "Ready");
        assert_eq!(select(["C", "de"]).gettext("Ready"), "Ready");
    }
}
