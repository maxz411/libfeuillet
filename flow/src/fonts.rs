//! The fonts a layout can use: the document's embedded faces, then the
//! host's, then the system's.

use std::borrow::Cow;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};

use feuillet_page::peniko::{Blob, FontData};

use parley::fontique::{Collection, CollectionOptions, FontInfoOverride, Script, SourceCache};
use parley::{
    FontContext, FontFamily, FontFamilyName, FontStyle, FontWeight, GenericFamily, LayoutContext,
    StyleProperty,
};

use crate::FontFace;
use crate::tree::{self, Family, Generic};

/// A font context set up for one document, cloned for each thread.
#[derive(Clone)]
pub(crate) struct Fonts {
    pub context: FontContext,
    /// The host's families, then symbol families, the book's own and last
    /// the placeholder, appended to every family list so a browser host
    /// with no system fonts still finds glyphs.
    pub fallbacks: Vec<Arc<str>>,
    /// Set when a layout met text it had no face for. Shared by clones.
    pub faceless: Arc<AtomicBool>,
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

/// Scripts whose fallback families are looked up once, for every document.
/// Fontique keeps no answer for these in a paragraph with a language, so it
/// would ask the system again, one thread at a time, for every paragraph; an
/// answer found without a language serves those too.
const SCRIPTS: [&[u8; 4]; 9] = [
    b"Latn", b"Grek", b"Cyrl", b"Zyyy", b"Zinh", b"Hira", b"Kana", b"Hang", b"Thai",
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
                let mut base = Collection::new(CollectionOptions {
                    shared: false,
                    system_fonts: cfg!(feature = "system-fonts"),
                });
                for script in SCRIPTS {
                    drop(base.fallback_families(Script::from_bytes(*script)));
                }
                base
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
        collection.register_fonts(
            placeholder_blob(),
            Some(FontInfoOverride {
                family_name: Some(PLACEHOLDER),
                ..FontInfoOverride::default()
            }),
        );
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
        // Then the book's own families, and last the placeholder, so that
        // there is always a face. Parley gives text no family covers to the
        // first family that has a face, so the placeholder shapes text only
        // when nothing before it has one: no system or host font and no
        // embedded one.
        for face in embedded {
            if !fallbacks.contains(&face.family) {
                fallbacks.push(face.family.clone());
            }
        }
        fallbacks.push(Arc::from(PLACEHOLDER));
        if !host_ids.is_empty() {
            for generic in GENERICS {
                let system: Vec<_> = collection.generic_families(generic).collect();
                let families = host_ids
                    .iter()
                    .copied()
                    .chain(system.into_iter().filter(|id| !host_ids.contains(id)));
                collection.set_generic_families(generic, families);
            }
        }
        Self {
            context: FontContext {
                collection,
                source_cache: SourceCache::default(),
            },
            fallbacks,
            faceless: Arc::default(),
        }
    }
}

/// The system's faces for `text`, one for each part of it no earlier one has.
pub fn faces(text: &str) -> Vec<FontData> {
    let mut fonts = Fonts::new(&[], &[]);
    let mut layouts = LayoutContext::<u32>::new();
    let sans = [Family::Generic(Generic::SansSerif)];
    let mut builder = layouts.ranged_builder(&mut fonts.context, text, 1., false);
    builder.push_default(StyleProperty::FontFamily(families(&fonts.fallbacks, &sans)));
    let mut layout = builder.build(text);
    layout.break_all_lines(None);
    let mut found = Vec::<FontData>::new();
    for run in layout.lines().flat_map(|line| line.runs()) {
        let font = run.font();
        if !is_placeholder(font) && !found.contains(font) {
            found.push(font.clone());
        }
    }
    found
}

const PLACEHOLDER: &str = "feuillet placeholder";

/// The last face of every family list: parley lays out a paragraph, its
/// inline pictures included, only with some face.
fn placeholder_blob() -> Blob<u8> {
    static BLOB: OnceLock<Blob<u8>> = OnceLock::new();
    BLOB.get_or_init(|| Blob::new(Arc::new(placeholder())))
        .clone()
}

