//! Opens a PDF in a window.
//!
//! cargo run --release --example view -- paper.pdf
//!
//! Scroll with the wheel, the arrow keys, Page Up and Page Down, Home and End. Zoom with
//! the buttons, a pinch, Ctrl and the wheel or + and -. Press 0 to fit the width.
//! Tab or Shift-Tab moves between the page and the buttons. Enter or Space
//! activates a focused button, and Escape returns focus to the page.

use std::error::Error;
use std::sync::Arc;

use feuillet::kurbo::{Point, Vec2};
use feuillet::{Document, MAX_ZOOM, MIN_ZOOM, Viewer, wgpu};
use winit::application::ApplicationHandler;
use winit::dpi::PhysicalPosition;
use winit::event::{ElementState, MouseButton, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::keyboard::{Key, ModifiersState, NamedKey};
use winit::window::{CursorIcon, Window, WindowId};

/// How far one notch of the wheel or one press of an arrow key scrolls, in pixels.
const STEP: f64 = 60.0;

// The blit reads the page one-to-one, then draws two 36-point buttons without
// touching the viewer's cached pixels. The buttons' center is in device pixels and the
// pointer is in points from it.
const DISPLAY: &str = r#"
@group(0) @binding(0) var page: texture_2d<f32>;
@group(0) @binding(1) var<uniform> controls: array<vec4f, 2>;

@vertex fn vertex(@builtin(vertex_index) i: u32) -> @builtin(position) vec4f {
    let corners = array(vec2f(-1, -1), vec2f(3, -1), vec2f(-1, 3));
    return vec4f(corners[i], 0, 1);
}

@fragment fn fragment(@builtin(position) p: vec4f) -> @location(0) vec4f {
    let paper = textureLoad(page, vec2i(p.xy), 0);
    let scale = controls[0].z;
    let pt = (p.xy - controls[0].xy) / scale;
    if abs(pt.x) > 48 || abs(pt.y) > 30 { return paper; }

    // Distance to a rounded rectangle around both buttons.
    let d = abs(pt) - vec2f(26, 8);
    let edge = length(max(d, vec2f(0))) + min(max(d.x, d.y), 0.0) - 10;
    let shadow = 0.22 * exp(-0.28 * max(edge, 0.0));
    let light = controls[0].w * exp(-dot(pt - controls[1].xy, pt - controls[1].xy) / 340);
    // The last two components identify the focused and disabled button.
    let side = select(-1.0, 1.0, pt.x >= 0);
    let disabled = controls[1].w == side;
    let fill = vec3f(0.13, 0.14, 0.16) + select(light, 0.0, disabled);
    let q = abs(vec2f(abs(pt.x) - 18, pt.y));
    let icon = min(max(q.x - 7, q.y - 1), select(8.0, max(q.y - 7, q.x - 1), pt.x > 0));
    let glyph = select(vec3f(1), vec3f(0.55), disabled);
    var ink = mix(fill, glyph, saturate(0.5 - icon * scale));
    if controls[1].z == side {
        let ring = abs(length(q) - 14.0) - 1.0;
        ink = mix(ink, vec3f(0.5, 0.81, 1.0), saturate(0.5 - ring * scale));
    }
    return vec4f(mix(paper.rgb * (1 - shadow), ink, saturate(0.5 - edge * scale)), 1);
}
"#;

fn display_pipeline(device: &wgpu::Device, format: wgpu::TextureFormat) -> wgpu::RenderPipeline {
    let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
        label: None,
        source: wgpu::ShaderSource::Wgsl(DISPLAY.into()),
    });
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: None,
        layout: None,
        vertex: wgpu::VertexState {
            module: &shader,
            entry_point: None,
            compilation_options: Default::default(),
            buffers: &[],
        },
        fragment: Some(wgpu::FragmentState {
            module: &shader,
            entry_point: None,
            compilation_options: Default::default(),
            targets: &[Some(format.into())],
        }),
        primitive: Default::default(),
        depth_stencil: None,
        multisample: Default::default(),
        multiview_mask: None,
        cache: None,
    })
}

