use bytemuck::{Pod, Zeroable};
use gpui::BackdropBlur;
use wgpu::{Device, Extent3d, TextureFormat, TextureUsages, TextureView};

const FRAME_USAGE: TextureUsages = TextureUsages::RENDER_ATTACHMENT
    .union(TextureUsages::COPY_SRC)
    .union(TextureUsages::TEXTURE_BINDING);

#[repr(C)]
#[derive(Clone, Copy, Pod, Zeroable)]
struct Params {
    source_size: [f32; 2],
    output_size: [f32; 2],
    copy_origin: [f32; 2],
    offset: f32,
    opacity: f32,
    bounds: [f32; 4],
    corners: [f32; 4],
    downsample: u32,
    composite: u32,
    padding: [u32; 2],
}

struct Step {
    source: TextureView,
    original: TextureView,
    params: wgpu::Buffer,
    group: wgpu::BindGroup,
}

pub(crate) struct Kawase {
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    blitter: wgpu::util::TextureBlitter,
    frame: TextureView,
    levels: Vec<TextureView>,
    steps: Vec<Step>,
    next_step: usize,
}

fn extent([width, height]: [u32; 2]) -> Extent3d {
    Extent3d {
        width,
        height,
        depth_or_array_layers: 1,
    }
}

fn texture(
    device: &Device,
    format: TextureFormat,
    size: Extent3d,
    usage: TextureUsages,
) -> TextureView {
    device
        .create_texture(&wgpu::TextureDescriptor {
            label: Some("kawase_texture"),
            size,
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage,
            view_formats: &[],
        })
        .create_view(&Default::default())
}

impl Kawase {
    pub fn supported(device: &Device, format: TextureFormat) -> bool {
        let features = format.guaranteed_format_features(device.features());
        features
            .allowed_usages
            .contains(FRAME_USAGE | TextureUsages::COPY_DST)
            && features
                .flags
                .contains(wgpu::TextureFormatFeatureFlags::FILTERABLE)
    }

    pub fn new(device: &Device, target: &wgpu::Texture) -> Self {
        let format = target.format();
        let shader = device.create_shader_module(wgpu::include_wgsl!("kawase.wgsl"));
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("dual_kawase"),
            layout: None,
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs_main"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs_main"),
                compilation_options: Default::default(),
                targets: &[Some(wgpu::ColorTargetState {
                    format,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
            }),
            primitive: Default::default(),
            depth_stencil: None,
            multisample: Default::default(),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("kawase_linear_clamp"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });

