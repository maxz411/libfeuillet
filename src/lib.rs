//! A PDF viewer for embedding in other apps.
//!
//! [Hayro](https://github.com/LaurenzV/hayro) interprets each page. The GPU
//! [`Viewer`] and software [`CpuViewer`] fit text at the requested pixel size and
//! use [Vello](https://github.com/linebender/vello) for antialiased coverage.
//! Each successful render is complete, including the first frame of a zoom.
//! Native viewers prepare nearby pages on a background thread. Drawing a page
//! that is not ready yet can block. In a browser, use a worker for large PDFs.
//!
//! ```no_run
//! # fn show(device: &feuillet::wgpu::Device, queue: &feuillet::wgpu::Queue, bytes: Vec<u8>)
//! # -> Result<(), Box<dyn std::error::Error>> {
//! let mut viewer = feuillet::Viewer::new(device, feuillet::Document::new(bytes)?)?;
//! viewer.resize(1280, 800);
//! viewer.fit_width();
//! let frame = viewer.render(device, queue)?;
//! # Ok(()) }
//! ```

mod arena;
mod build;
mod cache;
mod coverage;
mod cpu;
mod device;
#[cfg(feature = "djvu")]
mod djvu;
mod document;
#[cfg(not(target_arch = "wasm32"))]
mod ffi;
mod fonts;
mod formats;
mod gpu;
mod hits;
mod laid;
mod navigation;
#[cfg(not(target_arch = "wasm32"))]
mod print;
#[cfg(test)]
mod test_pdf;
mod text;
mod theme;
mod viewer;
#[cfg(target_arch = "wasm32")]
mod web;
#[cfg(target_arch = "wasm32")]
mod web_cpu;

pub use cpu::{CancelToken, Cpu, CpuViewer, PixelFormat, RenderTarget, Snapshot, SnapshotError};
pub use document::{Document, EditError, Renderer};
pub use feuillet_page as page;
pub use feuillet_page::{
    Action, Destination, Format, LayoutOptions, Link, Location, Margins, OpenError, OutlineEntry,
    Part, PartKey, PartKind, Resources,
};
pub use formats::OpenOptions;
pub use hayro_edit::{
    Align, Annotation, Changes, Choice, Control, Edit, Face, Field, Form, Found, Kind, OFF, flags,
};
pub use hayro_interpret::hayro_syntax::object::ObjectIdentifier;
pub use hayro_interpret::hayro_syntax::{DecryptionError, Encryption, LoadPdfError};
pub use hits::{Hit, HitTester};
#[cfg(not(target_arch = "wasm32"))]
pub use print::Tile;
pub use text::{TextGlyph, TextLayer, TextLine};
pub use theme::Theme;
pub use vello;
pub use vello::{kurbo, wgpu};
pub use viewer::{Gpu, MAX_ZOOM, MIN_ZOOM, Viewer, Viewport};

/// Why a complete frame could not be produced.
#[derive(Debug, thiserror::Error)]
pub enum RenderError {
    #[error("PDF rendering thread stopped")]
    WorkerStopped,
    #[error("Viewport exceeds the renderer's size limit")]
    Size,
    #[error("Page coverage exceeds the graphics device's buffer limits")]
    Coverage,
    #[error(transparent)]
    Gpu(#[from] vello::Error),
}