/// Whether a run was shaped in the placeholder: there was no real face.
pub(crate) fn is_placeholder(font: &FontData) -> bool {
    font.data.id() == placeholder_blob().id()
}

/// A TrueType font of one empty glyph, mapping no characters.
fn placeholder() -> Vec<u8> {
    let mut head = Vec::new();
    head.extend(0x0001_0000u32.to_be_bytes()); // version
    head.extend(0x0001_0000u32.to_be_bytes()); // revision
    head.extend(0u32.to_be_bytes()); // checksum adjustment
    head.extend(0x5F0F_3CF5u32.to_be_bytes()); // magic
    head.extend(0u16.to_be_bytes()); // flags
    head.extend(1000u16.to_be_bytes()); // units per em
    head.extend([0; 16]); // created, modified
    head.extend([0; 8]); // bounds
    head.extend([0, 0, 0, 8, 0, 2]); // mac style, lowest ppem, direction
    head.extend([0; 4]); // short loca, glyph data format
    let mut maxp = Vec::new();
    maxp.extend(0x0001_0000u32.to_be_bytes());
    maxp.extend(1u16.to_be_bytes()); // glyphs
    maxp.extend([0; 26]);
    let mut hhea = Vec::new();
    hhea.extend(0x0001_0000u32.to_be_bytes());
    for v in [800i16, -200, 0, 600, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0] {
        hhea.extend(v.to_be_bytes()); // ascent, descent, gap, widest, ...
    }
    hhea.extend(1u16.to_be_bytes()); // horizontal metrics
    let hmtx = [600i16.to_be_bytes(), 0i16.to_be_bytes()].concat();
    let loca = [0u8; 4].to_vec();
    // A Windows Unicode format 4 subtable with only its closing segment.
    let mut cmap = Vec::new();
    for v in [0u16, 1, 3, 1, 0, 12] {
        cmap.extend(v.to_be_bytes()); // version, tables, platform, encoding, offset
    }
    for v in [4u16, 24, 0, 2, 2, 0, 0, 0xFFFF, 0, 0xFFFF, 1, 0] {
        cmap.extend(v.to_be_bytes());
    }
    // An empty naming table: the family's name is given on registering.
    let name = [0u16, 0, 6].map(u16::to_be_bytes).concat();
    let tables: [(&[u8; 4], Vec<u8>); 8] = [
        (b"cmap", cmap),
        (b"glyf", Vec::new()),
        (b"head", head),
        (b"hhea", hhea),
        (b"hmtx", hmtx),
        (b"loca", loca),
        (b"maxp", maxp),
        (b"name", name),
    ];
    let mut font = Vec::new();
    font.extend(0x0001_0000u32.to_be_bytes());
    font.extend((tables.len() as u16).to_be_bytes());
    font.extend([0; 6]);
    let mut offset = 12 + 16 * tables.len();
    let mut body = Vec::new();
    for (tag, data) in &tables {
        font.extend(*tag);
        font.extend(0u32.to_be_bytes());
        font.extend((offset as u32).to_be_bytes());
        font.extend((data.len() as u32).to_be_bytes());
        body.extend(data);
        body.resize(body.len().next_multiple_of(4), 0);
        offset = 12 + 16 * tables.len() + body.len();
    }
    font.extend(body);
    font
}

/// A style's family list for parley: its own families, serif when it names
/// no generic (so a missing named family falls to the reader's serif, not to
/// another of the book's faces), then the fallbacks.
pub(crate) fn families(fallbacks: &[Arc<str>], families: &[Family]) -> FontFamily<'static> {
    let mut list: Vec<FontFamilyName<'static>> = families
        .iter()
        .map(|family| match family {
            Family::Named(name) => FontFamilyName::Named(Cow::Owned(name.to_string())),
            Family::Generic(generic) => FontFamilyName::Generic(generic_family(*generic)),
        })
        .collect();
    if !families
        .iter()
        .any(|family| matches!(family, Family::Generic(_)))
    {
        list.push(FontFamilyName::Generic(GenericFamily::Serif));
    }
    for name in fallbacks {
        list.push(FontFamilyName::Named(Cow::Owned(name.to_string())));
    }
    FontFamily::List(Cow::Owned(list))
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
