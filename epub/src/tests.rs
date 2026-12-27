//! Books built here, small enough to read whole.

use std::io::Write;
use std::sync::Arc;

use feuillet_flow::Content;
use feuillet_flow::tree::{
    Body, Break, Display, Element, Family, FontStyle, Generic, Length, LineHeight, Marker, Node,
    Target, TextAlign, VerticalAlign, WhiteSpace,
};
use feuillet_page::OpenError;

use crate::fonts::{self, Obfuscation};
use crate::{Epub, css};

const CONTAINER: &str = r#"<?xml version="1.0"?>
<container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container">
  <rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles>
</container>"#;

fn zip(files: &[(&str, &[u8])]) -> Arc<[u8]> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    writer.start_file("mimetype", options).unwrap();
    writer.write_all(b"application/epub+zip").unwrap();
    for (name, data) in files {
        writer.start_file(*name, options).unwrap();
        writer.write_all(data).unwrap();
    }
    writer.finish().unwrap().into_inner().into()
}

/// An EPUB 3 package around `manifest` items and `spine` itemrefs.
fn opf(metadata: &str, manifest: &str, spine: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<package xmlns="http://www.idpf.org/2007/opf" version="3.0" unique-identifier="uid">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/">
    <dc:identifier id="uid">urn:uuid:12345678-9abc-def0-1234-56789abcdef0</dc:identifier>
    <dc:title>A Small Book</dc:title>
    <dc:language>en</dc:language>
    {metadata}
  </metadata>
  <manifest>{manifest}</manifest>
  <spine>{spine}</spine>
</package>"#
    )
}

fn xhtml(head: &str, body: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<html xmlns="http://www.w3.org/1999/xhtml" xmlns:epub="http://www.idpf.org/2007/ops"><head><title>t</title>{head}</head><body>{body}</body></html>"#
    )
}

/// A one-chapter book with this stylesheet and body.
fn chapter(css: &str, body: &str) -> Epub {
    let opf = opf(
        "",
        r#"<item id="c1" href="text/c1.xhtml" media-type="application/xhtml+xml"/>
           <item id="css" href="style.css" media-type="text/css"/>
           <item id="img" href="images/a.png" media-type="image/png"/>
           <item id="c2" href="text/c2.xhtml" media-type="application/xhtml+xml"/>"#,
        r#"<itemref idref="c1"/><itemref idref="c2"/>"#,
    );
    let c1 = xhtml(r#"<link rel="stylesheet" href="../style.css"/>"#, body);
    let c2 = xhtml("", r#"<p id="end">End</p>"#);
    Epub::open(zip(&[
        ("META-INF/container.xml", CONTAINER.as_bytes()),
        ("OEBPS/content.opf", opf.as_bytes()),
        ("OEBPS/text/c1.xhtml", c1.as_bytes()),
        ("OEBPS/text/c2.xhtml", c2.as_bytes()),
        ("OEBPS/style.css", css.as_bytes()),
        ("OEBPS/images/a.png", PNG),
    ]))
    .unwrap()
}

/// A 1×1 PNG's first bytes: enough for its size.
const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x02\0\0\0\x03\x08\x06\0\0\0";

/// Every element in document order.
fn elements(nodes: &[Node]) -> Vec<&Element> {
    let mut out = Vec::new();
    for node in nodes {
        if let Node::Element(e) = node {
            out.push(e);
            if let Body::Children(children) = &e.body {
                out.extend(elements(children));
            }
        }
    }
    out
}

/// The element with this id.
fn by_id<'a>(nodes: &'a [Node], id: &str) -> &'a Element {
    elements(nodes)
        .into_iter()
        .find(|e| e.id.as_deref() == Some(id))
        .unwrap_or_else(|| panic!("no #{id}"))
}

fn children(e: &Element) -> &[Node] {
    match &e.body {
        Body::Children(c) => c,
        _ => &[],
    }
}

fn text(nodes: &[Node]) -> String {
    let mut out = String::new();
    for node in nodes {
        match node {
            Node::Text(t) => out.push_str(&t.text),
            Node::Element(e) => out.push_str(&text(children(e))),
            Node::Break => out.push('\n'),
        }
    }
    out
}