#[derive(Clone, Copy, PartialEq)]
enum Zoom {
    In = 1,
    Out = -1,
}

impl Zoom {
    fn disabled(zoom: f64) -> Option<Self> {
        if zoom >= MAX_ZOOM {
            Some(Self::In)
        } else if zoom <= MIN_ZOOM {
            Some(Self::Out)
        } else {
            None
        }
    }

    fn apply(self, viewer: &mut Viewer, center: Point) {
        if Self::disabled(viewer.zoom()) == Some(self) {
            return;
        }
        let factor = if self == Self::In { 1.25 } else { 0.8 };
        let zoom = viewer.zoom() * factor;
        viewer.zoom_to(zoom, center);
    }
}

struct Gpu {
    window: Arc<Window>,
    surface: wgpu::Surface<'static>,
    config: wgpu::SurfaceConfiguration,
    device: wgpu::Device,
    queue: wgpu::Queue,
    pipeline: wgpu::RenderPipeline,
    controls: wgpu::Buffer,
    viewer: Viewer,
    cursor: Point,
    pressed: Option<Zoom>,
    focus: Option<Zoom>,
}

struct App {
    document: Option<Document>,
    gpu: Option<Gpu>,
    modifiers: ModifiersState,
}

impl Gpu {
    fn new(window: Arc<Window>, document: Document) -> Result<Self, Box<dyn Error>> {
        let instance = wgpu::Instance::default();
        let surface = instance.create_surface(window.clone())?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            // A machine with two GPUs would otherwise draw on the slower one.
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            ..Default::default()
        }))?;
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
                required_limits: adapter.limits(),
                ..Default::default()
            }))?;
        let size = window.inner_size();
        let mut config = surface
            .get_default_config(&adapter, size.width.max(1), size.height.max(1))
            .ok_or("the window cannot be drawn to by this GPU")?;
        // Vello already wrote sRGB bytes. Avoid a second sRGB encoding on presentation.
        config.format = surface
            .get_capabilities(&adapter)
            .formats
            .into_iter()
            .find(|format| {
                matches!(
                    format,
                    wgpu::TextureFormat::Rgba8Unorm | wgpu::TextureFormat::Bgra8Unorm
                )
            })
            .ok_or("no unorm surface format")?;
        surface.configure(&device, &config);
        let pipeline = display_pipeline(&device, config.format);
        let controls = device.create_buffer(&wgpu::BufferDescriptor {
            label: None,
            size: 32,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let mut viewer = Viewer::new(&device, document)?;
        viewer.resize(config.width, config.height);
        viewer.fit_width();
        Ok(Self {
            window,
            surface,
            config,
            device,
            queue,
            pipeline,
            controls,
            viewer,
            cursor: Point::ZERO,
            pressed: None,
            focus: None,
        })
    }

    fn buttons(&self) -> (Point, f64) {
        let width = f64::from(self.config.width);
        let height = f64::from(self.config.height);
        let scale = self
            .window
            .scale_factor()
            .min(width / 104.0)
            .min(height / 68.0);
        (
            Point::new(width - 52.0 * scale, height - 34.0 * scale).round(),
            scale,
        )
    }

    fn hovered(&self) -> Option<Zoom> {
        let (center, scale) = self.buttons();
        let p = (self.cursor - center) / scale;
        (p.x.abs() < 36.0 && p.y.abs() < 18.0).then_some(if p.x < 0.0 {
            Zoom::Out
        } else {
            Zoom::In
        })
    }

    fn update_controls(&self) {
        let hovered = self.hovered();
        let disabled = Zoom::disabled(self.viewer.zoom());
        self.window
            .set_cursor(if hovered.is_some() && hovered != disabled {
                CursorIcon::Pointer
            } else {
                CursorIcon::Default
            });
        let hint = match disabled.filter(|button| [hovered, self.focus].contains(&Some(*button))) {
            Some(Zoom::In) => " · Maximum zoom reached. Press - to zoom out.",
            Some(Zoom::Out) => " · Minimum zoom reached. Press + to zoom in.",
            None => "",
        };
        self.window.set_title(&format!(
            "libfeuillet: page {} of {}{hint}",
            self.viewer.page() + 1,
            self.viewer.page_count()
        ));
    }

    fn draw(&mut self) -> Result<(), Box<dyn Error>> {
        let frame = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(frame)
            | wgpu::CurrentSurfaceTexture::Suboptimal(frame) => frame,
            _ => {
                self.surface.configure(&self.device, &self.config);
                self.window.request_redraw();
                return Ok(());
            }
        };
        let (center, scale) = self.buttons();
        let cursor = (self.cursor - center) / scale;
        let disabled = Zoom::disabled(self.viewer.zoom());
        let light = match self.hovered().filter(|button| Some(*button) != disabled) {
            None => 0.0,
            Some(button) if self.pressed == Some(button) => 0.38,
            Some(_) => 0.18,
        };
        let side = |button: Option<Zoom>| button.map_or(0.0, |b| b as i8 as f64);
        let controls = [
            center.x,
            center.y,
            scale,
            light,
            cursor.x,
            cursor.y,
            side(self.focus),
            side(disabled),
        ];
        self.queue.write_buffer(
            &self.controls,
            0,
            bytemuck::cast_slice(&controls.map(|v| v as f32)),
        );
        let page = self.viewer.render(&self.device, &self.queue)?;
        let bindings = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &self.pipeline.get_bind_group_layout(0),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(
                        &page.create_view(&Default::default()),
                    ),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: self.controls.as_entire_binding(),
                },
            ],
        });
        let mut encoder = self.device.create_command_encoder(&Default::default());
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &frame.texture.create_view(&Default::default()),
                    depth_slice: None,
                    resolve_target: None,
                    ops: Default::default(),
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &bindings, &[]);
            pass.draw(0..3, 0..1);
        }
        self.queue.submit([encoder.finish()]);
        self.queue.present(frame);
        Ok(())
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let Some(document) = self.document.take() else {
            return;
        };
        let attributes = Window::default_attributes().with_title("libfeuillet");
        let gpu = event_loop
            .create_window(attributes)
            .map_err(Into::into)
            .and_then(|window| Gpu::new(Arc::new(window), document));
        match gpu {
            Ok(gpu) => self.gpu = Some(gpu),
            Err(error) => {
                eprintln!("{error}");
                event_loop.exit();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        let Some(gpu) = &mut self.gpu else {
            return;
        };
        let center = Point::new(
            f64::from(gpu.config.width) / 2.0,
            f64::from(gpu.config.height) / 2.0,
        );
        let page = (f64::from(gpu.config.height) - STEP).max(1.0);
        let zoom = gpu.viewer.zoom();
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Resized(size) => {
                gpu.config.width = size.width.max(1);
                gpu.config.height = size.height.max(1);
                gpu.surface.configure(&gpu.device, &gpu.config);
                gpu.viewer.resize(gpu.config.width, gpu.config.height);
            }
            WindowEvent::ModifiersChanged(modifiers) => {
                self.modifiers = modifiers.state();
                return;
            }
            WindowEvent::CursorMoved { position, .. } => {
                let previous = gpu.hovered();
                gpu.cursor = Point::new(position.x, position.y);
                if gpu.hovered() == previous {
                    if previous.is_some() {
                        gpu.window.request_redraw();
                    }
                    return;
                }
            }
            WindowEvent::CursorLeft { .. } | WindowEvent::Focused(false) => {
                gpu.pressed = None;
                gpu.cursor = Point::ZERO;
            }
            WindowEvent::MouseInput {
                button: MouseButton::Left,
                state,
                ..
            } => {
                if state.is_pressed() {
                    gpu.focus = None;
                    gpu.pressed = gpu
                        .hovered()
                        .filter(|button| Some(*button) != Zoom::disabled(zoom));
                } else if let Some(button) = gpu.pressed.take()
                    && gpu.hovered() == Some(button)
                {
                    button.apply(&mut gpu.viewer, center);
                }
            }
            WindowEvent::PinchGesture { delta, .. } if delta.is_finite() => {
                gpu.viewer.zoom_to(zoom * delta.exp(), gpu.cursor);
            }
            WindowEvent::MouseWheel { delta, .. } => {
                let delta = match delta {
                    MouseScrollDelta::LineDelta(x, y) => {
                        Vec2::new(f64::from(x), f64::from(y)) * STEP
                    }
                    MouseScrollDelta::PixelDelta(PhysicalPosition { x, y }) => Vec2::new(x, y),
                };
                if self.modifiers.control_key() {
                    gpu.viewer
                        .zoom_to(zoom * (delta.y / 400.0).exp(), gpu.cursor);
                } else {
                    gpu.viewer.scroll_by(-delta);
                }
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                let viewer = &mut gpu.viewer;
                match event.logical_key.as_ref() {
                    Key::Named(NamedKey::Tab) => {
                        gpu.focus = match (gpu.focus, self.modifiers.shift_key()) {
                            (None, false) | (Some(Zoom::In), true) => Some(Zoom::Out),
                            (None, true) | (Some(Zoom::Out), false) => Some(Zoom::In),
                            _ => None,
                        };
                    }
                    Key::Named(NamedKey::Escape) => gpu.focus = None,
                    Key::Named(key @ (NamedKey::Enter | NamedKey::Space)) => {
                        if let Some(button) = gpu.focus {
                            button.apply(viewer, center);
                        } else if key == NamedKey::Space {
                            viewer.scroll_by(Vec2::new(0.0, page));
                        }
                    }
                    Key::Named(NamedKey::ArrowDown) => viewer.scroll_by(Vec2::new(0.0, STEP)),
                    Key::Named(NamedKey::ArrowUp) => viewer.scroll_by(Vec2::new(0.0, -STEP)),
                    Key::Named(NamedKey::ArrowRight) => viewer.scroll_by(Vec2::new(STEP, 0.0)),
                    Key::Named(NamedKey::ArrowLeft) => viewer.scroll_by(Vec2::new(-STEP, 0.0)),
                    Key::Named(NamedKey::PageDown) => {
                        viewer.scroll_by(Vec2::new(0.0, page));
                    }
                    Key::Named(NamedKey::PageUp) => viewer.scroll_by(Vec2::new(0.0, -page)),
                    Key::Named(NamedKey::Home) => viewer.go_to(0),
                    Key::Named(NamedKey::End) => {
                        let last = viewer.page_count().saturating_sub(1);
                        viewer.go_to(last);
                    }
                    Key::Character("+" | "=") => Zoom::In.apply(viewer, center),
                    Key::Character("-") => Zoom::Out.apply(viewer, center),
                    Key::Character("0") => viewer.fit_width(),
                    _ => return,
                }
            }
            WindowEvent::RedrawRequested => {
                if let Err(error) = gpu.draw() {
                    eprintln!("{error}");
                    event_loop.exit();
                }
                return;
            }
            _ => return,
        }
        gpu.update_controls();
        gpu.window.request_redraw();
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let path = std::env::args().nth(1).ok_or("usage: view <file.pdf>")?;
    let mut app = App {
        document: Some(Document::new(std::fs::read(path)?)?),
        gpu: None,
        modifiers: ModifiersState::empty(),
    };
    EventLoop::new()?.run_app(&mut app)?;
    Ok(())
}
