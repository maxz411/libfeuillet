//! Retain PDF operations in points. Nothing in this cache depends on zoom.
use crate::{
    RenderError,
    coverage::{Coverage, Rasterizer},
};
use std::collections::HashMap;
use std::sync::Arc;

use crate::device::{color, fill_rule};
use hayro_interpret::font::{Glyph, GlyphRun, OutlineGlyph};
use hayro_interpret::hayro_cmap::WritingMode;
use hayro_interpret::hayro_syntax::Pdf;
use hayro_interpret::util::TransformExt;
use hayro_interpret::{
    BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps,
    InterpreterCache, InterpreterSettings, Paint, SoftMask, interpret_page,
};
use vello::kurbo::{Affine, BezPath, Rect};
use vello::peniko::{Color, Fill};

pub(crate) enum Op {
    Glyph {
        index: usize,
        transform: Affine,
        color: Color,
        horizontal: bool,
    },
    Path(Box<Path>),
    Clip(BezPath, Fill),
    Rect(Rect),
    Pop,
}

pub(crate) struct Path {
    pub path: BezPath,
    pub transform: Affine,
    pub color: Color,
    pub mode: DrawMode,
}

/// Pages needing compositing other than solid source-over go through the full PDF renderer.
#[derive(Default)]
pub(crate) struct Page {
    pub ops: Vec<Op>,
    pub glyphs: Vec<OutlineGlyph>,
    ids: HashMap<u128, usize>,
    complex: bool,
    stroked_text: bool,
}

impl Page {
    fn read<'a>(
        pdf: &'a Pdf,
        index: usize,
        cache: &InterpreterCache<'a>,
        settings: &InterpreterSettings,
    ) -> Drawing {
        let page = &pdf.pages()[index];
        let (w, h) = page.render_dimensions();
        let mut list = Self::default();

        let mut ctx = Context::new(
            page.initial_transform(true).to_kurbo(),
            Rect::new(0., 0., w.into(), h.into()),
            cache,
            page.xref(),
            settings.clone(),
        );
        interpret_page(page, &mut ctx, &mut list);
        list.ids = HashMap::new();
        if list.complex {
            Drawing::Full {
                stroked_text: list.stroked_text,
            }
        } else {
            Drawing::Simple(Box::new((list, Rasterizer::default())))
        }
    }

    fn solid(&mut self, props: &DrawProps<'_>) -> Option<Color> {
        if let Paint::Color(c) = &props.paint
            && props.soft_mask.is_none()
            && props.blend_mode == BlendMode::Normal
        {
            return Some(color(&c.to_rgba()));
        }
        self.complex = true;
        None
    }
}