#[test]
fn opens_spine_metadata_and_navigation() {
    let opf = opf(
        "",
        r#"<item id="nav" href="nav.xhtml" media-type="application/xhtml+xml" properties="nav"/>
           <item id="c1" href="c1.xhtml" media-type="application/xhtml+xml"/>
           <item id="notes" href="notes.xhtml" media-type="application/xhtml+xml"/>
           <item id="c2" href="c%202.xhtml" media-type="application/xhtml+xml"/>
           <item id="gone" href="missing.xhtml" media-type="application/xhtml+xml"/>
           <item id="pdf" href="a.pdf" media-type="application/pdf"/>"#,
        r#"<itemref idref="c1"/><itemref idref="notes" linear="no"/><itemref idref="gone"/>
           <itemref idref="pdf"/><itemref idref="c2"/>"#,
    );
    let nav = xhtml(
        "",
        r##"<nav epub:type="toc"><ol>
              <li><a href="c1.xhtml">One</a><ol><li><a href="c1.xhtml#s2">  Part
              two </a></li></ol></li>
              <li><span>Group</span><ol><li><a href="c%202.xhtml">Two</a></li></ol></li>
              <li><a href="notes.xhtml#n1">Notes</a></li>
              <li><a href="https://example.com/">Web</a></li>
            </ol></nav>
            <nav epub:type="landmarks"><ol><li><a href="c1.xhtml">Start</a></li></ol></nav>"##,
    );
    let c1 = xhtml("", "<p>One</p>");
    let book = Epub::open(zip(&[
        ("META-INF/container.xml", CONTAINER.as_bytes()),
        ("OEBPS/content.opf", opf.as_bytes()),
        ("OEBPS/nav.xhtml", nav.as_bytes()),
        ("OEBPS/c1.xhtml", c1.as_bytes()),
        ("OEBPS/notes.xhtml", c1.as_bytes()),
        ("OEBPS/c 2.xhtml", c1.as_bytes()),
        ("OEBPS/a.pdf", b"%PDF-1.4"),
    ]))
    .unwrap();
    assert_eq!(book.title(), Some("A Small Book"));
    // Linear items in order, then the non-linear one; missing and non-XHTML
    // items skipped.
    assert_eq!(book.section_count(), 3);
    let paths: Vec<&str> = book.book.sections.iter().map(|s| s.path.as_str()).collect();
    assert_eq!(
        paths,
        ["OEBPS/c1.xhtml", "OEBPS/c 2.xhtml", "OEBPS/notes.xhtml"]
    );
    let internal = |section, id: Option<&str>| {
        Some(Target::Internal {
            section,
            id: id.map(Into::into),
        })
    };
    let contents = book.contents();
    assert_eq!(contents.len(), 4);
    assert_eq!(contents[0].title, "One");
    assert_eq!(contents[0].target, internal(0, None));
    assert_eq!(contents[0].children[0].title, "Part two");
    assert_eq!(contents[0].children[0].target, internal(0, Some("s2")));
    assert_eq!(contents[1].title, "Group");
    assert_eq!(contents[1].target, None);
    assert_eq!(contents[1].children[0].target, internal(1, None));
    assert_eq!(contents[2].target, internal(2, Some("n1")));
    assert_eq!(contents[3].title, "Web");
    assert_eq!(contents[3].target, None);
}

#[test]
fn falls_back_to_the_ncx() {
    let opf = r#"<?xml version="1.0"?>
<package xmlns="http://www.idpf.org/2007/opf" version="2.0" unique-identifier="uid">
  <metadata xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:identifier id="uid">x</dc:identifier><dc:title>Old</dc:title></metadata>
  <manifest><item id="ncx" href="toc.ncx" media-type="application/x-dtbncx+xml"/>
    <item id="c1" href="c1.html" media-type="application/xhtml+xml"/></manifest>
  <spine toc="ncx"><itemref idref="c1"/></spine>
</package>"#;
    let ncx = r#"<?xml version="1.0"?>
<ncx xmlns="http://www.daisy.org/z3986/2005/ncx/" version="2005-1"><head/><docTitle><text>Old</text></docTitle>
<navMap><navPoint id="p1" playOrder="1"><navLabel><text>Chapter</text></navLabel><content src="c1.html#top"/></navPoint></navMap></ncx>"#;
    let book = Epub::open(zip(&[
        ("META-INF/container.xml", CONTAINER.as_bytes()),
        ("OEBPS/content.opf", opf.as_bytes()),
        ("OEBPS/toc.ncx", ncx.as_bytes()),
        ("OEBPS/c1.html", b"<html><body><p id=top>Hi</body></html>"),
    ]))
    .unwrap();
    let contents = book.contents();
    assert_eq!(contents.len(), 1);
    assert_eq!(contents[0].title, "Chapter");
    assert_eq!(
        contents[0].target,
        Some(Target::Internal {
            section: 0,
            id: Some("top".into())
        })
    );
    assert_eq!(text(&book.section(0).nodes), "Hi");
}

#[test]
fn rejects_what_is_not_a_book() {
    assert!(matches!(
        Epub::open(Arc::from(&b"PK\x03\x04 not really"[..])),
        Err(OpenError::Damaged(_))
    ));
    let no_package = zip(&[("META-INF/container.xml", CONTAINER.as_bytes())]);
    assert!(matches!(Epub::open(no_package), Err(OpenError::Damaged(_))));
}

fn minimal(extra: &[(&str, &[u8])]) -> Result<Epub, OpenError> {
    let opf = opf(
        "",
        r#"<item id="c1" href="c1.xhtml" media-type="application/xhtml+xml"/>
           <item id="f" href="f.otf" media-type="font/otf"/>"#,
        r#"<itemref idref="c1"/>"#,
    );
    let c1 = xhtml("", "<p>Hi</p>");
    let mut files: Vec<(&str, &[u8])> = vec![
        ("META-INF/container.xml", CONTAINER.as_bytes()),
        ("OEBPS/content.opf", opf.as_bytes()),
        ("OEBPS/c1.xhtml", c1.as_bytes()),
    ];
    files.extend_from_slice(extra);
    Epub::open(zip(&files))
}

fn encryption(algorithm: &str, uri: &str) -> String {
    format!(
        r#"<?xml version="1.0"?>
<encryption xmlns="urn:oasis:names:tc:opendocument:xmlns:container" xmlns:enc="http://www.w3.org/2001/04/xmlenc#">
  <enc:EncryptedData>
    <enc:EncryptionMethod Algorithm="{algorithm}"/>
    <enc:CipherData><enc:CipherReference URI="{uri}"/></enc:CipherData>
  </enc:EncryptedData>
</encryption>"#
    )
}

#[test]
fn refuses_drm() {
    assert!(minimal(&[]).is_ok());
    assert_eq!(
        minimal(&[("META-INF/rights.xml", b"<rights/>")]).err(),
        Some(OpenError::Protected)
    );
    assert_eq!(
        minimal(&[("META-INF/sinf.xml", b"<sinf/>")]).err(),
        Some(OpenError::Protected)
    );
    let aes = encryption(
        "http://www.w3.org/2001/04/xmlenc#aes128-cbc",
        "OEBPS/c1.xhtml",
    );
    assert_eq!(
        minimal(&[("META-INF/encryption.xml", aes.as_bytes())]).err(),
        Some(OpenError::Protected)
    );
    let fonts_only = encryption("http://www.idpf.org/2008/embedding", "OEBPS/f.otf");
    assert!(minimal(&[("META-INF/encryption.xml", fonts_only.as_bytes())]).is_ok());
}

