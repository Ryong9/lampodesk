//! Presents decoded NV12 frames with wgpu (Direct3D 12 on Windows, Metal on macOS).
//!
//! The picture is drawn as soon as it arrives and presented without waiting for a queue of
//! earlier frames: on a remote desktop the newest frame is the only one worth showing.

use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use winit::window::Window;

use crate::decode::Frame;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SurfaceIssue {
    Occluded,
    Timeout,
    Reconfigure,
    Validation,
}

const SHADER: &str = r#"
struct Params {
    // Scale of the picture quad in clip space; letterboxes when the window's aspect differs.
    scale: vec2<f32>,
    // 1.0 when the surface format applies sRGB encoding on write, so we must hand it linear light.
    linearize: f32,
    _pad: f32,
};

@group(0) @binding(0) var y_tex: texture_2d<f32>;
@group(0) @binding(1) var uv_tex: texture_2d<f32>;
@group(0) @binding(2) var samp: sampler;
@group(0) @binding(3) var<uniform> params: Params;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) tex: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) i: u32) -> VsOut {
    // Triangle strip covering the quad: (0,0) (1,0) (0,1) (1,1).
    let corner = vec2<f32>(f32(i & 1u), f32(i >> 1u));
    var out: VsOut;
    out.pos = vec4<f32>((corner * 2.0 - 1.0) * params.scale * vec2<f32>(1.0, -1.0), 0.0, 1.0);
    out.tex = corner;
    return out;
}

@fragment
fn fs(in: VsOut) -> @location(0) vec4<f32> {
    // BT.709, studio range: Y in [16, 235], chroma in [16, 240], as produced by the host.
    let y = (textureSample(y_tex, samp, in.tex).r - 16.0 / 255.0) * (255.0 / 219.0);
    let c = (textureSample(uv_tex, samp, in.tex).rg - vec2<f32>(128.0 / 255.0)) * (255.0 / 224.0);
    var rgb = vec3<f32>(
        y + 1.5748 * c.y,
        y - 0.1873 * c.x - 0.4681 * c.y,
        y + 1.8556 * c.x,
    );
    rgb = clamp(rgb, vec3<f32>(0.0), vec3<f32>(1.0));
    if (params.linearize > 0.5) {
        let low = rgb / 12.92;
        let high = pow((rgb + vec3<f32>(0.055)) / 1.055, vec3<f32>(2.4));
        rgb = select(high, low, rgb <= vec3<f32>(0.04045));
    }
    return vec4<f32>(rgb, 1.0);
}
"#;

#[repr(C)]
#[derive(Clone, Copy, bytemuck::Pod, bytemuck::Zeroable)]
struct Params {
    scale: [f32; 2],
    linearize: f32,
    _pad: f32,
}

struct Picture {
    y: wgpu::Texture,
    uv: wgpu::Texture,
    bind_group: wgpu::BindGroup,
    width: u32,
    height: u32,
}

/// One frame of the user interface drawn over the picture.
pub struct Overlay {
    pub jobs: Vec<egui::ClippedPrimitive>,
    pub textures: egui::TexturesDelta,
    pub pixels_per_point: f32,
}

pub struct Renderer {
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    pipeline: wgpu::RenderPipeline,
    layout: wgpu::BindGroupLayout,
    sampler: wgpu::Sampler,
    params: wgpu::Buffer,
    picture: Option<Picture>,
    linearize: bool,
    ui: egui_wgpu::Renderer,
    /// The part of the window the picture may use, in physical pixels: (x, y, width, height).
    /// `None` is the whole window. The rest belongs to the toolbar and the side panel.
    content: Option<(f32, f32, f32, f32)>,
}

