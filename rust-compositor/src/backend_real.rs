//! The real backend: DRM/KMS modeset + wgpu render + dumb-buffer scanout.
//!
//! The frame is rendered by wgpu into an offscreen texture (a
//! fullscreen-triangle WGSL shader paints the `Frame`: background
//! plus up to 8 rectangles), copied into a mapped readback buffer,
//! and memcpy'd into a DRM dumb buffer that the CRTC scans out.
//! wgpu cannot own DRM scanout directly (its `VK_KHR_display`
//! path assumes a display surface the render node cannot drive —
//! the design doc's §3c warning), so the dumb buffer is the
//! honest bridge: wgpu renders, DRM scans out.
//!
//! Nothing here runs on this VM — there is no DRM node and no
//! wgpu adapter — but it must compile, and `init` on a non-DRM fd
//! fails cleanly (see the test) instead of panicking. On a real
//! card (the development workstation, virtio-gpu in the QEMU guest) `init` modesets
//! to the preferred mode and the first `present` puts the frame on
//! the screen. The adapter request uses `force_fallback_adapter`:
//! in the guest the only Vulkan device is lavapipe (software), and
//! wgpu skips software adapters unless forced.

use std::os::fd::OwnedFd;

use drm::buffer::Buffer as DrmBuffer;
use drm::control::dumbbuffer::DumbBuffer;
use drm::control::framebuffer;
use drm::control::Device as ControlDevice;

use crate::backend::Backend;
use crate::drm::{attach_scanout, disable_crtc, flush_scanout, modeset, DrmCard, Modeset};
use crate::frame::Frame;

/// Maximum rectangles the shader takes in one frame. The first
/// frame uses 3; anything beyond this is dropped (logged).
const MAX_RECTS: usize = 8;

/// One WGSL shader for the whole frame: a fullscreen triangle,
/// the background color, and up to [`MAX_RECTS`] rectangles from
/// the uniform. Coordinates are in frame pixels (y down), matching
/// [`Frame::rasterize`] so the mock and the real backend paint
/// the same pixels.
const SHADER: &str = r#"
struct Rect {
    xywh: vec4<f32>,
    rgba: vec4<f32>,
};
struct Uniforms {
    bg: vec4<f32>,
    size: vec2<f32>,
    count: u32,
    _pad: u32,
    rects: array<Rect, 8>,
};
@group(0) @binding(0) var<uniform> u: Uniforms;

@vertex
fn vs(@builtin(vertex_index) i: u32) -> @builtin(position) vec4<f32> {
    var p = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 3.0, -1.0),
        vec2<f32>(-1.0,  3.0),
    );
    return vec4<f32>(p[i], 0.0, 1.0);
}

@fragment
fn fs(@builtin(position) pos: vec4<f32>) -> @location(0) vec4<f32> {
    var c = u.bg;
    for (var i = 0u; i < u.count; i++) {
        let r = u.rects[i];
        if (pos.x >= r.xywh.x && pos.x < r.xywh.x + r.xywh.z
            && pos.y >= r.xywh.y && pos.y < r.xywh.y + r.xywh.w) {
            c = r.rgba;
        }
    }
    return c;
}
"#;

/// Size of the uniform block: bg (16) + size (8) + count (4) +
/// pad (4) + 8 rects x 32 bytes.
const UNIFORM_BYTES: usize = 16 + 8 + 4 + 4 + MAX_RECTS * 32;

pub struct RealBackend {
    card: Option<DrmCard>,
    modeset: Option<Modeset>,
    dumb: Option<DumbBuffer>,
    fb: Option<framebuffer::Handle>,
    width: u32,
    height: u32,
    device: Option<wgpu::Device>,
    queue: Option<wgpu::Queue>,
    texture: Option<wgpu::Texture>,
    readback: Option<wgpu::Buffer>,
    bytes_per_row: u32,
    pipeline: Option<wgpu::RenderPipeline>,
    uniform: Option<wgpu::Buffer>,
    bind_group: Option<wgpu::BindGroup>,
}

impl RealBackend {
    pub fn new() -> Self {
        Self {
            card: None,
            modeset: None,
            dumb: None,
            fb: None,
            width: 0,
            height: 0,
            device: None,
            queue: None,
            texture: None,
            readback: None,
            bytes_per_row: 0,
            pipeline: None,
            uniform: None,
            bind_group: None,
        }
    }

    /// Encode the frame into the uniform block (f32s, native
    /// endian): bg, size, count, pad, then the rects.
    fn uniform_bytes(frame: &Frame, width: u32, height: u32) -> Vec<u8> {
        let mut floats: Vec<f32> = Vec::with_capacity(UNIFORM_BYTES / 4);
        let bg = frame.background.as_f32();
        floats.extend_from_slice(&bg);
        floats.push(width as f32);
        floats.push(height as f32);
        let rects: Vec<_> = frame.rects.iter().take(MAX_RECTS).collect();
        floats.push(rects.len() as f32);
        floats.push(0.0);
        for r in &rects {
            floats.extend_from_slice(&[r.x as f32, r.y as f32, r.w as f32, r.h as f32]);
            floats.extend_from_slice(&r.color.as_f32());
        }
        for _ in rects.len()..MAX_RECTS {
            floats.extend_from_slice(&[0.0; 8]);
        }
        let mut bytes = Vec::with_capacity(UNIFORM_BYTES);
        for f in floats {
            bytes.extend_from_slice(&f.to_ne_bytes());
        }
        bytes
    }
}

