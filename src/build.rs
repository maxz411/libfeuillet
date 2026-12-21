//! Retain PDF operations in points. Nothing in this cache depends on zoom.
use crate::{
    RenderError,
    coverage::{Coverage, GlyphCache, Rasterizer},
};
use rustc_hash::FxHashMap;
use std::sync::Arc;

use crate::device::{color, fill_rule};
use hayro_interpret::font::{Glyph, GlyphRun, OutlineGlyph};
use hayro_interpret::hayro_cmap::WritingMode;
use hayro_interpret::hayro_syntax::Pdf;
use hayro_interpret::util::TransformExt;
use hayro_interpret::{
    BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps,
    InterpreterCache, InterpreterSettings, Paint, RenderContent, SoftMask, interpret_page,
};
use vello::kurbo::{Affine, BezPath, Rect, Shape};
use vello::peniko::{Color, Fill};

pub(crate) enum Op {
    Glyph {
        index: usize,
        transform: Affine,
        color: Color,
        rgba: u32,
        horizontal: bool,
    },
    Path(Box<Path>),
    Clip(BezPath, Fill),
    Rect(Rect),
    Pop,
}

pub(crate) struct Path {
    pub path: BezPath,
    pub bbox: Rect,
    pub rect: Option<Rect>,
    pub transform: Affine,
    pub color: Color,
    pub mode: DrawMode,
}

/// Pages needing compositing other than solid source-over go through the full PDF renderer.
#[derive(Default)]
pub(crate) struct Page {
    pub ops: Vec<Op>,
    pub glyphs: Vec<OutlineGlyph>,
    pub glyph_keys: Vec<u128>,
    ids: FxHashMap<u128, usize>,
    complex: bool,
    stroked_text: bool,
}

impl Page {
    pub(crate) fn read_content<'a>(
        pdf: &'a Pdf,
        index: usize,
        cache: &InterpreterCache<'a>,
        render_content: RenderContent,
    ) -> Drawing {
        let page = &pdf.pages()[index];
        let (w, h) = page.render_dimensions();
        let mut list = Self::default();

        let mut ctx = Context::new(
            page.initial_transform(true).to_kurbo(),
            Rect::new(0., 0., w.into(), h.into()),
            cache,
            page.xref(),
            InterpreterSettings {
                render_content,
                ..Default::default()
            },
        );
        interpret_page(page, &mut ctx, &mut list);
        list.ids = FxHashMap::default();
        if list.complex {
            Drawing::Full {
                stroked_text: list.stroked_text,
            }
        } else {
            Drawing::Simple(Box::new((list, Rasterizer::default())))
        }
    }

    fn read<'a>(pdf: &'a Pdf, index: usize, cache: &InterpreterCache<'a>) -> Drawing {
        Self::read_content(pdf, index, cache, RenderContent::all())
    }

    fn mark_complex(&mut self) {
        if !self.complex {
            self.complex = true;
            self.ops.clear();
            self.glyphs.clear();
            self.glyph_keys.clear();
            self.ids.clear();
        }
    }

    fn solid(&mut self, props: &DrawProps<'_>) -> Option<Color> {
        if self.complex {
            return None;
        }
        if let Paint::Color(c) = &props.paint
            && props.soft_mask.is_none()
            && props.blend_mode == BlendMode::Normal
        {
            return Some(color(&c.to_rgba()));
        }
        self.mark_complex();
        None
    }
}

impl<'a> Device<'a> for Page {
    fn draw_path(&mut self, path: &BezPath, props: DrawProps<'a>, mode: &DrawMode) {
        if self.complex {
            return;
        }
        if let Some(color) = self.solid(&props) {
            let rect = crate::device::rectangle(path);
            let bbox = rect.unwrap_or_else(|| path.bounding_box());
            self.ops.push(Op::Path(Box::new(Path {
                path: path.clone(),
                bbox,
                rect,
                transform: props.transform,
                color,
                mode: mode.clone(),
            })));
        }
    }
    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, mode: &DrawMode) {
        if matches!(mode, DrawMode::Invisible) {
            return;
        }
        if !matches!(mode, DrawMode::Fill(_)) {
            self.mark_complex();
            self.stroked_text = true;
            return;
        }
        if self.complex {
            return;
        }
        let Some(color) = self.solid(&props) else {
            return;
        };
        let horizontal = run.writing_mode() == WritingMode::Horizontal;
        let rgba = u32::from_le_bytes(color.to_rgba8().to_u8_array());
        for glyph in run.glyphs() {
            match &**glyph {
                Glyph::Outline(g) => {
                    let gkey = g.identifier().glyph_key();
                    let index = *self.ids.entry(gkey).or_insert_with(|| {
                        self.glyphs.push(g.clone());
                        self.glyph_keys.push(gkey);
                        self.glyphs.len() - 1
                    });
                    self.ops.push(Op::Glyph {
                        index,
                        transform: props.transform * glyph.transform(),
                        color,
                        rgba,
                        horizontal,
                    });
                }
                Glyph::Type3(g) => {
                    g.interpret(self, props.transform, glyph.transform(), &props.paint)
                }
            }
        }
    }
    fn push_clip_path(&mut self, clip: &ClipPath) {
        if self.complex {
            return;
        }
        if let Some(rect) = crate::device::rectangle(&clip.path) {
            self.push_clip_rect(&rect);
            return;
        }
        self.ops
            .push(Op::Clip(clip.path.clone(), fill_rule(clip.fill)));
    }
    fn push_clip_rect(&mut self, rect: &Rect) {
        if self.complex {
            return;
        }
        self.ops.push(Op::Rect(*rect));
    }
    fn pop_clip(&mut self) {
        if self.complex {
            return;
        }
        self.ops.push(Op::Pop);
    }
    fn push_transparency_group(
        &mut self,
        opacity: f32,
        mask: Option<SoftMask<'a>>,
        mode: BlendMode,
        _: bool,
        knockout: bool,
    ) {
        if opacity != 1. || mask.is_some() || mode != BlendMode::Normal || knockout {
            self.mark_complex();
        }
    }
    fn pop_transparency_group(&mut self) {}
    fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {
        self.mark_complex();
    }
}