/// A minimal OpenType file: a `name` table with a family name.
fn font(family: &str) -> Vec<u8> {
    let name: Vec<u8> = family.encode_utf16().flat_map(u16::to_be_bytes).collect();
    let mut table = Vec::new();
    for v in [0u16, 1, 18, 3, 1, 0x409, 1, name.len() as u16, 0] {
        table.extend(v.to_be_bytes());
    }
    table.extend(&name);
    let mut out = Vec::new();
    out.extend([0, 1, 0, 0]);
    for v in [1u16, 16, 0, 0] {
        out.extend(v.to_be_bytes());
    }
    out.extend(b"name");
    out.extend(0u32.to_be_bytes());
    out.extend(28u32.to_be_bytes());
    out.extend((table.len() as u32).to_be_bytes());
    out.extend(table);
    // Past the obfuscated prefix.
    out.resize(2048, 7);
    out
}

#[test]
fn reads_embedded_and_obfuscated_fonts() {
    let plain = font("Plain Family");
    let uid = "urn:uuid:12345678-9abc-def0-1234-56789abcdef0";
    let mut idpf = font("Idpf Inside");
    fonts::deobfuscate(&mut idpf, Obfuscation::Idpf, uid);
    let mut adobe = font("Adobe Inside");
    fonts::deobfuscate(&mut adobe, Obfuscation::Adobe, uid);
    assert_ne!(&adobe[..4], &[0, 1, 0, 0]);

    let opf = opf(
        "",
        r#"<item id="c1" href="c1.xhtml" media-type="application/xhtml+xml"/>
           <item id="css" href="css/s.css" media-type="text/css"/>
           <item id="f1" href="fonts/body%20&amp;%20(idpf).otf" media-type="font/otf"/>
           <item id="f2" href="fonts/adobe.otf" media-type="application/vnd.ms-opentype"/>
           <item id="f3" href="fonts/plain.ttf" media-type="font/ttf"/>
           <item id="f4" href="fonts/junk.otf" media-type="font/otf"/>"#,
        r#"<itemref idref="c1"/>"#,
    );
    let css = r#"
        @font-face { font-family: "Body Serif"; src: url("../fonts/body & (idpf).otf"); font-weight: bold; font-style: italic }
        @media print { @font-face { font-family: Hidden; src: url(../fonts/plain.ttf) } }
        @font-face { font-family: 'Display'; src: url("../fonts/missing.woff2") format("woff2"), url(../fonts/adobe.otf) }
        @font-face { font-family: Junk; src: url(../fonts/junk.otf) }
    "#;
    let encryption_xml = r#"<encryption xmlns="urn:oasis:names:tc:opendocument:xmlns:container" xmlns:enc="http://www.w3.org/2001/04/xmlenc#">
  <enc:EncryptedData><enc:EncryptionMethod Algorithm="http://www.idpf.org/2008/embedding"/>
    <enc:CipherData><enc:CipherReference URI="OEBPS/fonts/body%20&amp;%20(idpf).otf"/></enc:CipherData></enc:EncryptedData>
  <enc:EncryptedData><enc:EncryptionMethod Algorithm="http://ns.adobe.com/pdf/enc#RC"/>
    <enc:CipherData><enc:CipherReference URI="OEBPS/fonts/adobe.otf"/></enc:CipherData></enc:EncryptedData>
</encryption>"#;
    let c1 = xhtml("", "<p>Hi</p>");
    let book = Epub::open(zip(&[
        ("META-INF/container.xml", CONTAINER.as_bytes()),
        ("META-INF/encryption.xml", encryption_xml.as_bytes()),
        ("OEBPS/content.opf", opf.as_bytes()),
        ("OEBPS/c1.xhtml", c1.as_bytes()),
        ("OEBPS/css/s.css", css.as_bytes()),
        ("OEBPS/fonts/body & (idpf).otf", &idpf),
        ("OEBPS/fonts/adobe.otf", &adobe),
        ("OEBPS/fonts/plain.ttf", &plain),
        ("OEBPS/fonts/junk.otf", b"not a font"),
    ]))
    .unwrap();
    let fonts = book.fonts();
    let summary: Vec<(&str, Option<u16>, Option<bool>)> = fonts
        .iter()
        .map(|f| (&*f.family, f.weight, f.italic))
        .collect();
    assert_eq!(
        summary,
        [
            ("Body Serif", Some(700), Some(true)),
            ("Display", None, None),
            // Not named by any @font-face: under the family inside it.
            ("Plain Family", None, None),
        ]
    );
    for f in &fonts {
        assert_eq!(&f.data.data.as_ref()[..4], &[0, 1, 0, 0]);
    }
    // Asked again, it gives the same fonts, not new copies.
    assert_eq!(book.fonts()[0].data.data.id(), fonts[0].data.data.id());
    assert_eq!(
        fonts::family_name(fonts[0].data.data.as_ref()).as_deref(),
        Some("Idpf Inside")
    );
}