impl Default for RealBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl Backend for RealBackend {
    fn init(&mut self, gpu: Option<OwnedFd>) -> Result<(u32, u32), String> {
        let gpu = gpu.ok_or_else(|| "no GPU fd passed to the real backend".to_string())?;
        let card = DrmCard(gpu);
        let ms = modeset(&card)?;
        let (dumb, fb) = attach_scanout(&card, &ms)?;
        let (width, height) = (ms.width, ms.height);

        // wgpu: offscreen only, no surface. The fallback adapter
        // flag is what lets lavapipe (software Vulkan) answer in
        // the QEMU guest.
        let instance = wgpu::Instance::new(&wgpu::InstanceDescriptor::default());
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            compatible_surface: None,
            force_fallback_adapter: true,
        }))
        .map_err(|e| format!("no wgpu adapter: {e}"))?;
        let (device, queue) =
            pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor::default()))
                .map_err(|e| format!("cannot open wgpu device: {e}"))?;

        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("frame"),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            // Rgba8Unorm (not Srgb): the clear/shader colors are
            // raw byte values, and the readback must match them
            // exactly when copied into the XRGB dumb buffer.
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
            view_formats: &[],
        });
        let bytes_per_row = width
            .checked_mul(4)
            .ok_or_else(|| "frame width overflows".to_string())?
            .div_ceil(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT)
            * wgpu::COPY_BYTES_PER_ROW_ALIGNMENT;
        let readback = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("readback"),
            size: (bytes_per_row * height) as u64,
            usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let uniform = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("frame-uniform"),
            size: UNIFORM_BYTES as u64,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let bind_group_layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("frame-uniform"),
            entries: &[wgpu::BindGroupLayoutEntry {
                binding: 0,
                visibility: wgpu::ShaderStages::FRAGMENT,
                ty: wgpu::BindingType::Buffer {
                    ty: wgpu::BufferBindingType::Uniform,
                    has_dynamic_offset: false,
                    min_binding_size: None,
                },
                count: None,
            }],
        });
        let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("frame-uniform"),
            layout: &bind_group_layout,
            entries: &[wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                    buffer: &uniform,
                    offset: 0,
                    size: None,
                }),
            }],
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("frame"),
            source: wgpu::ShaderSource::Wgsl(SHADER.into()),
        });
        let pipeline_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("frame"),
            bind_group_layouts: &[&bind_group_layout],
            push_constant_ranges: &[],
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("frame"),
            layout: Some(&pipeline_layout),
            vertex: wgpu::VertexState {
                module: &shader,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu::FragmentState {
                module: &shader,
                entry_point: Some("fs"),
                targets: &[Some(wgpu::ColorTargetState {
                    format: wgpu::TextureFormat::Rgba8Unorm,
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview: None,
            cache: None,
        });

        self.card = Some(card);
        self.modeset = Some(ms);
        self.dumb = Some(dumb);
        self.fb = Some(fb);
        self.width = width;
        self.height = height;
        self.device = Some(device);
        self.queue = Some(queue);
        self.texture = Some(texture);
        self.readback = Some(readback);
        self.bytes_per_row = bytes_per_row;
        self.pipeline = Some(pipeline);
        self.uniform = Some(uniform);
        self.bind_group = Some(bind_group);
        Ok((width, height))
    }

    fn present(&mut self, frame: &Frame) -> Result<(), String> {
        // Clone the wgpu handles (cheap Arc clones) so the dumb
        // buffer can be borrowed mutably below without fighting
        // the borrow checker.
        let device = self.device.clone().ok_or("real backend not initialized")?;
        let queue = self.queue.clone().ok_or("real backend not initialized")?;
        let texture = self.texture.clone().ok_or("real backend not initialized")?;
        let readback = self
            .readback
            .clone()
            .ok_or("real backend not initialized")?;
        let pipeline = self
            .pipeline
            .clone()
            .ok_or("real backend not initialized")?;
        let uniform = self.uniform.clone().ok_or("real backend not initialized")?;
        let bind_group = self
            .bind_group
            .clone()
            .ok_or("real backend not initialized")?;
        if frame.rects.len() > MAX_RECTS {
            println!(
                "[compositor] frame has {} rects, shader takes {}; extra rects dropped",
                frame.rects.len(),
                MAX_RECTS
            );
        }
        queue.write_buffer(
            &uniform,
            0,
            &Self::uniform_bytes(frame, self.width, self.height),
        );
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor {
            label: Some("frame"),
        });
        {
            let mut pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("frame"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color::TRANSPARENT),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                occlusion_query_set: None,
                timestamp_writes: None,
            });
            pass.set_pipeline(&pipeline);
            pass.set_bind_group(0, &bind_group, &[]);
            pass.draw(0..3, 0..1);
        }
        encoder.copy_texture_to_buffer(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::TexelCopyBufferInfo {
                buffer: &readback,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(self.bytes_per_row),
                    rows_per_image: Some(self.height),
                },
            },
            wgpu::Extent3d {
                width: self.width,
                height: self.height,
                depth_or_array_layers: 1,
            },
        );
        queue.submit([encoder.finish()]);
        device
            .poll(wgpu::PollType::Wait)
            .map_err(|e| format!("wgpu poll failed: {e}"))?;

        // Map the readback and copy it into the dumb buffer
        // (RGBA -> XRGB, row by row, honoring both pitches).
        // Window images paste over the shader's output first, so
        // client content reaches the screen the same way it
        // reaches the mock backend's rasterizer.
        let slice = readback.slice(..);
        slice.map_async(wgpu::MapMode::Read, |_| {});
        device
            .poll(wgpu::PollType::Wait)
            .map_err(|e| format!("wgpu poll failed: {e}"))?;
        let mut data = slice.get_mapped_range_mut();
        frame.blit_images_into(
            &mut data,
            self.width,
            self.height,
            self.bytes_per_row as usize,
        );
        let card = self.card.as_ref().ok_or("real backend not initialized")?;
        let dumb = self.dumb.as_mut().ok_or("real backend not initialized")?;
        // Read the pitch before mapping: the mapping borrows
        // the dumb buffer mutably, so no other borrow of it can
        // be live while the mapping exists.
        let dumb_pitch = dumb.pitch() as usize;
        let mut mapping = card
            .map_dumb_buffer(dumb)
            .map_err(|e| format!("cannot map dumb buffer: {e}"))?;
        let dst = mapping.as_mut();
        for y in 0..self.height as usize {
            let src = &data[y * self.bytes_per_row as usize..];
            let dst_row = &mut dst[y * dumb_pitch..];
            for x in 0..self.width as usize {
                // RGBA -> XRGB: B, G, R, 0.
                dst_row[x * 4] = src[x * 4 + 2];
                dst_row[x * 4 + 1] = src[x * 4 + 1];
                dst_row[x * 4 + 2] = src[x * 4];
                dst_row[x * 4 + 3] = 0;
            }
        }
        drop(mapping);
        drop(data);
        readback.unmap();
        let fb = self.fb.ok_or("real backend not initialized")?;
        flush_scanout(card, fb, self.width, self.height)
    }

    fn shutdown(&mut self) {
        // Disable the CRTC so the display goes dark instead of
        // freezing on the last frame; the dumb buffer and fb are
        // dropped with the backend.
        if let (Some(card), Some(ms)) = (&self.card, &self.modeset) {
            disable_crtc(card, ms.crtc);
        }
        self.device = None;
        self.queue = None;
    }

    fn name(&self) -> &'static str {
        "drm+wgpu"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::palette;

    #[test]
    fn uniform_block_layout_matches_shader() {
        // bg (4) + size (2) + count (1) + pad (1) + 8 rects x 8
        // floats = 72 floats = 288 bytes.
        let frame = Frame {
            background: palette::BASE,
            rects: vec![crate::frame::Rect {
                x: 10,
                y: 20,
                w: 30,
                h: 40,
                color: palette::ACCENT,
            }],
            images: vec![],
        };
        let bytes = RealBackend::uniform_bytes(&frame, 1024, 768);
        assert_eq!(bytes.len(), UNIFORM_BYTES);
        let floats: Vec<f32> = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| f32::from_ne_bytes([c[0], c[1], c[2], c[3]]))
            .collect();
        assert_eq!(floats[0..4], palette::BASE.as_f32());
        assert_eq!(floats[4], 1024.0);
        assert_eq!(floats[5], 768.0);
        assert_eq!(floats[6], 1.0); // one rect
        assert_eq!(floats[7], 0.0); // pad
        assert_eq!(floats[8..12], [10.0, 20.0, 30.0, 40.0]);
        assert_eq!(floats[12..16], palette::ACCENT.as_f32());
        // The remaining rect slots are zero.
        assert!(floats[16..].iter().all(|f| *f == 0.0));
    }

    #[test]
    fn init_on_a_non_drm_fd_fails_cleanly() {
        // /dev/null is a valid fd but not a DRM device: the
        // modeset ioctl fails and `init` returns a clear error
        // instead of panicking. This is the whole real-backend
        // test that can run on this VM.
        let null = std::fs::File::open("/dev/null").unwrap();
        let fd = std::os::fd::OwnedFd::from(null);
        let mut backend = RealBackend::new();
        let err = backend.init(Some(fd)).unwrap_err();
        assert!(
            err.contains("DRM") || err.contains("connector") || err.contains("resources"),
            "{err}"
        );
    }

    #[test]
    fn init_without_a_gpu_fd_fails_cleanly() {
        let mut backend = RealBackend::new();
        let err = backend.init(None).unwrap_err();
        assert!(err.contains("no GPU fd"), "{err}");
    }
}
