//! The fonts a layout can use: the document's embedded faces, then the
//! host's, then the system's.

use std::borrow::Cow;
use std::sync::{Arc, OnceLock};

use feuillet_page::peniko::FontData;

use parley::fontique::{Collection, CollectionOptions, FontInfoOverride, SourceCache};
use parley::{FontContext, FontFamily, FontFamilyName, FontStyle, FontWeight, GenericFamily};

use crate::FontFace;
use crate::tree::{self, Family, Generic};

/// A font context set up for one document, cloned for each thread.
#[derive(Clone)]
pub(crate) struct Fonts {
    pub context: FontContext,
    /// The host's families, appended to every family list so a browser host
    /// with no system fonts still finds glyphs.
    pub fallbacks: Vec<Arc<str>>,
}

/// System families with wide symbol coverage, on macOS, Windows and Linux.
const SYMBOL_FAMILIES: [&str; 6] = [
    "Apple Symbols",
    "Arial Unicode MS",
    "Segoe UI Symbol",
    "Noto Sans Symbols",
    "Noto Sans Symbols 2",
    "DejaVu Sans",
];

const GENERICS: [GenericFamily; 9] = [
    GenericFamily::Serif,
    GenericFamily::SansSerif,
    GenericFamily::Monospace,
    GenericFamily::Cursive,
    GenericFamily::Fantasy,
    GenericFamily::SystemUi,
    GenericFamily::Math,
    GenericFamily::Emoji,
    GenericFamily::UiSansSerif,
];

impl Fonts {
    pub fn new(embedded: &[FontFace], host: &[FontData]) -> Self {
        // Finding the system's fonts takes tens of milliseconds, so it is
        // done once; clones share it and keep their own registrations.
        static BASE: OnceLock<Collection> = OnceLock::new();
        let mut collection = BASE
            .get_or_init(|| {
                Collection::new(CollectionOptions {
                    shared: false,
                    system_fonts: cfg!(feature = "system-fonts"),
                })
            })
            .clone();
        for face in embedded {
            collection.register_fonts(
                face.data.data.clone(),
                Some(FontInfoOverride {
                    family_name: Some(&face.family),
                    weight: face.weight.map(|weight| FontWeight::new(f32::from(weight))),
                    style: face.italic.map(|italic| {
                        if italic {
                            FontStyle::Italic
                        } else {
                            FontStyle::Normal
                        }
                    }),
                    ..FontInfoOverride::default()
                }),
            );
        }
        let mut host_ids = Vec::new();
        for font in host {
            for (id, _) in collection.register_fonts(font.data.clone(), None) {
                if !host_ids.contains(&id) {
                    host_ids.push(id);
                }
            }
        }
        let mut fallbacks: Vec<Arc<str>> = host_ids
            .iter()
            .filter_map(|&id| collection.family_name(id).map(Arc::from))
            .collect();
        // Fontique falls back by script, which misses symbols set among
        // Latin text (arrows, checks, math): name system families that
        // cover them, last.
        for name in SYMBOL_FAMILIES {
            if let Some(id) = collection.family_id(name)
                && let Some(name) = collection.family_name(id)
            {
                fallbacks.push(Arc::from(name));
            }
        }
        if !host_ids.is_empty() {
            for generic in GENERICS {
                let system: Vec<_> = collection.generic_families(generic).collect();
                let families: Vec<_> = host_ids
                    .iter()
                    .copied()
                    .chain(system.into_iter().filter(|id| !host_ids.contains(id)))
                    .collect();
                collection.set_generic_families(generic, families.into_iter());
            }
        }
        Self {
            context: FontContext {
                collection,
                source_cache: SourceCache::default(),
            },
            fallbacks,
        }
    }
}

/// A style's family list for parley, with the host's families after it.
pub(crate) fn families(fallbacks: &[Arc<str>], families: &[Family]) -> FontFamily<'static> {
    {
        let mut list: Vec<FontFamilyName<'static>> = families
            .iter()
            .map(|family| match family {
                Family::Named(name) => FontFamilyName::Named(Cow::Owned(name.to_string())),
                Family::Generic(generic) => FontFamilyName::Generic(generic_family(*generic)),
            })
            .collect();
        for name in fallbacks {
            list.push(FontFamilyName::Named(Cow::Owned(name.to_string())));
        }
        if list.is_empty() {
            list.push(FontFamilyName::Generic(GenericFamily::Serif));
        }
        FontFamily::List(Cow::Owned(list))
    }
}

fn generic_family(generic: Generic) -> GenericFamily {
    match generic {
        Generic::Serif => GenericFamily::Serif,
        Generic::SansSerif => GenericFamily::SansSerif,
        Generic::Monospace => GenericFamily::Monospace,
        Generic::Cursive => GenericFamily::Cursive,
        Generic::Fantasy => GenericFamily::Fantasy,
        Generic::SystemUi => GenericFamily::SystemUi,
        Generic::Math => GenericFamily::Math,
    }
}

pub(crate) fn font_style(style: tree::FontStyle) -> FontStyle {
    match style {
        tree::FontStyle::Normal => FontStyle::Normal,
        tree::FontStyle::Italic => FontStyle::Italic,
        tree::FontStyle::Oblique => FontStyle::Oblique(None),
    }
}