        Self {
            layout: pipeline.get_bind_group_layout(0),
            pipeline,
            sampler,
            blitter: wgpu::util::TextureBlitter::new(device, format),
            frame: texture(device, format, target.size(), FRAME_USAGE),
            levels: Vec::new(),
            steps: Vec::new(),
            next_step: 0,
        }
    }

    pub fn begin_frame(&mut self, device: &Device, size: Extent3d) {
        if self.frame.texture().size() != size {
            self.frame = texture(device, self.frame.texture().format(), size, FRAME_USAGE);
        }
        self.next_step = 0;
    }

    pub fn frame(&self) -> &TextureView {
        &self.frame
    }

    // A surface only guarantees RENDER_ATTACHMENT. Never copy from it or
    // bind it as a sampled texture, even on Vulkan swapchains that allow it.
    pub fn present(
        &mut self,
        device: &Device,
        encoder: &mut wgpu::CommandEncoder,
        target: &TextureView,
    ) {
        // Unused bindings can retain obsolete, smaller texture buckets.
        self.steps.truncate(self.next_step);
        self.blitter.copy(device, encoder, &self.frame, target);
    }

    pub fn draw(
        &mut self,
        device: &Device,
        queue: &wgpu::Queue,
        encoder: &mut wgpu::CommandEncoder,
        blur: &BackdropBlur,
    ) {
        let frame = self.frame.texture();
        let bounds = blur.bounds;
        let clipped = bounds.intersect(&blur.content_mask.bounds);
        let x = clipped.left().0.max(0.);
        let y = clipped.top().0.max(0.);
        let right = clipped.right().0.min(frame.width() as f32);
        let bottom = clipped.bottom().0.min(frame.height() as f32);
        let radius = blur.blur_radius.0;
        if right <= x || bottom <= y || radius <= 0. || blur.opacity <= 0. {
            return;
        }

        let pad = blur.padding().0;
        let left = (x - pad).floor().max(0.) as u32;
        let top = (y - pad).floor().max(0.) as u32;
        let size = [
            ((right + pad).ceil() as u32).min(frame.width()) - left,
            ((bottom + pad).ceil() as u32).min(frame.height()) - top,
        ];
        let depth = (radius / 2.).log2().floor().clamp(1., 5.) as usize;
        let level_size = |i: usize| size.map(|n| n.div_ceil(1u32 << i));
        let limit = device.limits().max_texture_dimension_2d;
        for i in 0..=depth {
            let [mut width, mut height] = level_size(i).map(|n| n.next_multiple_of(64).min(limit));
            if let Some(view) = self.levels.get(i) {
                let old = view.texture();
                if old.width() >= width && old.height() >= height {
                    continue;
                }
                width = width.max(old.width());
                height = height.max(old.height());
            }
            let usage = TextureUsages::TEXTURE_BINDING
                | if i == 0 {
                    TextureUsages::COPY_DST
                } else {
                    TextureUsages::RENDER_ATTACHMENT
                };
            let view = texture(device, frame.format(), extent([width, height]), usage);
            if i == self.levels.len() {
                self.levels.push(view);
            } else {
                self.levels[i] = view;
            }
        }

        let original = &self.levels[0];
        encoder.copy_texture_to_texture(
            wgpu::TexelCopyTextureInfo {
                origin: wgpu::Origin3d {
                    x: left,
                    y: top,
                    z: 0,
                },
                ..frame.as_image_copy()
            },
            original.texture().as_image_copy(),
            extent(size),
        );

        let r = blur.corner_radii;
        let down = (0..depth).map(|i| (i, i + 1));
        let up = (1..=depth).rev().map(|i| (i, i - 1));
        for (src, dst) in down.chain(up) {
            let source = &self.levels[src];
            let composite = dst == 0;
            let output_size = level_size(dst).map(|n| n as f32);
            let params = Params {
                source_size: level_size(src).map(|n| n as f32),
                output_size,
                copy_origin: [left as f32, top as f32],
                offset: radius / (2u32 << depth) as f32,
                opacity: blur.opacity,
                bounds: [
                    bounds.origin.x.0,
                    bounds.origin.y.0,
                    bounds.size.width.0,
                    bounds.size.height.0,
                ],
                corners: [
                    r.top_left.0,
                    r.top_right.0,
                    r.bottom_right.0,
                    r.bottom_left.0,
                ],
                downsample: (src < dst) as u32,
                composite: composite as u32,
                padding: [0; 2],
            };

            // Queue writes precede the whole submission. Each pass, including
            // those of later elements, needs its own uniform until the next frame.
            let index = self.next_step;
            self.next_step += 1;
            if self
                .steps
                .get(index)
                .is_none_or(|step| &step.source != source || &step.original != original)
            {
                let step = Step::new(device, &self.layout, &self.sampler, source, original);
                if index == self.steps.len() {
                    self.steps.push(step);
                } else {
                    self.steps[index] = step;
                }
            }
            let step = &self.steps[index];
            queue.write_buffer(&step.params, 0, bytemuck::bytes_of(&params));

            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("dual_kawase"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: if composite {
                        &self.frame
                    } else {
                        &self.levels[dst]
                    },
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: if composite {
                            wgpu::LoadOp::Load
                        } else {
                            wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT)
                        },
                        store: wgpu::StoreOp::Store,
                    },
                })],
                ..Default::default()
            });
            if composite {
                pass.set_viewport(x, y, right - x, bottom - y, 0., 1.);
            } else {
                pass.set_viewport(0., 0., output_size[0], output_size[1], 0., 1.);
            }
            pass.set_pipeline(&self.pipeline);
            pass.set_bind_group(0, &step.group, &[]);
            pass.draw(0..3, 0..1);
        }
    }
}

impl Step {
    fn new(
        device: &Device,
        layout: &wgpu::BindGroupLayout,
        sampler: &wgpu::Sampler,
        source: &TextureView,
        original: &TextureView,
    ) -> Self {
        let params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("kawase_params"),
            size: std::mem::size_of::<Params>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            layout,
            label: Some("kawase_step"),
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(source),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(original),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 3,
                    resource: params.as_entire_binding(),
                },
            ],
        });
        Self {
            source: source.clone(),
            original: original.clone(),
            params,
            group,
        }
    }
}