impl<'a> Device<'a> for Page {
    fn draw_path(&mut self, path: &BezPath, props: DrawProps<'a>, mode: &DrawMode) {
        if let Some(color) = self.solid(&props) {
            self.ops.push(Op::Path(Box::new(Path {
                path: path.clone(),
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
            self.complex = true;
            self.stroked_text = true;
            return;
        }
        let Some(color) = self.solid(&props) else {
            return;
        };
        for glyph in run.glyphs() {
            match &**glyph {
                Glyph::Outline(g) => {
                    let index = *self
                        .ids
                        .entry(g.identifier().glyph_key())
                        .or_insert_with(|| {
                            self.glyphs.push(g.clone());
                            self.glyphs.len() - 1
                        });
                    self.ops.push(Op::Glyph {
                        index,
                        transform: props.transform * glyph.transform(),
                        color,
                        horizontal: run.writing_mode() == WritingMode::Horizontal,
                    });
                }
                Glyph::Type3(g) => {
                    g.interpret(self, props.transform, glyph.transform(), &props.paint)
                }
            }
        }
    }
    fn push_clip_path(&mut self, clip: &ClipPath) {
        if let Some(rect) = crate::device::rectangle(&clip.path) {
            self.push_clip_rect(&rect);
            return;
        }
        self.ops
            .push(Op::Clip(clip.path.clone(), fill_rule(clip.fill)));
    }
    fn push_clip_rect(&mut self, rect: &Rect) {
        self.ops.push(Op::Rect(*rect));
    }
    fn pop_clip(&mut self) {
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
        self.complex |= opacity != 1. || mask.is_some() || mode != BlendMode::Normal || knockout;
    }
    fn pop_transparency_group(&mut self) {}
    fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {
        self.complex = true;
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

enum Drawing {
    Simple(Box<(Page, Rasterizer)>),
    Full { stroked_text: bool },
}

struct Cache {
    pages: HashMap<usize, Drawing>,
    settings: InterpreterSettings,
}

impl Cache {
    fn new(settings: InterpreterSettings) -> Self {
        Self {
            pages: HashMap::new(),
            settings,
        }
    }
    fn page<'a>(&mut self, pdf: &'a Pdf, cache: &InterpreterCache<'a>, i: usize) -> &mut Drawing {
        self.pages
            .entry(i)
            .or_insert_with(|| Page::read(pdf, i, cache, &self.settings))
    }
    fn prepare<'a>(
        &mut self,
        pdf: &'a Pdf,
        cache: &InterpreterCache<'a>,
        request: &Request,
        mut coverage: Coverage,
    ) -> Coverage {
        coverage.reset(request);
        let start = request.visible.first().map_or(0, |p| p.0.saturating_sub(3));
        let end = request.visible.last().map_or(0, |p| p.0 + 4);
        self.pages.retain(|i, _| (start..end).contains(i));
        for &(i, paper) in &request.visible {
            match self.page(pdf, cache, i) {
                Drawing::Simple(pair) => pair.1.page(&mut coverage, &pair.0, paper, request.zoom),
                Drawing::Full { stroked_text } => coverage.complex.push((i, paper, *stroked_text)),
            }
        }
        coverage
    }
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct Pages {
    jobs: std::sync::mpsc::SyncSender<(Request, Coverage)>,
    result: std::sync::mpsc::Receiver<Coverage>,
}

#[cfg(not(target_arch = "wasm32"))]
impl Pages {
    pub fn new(pdf: Arc<Pdf>, settings: InterpreterSettings) -> Self {
        let (jobs, todo) = std::sync::mpsc::sync_channel::<(Request, Coverage)>(1);
        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut cache = Cache::new(settings);
            let interpreter = InterpreterCache::new();
            let mut next = todo.recv();
            'jobs: while let Ok((request, coverage)) = next {
                let ready = cache.prepare(&pdf, &interpreter, &request, coverage);
                if done.send(ready).is_err() {
                    break;
                }
                if let (Some(&(first, _)), Some(&(last, _))) =
                    (request.visible.first(), request.visible.last())
                {
                    for i in (last + 1..(last + 4).min(pdf.pages().len()))
                        .chain((first.saturating_sub(2)..first).rev())
                    {
                        match todo.try_recv() {
                            Ok(job) => {
                                next = Ok(job);
                                continue 'jobs;
                            }
                            Err(std::sync::mpsc::TryRecvError::Disconnected) => break 'jobs,
                            Err(std::sync::mpsc::TryRecvError::Empty) => {}
                        }
                        if !cache.pages.contains_key(&i)
                            && let Drawing::Simple(pair) = cache.page(&pdf, &interpreter, i)
                        {
                            pair.1.fit(&pair.0, request.zoom);
                        }
                    }
                }
                next = todo.recv();
            }
        });
        Self { jobs, result }
    }
    pub fn prepare(
        &mut self,
        _pdf: &Pdf,
        request: Request,
        coverage: Coverage,
    ) -> Result<Coverage, RenderError> {
        self.jobs
            .send((request, coverage))
            .map_err(|_| RenderError::WorkerStopped)?;
        self.result.recv().map_err(|_| RenderError::WorkerStopped)
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) struct Pages(Cache);

#[cfg(target_arch = "wasm32")]
impl Pages {
    pub fn new(_: Arc<Pdf>, settings: InterpreterSettings) -> Self {
        Self(Cache::new(settings))
    }
    pub fn prepare(
        &mut self,
        pdf: &Pdf,
        request: Request,
        coverage: Coverage,
    ) -> Result<Coverage, RenderError> {
        Ok(self
            .0
            .prepare(pdf, &InterpreterCache::new(), &request, coverage))
    }
}
