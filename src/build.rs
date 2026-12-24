//! Retain PDF operations in points. Nothing in this cache depends on zoom.
use crate::{
    RenderError,
    coverage::{Coverage, GlyphCache, Rasterizer},
};
use rustc_hash::FxHashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::device::{color, fill_rule};
use crate::fonts::{Faces, FontGlyph};
use crate::laid::{Laid, glyph_transform};
use feuillet_page::{DisplayList, Op as ListOp, PathPaint};
use hayro_interpret::font::{Glyph, GlyphRun, HintingCache, OutlineGlyph};
use hayro_interpret::hayro_cmap::WritingMode;
use hayro_interpret::hayro_syntax::Pdf;
use hayro_interpret::util::TransformExt;
use hayro_interpret::{
    BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, FillRule, Image, ImageDrawProps,
    InterpreterCache, InterpreterSettings, Paint, RenderContent, SoftMask, StrokeProps,
    interpret_page,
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
    /// From a display list: a stroke is never thinner than
    /// [`MIN_PATH_STROKE`](crate::device::MIN_PATH_STROKE), as the full
    /// renderer draws it ([`crate::device::listed_stroke`]).
    pub listed: bool,
}

/// A glyph outline on a page: a PDF font's, or a display list's font.
#[derive(Clone)]
pub(crate) enum PageGlyph {
    Pdf(OutlineGlyph),
    Font(FontGlyph),
}

impl PageGlyph {
    /// The outline for 1000 units per em, y up.
    pub(crate) fn outline(&self) -> BezPath {
        match self {
            Self::Pdf(glyph) => glyph.outline(),
            Self::Font(glyph) => glyph.outline(),
        }
    }

    /// The outline hinted at `ppem`, or `None` if its font can't be hinted.
    pub(crate) fn hinted_outline(&self, ppem: f32, hinting: &HintingCache) -> Option<BezPath> {
        match self {
            Self::Pdf(glyph) => glyph.hinted_outline(ppem, hinting),
            Self::Font(glyph) => glyph.hinted_outline(ppem),
        }
    }
}

/// Pages needing compositing other than solid source-over go through the full PDF renderer.
#[derive(Default)]
pub(crate) struct Page {
    pub ops: Vec<Op>,
    pub glyphs: Vec<PageGlyph>,
    pub glyph_keys: Vec<u128>,
    ids: FxHashMap<u128, usize>,
    complex: bool,
}