/// Keep the font programs (which have thread-local state) on the interpreter
/// thread. Only final coverage, never a substitute zoom, crosses to the host.
pub(crate) struct Request {
    pub size: (u32, u32),
    pub visible: Vec<(usize, Rect)>,
    pub zoom: f64,
    pub origin: vello::kurbo::Vec2,
}

pub(crate) enum Drawing {
    Simple(Box<(Page, Rasterizer)>),
    Full { stroked_text: bool },
}

const MAX_CACHED_PAGES: usize = 24;

#[derive(Default)]
struct Cache {
    pages: FxHashMap<usize, Drawing>,
    glyphs: GlyphCache,
}

impl Cache {
    #[cfg(not(target_arch = "wasm32"))]
    fn page<'a>(&mut self, pdf: &'a Pdf, cache: &InterpreterCache<'a>, i: usize) -> &mut Drawing {
        self.pages
            .entry(i)
            .or_insert_with(|| Page::read(pdf, i, cache))
    }

    fn evict_distant(&mut self, request: &Request) {
        if self.pages.len() <= MAX_CACHED_PAGES {
            return;
        }
        let center = request.visible.first().map_or(0, |p| p.0);
        let mut keys: Vec<usize> = self.pages.keys().copied().collect();
        keys.sort_unstable_by_key(|&k| k.abs_diff(center));
        for k in keys.into_iter().skip(MAX_CACHED_PAGES) {
            self.pages.remove(&k);
        }
    }

    fn prepare<'a>(
        &mut self,
        pdf: &'a Pdf,
        cache: &InterpreterCache<'a>,
        request: &Request,
        mut coverage: Coverage,
    ) -> Coverage {
        coverage.reset(request);
        self.evict_distant(request);
        for &(i, paper) in &request.visible {
            match self
                .pages
                .entry(i)
                .or_insert_with(|| Page::read(pdf, i, cache))
            {
                Drawing::Simple(pair) => pair.1.page(
                    &mut coverage,
                    &pair.0,
                    &mut self.glyphs,
                    paper,
                    request.zoom,
                ),
                Drawing::Full { stroked_text } => coverage.complex.push((i, paper, *stroked_text)),
            }
        }
        coverage
    }
}

struct OwnedWorkerPdf {
    interpreter: InterpreterCache<'static>,
    pdf: Arc<Pdf>,
}

impl OwnedWorkerPdf {
    fn new(pdf: Arc<Pdf>) -> Self {
        Self {
            interpreter: InterpreterCache::new(),
            pdf,
        }
    }

    fn with<R>(&self, f: impl for<'a> FnOnce(&'a Pdf, &InterpreterCache<'a>) -> R) -> R {
        // SAFETY: `self.pdf` is heap-stable behind `Arc` and declared after
        // `self.interpreter`, so `interpreter` drops before `pdf`.
        let pdf: &'static Pdf = unsafe { &*Arc::as_ptr(&self.pdf) };
        f(pdf, &self.interpreter)
    }
}

#[cfg(not(target_arch = "wasm32"))]
enum WorkerCommand {
    Prepare(Request, Coverage),
    ReleasePdf,
    SetPdf(Arc<Pdf>, Option<Vec<usize>>),
}