#[test]
fn cascades_selectors_specificity_and_importance() {
    let css = r#"
        p { color: red; margin: 0 }
        .note { color: green }
        p.note { color: blue }
        #one { color: #123456 }
        div > p { font-size: 20px }
        div p { font-style: italic }
        h2 + p { text-indent: 2em }
        p:first-child { font-weight: bold }
        [lang="fr"] { text-align: center }
        p:hover, p::before { color: yellow }
        .imp { color: purple !important }
        @media print { p { color: black } }
        @media screen, print { .screen { letter-spacing: 1px } }
        @import url(never.css);
    "#;
    let body = r##"<div>
        <p id="one" class="note imp">a</p>
        <h2>h</h2>
        <p id="two" class="note" lang="fr" style="color: orange">b</p>
        <section><p id="three" class="screen">c</p></section>
        <p id="four" style="color: teal !important" class="imp">d</p>
    </div>"##;
    let book = chapter(css, body);
    let nodes = book.section(0).nodes.clone();
    let style = |id| by_id(&nodes, id).style.clone();
    // Important author beats id; italic from the descendant rule; bold from
    // :first-child; 20px from the child rule.
    let one = style("one");
    assert_eq!(one.color, [128, 0, 128, 255]);
    assert_eq!(one.font_style, FontStyle::Italic);
    assert_eq!(one.font_weight, 700);
    assert_eq!(one.font_size, 20.);
    // An inline style beats the rules; the adjacent sibling indents (2em of
    // 20px); the attribute selector centers.
    let two = style("two");
    assert_eq!(two.color, [255, 165, 0, 255]);
    assert_eq!(two.text_indent, Length::Px(40.));
    assert_eq!(two.text_align, TextAlign::Center);
    assert_eq!(two.font_weight, 400);
    assert_eq!(two.language.as_deref(), Some("fr"));
    let three = style("three");
    assert_eq!(three.font_size, 16.);
    assert_eq!(three.font_style, FontStyle::Italic);
    assert_eq!(three.color, [255, 0, 0, 255]);
    assert_eq!(three.letter_spacing, 1.);
    assert_eq!(style("four").color, [0, 128, 128, 255]);
    // The book's language is the root's.
    assert_eq!(three.language.as_deref(), Some("en"));
}

#[test]
fn computes_values() {
    let css = r#"
        body { font: italic bold 12pt/1.5 "Minion Pro", Georgia, serif; color: rgb(10, 20, 30) }
        .big { font-size: 150%; margin: 1em auto 2rem; padding: 1ex 10% 0 4px; line-height: 120% }
        .box { border: 2px solid #f00; border-left: none; background: url(x.png) #00ff0080;
               width: 50%; max-width: 30em; height: 100px; page-break-before: always;
               break-after: avoid; page-break-inside: avoid; orphans: 3; widows: 4 }
        .inh { color: inherit; font-weight: normal; font-family: monospace;
               text-transform: uppercase; white-space: pre-wrap; word-spacing: 0.5em }
        .unknown { colour: blue; display: run-in-fancy; margin: nonsense; transform: rotate(4deg) }
        .hsl { color: hsl(120, 100%, 25%) }
        .sub { vertical-align: sub; font-size: smaller }
        .dec { text-decoration: underline }
        .dec span { text-decoration: none }
    "#;
    let body = r#"<div id="big" class="big">x<div id="box" class="box">y</div></div>
        <p id="inh" class="inh unknown hsl">z</p><p class="dec">a<span id="under">b</span><sub id="sub">2</sub></p>"#;
    let book = chapter(css, body);
    let nodes = book.section(0).nodes.clone();
    let style = |id| by_id(&nodes, id).style.clone();
    let big = style("big");
    assert_eq!(big.font_size, 24.);
    assert_eq!(big.font_weight, 700);
    assert_eq!(big.font_style, FontStyle::Italic);
    assert_eq!(
        &*big.font_family,
        &[
            Family::Named("Minion Pro".into()),
            Family::Named("Georgia".into()),
            Family::Generic(Generic::Serif)
        ]
    );
    assert_eq!(
        big.margin,
        [Length::Px(24.), Length::Auto, Length::Px(32.), Length::Auto]
    );
    assert_eq!(
        big.padding,
        [
            Length::Px(12.),
            Length::Percent(10.),
            Length::Px(0.),
            Length::Px(4.)
        ]
    );
    assert_eq!(big.line_height, LineHeight::Px(28.8));
    assert_eq!(big.color, [10, 20, 30, 255]);
    let boxed = style("box");
    assert_eq!(boxed.line_height, LineHeight::Px(28.8));
    assert_eq!(boxed.border.map(|b| b.width), [2., 2., 2., 0.]);
    assert_eq!(boxed.border[0].color, [255, 0, 0, 255]);
    assert_eq!(boxed.background, Some([0, 255, 0, 128]));
    assert_eq!(boxed.width, Length::Percent(50.));
    assert_eq!(boxed.max_width, Length::Px(720.));
    assert_eq!(boxed.height, Length::Px(100.));
    assert_eq!(boxed.break_before, Break::Page);
    assert_eq!(boxed.break_after, Break::Avoid);
    assert_eq!(boxed.break_inside, feuillet_flow::tree::BreakInside::Avoid);
    assert_eq!((boxed.orphans, boxed.widows), (3, 4));
    let inh = style("inh");
    assert_eq!(inh.color, [0, 128, 0, 255]);
    assert_eq!(inh.font_weight, 400);
    assert_eq!(&*inh.font_family, &[Family::Generic(Generic::Monospace)]);
    assert_eq!(inh.white_space, WhiteSpace::PreWrap);
    assert_eq!(inh.word_spacing, 8.);
    assert_eq!(
        inh.margin,
        [
            Length::Px(16.),
            Length::Px(0.),
            Length::Px(16.),
            Length::Px(0.)
        ]
    );
    // Decorations reach the text inside, whatever it says.
    assert!(style("under").underline);
    let sub = style("sub");
    assert_eq!(sub.vertical_align, VerticalAlign::Sub);
    assert!((sub.font_size - 16. / 1.2).abs() < 0.01);
}

