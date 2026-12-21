//! Draw the sparse coverage as one instanced quad per run.
use crate::coverage::{Coverage, ROWS, SOLID};
use vello::wgpu::*;

pub(crate) struct Compositor {
    pipeline: RenderPipeline,
    viewport: Buffer,
    samples: Buffer,
    runs: Buffer,
    bind_group: BindGroup,
    quads: Vec<[u32; 4]>,
    alpha: Vec<u8>,
}

fn buffer(device: &Device, usage: BufferUsages, size: u64) -> Buffer {
    device.create_buffer(&BufferDescriptor {
        label: Some("feuillet coverage"),
        size,
        usage: usage | BufferUsages::COPY_DST,
        mapped_at_creation: false,
    })
}

fn upload(device: &Device, queue: &Queue, target: &mut Buffer, data: &[u8]) -> bool {
    let size = data.len() as u64;
    let reallocated = if size > target.size() {
        *target = buffer(device, target.usage(), size.next_power_of_two());
        true
    } else {
        false
    };
    if !data.is_empty() {
        queue.write_buffer(target, 0, data);
    }
    reallocated
}

fn make_bind_group(
    device: &Device,
    pipeline: &RenderPipeline,
    viewport: &Buffer,
    samples: &Buffer,
) -> BindGroup {
    device.create_bind_group(&BindGroupDescriptor {
        label: None,
        layout: &pipeline.get_bind_group_layout(0),
        entries: &[
            BindGroupEntry {
                binding: 0,
                resource: viewport.as_entire_binding(),
            },
            BindGroupEntry {
                binding: 1,
                resource: samples.as_entire_binding(),
            },
        ],
    })
}

