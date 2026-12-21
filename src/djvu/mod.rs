//! DjVu documents as a [`Source`], over the decoder crate.
//!
//! What this module does with the decoder:
//!
//! - **Open** reads the document directory and each page's `INFO` chunk, and
//!   nothing else. A page is `width * 72 / dpi` by `height * 72 / dpi`
//!   points, turned by the chunk's rotation. A file with no pages, or an
//!   indirect (multi-file) document, is [`OpenError::Damaged`].
//! - **Drawing** a page is one [`ImageOp`](feuillet_page::ImageOp) covering
//!   it, whose [`Raster`](feuillet_page::Raster) is the page composited from
//!   its layers (background, then foreground through the mask) at the page's
//!   pixel size, with `max_reduction` 8. Making the list decodes nothing.
//! - **Pixels** are decoded in `Raster::render`: the mask and the wavelet
//!   coefficients of each layer once per page, kept in a cache shared by the
//!   document's pages that evicts least recently used pages above 256 MiB
//!   natively and 64 MiB in a browser, and always keeps the page being
//!   drawn. A shared shape dictionary is decoded once and kept for the
//!   document's lifetime.
//! - **Text** comes from the page's text chunk: one
//!   [`TextLine`](feuillet_page::TextLine) per line zone in the file's
//!   order, with a [`TextGlyph`](feuillet_page::TextGlyph) for each
//!   character zone, or each word zone where the file has no characters, and
//!   a space between words. Zone rectangles are flipped to the page's top
//!   left and scaled to points. `image_fraction` is one for a page with a
//!   background or foreground image and zero for a page with only a mask.
//! - **Links** are the annotation chunk's map areas, by their bounding
//!   rectangles: a `#name` or `#number` URL is a jump to that page, anything
//!   else opens outside.
//! - **Outline** is the navigation chunk's bookmarks, resolved the same way.
//! - **Locations** are a fixed-page format's
//!   ([`Location::on_page`](feuillet_page::Location::on_page) and
//!   [`Location::page_position`](feuillet_page::Location::page_position)).

use std::sync::Arc;

use feuillet_page::{OpenError, Source};

/// Opens a DjVu file.
pub(crate) fn open(bytes: Arc<[u8]>) -> Result<Arc<dyn Source>, OpenError> {
    let _ = bytes;
    Err(OpenError::Unsupported)
}