#[test]
fn cells_take_their_alignment_from_their_row_as_in_css() {
    use feuillet_flow::tree::CellAlign;
    let book = chapter(
        ".row { display: table-row } .cell { display: table-cell } tr.low { vertical-align: bottom }",
        r#"<table><tr><td id="plain">a</td><td id="top" valign="top">b</td></tr>
           <tr class="low"><td id="low">c</td><td id="own" style="vertical-align: baseline">d</td></tr></table>
           <div class="row"><div class="cell" id="div">e</div></div>"#,
    );
    let section = book.section(0);
    let align = |id| by_id(&section.nodes, id).style.cell_align;
    assert_eq!(align("plain"), CellAlign::Middle);
    assert_eq!(align("top"), CellAlign::Top);
    assert_eq!(align("low"), CellAlign::Bottom);
    assert_eq!(align("own"), CellAlign::Baseline);
    // Not a `td`: CSS's initial value.
    assert_eq!(align("div"), CellAlign::Baseline);
}

#[test]
fn a_closed_details_shows_only_its_summary() {
    let book = chapter(
        "",
        "<details><summary>More</summary><p>hidden</p></details>\
         <details open><summary>Open</summary><p>shown</p></details>",
    );
    let section = book.section(0);
    assert_eq!(text(&section.nodes), "MoreOpenshown");
}

#[test]
fn builds_the_tree() {
    let body = r##"
        <p id="p1">Hello <a href="c2.xhtml#end">next</a> <a href="https://example.com/x">web</a>
           <a href="mailto:a@b.c">mail</a> <a href="javascript:alert(1)">js</a>
           <a href="../images/a.png">file</a> <a href="#p1">here</a><br/>line</p>
        <a id="empty"/>After the empty anchor
        <div style="display:none"><p id="hidden">no</p></div>
        <script>var x = "<p>no</p>";</script>
        <script src="x.js"/>
        <p>Kept after scripts</p>
        <img src="../images/a.png" alt="An image"/>
        <img src="../images/missing.svg" alt="Fallback"/>
        <svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" width="100%" viewBox="0 0 2 3">
          <image width="2" height="3" xlink:href="../images/a.png"/></svg>
        <svg xmlns="http://www.w3.org/2000/svg"><circle r="4"/></svg>
        <math xmlns="http://www.w3.org/1998/Math/MathML" alttext="x^2"><mi>x</mi></math>
        <form><input value="no"/><button>no</button>Form text</form>
        <video poster="../images/a.png"><p>no video</p></video>
        <p id="p1">Duplicate id</p>
        <img src="data:image/png;base64,iVBORw0KGgo="/>
    "##;
    let book = chapter("", body);
    let nodes = book.section(0).nodes.clone();
    assert_eq!(nodes.len(), 1, "the body");
    let body = match &nodes[0] {
        Node::Element(e) => e,
        _ => panic!(),
    };
    assert_eq!(body.display, Display::Block);
    let all = elements(&nodes);
    let links: Vec<Option<&Target>> = all
        .iter()
        .filter(|e| matches!(e.display, Display::Inline) && matches!(e.body, Body::Children(_)))
        .map(|e| e.link.as_ref())
        .collect();
    assert_eq!(
        links,
        [
            Some(&Target::Internal {
                section: 1,
                id: Some("end".into())
            }),
            Some(&Target::External("https://example.com/x".into())),
            Some(&Target::External("mailto:a@b.c".into())),
            None,
            None,
            Some(&Target::Internal {
                section: 0,
                id: Some("p1".into())
            }),
            // The empty anchor, and the math fallback.
            None,
            None,
        ]
    );
    let p1 = by_id(&nodes, "p1");
    assert!(children(p1).iter().any(|n| matches!(n, Node::Break)));
    // The self-closed anchor holds nothing; what follows it is the body's.
    assert!(children(by_id(&nodes, "empty")).is_empty());
    let all_text = text(&nodes);
    assert!(all_text.contains("After the empty anchor"));
    assert!(all_text.contains("Kept after scripts"));
    assert!(all_text.contains("Fallback"));
    assert!(all_text.contains("x^2"));
    assert!(all_text.contains("Form text"));
    for absent in ["no", "var x", "no video"] {
        assert!(!all_text.contains(absent), "{absent}");
    }
    let images: Vec<(&str, &str, &Display)> = all
        .iter()
        .filter_map(|e| match &e.body {
            Body::Image(i) => Some((&*i.source, i.alt.as_str(), &e.display)),
            _ => None,
        })
        .collect();
    assert_eq!(
        images,
        [
            ("OEBPS/images/a.png", "An image", &Display::Inline),
            ("OEBPS/images/a.png", "", &Display::Inline),
            ("OEBPS/images/a.png", "", &Display::Inline),
            ("data:image/png;base64,iVBORw0KGgo=", "", &Display::Inline),
        ]
    );
    let svg = all
        .iter()
        .filter(|e| matches!(e.body, Body::Image(_)))
        .nth(1)
        .unwrap();
    assert_eq!(svg.style.width, Length::Percent(100.));
    assert_eq!(book.resource("OEBPS/images/a.png").as_deref(), Some(PNG));
    // Laying out reads only the start of a picture.
    assert_eq!(
        book.resource_prefix("OEBPS/images/a.png", 8).as_deref(),
        Some(&PNG[..8])
    );
    assert_eq!(book.resource_prefix("OEBPS/images/gone.png", 8), None);
    assert_eq!(
        book.resource("data:image/png;base64,iVBORw0KGgo=")
            .as_deref(),
        Some(&b"\x89PNG\r\n\x1a\n"[..])
    );
    // Ids are unique: the second #p1 has none.
    let ids: Vec<&str> = all.iter().filter_map(|e| e.id.as_deref()).collect();
    assert_eq!(ids.iter().filter(|i| **i == "p1").count(), 1);
}