impl Renderer {
    pub fn new(window: Arc<Window>) -> Result<Self> {
        let size = window.inner_size();
        let mut desc = wgpu::InstanceDescriptor::new_without_display_handle();
        // Use each platform's native API: its presentation path is the best integrated with the
        // compositor, which is what decides display latency.
        desc.backends = if cfg!(windows) {
            wgpu::Backends::DX12
        } else if cfg!(target_os = "macos") {
            wgpu::Backends::METAL
        } else {
            wgpu::Backends::VULKAN | wgpu::Backends::GL
        };
        let instance = wgpu::Instance::new(desc);
        let surface = instance.create_surface(window).context("creating the window surface")?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::default(),
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
            ..Default::default()
        }))
        .map_err(|e| anyhow!("no usable graphics adapter: {e}"))?;
        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("lampodesk"),
            // The picture can be larger than the conservative default texture limit.
            required_limits: wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits()),
            ..Default::default()
        }))
        .context("creating the graphics device")?;

        let caps = surface.get_capabilities(&adapter);
        // A non-sRGB surface lets the shader write display-referred values directly.
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| !f.is_srgb())
            .or_else(|| caps.formats.first().copied())
            .ok_or_else(|| anyhow!("the surface supports no texture format"))?;
        // Immediate hands the picture to the compositor without waiting for a refresh, so the UI
        // thread never sits blocked while a newer frame arrives. In a window the compositor still
        // presents whole frames, so nothing tears; only an exclusive full-screen flip could.
        // `LAMPODESK_PRESENT=mailbox|fifo` overrides this for comparison.
        let preference = match std::env::var("LAMPODESK_PRESENT").as_deref() {
            Ok("fifo") => vec![wgpu::PresentMode::Fifo],
            Ok("mailbox") => vec![wgpu::PresentMode::Mailbox, wgpu::PresentMode::Fifo],
            _ => vec![wgpu::PresentMode::Immediate, wgpu::PresentMode::Mailbox, wgpu::PresentMode::Fifo],
        };
        let present_mode = preference
            .into_iter()
            .find(|m| caps.present_modes.contains(m))
            .unwrap_or(wgpu::PresentMode::Fifo);
        let mut config = surface
            .get_default_config(&adapter, size.width.max(1), size.height.max(1))
            .ok_or_else(|| anyhow!("the surface is not supported by the adapter"))?;
        config.format = format;
        config.present_mode = present_mode;
        config.desired_maximum_frame_latency = 1;
        surface.configure(&device, &config);
        log::info!(
            "renderer: {} ({:?}), {:?}, {:?}",
            adapter.get_info().name,
            adapter.get_info().backend,
            format,
            present_mode
        );

        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nv12"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let texture_entry = |binding| wgpu::BindGroupLayoutEntry {
            binding,
            visibility: wgpu::ShaderStages::FRAGMENT,
            ty: wgpu::BindingType::Texture {
                sample_type: wgpu::TextureSampleType::Float { filterable: true },
                view_dimension: wgpu::TextureViewDimension::D2,
                multisampled: false,
            },
            count: None,
        };
        let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nv12"),
            entries: &[
                texture_entry(0),
                texture_entry(1),
                wgpu::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu::ShaderStages::FRAGMENT,
                    ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
                    ty: wgpu::BindingType::Buffer {
                        ty: wgpu::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nv12"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("nv12"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                compilation_options: Default::default(),
                buffers: &[],
            },
            primitive: wgpu::PrimitiveState {
                topology: wgpu::PrimitiveTopology::TriangleStrip,
                ..Default::default()
            },
            depth_stencil: None,
            multisample: Default::default(),
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                compilation_options: Default::default(),
                targets: &[Some(format.into())],
            }),
            multiview_mask: None,
            cache: None,
        });
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nv12"),
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let params = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("params"),
            size: size_of::<Params>() as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let ui = egui_wgpu::Renderer::new(&device, format, egui_wgpu::RendererOptions::default());
        Ok(Self {
            surface,
            device,
            queue,
            config,
            pipeline,
            layout,
            sampler,
            params,
            picture: None,
            linearize: format.is_srgb(),
            ui,
            content: None,
        })
    }

    #[cfg(windows)]
    pub fn surface_size(&self) -> winit::dpi::PhysicalSize<u32> {
        winit::dpi::PhysicalSize::new(self.config.width, self.config.height)
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 || (width == self.config.width && height == self.config.height) {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
    }

    /// Size of the picture currently shown, if any.
    pub fn picture_size(&self) -> Option<(u32, u32)> {
        self.picture.as_ref().map(|p| (p.width, p.height))
    }

    /// Reserves part of the window for the picture; `None` gives it the whole window.
    pub fn set_content(&mut self, rect: Option<(f32, f32, f32, f32)>) {
        self.content = rect;
    }

    /// The picture's share of the window, clamped to the surface and never empty.
    fn content_rect(&self) -> (f32, f32, f32, f32) {
        content_within(self.content, self.config.width, self.config.height)
    }

    /// Where the picture sits inside the window, in physical pixels: (x, y, width, height).
    /// Pointer coordinates are mapped through this rectangle.
    pub fn picture_rect(&self) -> Option<(f64, f64, f64, f64)> {
        let (pw, ph) = self.picture_size()?;
        let (cx, cy, cw, ch) = self.content_rect();
        let (sx, sy) = letterbox(pw, ph, cw.round() as u32, ch.round() as u32);
        let (w, h) = (cw as f64 * sx as f64, ch as f64 * sy as f64);
        Some((cx as f64 + (cw as f64 - w) / 2.0, cy as f64 + (ch as f64 - h) / 2.0, w, h))
    }

    fn create_picture(&self, width: u32, height: u32) -> Picture {
        let make = |label, format, w, h| {
            self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
            })
        };
        let y = make("luma", wgpu::TextureFormat::R8Unorm, width, height);
        let uv = make("chroma", wgpu::TextureFormat::Rg8Unorm, width / 2, height / 2);
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("nv12"),
            layout: &self.layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&y.create_view(&Default::default())),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::TextureView(&uv.create_view(&Default::default())),
                },
                wgpu::BindGroupEntry { binding: 2, resource: wgpu::BindingResource::Sampler(&self.sampler) },
                wgpu::BindGroupEntry { binding: 3, resource: self.params.as_entire_binding() },
            ],
        });
        Picture { y, uv, bind_group, width, height }
    }

    fn upload(&mut self, frame: &Frame) {
        if frame.width < 2 || frame.height < 2 {
            return;
        }
        if self.picture_size() != Some((frame.width, frame.height)) {
            self.picture = Some(self.create_picture(frame.width, frame.height));
        }
        let picture = self.picture.as_ref().expect("created above");
        let write = |texture: &wgpu::Texture, data: &[u8], bytes_per_row: u32, w: u32, h: u32| {
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d::ZERO,
                    aspect: wgpu::TextureAspect::All,
                },
                data,
                wgpu::TexelCopyBufferLayout { offset: 0, bytes_per_row: Some(bytes_per_row), rows_per_image: Some(h) },
                wgpu::Extent3d { width: w, height: h, depth_or_array_layers: 1 },
            );
        };
        write(&picture.y, &frame.y, frame.width, frame.width, frame.height);
        write(&picture.uv, &frame.uv, frame.width, frame.width / 2, frame.height / 2);
    }

    pub fn on_submitted_work_done(&self, callback: impl FnOnce() + Send + 'static) {
        self.queue.on_submitted_work_done(callback);
    }

    /// Draws the current picture (or black, before the first frame) and presents it.
    #[cfg(not(windows))]
    pub fn render(&mut self, overlay: Option<Overlay>) {
        let _ = self.render_latest(|| None::<Frame>, overlay);
    }

    /// Like [`Renderer::render`], but asks `latest` for a new frame at the last possible moment:
    /// after the swap chain has handed out a back buffer. Acquiring the buffer can block until
    /// the display is ready for another frame, and whatever arrives during that wait should be
    /// the picture that gets shown. Returns the frame that was uploaded, if any.
    ///
    /// While the window cannot be drawn to, `latest` is not asked at all, and the caller's
    /// newest frame stays with the caller until it can be shown.
    pub fn render_latest<F: std::borrow::Borrow<Frame>>(
        &mut self,
        latest: impl FnOnce() -> Option<F>,
        overlay: Option<Overlay>,
    ) -> Result<Option<F>, SurfaceIssue> {
        let mut overlay = overlay;
        // The interface's textures (its font atlas, mostly) must reach the GPU even on a frame
        // that cannot be presented; egui only sends each change once.
        if let Some(overlay) = &overlay {
            for (id, deltas) in &overlay.textures.set {
                for delta in deltas {
                    self.ui.update_texture(&self.device, &self.queue, *id, delta);
                }
            }
        }
        let acquired = self.surface.get_current_texture();
        #[cfg(windows)]
        let acquired = match acquired {
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                // A still desktop may never wake us again. Try once with the refreshed
                // swap chain, retaining the last uploaded picture and pending egui deltas.
                self.surface.configure(&self.device, &self.config);
                self.surface.get_current_texture()
            }
            other => other,
        };
        let surface_texture = match acquired {
            wgpu::CurrentSurfaceTexture::Success(t) | wgpu::CurrentSurfaceTexture::Suboptimal(t) => Ok(t),
            wgpu::CurrentSurfaceTexture::Outdated | wgpu::CurrentSurfaceTexture::Lost => {
                #[cfg(not(windows))]
                self.surface.configure(&self.device, &self.config);
                Err(SurfaceIssue::Reconfigure)
            }
            wgpu::CurrentSurfaceTexture::Occluded => Err(SurfaceIssue::Occluded),
            wgpu::CurrentSurfaceTexture::Timeout => Err(SurfaceIssue::Timeout),
            wgpu::CurrentSurfaceTexture::Validation => Err(SurfaceIssue::Validation),
        };
        let surface_texture = surface_texture.inspect_err(|_| {
            // Nothing can be drawn, so nothing is uploaded either. What `write_texture` is given
            // is kept in staging memory until the next submit, and a frame that is not drawn
            // has none: uploading each picture here "to keep it current" kept every one of them
            // in memory for as long as the window was out of sight. At 1920x1080 and 60 pictures
            // a second that measured 190 MB a second.
            // The interface's textures above were staged the same way; send those on.
            self.settle_textures(&mut overlay);
            self.queue.submit([]);
        })?;
        let frame = latest();
        if let Some(frame) = &frame {
            self.upload(frame.borrow());
        }

        let (cx, cy, cw, ch) = self.content_rect();
        if let Some(picture) = &self.picture {
            let scale = letterbox(picture.width, picture.height, cw.round() as u32, ch.round() as u32);
            let params = Params {
                scale: [scale.0, scale.1],
                linearize: if self.linearize { 1.0 } else { 0.0 },
                _pad: 0.0,
            };
            self.queue.write_buffer(&self.params, 0, bytemuck::bytes_of(&params));
        }

        let view = surface_texture.texture.create_view(&Default::default());
        let mut encoder = self.device.create_command_encoder(&Default::default());
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: [self.config.width, self.config.height],
            pixels_per_point: overlay.as_ref().map_or(1.0, |o| o.pixels_per_point),
        };
        let mut before = Vec::new();
        if let Some(overlay) = &overlay {
            before = self.ui.update_buffers(&self.device, &self.queue, &mut encoder, &overlay.jobs, &screen);
        }
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("present"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
                })],
                ..Default::default()
            });
            if let Some(picture) = &self.picture {
                // The picture is letterboxed inside its share of the window.
                pass.set_viewport(cx, cy, cw, ch, 0.0, 1.0);
                pass.set_pipeline(&self.pipeline);
                pass.set_bind_group(0, &picture.bind_group, &[]);
                pass.draw(0..4, 0..1);
            }
            if let Some(overlay) = &overlay {
                pass.set_viewport(0.0, 0.0, self.config.width as f32, self.config.height as f32, 0.0, 1.0);
                let mut pass = pass.forget_lifetime();
                self.ui.render(&mut pass, &overlay.jobs, &screen);
            }
        }
        self.queue.submit(before.into_iter().chain([encoder.finish()]));
        self.queue.present(surface_texture);
        self.settle_textures(&mut overlay);
        Ok(frame)
    }

    /// Lets go of the textures the interface no longer uses and marks its texture changes as
    /// dealt with. egui checks that they were, in debug builds, when the changes are dropped:
    /// without this a debug build of the viewer stopped at its first frame.
    fn settle_textures(&mut self, overlay: &mut Option<Overlay>) {
        if let Some(overlay) = overlay {
            for id in &overlay.textures.free {
                self.ui.free_texture(id);
            }
            overlay.textures.clear();
        }
    }
}