impl Compositor {
    pub fn new(device: &Device) -> Self {
        let shader = device.create_shader_module(include_wgsl!("coverage.wgsl"));
        let pipeline = device.create_render_pipeline(&RenderPipelineDescriptor {
            label: Some("feuillet strips"),
            layout: None,
            vertex: VertexState {
                module: &shader,
                entry_point: Some("vertex"),
                compilation_options: Default::default(),
                buffers: &[Some(VertexBufferLayout {
                    array_stride: 16,
                    step_mode: VertexStepMode::Instance,
                    attributes: &vertex_attr_array![0=>Uint32x4],
                })],
            },
            primitive: PrimitiveState {
                topology: PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            fragment: Some(FragmentState {
                module: &shader,
                entry_point: Some("fragment"),
                compilation_options: Default::default(),
                targets: &[Some(ColorTargetState {
                    format: TextureFormat::Rgba8Unorm,
                    blend: Some(BlendState::ALPHA_BLENDING),
                    write_mask: ColorWrites::ALL,
                })],
            }),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        let viewport = buffer(device, BufferUsages::UNIFORM, 8);
        let samples = buffer(device, BufferUsages::STORAGE, 4);
        let runs = buffer(device, BufferUsages::VERTEX, 16);
        let bind_group = make_bind_group(device, &pipeline, &viewport, &samples);
        Self {
            pipeline,
            quads: Vec::new(),
            alpha: Vec::new(),
            viewport,
            samples,
            runs,
            bind_group,
        }
    }

    fn gather_bands(&mut self, data: &Coverage, y_min: i32, y_max: i32) {
        let mut total_alpha = 0usize;
        let mut total_runs = 0usize;
        for band in &data.bands {
            if band.runs.is_empty() || band.top + ROWS as i32 <= y_min || band.top >= y_max {
                continue;
            }
            total_alpha += band.storage.alphas.len();
            total_runs += band.runs.len();
        }
        self.alpha.reserve(total_alpha);
        self.quads.reserve(total_runs);

        for band in &data.bands {
            if band.runs.is_empty() || band.top + ROWS as i32 <= y_min || band.top >= y_max {
                continue;
            }
            let y_shift = (band.top + ROWS as i32) as u32;
            let base = (self.alpha.len() / 4) as u32;
            self.alpha.extend_from_slice(&band.storage.alphas);
            if band.top >= y_min && band.top + ROWS as i32 <= y_max {
                self.quads
                    .extend(band.runs.iter().map(|&[pos, w, offset, c]| {
                        [pos + (y_shift << 16), w, offset.saturating_add(base), c]
                    }));
            } else {
                for &[pos, w, offset, c] in &band.runs {
                    let sy = (pos >> 16) as i32 + band.top;
                    if sy + 4 <= y_min || sy >= y_max {
                        continue;
                    }
                    self.quads
                        .push([pos + (y_shift << 16), w, offset.saturating_add(base), c]);
                }
            }
        }
    }

    fn upload_buffers(
        &mut self,
        device: &Device,
        queue: &Queue,
        size: (u32, u32),
    ) -> Result<(), crate::RenderError> {
        let limits = device.limits();
        if (self.alpha.len() as u64).next_power_of_two() > limits.max_storage_buffer_binding_size
            || (self.quads.len() as u64 * 16).next_power_of_two() > limits.max_buffer_size
        {
            return Err(crate::RenderError::Coverage);
        }
        let (w, h) = size;
        queue.write_buffer(
            &self.viewport,
            0,
            bytemuck::cast_slice(&[w as f32, h as f32]),
        );
        let samples_grew = upload(device, queue, &mut self.samples, &self.alpha);
        if samples_grew {
            self.bind_group =
                make_bind_group(device, &self.pipeline, &self.viewport, &self.samples);
        }
        upload(
            device,
            queue,
            &mut self.runs,
            bytemuck::cast_slice(&self.quads),
        );
        Ok(())
    }

    pub fn draw(
        &mut self,
        device: &Device,
        queue: &Queue,
        target: &TextureView,
        data: &Coverage,
        clear: bool,
    ) -> Result<(), crate::RenderError> {
        self.quads.clear();
        self.alpha.clear();
        let (_, h) = data.size;
        self.gather_bands(data, 0, h as i32);
        if !clear && self.quads.is_empty() {
            return Ok(());
        }
        self.upload_buffers(device, queue, data.size)?;
        let mut encoder = device.create_command_encoder(&Default::default());
        let gray = if data.white { 1. } else { 82. / 255. };
        let load = if clear {
            LoadOp::Clear(Color {
                r: gray,
                g: gray,
                b: gray,
                a: 1.,
            })
        } else {
            LoadOp::Load
        };
        {
            let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: Some("feuillet"),
                color_attachments: &[Some(RenderPassColorAttachment {
                    view: target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: Operations {
                        load,
                        store: StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_pipeline(&self.pipeline);
            pass.set_vertex_buffer(0, self.runs.slice(..));
            pass.set_bind_group(0, &self.bind_group, &[]);
            pass.draw(0..4, 0..self.quads.len() as u32);
        }
        queue.submit([encoder.finish()]);
        Ok(())
    }

    /// Scroll fast path: copy unchanged rows from `prev` into `curr`, optionally
    /// copy a freshly rendered complex-page `strip` into the dirty band, and draw
    /// only the newly exposed horizontal strip with a scissor rect.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_shifted(
        &mut self,
        device: &Device,
        queue: &Queue,
        prev: &Texture,
        curr: &Texture,
        target: &TextureView,
        strip: Option<&Texture>,
        data: &Coverage,
        shift: i32,
    ) -> Result<(), crate::RenderError> {
        let (w, h) = data.size;
        let rows = shift.unsigned_abs();
        if rows == 0 || rows >= h {
            return self.draw(device, queue, target, data, strip.is_none());
        }
        let (src_y, dst_y, dirty_y0, dirty_y1) = if shift > 0 {
            (0, rows, 0, rows)
        } else {
            (rows, 0, h - rows, h)
        };
        let copy_h = h - rows;
        let dirty_h = dirty_y1 - dirty_y0;

        self.quads.clear();
        self.alpha.clear();
        if strip.is_none() {
            let bg = if data.white {
                u32::from_le_bytes([255, 255, 255, 255])
            } else {
                u32::from_le_bytes([82, 82, 82, 255])
            };
            let mut sy = dirty_y0;
            while sy < dirty_y1 {
                self.quads.push([(sy + ROWS as u32) << 16, w, SOLID, bg]);
                sy += 4;
            }
        }
        self.gather_bands(data, dirty_y0 as i32, dirty_y1 as i32);
        if !self.quads.is_empty() {
            self.upload_buffers(device, queue, data.size)?;
        }

        let mut encoder = device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_texture(
            TexelCopyTextureInfo {
                texture: prev,
                mip_level: 0,
                origin: Origin3d {
                    x: 0,
                    y: src_y,
                    z: 0,
                },
                aspect: TextureAspect::All,
            },
            TexelCopyTextureInfo {
                texture: curr,
                mip_level: 0,
                origin: Origin3d {
                    x: 0,
                    y: dst_y,
                    z: 0,
                },
                aspect: TextureAspect::All,
            },
            Extent3d {
                width: w,
                height: copy_h,
                depth_or_array_layers: 1,
            },
        );
        if let Some(strip) = strip {
            encoder.copy_texture_to_texture(
                TexelCopyTextureInfo {
                    texture: strip,
                    mip_level: 0,
                    origin: Origin3d::ZERO,
                    aspect: TextureAspect::All,
                },
                TexelCopyTextureInfo {
                    texture: curr,
                    mip_level: 0,
                    origin: Origin3d {
                        x: 0,
                        y: dirty_y0,
                        z: 0,
                    },
                    aspect: TextureAspect::All,
                },
                Extent3d {
                    width: w,
                    height: dirty_h,
                    depth_or_array_layers: 1,
                },
            );
        }
        if !self.quads.is_empty() {
            let mut pass = encoder.begin_render_pass(&RenderPassDescriptor {
                label: Some("feuillet"),
                color_attachments: &[Some(RenderPassColorAttachment {
                    view: target,
                    depth_slice: None,
                    resolve_target: None,
                    ops: Operations {
                        load: LoadOp::Load,
                        store: StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            pass.set_scissor_rect(0, dirty_y0, w, dirty_h);
            pass.set_pipeline(&self.pipeline);
            pass.set_vertex_buffer(0, self.runs.slice(..));
            pass.set_bind_group(0, &self.bind_group, &[]);
            pass.draw(0..4, 0..self.quads.len() as u32);
        }
        queue.submit([encoder.finish()]);
        Ok(())
    }
}