#[cfg(not(target_arch = "wasm32"))]
enum WorkerReply {
    Prepared(Coverage),
    Released,
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct Pages {
    jobs: std::sync::mpsc::SyncSender<WorkerCommand>,
    result: std::sync::mpsc::Receiver<WorkerReply>,
}

#[cfg(not(target_arch = "wasm32"))]
impl Pages {
    pub fn new(pdf: Arc<Pdf>) -> Self {
        let (jobs, todo) = std::sync::mpsc::sync_channel::<WorkerCommand>(1);
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut cache = Cache::default();
            let mut pdf_holder: Option<OwnedWorkerPdf> = Some(OwnedWorkerPdf::new(pdf));
            let mut next = todo.recv();
            'jobs: while let Ok(cmd) = next {
                match cmd {
                    WorkerCommand::ReleasePdf => {
                        pdf_holder = None;
                        if done.send(WorkerReply::Released).is_err() {
                            break;
                        }
                        next = todo.recv();
                        continue;
                    }
                    WorkerCommand::SetPdf(new_pdf, dirty_pages) => {
                        match dirty_pages {
                            Some(pages) => {
                                for p in pages {
                                    cache.pages.remove(&p);
                                }
                            }
                            None => cache.pages.clear(),
                        }
                        pdf_holder = Some(OwnedWorkerPdf::new(new_pdf));
                        next = todo.recv();
                        continue;
                    }
                    WorkerCommand::Prepare(request, coverage) => {
                        let Some(ref owned) = pdf_holder else {
                            break;
                        };
                        let ready = owned.with(|pdf, interpreter| {
                            cache.prepare(pdf, interpreter, &request, coverage)
                        });
                        if done.send(WorkerReply::Prepared(ready)).is_err() {
                            break;
                        }
                        if let (Some(&(first, _)), Some(&(last, _))) =
                            (request.visible.first(), request.visible.last())
                        {
                            // Wait briefly before prefetching off-screen pages so active
                            // scrolling, page-downs, and zooming never block behind prefetch.
                            match todo.recv_timeout(std::time::Duration::from_millis(4)) {
                                Ok(job) => {
                                    next = Ok(job);
                                    continue 'jobs;
                                }
                                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break 'jobs,
                                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                            }
                            let page_count = owned.pdf.pages().len();
                            for i in (last + 1..(last + 4).min(page_count))
                                .chain((first.saturating_sub(2)..first).rev())
                            {
                                match todo.try_recv() {
                                    Ok(job) => {
                                        next = Ok(job);
                                        continue 'jobs;
                                    }
                                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                                        break 'jobs;
                                    }
                                    Err(std::sync::mpsc::TryRecvError::Empty) => {}
                                }
                                if !cache.pages.contains_key(&i) {
                                    let is_simple = owned.with(|pdf, interpreter| {
                                        matches!(
                                            cache.page(pdf, interpreter, i),
                                            Drawing::Simple(_)
                                        )
                                    });
                                    if is_simple {
                                        match todo.try_recv() {
                                            Ok(job) => {
                                                next = Ok(job);
                                                continue 'jobs;
                                            }
                                            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                                                break 'jobs;
                                            }
                                            Err(std::sync::mpsc::TryRecvError::Empty) => {}
                                        }
                                        if let Some(Drawing::Simple(pair)) = cache.pages.get_mut(&i)
                                        {
                                            pair.1.fit(&pair.0, &mut cache.glyphs, request.zoom);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                next = todo.recv();
            }
        });
        Self { jobs, result }
    }

    pub fn release_pdf(&mut self) {
        if self.jobs.send(WorkerCommand::ReleasePdf).is_ok() {
            let _ = self.result.recv();
        }
    }

    pub fn set_pdf(&mut self, pdf: Arc<Pdf>, dirty_pages: Option<Vec<usize>>) {
        let _ = self.jobs.send(WorkerCommand::SetPdf(pdf, dirty_pages));
    }

    pub fn prepare(
        &mut self,
        _pdf: &Pdf,
        request: Request,
        coverage: Coverage,
    ) -> Result<Coverage, RenderError> {
        self.jobs
            .send(WorkerCommand::Prepare(request, coverage))
            .map_err(|_| RenderError::WorkerStopped)?;
        match self.result.recv() {
            Ok(WorkerReply::Prepared(cov)) => Ok(cov),
            _ => Err(RenderError::WorkerStopped),
        }
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) struct Pages {
    cache: Cache,
    owned: Option<OwnedWorkerPdf>,
}

#[cfg(target_arch = "wasm32")]
impl Pages {
    pub fn new(pdf: Arc<Pdf>) -> Self {
        Self {
            cache: Cache::default(),
            owned: Some(OwnedWorkerPdf::new(pdf)),
        }
    }
    pub fn release_pdf(&mut self) {
        self.owned = None;
    }
    pub fn set_pdf(&mut self, pdf: Arc<Pdf>, dirty_pages: Option<Vec<usize>>) {
        match dirty_pages {
            Some(pages) => {
                for p in pages {
                    self.cache.pages.remove(&p);
                }
            }
            None => self.cache.pages.clear(),
        }
        self.owned = Some(OwnedWorkerPdf::new(pdf));
    }
    pub fn prepare(
        &mut self,
        _pdf: &Pdf,
        request: Request,
        coverage: Coverage,
    ) -> Result<Coverage, RenderError> {
        let Some(ref owned) = self.owned else {
            return Err(RenderError::WorkerStopped);
        };
        Ok(owned.with(|pdf, interpreter| self.cache.prepare(pdf, interpreter, &request, coverage)))
    }
}