/// Clamps the picture's share of a `width` x `height` surface so that it lies inside the surface
/// and is at least one pixel each way.
fn content_within(content: Option<(f32, f32, f32, f32)>, width: u32, height: u32) -> (f32, f32, f32, f32) {
    let (sw, sh) = (width.max(1) as f32, height.max(1) as f32);
    let Some((x, y, w, h)) = content else { return (0.0, 0.0, sw, sh) };
    let x = x.clamp(0.0, sw - 1.0);
    let y = y.clamp(0.0, sh - 1.0);
    (x, y, w.clamp(1.0, sw - x), h.clamp(1.0, sh - y))
}

/// Clip-space scale that fits a `pw` x `ph` picture inside a `ww` x `wh` window, preserving the
/// picture's aspect ratio.
fn letterbox(pw: u32, ph: u32, ww: u32, wh: u32) -> (f32, f32) {
    if pw == 0 || ph == 0 || ww == 0 || wh == 0 {
        return (1.0, 1.0);
    }
    let picture = pw as f64 / ph as f64;
    let window = ww as f64 / wh as f64;
    if window > picture {
        ((picture / window) as f32, 1.0)
    } else {
        (1.0, (window / picture) as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::{content_within, letterbox};

    #[test]
    fn the_pictures_share_of_the_window_stays_inside_it() {
        assert_eq!(content_within(None, 1280, 800), (0.0, 0.0, 1280.0, 800.0));
        // Below a 96-pixel toolbar and left of a 680-pixel panel.
        assert_eq!(content_within(Some((0.0, 96.0, 600.0, 704.0)), 1280, 800), (0.0, 96.0, 600.0, 704.0));
        // A window too small for the toolbar and panel still leaves a sliver, not a negative size.
        let (x, y, w, h) = content_within(Some((0.0, 96.0, -80.0, -16.0)), 600, 80);
        assert!(x >= 0.0 && y < 80.0 && w >= 1.0 && h >= 1.0 && y + h <= 80.0);
        // A minimised window has no size at all.
        assert_eq!(content_within(Some((0.0, 96.0, 10.0, 10.0)), 0, 0), (0.0, 0.0, 1.0, 1.0));
    }

    #[test]
    fn letterbox_preserves_aspect() {
        assert_eq!(letterbox(1920, 1080, 1920, 1080), (1.0, 1.0));
        // Wider window: bars left and right.
        let (sx, sy) = letterbox(1600, 1200, 3200, 1200);
        assert!((sx - 0.5).abs() < 1e-6 && sy == 1.0);
        // Taller window: bars top and bottom.
        let (sx, sy) = letterbox(1600, 1200, 1600, 2400);
        assert!(sx == 1.0 && (sy - 0.5).abs() < 1e-6);
        assert_eq!(letterbox(0, 0, 100, 100), (1.0, 1.0));
    }
}