#[test]
fn text_points_at_its_source() {
    let body = "<p id=\"a\">Caf\u{e9} &amp; <b>bar</b>\n baz</p><pre id=\"pre\">  x\n  y</pre>";
    let book = chapter("", body);
    let source = xhtml(r#"<link rel="stylesheet" href="../style.css"/>"#, body);
    let nodes = book.section(0).nodes.clone();
    let mut checked = 0;
    for e in elements(&nodes) {
        assert!(source[e.source as usize..].starts_with('<'));
        for node in children(e) {
            if let Node::Text(t) = node {
                let slice = &source[t.source.start as usize..t.source.end as usize];
                if !t.text.contains('&') {
                    assert_eq!(slice, t.text);
                    checked += 1;
                } else {
                    assert_eq!(slice, "Caf\u{e9} &amp; ");
                }
            }
        }
    }
    assert!(checked >= 3);
    let pre = by_id(&nodes, "pre");
    assert_eq!(text(children(pre)), "  x\n  y");
    assert_eq!(pre.style.white_space, WhiteSpace::Pre);
    assert!(source[pre.source as usize..].starts_with("<pre"));
}

#[test]
fn drops_collapsible_white_space_between_blocks() {
    let book = chapter("", "\n  <p>a</p>\n  <p>b <i>c</i> d</p>\n  ");
    let nodes = book.section(0).nodes.clone();
    let body = elements(&nodes)[0];
    assert_eq!(children(body).len(), 2);
    let second = match &children(body)[1] {
        Node::Element(e) => e,
        _ => panic!(),
    };
    assert_eq!(text(children(second)), "b c d");
}

#[test]
fn numbers_lists() {
    let css = ".roman { list-style-type: upper-roman } .none { list-style: none }";
    let body = r#"
        <ol id="o" start="3"><li id="a">a</li><li id="b" value="10">b</li><li id="c">c</li></ol>
        <ol reversed="reversed"><li id="r1">x</li><li id="r2">y</li></ol>
        <ol class="roman"><li id="iv" value="4">x</li></ol>
        <ul><li id="disc">x<ul><li id="circle">y<ul><li id="square">z</li></ul></li></ul></li></ul>
        <ul class="none"><li id="plain">x</li></ul>
        <ol type="a"><li id="alpha">x</li><li id="beta">y</li></ol>
        <ol start="9223372036854775807"><li id="last">x</li><li>y</li></ol>
    "#;
    let book = chapter(css, body);
    let nodes = book.section(0).nodes.clone();
    let marker = |id| match &by_id(&nodes, id).display {
        Display::ListItem(m) => m.clone(),
        other => panic!("{other:?}"),
    };
    let t = |s: &str| Marker::Text(s.into());
    assert_eq!(marker("a"), t("3."));
    assert_eq!(marker("b"), t("10."));
    assert_eq!(marker("c"), t("11."));
    assert_eq!(marker("r1"), t("2."));
    assert_eq!(marker("r2"), t("1."));
    assert_eq!(marker("iv"), t("IV."));
    assert_eq!(marker("disc"), Marker::Disc);
    assert_eq!(marker("circle"), Marker::Circle);
    assert_eq!(marker("square"), Marker::Square);
    assert_eq!(marker("plain"), Marker::None);
    assert_eq!(marker("alpha"), t("a."));
    assert_eq!(marker("beta"), t("b."));
    assert_eq!(marker("last"), t("9223372036854775807."));
    assert_eq!(by_id(&nodes, "o").style.padding[3], Length::Px(40.));
}

#[test]
fn builds_tables() {
    let css = "table.c { border-collapse: collapse } .side { caption-side: bottom }";
    let body = r#"
        <table id="t" class="c" border="1">
          <caption>Top</caption>
          <tfoot><tr id="foot"><td>f</td></tr></tfoot>
          <thead><tr id="head"><th>h1</th><th>h2</th></tr></thead>
          <tbody><tr id="r1"><td colspan="2" rowspan="0">wide</td></tr>
                 <tr id="r2"><td>a</td><td>b</td></tr></tbody>
          <tr id="r3"><td>c</td></tr>
        </table>
        <table id="u"><caption class="side">Bottom</caption><td>lonely</td></table>
        <div style="display: table" id="css"><div style="display: table-row" id="r4">
          <span style="display: table-cell">a</span>stray<span style="display: table-cell">b</span></div></div>
        <div style="display: table-row" id="lost">row outside a table</div>
    "#;
    let book = chapter(css, body);
    let nodes = book.section(0).nodes.clone();
    let t = by_id(&nodes, "t");
    assert_eq!(t.display, Display::Table { collapse: true });
    assert_eq!(t.style.border[0].width, 1.);
    let rows: Vec<(Option<&str>, &Display)> = children(t)
        .iter()
        .map(|n| match n {
            Node::Element(e) => (e.id.as_deref(), &e.display),
            _ => panic!("a row"),
        })
        .collect();
    let row = |header| Display::TableRow { header };
    assert_eq!(
        rows,
        [
            (Some("head"), &row(true)),
            (Some("r1"), &row(false)),
            (Some("r2"), &row(false)),
            (Some("r3"), &row(false)),
            (Some("foot"), &row(false)),
        ]
    );
    // `rowspan="0"` reaches the last row of its group.
    let r1 = by_id(&nodes, "r1");
    match &children(r1)[0] {
        Node::Element(cell) => {
            assert_eq!(
                cell.display,
                Display::TableCell {
                    columns: 2,
                    rows: 2
                }
            );
            assert_eq!(cell.style.border[0].width, 1.);
        }
        _ => panic!(),
    }
    // Stray text in a row is an anonymous cell between the real ones.
    let r4 = by_id(&nodes, "r4");
    assert_eq!(children(r4).len(), 3);
    assert_eq!(text(children(r4)), "astrayb");
    // The caption is a block before its table, or after with caption-side.
    let body_children = children(elements(&nodes)[0]);
    let order: Vec<String> = body_children
        .iter()
        .map(|n| match n {
            Node::Element(e) => {
                e.id.as_deref()
                    .map_or_else(|| text(children(e)), str::to_string)
            }
            _ => String::new(),
        })
        .collect();
    assert_eq!(order, ["Top", "t", "u", "Bottom", "css", "lost"]);
    // A cell outside a row gets an anonymous row; a row outside a table is a
    // block.
    let u = by_id(&nodes, "u");
    assert_eq!(text(children(u)), "lonely");
    assert_eq!(by_id(&nodes, "lost").display, Display::Block);
}

fn fixed_book(pages: &[&str]) -> Result<Epub, OpenError> {
    let mut manifest = String::from(r#"<item id="img" href="p.png" media-type="image/png"/>"#);
    let mut spine = String::new();
    let mut docs = Vec::new();
    for (i, page) in pages.iter().enumerate() {
        manifest +=
            &format!(r#"<item id="p{i}" href="p{i}.xhtml" media-type="application/xhtml+xml"/>"#);
        spine += &format!(r#"<itemref idref="p{i}"/>"#);
        docs.push((format!("OEBPS/p{i}.xhtml"), page.to_string()));
    }
    let opf = opf(
        r#"<meta property="rendition:layout">pre-paginated</meta>"#,
        &manifest,
        &spine,
    );
    let mut files: Vec<(&str, &[u8])> = vec![
        ("META-INF/container.xml", CONTAINER.as_bytes()),
        ("OEBPS/content.opf", opf.as_bytes()),
        ("OEBPS/p.png", PNG),
    ];
    for (name, doc) in &docs {
        files.push((name, doc.as_bytes()));
    }
    Epub::open(zip(&files))
}

#[test]
fn opens_fixed_layout_comics() {
    let viewport = xhtml(
        r#"<meta name="viewport" content="width=1200, height=1800"/>"#,
        r#"<div><img src="p.png" alt="Page"/></div>"#,
    );
    let svg = xhtml(
        "",
        r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" viewBox="0 0 600 900"><image xlink:href="p.png"/></svg>"#,
    );
    let natural = xhtml("", r#"<img src="p.png"/>"#);
    let book = fixed_book(&[&viewport, &svg, &natural]).unwrap();
    assert_eq!(book.section_count(), 3);
    let sizes: Vec<Option<(f32, f32)>> = (0..3).map(|i| book.section(i).page).collect();
    assert_eq!(
        sizes,
        [Some((1200., 1800.)), Some((600., 900.)), Some((2., 3.))]
    );
    let first = book.section(0);
    let image = elements(&first.nodes)[0];
    assert!(
        matches!(&image.body, Body::Image(i) if &*i.source == "OEBPS/p.png" && i.alt == "Page")
    );
    assert_eq!(image.style.width, Length::Px(1200.));
    assert_eq!(image.style.height, Length::Px(1800.));

    let text_page = xhtml(
        r#"<meta name="viewport" content="width=1200, height=1800"/>"#,
        r#"<img src="p.png"/><p>Speech</p>"#,
    );
    assert_eq!(
        fixed_book(&[&viewport, &text_page]).err(),
        Some(OpenError::FixedLayout)
    );
    let two_images = xhtml("", r#"<img src="p.png"/><img src="p.png"/>"#);
    assert_eq!(
        fixed_book(&[&two_images]).err(),
        Some(OpenError::FixedLayout)
    );
}

#[test]
fn survives_malformed_markup() {
    let body = r#"<p>unclosed <b>bold <i>both</p><table><tr><td>cell<p>in cell</table>
        <div><span>a<div>block in inline</div>b</span></div></body></html>trailing"#;
    let book = chapter("p { color: red; } } { broken ;; .x { color: blue", body);
    let nodes = book.section(0).nodes.clone();
    let all = text(&nodes);
    for piece in [
        "unclosed",
        "bold",
        "both",
        "cell",
        "in cell",
        "block in inline",
        "trailing",
    ] {
        assert!(all.contains(piece), "{piece}");
    }
    assert_eq!(book.section(7).nodes.len(), 0);
}

/// Opens every book listed (one path a line) in the file `FEUILLET_EPUBS`
/// names, checks each text run against the bytes it points at, and lays the
/// book out, timing the whole open:
/// `cargo test -p feuillet-epub --release -- --ignored local_books`.
#[test]
#[ignore]
fn local_books() {
    let Ok(list) = std::env::var("FEUILLET_EPUBS") else {
        return;
    };
    let (mut opened, mut failed, mut runs, mut exact) = (0, 0, 0usize, 0usize);
    for path in std::fs::read_to_string(list).unwrap().lines() {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let start = std::time::Instant::now();
        let laid = Epub::open(bytes.clone().into()).and_then(|book| {
            feuillet_flow::layout(Arc::new(book), &Default::default(), &[])
                .map(|source| source.page_count())
        });
        if let Ok(pages) = laid {
            eprintln!(
                "{pages:6} pages in {:7.1} ms: {path}",
                start.elapsed().as_secs_f64() * 1e3
            );
        }
        let book = match Epub::open(bytes.into()) {
            Ok(book) => book,
            Err(e) => {
                eprintln!("{e:?}: {path}");
                failed += 1;
                continue;
            }
        };
        opened += 1;
        for (i, item) in book.book.sections.iter().enumerate() {
            let source = book.read(&item.path).unwrap_or_default();
            let section = book.section(i);
            let mut stack: Vec<&Node> = section.nodes.iter().collect();
            while let Some(node) = stack.pop() {
                match node {
                    Node::Element(e) => stack.extend(children(e)),
                    Node::Text(t) if !t.source.is_empty() => {
                        runs += 1;
                        let slice = source.get(t.source.start as usize..t.source.end as usize);
                        if slice == Some(t.text.as_bytes()) {
                            exact += 1;
                        } else if !slice.is_some_and(|s| s.contains(&b'&') || s.contains(&b'\r')) {
                            eprintln!(
                                "{path} §{i} {:?} at {:?}: {:?}",
                                t.text,
                                t.source,
                                slice.map(String::from_utf8_lossy)
                            );
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    eprintln!("opened {opened}, failed {failed}, {exact} of {runs} text runs match their bytes");
}

#[test]
fn reads_values_with_comments_and_hues_with_units() {
    let css = r#"
        #a { /* one: */ color /* two */: red /* three; */; margin: 1px /* four */ 2px;
             text-indent: 3px !important /* five */; font-family: "a /* b */" }
        #a { text-indent: 4px }
        #turn { color: hsl(0.5turn 100% 50%) }
        #grad { color: hsl(200grad, 100%, 50%) }
        #rad { color: hsl(3.14159265rad 100% 50%) }
        #deg { color: hsl(540deg 100% 50%) }
        #unknown { color: hsl(1px 100% 50%) }
    "#;
    let body = r#"<p id="a">a</p><p id="turn">b</p><p id="grad">c</p>
        <p id="rad">d</p><p id="deg">e</p><p id="unknown">f</p>"#;
    let book = chapter(css, body);
    let nodes = book.section(0).nodes.clone();
    let style = &by_id(&nodes, "a").style;
    assert_eq!(style.color, [255, 0, 0, 255]);
    assert_eq!(style.margin[0], Length::Px(1.));
    assert_eq!(style.margin[1], Length::Px(2.));
    assert_eq!(style.text_indent, Length::Px(3.));
    assert_eq!(style.font_family[..], [Family::Named("a /* b */".into())]);
    for id in ["turn", "grad", "rad", "deg"] {
        assert_eq!(by_id(&nodes, id).style.color, [0, 255, 255, 255], "{id}");
    }
    assert_eq!(by_id(&nodes, "unknown").style.color, [0, 0, 0, 255]);
}

#[test]
fn an_imported_name_can_have_parentheses() {
    let mut items = Vec::new();
    css::split(r#"@import url( "theme (dark).css" ) screen;"#, &mut items);
    assert!(matches!(&items[..], [css::Item::Import(url)] if url == "theme (dark).css"));
}

#[test]
fn unusual_stylesheets_and_nesting_are_bounded() {
    // A stylesheet cut off after non-ASCII text, and @media nested deep.
    let cut = "p { color: red } p::before { content: \"\u{e9}\u{e9}\"";
    let nested = "@media screen {".repeat(10_000) + "p { color: blue }";
    for css in [cut, &nested, "@font-face { src: url(\u{e9}"] {
        let book = chapter(css, "<p>Text</p>");
        assert_eq!(text(&book.section(0).nodes), "Text");
    }
    // Deep nesting keeps its text in a shallow tree. (html5ever's scope
    // checks make parsing it quadratic, so this stays modest.)
    let body = "<div>".repeat(4_000) + "deep words" + &"</div>".repeat(4_000);
    let book = chapter("", &body);
    let section = book.section(0);
    fn depth(nodes: &[Node]) -> usize {
        nodes
            .iter()
            .map(|node| match node {
                Node::Element(e) => 1 + depth(children(e)),
                _ => 0,
            })
            .max()
            .unwrap_or(0)
    }
    assert!(depth(&section.nodes) <= 65, "{}", depth(&section.nodes));
    assert!(text(&section.nodes).contains("deep words"));
}

#[test]
fn an_entry_name_with_a_percent_sign_is_read_by_one_decoded_name() {
    // The href `plate%2520a.png` names the entry `plate%20a.png`.
    let opf = opf(
        "",
        r#"<item id="c1" href="c%2520one.xhtml" media-type="application/xhtml+xml"/>
           <item id="img" href="plate%2520a.png" media-type="image/png"/>"#,
        r#"<itemref idref="c1"/>"#,
    );
    let c1 = xhtml(
        "",
        r#"<p>Plate</p><img src="plate%2520a.png" alt="A plate"/>"#,
    );
    let book = Epub::open(zip(&[
        ("META-INF/container.xml", CONTAINER.as_bytes()),
        ("OEBPS/content.opf", opf.as_bytes()),
        ("OEBPS/c%20one.xhtml", c1.as_bytes()),
        ("OEBPS/plate%20a.png", PNG),
    ]))
    .unwrap();
    assert_eq!(book.section_count(), 1);
    let section = book.section(0);
    let source = elements(&section.nodes)
        .into_iter()
        .find_map(|e| match &e.body {
            Body::Image(i) => Some(i.source.clone()),
            _ => None,
        })
        .expect("the picture");
    assert_eq!(&*source, "OEBPS/plate%20a.png");
    assert_eq!(book.resource(&source).as_deref(), Some(PNG));
    assert_eq!(book.resource_prefix(&source, 8).as_deref(), Some(&PNG[..8]));
}