impl Page {
    pub(crate) fn read_content<'a>(
        pdf: &'a Pdf,
        index: usize,
        cache: &InterpreterCache<'a>,
        render_content: RenderContent,
    ) -> Drawing {
        Self::read_content_cancellable(pdf, index, cache, render_content, None)
            .expect("uncancellable read_content cannot be cancelled")
    }

    pub(crate) fn read_content_cancellable<'a>(
        pdf: &'a Pdf,
        index: usize,
        cache: &InterpreterCache<'a>,
        render_content: RenderContent,
        cancel: Option<Arc<AtomicBool>>,
    ) -> Result<Drawing, ()> {
        if cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(());
        }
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
                cancel: cancel.clone(),
                ..Default::default()
            },
        );
        interpret_page(page, &mut ctx, &mut list);
        if cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(());
        }
        list.ids = FxHashMap::default();
        Ok(if list.complex {
            Drawing::Full
        } else {
            Drawing::Simple(Box::new((list, Rasterizer::default())))
        })
    }

    fn read<'a>(pdf: &'a Pdf, index: usize, cache: &InterpreterCache<'a>) -> Drawing {
        Self::read_content(pdf, index, cache, RenderContent::all())
    }

    /// A display list's page: simple unless it draws an image, which only the
    /// full renderer composites, or a stroke whose two ends are capped
    /// differently, which the simple one draws with one cap.
    pub(crate) fn from_list(list: &DisplayList, faces: &Faces) -> Drawing {
        if list.ops.iter().any(|op| match op {
            ListOp::Image(_) => true,
            ListOp::Path(path) => matches!(
                &path.paint,
                PathPaint::Stroke(stroke) if stroke.start_cap != stroke.end_cap
            ),
            _ => false,
        }) {
            return Drawing::Full;
        }
        let mut page = Self::default();
        for op in &list.ops {
            match op {
                ListOp::Glyphs(run) => {
                    let Some(face) = faces.face(&run.font, &run.coords) else {
                        continue;
                    };
                    let rgba = u32::from_le_bytes(run.color.to_rgba8().to_u8_array());
                    for glyph in &run.glyphs {
                        let glyph_font = face.glyph(glyph.id);
                        let key = glyph_font.key();
                        let index = *page.ids.entry(key).or_insert_with(|| {
                            page.glyphs.push(PageGlyph::Font(glyph_font));
                            page.glyph_keys.push(key);
                            page.glyphs.len() - 1
                        });
                        page.ops.push(Op::Glyph {
                            index,
                            transform: glyph_transform(run, glyph),
                            color: run.color,
                            rgba,
                            horizontal: true,
                        });
                    }
                }
                ListOp::Rect { rect, color } => page.ops.push(Op::Path(Box::new(Path {
                    path: rect.to_path(0.1),
                    bbox: *rect,
                    rect: Some(*rect),
                    transform: Affine::IDENTITY,
                    color: *color,
                    mode: DrawMode::Fill(FillRule::NonZero),
                    listed: true,
                }))),
                ListOp::Path(path) => {
                    let mode = match &path.paint {
                        PathPaint::Fill(Fill::NonZero) => DrawMode::Fill(FillRule::NonZero),
                        PathPaint::Fill(Fill::EvenOdd) => DrawMode::Fill(FillRule::EvenOdd),
                        PathPaint::Stroke(stroke) => DrawMode::Stroke(StrokeProps {
                            line_width: stroke.width as f32,
                            line_cap: stroke.start_cap,
                            line_join: stroke.join,
                            miter_limit: stroke.miter_limit as f32,
                            dash_array: stroke.dash_pattern.iter().map(|&d| d as f32).collect(),
                            dash_offset: stroke.dash_offset as f32,
                        }),
                    };
                    let rect = match path.paint {
                        PathPaint::Fill(_) => crate::device::rectangle(&path.path),
                        PathPaint::Stroke(_) => None,
                    };
                    page.ops.push(Op::Path(Box::new(Path {
                        bbox: rect.unwrap_or_else(|| path.path.bounding_box()),
                        rect,
                        path: path.path.clone(),
                        transform: path.transform,
                        color: path.color,
                        mode,
                        listed: true,
                    })));
                }
                ListOp::PushClip(rect) => page.ops.push(Op::Rect(*rect)),
                ListOp::PopClip => page.ops.push(Op::Pop),
                ListOp::Image(_) => unreachable!("pages with images are drawn in full"),
            }
        }
        page.ids = FxHashMap::default();
        Drawing::Simple(Box::new((page, Rasterizer::default())))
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
                listed: false,
            })));
        }
    }
    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, mode: &DrawMode) {
        if matches!(mode, DrawMode::Invisible) {
            return;
        }
        if !matches!(mode, DrawMode::Fill(_)) || run.is_stroked_or_clipped() {
            self.mark_complex();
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
                        self.glyphs.push(PageGlyph::Pdf(g.clone()));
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
    pub paper: Color,
}

pub(crate) enum Drawing {
    Simple(Box<(Page, Rasterizer)>),
    Full,
}

const MAX_CACHED_PAGES: usize = 24;

#[derive(Default)]
struct Cache {
    pages: FxHashMap<usize, Drawing>,
    glyphs: GlyphCache,
}

impl Cache {
    #[cfg(not(target_arch = "wasm32"))]
    fn page(&mut self, i: usize, read: impl FnOnce(usize) -> Drawing) -> &mut Drawing {
        self.pages.entry(i).or_insert_with(|| read(i))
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

    fn prepare(
        &mut self,
        mut read: impl FnMut(usize) -> Drawing,
        request: &Request,
        mut coverage: Coverage,
    ) -> Coverage {
        coverage.reset(request);
        self.evict_distant(request);
        for &(i, paper) in &request.visible {
            match self.pages.entry(i).or_insert_with(|| read(i)) {
                Drawing::Simple(pair) => pair.1.page(
                    &mut coverage,
                    &pair.0,
                    &mut self.glyphs,
                    paper,
                    request.zoom,
                ),
                Drawing::Full => coverage.complex.push((i, paper)),
            }
        }
        coverage
    }
}

/// What a viewer's pages come from.
pub(crate) enum Origin {
    Pdf(Arc<Pdf>),
    Laid(Arc<Laid>),
}

/// What the worker reads pages from.
enum Holder {
    Pdf(OwnedWorkerPdf),
    Laid(Arc<Laid>),
}

impl Holder {
    fn new(origin: Origin) -> Self {
        match origin {
            Origin::Pdf(pdf) => Self::Pdf(OwnedWorkerPdf::new(pdf)),
            Origin::Laid(laid) => Self::Laid(laid),
        }
    }

    fn prepare(&self, cache: &mut Cache, request: &Request, coverage: Coverage) -> Coverage {
        match self {
            Self::Pdf(owned) => owned.with(|pdf, interpreter| {
                cache.prepare(|i| Page::read(pdf, i, interpreter), request, coverage)
            }),
            Self::Laid(laid) => cache.prepare(|i| laid.read(i), request, coverage),
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn page_count(&self) -> usize {
        match self {
            Self::Pdf(owned) => owned.pdf.pages().len(),
            Self::Laid(laid) => laid.source.page_count(),
        }
    }

    /// Reads a page into the cache, returning whether it is simple.
    #[cfg(not(target_arch = "wasm32"))]
    fn read(&self, cache: &mut Cache, i: usize) -> bool {
        match self {
            Self::Pdf(owned) => owned.with(|pdf, interpreter| {
                matches!(
                    cache.page(i, |i| Page::read(pdf, i, interpreter)),
                    Drawing::Simple(_)
                )
            }),
            Self::Laid(laid) => matches!(cache.page(i, |i| laid.read(i)), Drawing::Simple(_)),
        }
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
    pub fn new(origin: Origin) -> Self {
        let (jobs, todo) = std::sync::mpsc::sync_channel::<WorkerCommand>(1);
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut cache = Cache::default();
            let mut holder: Option<Holder> = Some(Holder::new(origin));
            let mut next = todo.recv();
            'jobs: while let Ok(cmd) = next {
                match cmd {
                    WorkerCommand::ReleasePdf => {
                        holder = None;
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
                        holder = Some(Holder::Pdf(OwnedWorkerPdf::new(new_pdf)));
                        next = todo.recv();
                        continue;
                    }
                    WorkerCommand::Prepare(request, coverage) => {
                        let Some(ref owned) = holder else {
                            break;
                        };
                        let ready = owned.prepare(&mut cache, &request, coverage);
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
                            let page_count = owned.page_count();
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
                                    let is_simple = owned.read(&mut cache, i);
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
    owned: Option<Holder>,
}

#[cfg(target_arch = "wasm32")]
impl Pages {
    pub fn new(origin: Origin) -> Self {
        Self {
            cache: Cache::default(),
            owned: Some(Holder::new(origin)),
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
        self.owned = Some(Holder::Pdf(OwnedWorkerPdf::new(pdf)));
    }
    pub fn prepare(
        &mut self,
        request: Request,
        coverage: Coverage,
    ) -> Result<Coverage, RenderError> {
        let Some(ref owned) = self.owned else {
            return Err(RenderError::WorkerStopped);
        };
        Ok(owned.prepare(&mut self.cache, &request, coverage))
    }
}
