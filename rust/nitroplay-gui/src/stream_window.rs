//! Ventana nativa de streaming PS5/PS4 sobre `wgpu` con backend obligatorio DirectX 12 (`Backends::DX12`).
//! Renderiza vídeo NV12 directamente en GPU, aplica marco PNG transparente (`viewport_rect`),
//! atajos `F9`/`F11` y entrada en tiempo real por teclado y mando XInput.

#![cfg(windows)]

use crate::video_decoder::Nv12Frame;
use image::imageops::FilterType;
use image::RgbaImage;
use nitroplay_core::takion::ControllerHandle;
use nitroplay_core::takion_proto::{btn, ControllerState};
use std::collections::{HashSet, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tao::event::ElementState;
use tao::event_loop::EventLoopWindowTarget;
use tao::keyboard::KeyCode;
use tao::window::{Fullscreen, Icon, Window, WindowBuilder, WindowId};
use windows::Win32::UI::Input::XboxController::{
    XInputGetState, XINPUT_GAMEPAD_A, XINPUT_GAMEPAD_B, XINPUT_GAMEPAD_BACK,
    XINPUT_GAMEPAD_DPAD_DOWN, XINPUT_GAMEPAD_DPAD_LEFT, XINPUT_GAMEPAD_DPAD_RIGHT,
    XINPUT_GAMEPAD_DPAD_UP, XINPUT_GAMEPAD_LEFT_SHOULDER, XINPUT_GAMEPAD_LEFT_THUMB,
    XINPUT_GAMEPAD_RIGHT_SHOULDER, XINPUT_GAMEPAD_RIGHT_THUMB, XINPUT_GAMEPAD_START,
    XINPUT_GAMEPAD_X, XINPUT_GAMEPAD_Y, XINPUT_STATE,
};

const NV12_WGSL: &str = r#"
struct Uniforms {
    rect: vec4<f32>,
    params: vec4<f32>, // x: tex_w, y: tex_h, z: sharpness, w: is_srgb_surface
    color: vec4<f32>, // x: midtone gamma, y: saturation, z: local contrast
}

@group(0) @binding(0) var t_y: texture_2d<f32>;
@group(0) @binding(1) var t_uv: texture_2d<f32>;
@group(0) @binding(2) var s_lin: sampler;
@group(0) @binding(3) var<uniform> u: Uniforms;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) vid: u32) -> VsOut {
    let corners = array<vec2<f32>, 4>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 1.0)
    );
    let c = corners[vid];
    let sx = u.rect.x + c.x * u.rect.z;
    let sy = u.rect.y + c.y * u.rect.w;
    var out: VsOut;
    out.pos = vec4<f32>(sx * 2.0 - 1.0, 1.0 - sy * 2.0, 0.0, 1.0);
    out.uv = c;
    return out;
}

fn srgb_to_linear_ch(c: f32) -> f32 {
    if c <= 0.04045 {
        return c / 12.92;
    }
    return pow((c + 0.055) / 1.055, 2.4);
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    var y = textureSample(t_y, s_lin, in.uv).r;
    if u.params.z > 0.01 && u.params.x > 1.0 && u.params.y > 1.0 {
        let dx = 1.0 / u.params.x;
        let dy = 1.0 / u.params.y;
        let n = textureSample(t_y, s_lin, clamp(in.uv + vec2<f32>(0.0, -dy), vec2<f32>(0.0), vec2<f32>(1.0))).r;
        let s = textureSample(t_y, s_lin, clamp(in.uv + vec2<f32>(0.0,  dy), vec2<f32>(0.0), vec2<f32>(1.0))).r;
        let w = textureSample(t_y, s_lin, clamp(in.uv + vec2<f32>(-dx, 0.0), vec2<f32>(0.0), vec2<f32>(1.0))).r;
        let e = textureSample(t_y, s_lin, clamp(in.uv + vec2<f32>( dx, 0.0), vec2<f32>(0.0), vec2<f32>(1.0))).r;
        // Refuerzo local conservador: evita amplificar bandas en zonas casi planas.
        let lo = min(y, min(min(n, s), min(w, e)));
        let hi = max(y, max(max(n, s), max(w, e)));
        let contrast = hi - lo;
        let gain = smoothstep(0.012, 0.085, contrast);
        let correction = (y - (n + s + w + e) * 0.25) * u.params.z * 0.55 * gain;
        let halo_limit = min(0.025, contrast * 0.10);
        y = clamp(y + clamp(correction, -halo_limit, halo_limit), 0.0, 1.0);
    }

    let uv_sample = textureSample(t_uv, s_lin, in.uv).rg;
    let cy = max(y - (16.0 / 255.0), 0.0) * 1.16438356;
    let cb = uv_sample.x - (128.0 / 255.0);
    let cr = uv_sample.y - (128.0 / 255.0);

    // BT.709 is the SDR HD fallback; keep BT.601 for legacy SD profiles.
    let sd = vec4<f32>(1.59602678, 0.39176229, 0.81296765, 2.01723214);
    let hd = vec4<f32>(1.79274107, 0.21324861, 0.53290933, 2.11240179);
    let matrix = select(sd, hd, u.params.y >= 720.0);
    let r_s = clamp(cy + matrix.x * cr, 0.0, 1.0);
    let g_s = clamp(cy - matrix.y * cb - matrix.z * cr, 0.0, 1.0);
    let b_s = clamp(cy + matrix.w * cb, 0.0, 1.0);

    let rgb = vec3<f32>(r_s, g_s, b_s);
    let luma = dot(rgb, vec3<f32>(0.2126, 0.7152, 0.0722));
    let lift = pow(luma, u.color.x);
    let contrast = (lift - 0.5) * (lift * (1.0 - lift)) * u.color.z;
    let adjusted = clamp(vec3<f32>(lift + contrast) + (rgb - vec3<f32>(luma)) * u.color.y, vec3<f32>(0.0), vec3<f32>(1.0));
    if u.params.w > 0.5 {
        return vec4<f32>(srgb_to_linear_ch(adjusted.r), srgb_to_linear_ch(adjusted.g), srgb_to_linear_ch(adjusted.b), 1.0);
    }
    return vec4<f32>(adjusted, 1.0);
}
"#;

const OVERLAY_WGSL: &str = r#"
struct Uniforms {
    rect: vec4<f32>,
    params: vec4<f32>, // x: is_srgb_surface
}

@group(0) @binding(0) var t_frame: texture_2d<f32>;
@group(0) @binding(1) var s_lin: sampler;
@group(0) @binding(2) var<uniform> u: Uniforms;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
}

@vertex
fn vs_main(@builtin(vertex_index) vid: u32) -> VsOut {
    let corners = array<vec2<f32>, 4>(
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 1.0)
    );
    let c = corners[vid];
    let sx = u.rect.x + c.x * u.rect.z;
    let sy = u.rect.y + c.y * u.rect.w;
    var out: VsOut;
    out.pos = vec4<f32>(sx * 2.0 - 1.0, 1.0 - sy * 2.0, 0.0, 1.0);
    out.uv = c;
    return out;
}

fn linear_to_srgb_ch(c: f32) -> f32 {
    if c <= 0.0031308 {
        return c * 12.92;
    }
    return 1.055 * pow(c, 1.0 / 2.4) - 0.055;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    let col = textureSample(t_frame, s_lin, in.uv);
    if u.params.x < 0.5 {
        return vec4<f32>(linear_to_srgb_ch(col.r), linear_to_srgb_ch(col.g), linear_to_srgb_ch(col.b), col.a);
    }
    return col;
}
"#;

#[derive(Debug, Clone)]
pub struct FrameOverlaySpec {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub viewport: [f32; 4],
}

/// Procesa una imagen de marco (PNG/JPG/WebP) y vuelve transparente el hueco central oscuro si no lo es ya.
pub fn load_frame_overlay(path: &Path, explicit_vp: Option<[f32; 4]>) -> Option<FrameOverlaySpec> {
    let img = image::open(path).ok()?;
    let (ow, oh) = (img.width(), img.height());
    if ow < 16 || oh < 16 {
        return None;
    }
    let mut rgba: RgbaImage = if ow > 1920 {
        let nh = ((oh as u64) * 1920 / (ow as u64)).max(16) as u32;
        image::imageops::resize(&img.to_rgba8(), 1920, nh, FilterType::Triangle)
    } else {
        img.to_rgba8()
    };
    let detected_vp = punch_center_hole_if_opaque(&mut rgba);
    let viewport = explicit_vp
        .or(detected_vp)
        .unwrap_or([0.14, 0.12, 0.72, 0.76]);
    let (w, h) = rgba.dimensions();
    Some(FrameOverlaySpec {
        width: w,
        height: h,
        rgba: rgba.into_raw(),
        viewport,
    })
}

fn punch_center_hole_if_opaque(img: &mut RgbaImage) -> Option<[f32; 4]> {
    let (w, h) = img.dimensions();
    let cx = (w / 2) as i32;
    let cy = (h / 2) as i32;
    let center = img.get_pixel(cx as u32, cy as u32).0;
    if center[3] < 25 {
        return None;
    }
    let mut sx = cx;
    let mut sy = cy;
    let mut best = u32::MAX;
    for oy in [-12, -6, 0, 6, 12] {
        for ox in [-12, -6, 0, 6, 12] {
            let tx = cx + ox;
            let ty = cy + oy;
            if tx >= 0 && tx < w as i32 && ty >= 0 && ty < h as i32 {
                let p = img.get_pixel(tx as u32, ty as u32).0;
                let sum = p[0] as u32 + p[1] as u32 + p[2] as u32;
                if p[3] > 128 && sum < best {
                    best = sum;
                    sx = tx;
                    sy = ty;
                }
            }
        }
    }
    let seed = img.get_pixel(sx as u32, sy as u32).0;
    if !(seed[0] < 50 && seed[1] < 50 && seed[2] < 50 && seed[3] > 128) {
        return None;
    }

    let total = (w as usize) * (h as usize);
    let mut visited = vec![false; total];
    let mut queue = VecDeque::with_capacity(4096);
    visited[(sy as usize) * (w as usize) + (sx as usize)] = true;
    queue.push_back((sx as u32, sy as u32));

    let (mut min_x, mut max_x, mut min_y, mut max_y) = (w, 0u32, h, 0u32);
    while let Some((x, y)) = queue.pop_front() {
        img.get_pixel_mut(x, y).0[3] = 0;
        min_x = min_x.min(x);
        max_x = max_x.max(x);
        min_y = min_y.min(y);
        max_y = max_y.max(y);

        let neighbors = [
            x.checked_sub(1).map(|nx| (nx, y)),
            (x + 1 < w).then_some((x + 1, y)),
            y.checked_sub(1).map(|ny| (x, ny)),
            (y + 1 < h).then_some((x, y + 1)),
        ];
        for (nx, ny) in neighbors.into_iter().flatten() {
            let vi = (ny as usize) * (w as usize) + (nx as usize);
            if !visited[vi] {
                let p = img.get_pixel(nx, ny).0;
                if p[0] < 52 && p[1] < 52 && p[2] < 52 && p[3] > 128 {
                    visited[vi] = true;
                    queue.push_back((nx, ny));
                }
            }
        }
    }

    if max_x > min_x && max_y > min_y {
        let bw = (max_x - min_x + 1) as f32;
        let bh = (max_y - min_y + 1) as f32;
        if bw > (w as f32) * 0.25 && bh > (h as f32) * 0.25 {
            return Some([
                (min_x as f32) / (w as f32),
                (min_y as f32) / (h as f32),
                bw / (w as f32),
                bh / (h as f32),
            ]);
        }
    }
    None
}

fn fit_aspect_norm(win_w: u32, win_h: u32, target_aspect: f32) -> [f32; 4] {
    let wf = (win_w.max(1)) as f32;
    let hf = (win_h.max(1)) as f32;
    let win_aspect = wf / hf;
    if win_aspect > target_aspect {
        let vw = target_aspect / win_aspect;
        [(1.0 - vw) * 0.5, 0.0, vw, 1.0]
    } else {
        let vh = win_aspect / target_aspect;
        [0.0, (1.0 - vh) * 0.5, 1.0, vh]
    }
}

pub fn compute_composition_rects(
    win_w: u32,
    win_h: u32,
    video_w: u32,
    video_h: u32,
    frame_size: Option<(u32, u32)>,
    frame_vp: [f32; 4],
    show_frame: bool,
) -> ([f32; 4], Option<[f32; 4]>) {
    let video_aspect = (video_w.max(1) as f32) / (video_h.max(1) as f32);
    if let (true, Some((fw, fh))) = (show_frame, frame_size) {
        let frame_aspect = (fw.max(1) as f32) / (fh.max(1) as f32);
        let f_rect = fit_aspect_norm(win_w, win_h, frame_aspect);
        let v_rect = [
            f_rect[0] + frame_vp[0] * f_rect[2],
            f_rect[1] + frame_vp[1] * f_rect[3],
            frame_vp[2] * f_rect[2],
            frame_vp[3] * f_rect[3],
        ];
        (v_rect, Some(f_rect))
    } else {
        (fit_aspect_norm(win_w, win_h, video_aspect), None)
    }
}

fn pack_video_uniform(rect: [f32; 4], sample: [f32; 4], color: [f32; 4]) -> [u8; 48] {
    let mut out = [0; 48];
    out[..32].copy_from_slice(&pack_two_vec4(rect, sample));
    for (i, value) in color.iter().enumerate() {
        out[32 + i * 4..36 + i * 4].copy_from_slice(&value.to_le_bytes());
    }
    out
}

fn video_color_profile(vendor: u32, mode: &str) -> (&'static str, [f32; 4]) {
    let gpu = match vendor {
        0x10de => "NVIDIA",
        0x1002 | 0x1022 => "AMD",
        0x8086 => "Intel",
        _ => "Genérica",
    };
    let color = match mode {
        "natural" => [1.0, 1.0, 0.0, 0.0],
        "vivid" => [0.86, 1.17, 0.16, 0.0],
        _ => [0.94, 1.06, 0.08, 0.0],
    };
    (gpu, color)
}

fn pack_two_vec4(a: [f32; 4], b: [f32; 4]) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (i, v) in a.into_iter().chain(b).enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    out
}

struct Nv12Textures {
    width: u32,
    height: u32,
    y_tex: wgpu::Texture,
    uv_tex: wgpu::Texture,
    bind_group: wgpu::BindGroup,
}

struct OverlayResources {
    width: u32,
    height: u32,
    viewport: [f32; 4],
    _tex: wgpu::Texture,
    bind_group: wgpu::BindGroup,
}

pub struct Dx12StreamRenderer {
    _instance: wgpu::Instance,
    surface: wgpu::Surface<'static>,
    device: wgpu::Device,
    queue: wgpu::Queue,
    config: wgpu::SurfaceConfiguration,
    is_srgb_surface: bool,
    sampler: wgpu::Sampler,
    nv12_bgl: wgpu::BindGroupLayout,
    nv12_pipeline: wgpu::RenderPipeline,
    nv12_ubo: wgpu::Buffer,
    nv12_tex: Nv12Textures,
    overlay_bgl: wgpu::BindGroupLayout,
    overlay_pipeline: wgpu::RenderPipeline,
    overlay_ubo: wgpu::Buffer,
    overlay: Option<OverlayResources>,
    has_video_frame: bool,
    sharpness: f32,
    video_color: [f32; 4],
}

impl Dx12StreamRenderer {
    pub fn new(
        window: Arc<Window>,
        video_w: u32,
        video_h: u32,
        sharpness: f32,
        frame_overlay: Option<&FrameOverlaySpec>,
    ) -> Result<Self, String> {
        let size = window.inner_size();
        let win_w = size.width.max(320);
        let win_h = size.height.max(180);

        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::DX12,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let surface = instance
            .create_surface(window)
            .map_err(|e| format!("No se pudo crear superficie DX12: {e}"))?;
        let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: Some(&surface),
            force_fallback_adapter: false,
            ..Default::default()
        }))
        .map_err(|e| format!("No hay adaptador gráfico DirectX 12 disponible: {e}"))?;

        let info = adapter.get_info();
        if info.backend != wgpu::Backend::Dx12 {
            return Err(format!(
                "Se esperaba backend DX12 y se devolvió {:?}",
                info.backend
            ));
        }

        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("NitroPlay DX12"),
            ..wgpu::DeviceDescriptor::default()
        }))
        .map_err(|e| format!("No se pudo abrir dispositivo DirectX 12: {e}"))?;

        let caps = surface.get_capabilities(&adapter);
        let format = caps
            .formats
            .iter()
            .copied()
            .find(|f| f.is_srgb())
            .or_else(|| caps.formats.first().copied())
            .ok_or_else(|| "La superficie DX12 no publicó formatos válidos.".to_string())?;
        let present_mode = if caps.present_modes.contains(&wgpu::PresentMode::Mailbox) {
            wgpu::PresentMode::Mailbox
        } else {
            wgpu::PresentMode::Fifo
        };
        let alpha_mode = caps
            .alpha_modes
            .first()
            .copied()
            .unwrap_or(wgpu::CompositeAlphaMode::Opaque);

        let config = wgpu::SurfaceConfiguration {
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            format,
            color_space: wgpu::SurfaceColorSpace::Auto,
            width: win_w,
            height: win_h,
            present_mode,
            alpha_mode,
            view_formats: vec![],
            desired_maximum_frame_latency: 1,
        };
        surface.configure(&device, &config);

        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            label: Some("nitroplay-linear"),
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            mipmap_filter: wgpu::MipmapFilterMode::Nearest,
            ..Default::default()
        });

        let nv12_ubo = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("nv12-ubo"),
            size: 48,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let overlay_ubo = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("overlay-ubo"),
            size: 32,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });

        let nv12_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("nv12-bgl"),
            entries: &[
                tex_entry(0),
                tex_entry(1),
                sampler_entry(2),
                ubo_entry(3),
            ],
        });
        let overlay_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: Some("overlay-bgl"),
            entries: &[tex_entry(0), sampler_entry(1), ubo_entry(2)],
        });

        let nv12_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nv12-shader"),
            source: wgpu::ShaderSource::Wgsl(NV12_WGSL.into()),
        });
        let nv12_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("nv12-layout"),
            bind_group_layouts: &[Some(&nv12_bgl)],
            immediate_size: 0,
        });
        let nv12_pipeline = create_quad_pipeline(
            &device,
            "nv12-pipe",
            &nv12_layout,
            &nv12_shader,
            format,
            wgpu::BlendState::REPLACE,
        );

        let overlay_shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("overlay-shader"),
            source: wgpu::ShaderSource::Wgsl(OVERLAY_WGSL.into()),
        });
        let overlay_layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("overlay-layout"),
            bind_group_layouts: &[Some(&overlay_bgl)],
            immediate_size: 0,
        });
        let overlay_pipeline = create_quad_pipeline(
            &device,
            "overlay-pipe",
            &overlay_layout,
            &overlay_shader,
            format,
            wgpu::BlendState::ALPHA_BLENDING,
        );

        let vw = video_w.max(64) & !1;
        let vh = video_h.max(64) & !1;
        let nv12_tex = create_nv12_textures(&device, &queue, &nv12_bgl, &sampler, &nv12_ubo, vw, vh);

        let color_mode = crate::video_color_preference();
        let (vendor, video_color) = video_color_profile(info.vendor, &color_mode);
        crate::log_line(&format!("Color de vídeo DX12: {vendor}, modo {color_mode} (shader NitroPlay)"));
        let mut renderer = Self {
            _instance: instance,
            surface,
            device,
            queue,
            config,
            is_srgb_surface: format.is_srgb(),
            sampler,
            nv12_bgl,
            nv12_pipeline,
            nv12_ubo,
            nv12_tex,
            overlay_bgl,
            overlay_pipeline,
            overlay_ubo,
            overlay: None,
            has_video_frame: false,
            sharpness,
            video_color,
        };
        if let Some(spec) = frame_overlay {
            renderer.set_frame_overlay(Some(spec));
        }
        Ok(renderer)
    }

    pub fn resize(&mut self, width: u32, height: u32) {
        if width < 16 || height < 16 {
            return;
        }
        self.config.width = width;
        self.config.height = height;
        self.surface.configure(&self.device, &self.config);
    }

    pub fn set_frame_overlay(&mut self, spec: Option<&FrameOverlaySpec>) {
        let Some(spec) = spec else {
            self.overlay = None;
            return;
        };
        if spec.width < 2 || spec.height < 2 || spec.rgba.len() != (spec.width * spec.height * 4) as usize {
            self.overlay = None;
            return;
        }
        let tex = self.device.create_texture(&wgpu::TextureDescriptor {
            label: Some("frame-overlay"),
            size: wgpu::Extent3d {
                width: spec.width,
                height: spec.height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        self.queue.write_texture(
            tex.as_image_copy(),
            &spec.rgba,
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(spec.width * 4),
                rows_per_image: Some(spec.height),
            },
            wgpu::Extent3d {
                width: spec.width,
                height: spec.height,
                depth_or_array_layers: 1,
            },
        );
        let view = tex.create_view(&Default::default());
        let bind_group = self.device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some("overlay-bg"),
            layout: &self.overlay_bgl,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(&view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(&self.sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: self.overlay_ubo.as_entire_binding(),
                },
            ],
        });
        self.overlay = Some(OverlayResources {
            width: spec.width,
            height: spec.height,
            viewport: spec.viewport,
            _tex: tex,
            bind_group,
        });
    }

    pub fn upload_nv12(&mut self, frame: &Nv12Frame) {
        let w = frame.width & !1;
        let h = frame.height & !1;
        if w < 16 || h < 16 {
            return;
        }
        if self.nv12_tex.width != w || self.nv12_tex.height != h {
            self.nv12_tex = create_nv12_textures(
                &self.device,
                &self.queue,
                &self.nv12_bgl,
                &self.sampler,
                &self.nv12_ubo,
                w,
                h,
            );
        }
        let y_needed = (w as usize) * (h as usize);
        let uv_needed = (w as usize) * ((h / 2) as usize);
        if frame.y_plane.len() < y_needed || frame.uv_plane.len() < uv_needed {
            return;
        }
        self.queue.write_texture(
            self.nv12_tex.y_tex.as_image_copy(),
            &frame.y_plane[..y_needed],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w),
                rows_per_image: Some(h),
            },
            wgpu::Extent3d {
                width: w,
                height: h,
                depth_or_array_layers: 1,
            },
        );
        self.queue.write_texture(
            self.nv12_tex.uv_tex.as_image_copy(),
            &frame.uv_plane[..uv_needed],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(w),
                rows_per_image: Some(h / 2),
            },
            wgpu::Extent3d {
                width: w / 2,
                height: h / 2,
                depth_or_array_layers: 1,
            },
        );
        self.has_video_frame = true;
    }

    pub fn render(&mut self, show_frame: bool) {
        let frame_dims = self.overlay.as_ref().map(|o| (o.width, o.height));
        let frame_vp = self
            .overlay
            .as_ref()
            .map(|o| o.viewport)
            .unwrap_or([0.0, 0.0, 1.0, 1.0]);
        let (video_rect, frame_rect) = compute_composition_rects(
            self.config.width,
            self.config.height,
            self.nv12_tex.width,
            self.nv12_tex.height,
            frame_dims,
            frame_vp,
            show_frame,
        );
        let srgb_flag = if self.is_srgb_surface { 1.0 } else { 0.0 };
        let nv12_data = pack_video_uniform(
            video_rect,
            [
                self.nv12_tex.width as f32,
                self.nv12_tex.height as f32,
                self.sharpness,
                srgb_flag,
            ],
            self.video_color,
        );
        self.queue.write_buffer(&self.nv12_ubo, 0, &nv12_data);

        if let Some(f_rect) = frame_rect {
            let ov_data = pack_two_vec4(f_rect, [srgb_flag, 0.0, 0.0, 0.0]);
            self.queue.write_buffer(&self.overlay_ubo, 0, &ov_data);
        }

        let tex = match self.surface.get_current_texture() {
            wgpu::CurrentSurfaceTexture::Success(t) => t,
            wgpu::CurrentSurfaceTexture::Suboptimal(t) => {
                self.surface.configure(&self.device, &self.config);
                t
            }
            wgpu::CurrentSurfaceTexture::Outdated => {
                self.surface.configure(&self.device, &self.config);
                return;
            }
            wgpu::CurrentSurfaceTexture::Timeout
            | wgpu::CurrentSurfaceTexture::Occluded
            | wgpu::CurrentSurfaceTexture::Lost
            | wgpu::CurrentSurfaceTexture::Validation => return,
        };

        let view = tex.texture.create_view(&Default::default());
        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("nitroplay-render"),
            });
        {
            let mut rpass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("nitroplay-main-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &view,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 0.012,
                            g: 0.018,
                            b: 0.038,
                            a: 1.0,
                        }),
                        store: wgpu::StoreOp::Store,
                    },
                })],
                depth_stencil_attachment: None,
                timestamp_writes: None,
                occlusion_query_set: None,
                multiview_mask: None,
            });
            if self.has_video_frame {
                rpass.set_pipeline(&self.nv12_pipeline);
                rpass.set_bind_group(0, &self.nv12_tex.bind_group, &[]);
                rpass.draw(0..4, 0..1);
            }
            if frame_rect.is_some() {
                if let Some(ref ov) = self.overlay {
                    rpass.set_pipeline(&self.overlay_pipeline);
                    rpass.set_bind_group(0, &ov.bind_group, &[]);
                    rpass.draw(0..4, 0..1);
                }
            }
        }
        self.queue.submit(std::iter::once(encoder.finish()));
        self.queue.present(tex);
    }
}

fn tex_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Texture {
            sample_type: wgpu::TextureSampleType::Float { filterable: true },
            view_dimension: wgpu::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

fn sampler_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::FRAGMENT,
        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
        count: None,
    }
}

fn ubo_entry(binding: u32) -> wgpu::BindGroupLayoutEntry {
    wgpu::BindGroupLayoutEntry {
        binding,
        visibility: wgpu::ShaderStages::VERTEX_FRAGMENT,
        ty: wgpu::BindingType::Buffer {
            ty: wgpu::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn create_quad_pipeline(
    device: &wgpu::Device,
    label: &str,
    layout: &wgpu::PipelineLayout,
    shader: &wgpu::ShaderModule,
    format: wgpu::TextureFormat,
    blend: wgpu::BlendState,
) -> wgpu::RenderPipeline {
    device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu::VertexState {
            module: shader,
            entry_point: Some("vs_main"),
            compilation_options: Default::default(),
            buffers: &[],
        },
        primitive: wgpu::PrimitiveState {
            topology: wgpu::PrimitiveTopology::TriangleStrip,
            ..Default::default()
        },
        depth_stencil: None,
        multisample: wgpu::MultisampleState::default(),
        fragment: Some(wgpu::FragmentState {
            module: shader,
            entry_point: Some("fs_main"),
            compilation_options: Default::default(),
            targets: &[Some(wgpu::ColorTargetState {
                format,
                blend: Some(blend),
                write_mask: wgpu::ColorWrites::ALL,
            })],
        }),
        multiview_mask: None,
        cache: None,
    })
}

fn create_nv12_textures(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    bgl: &wgpu::BindGroupLayout,
    sampler: &wgpu::Sampler,
    ubo: &wgpu::Buffer,
    width: u32,
    height: u32,
) -> Nv12Textures {
    let y_tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("nv12-y"),
        size: wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::R8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });
    let uv_tex = device.create_texture(&wgpu::TextureDescriptor {
        label: Some("nv12-uv"),
        size: wgpu::Extent3d {
            width: width / 2,
            height: height / 2,
            depth_or_array_layers: 1,
        },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Rg8Unorm,
        usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
        view_formats: &[],
    });

    // Relleno inicial negro en estudio BT.601 (Y=16, U=128, V=128)
    let y_init = vec![16u8; (width * height) as usize];
    queue.write_texture(
        y_tex.as_image_copy(),
        &y_init,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width),
            rows_per_image: Some(height),
        },
        wgpu::Extent3d {
            width,
            height,
            depth_or_array_layers: 1,
        },
    );
    let uv_init = vec![128u8; (width * (height / 2)) as usize];
    queue.write_texture(
        uv_tex.as_image_copy(),
        &uv_init,
        wgpu::TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(width),
            rows_per_image: Some(height / 2),
        },
        wgpu::Extent3d {
            width: width / 2,
            height: height / 2,
            depth_or_array_layers: 1,
        },
    );

    let y_view = y_tex.create_view(&Default::default());
    let uv_view = uv_tex.create_view(&Default::default());
    let bind_group = device.create_bind_group(&wgpu::BindGroupDescriptor {
        label: Some("nv12-bg"),
        layout: bgl,
        entries: &[
            wgpu::BindGroupEntry {
                binding: 0,
                resource: wgpu::BindingResource::TextureView(&y_view),
            },
            wgpu::BindGroupEntry {
                binding: 1,
                resource: wgpu::BindingResource::TextureView(&uv_view),
            },
            wgpu::BindGroupEntry {
                binding: 2,
                resource: wgpu::BindingResource::Sampler(sampler),
            },
            wgpu::BindGroupEntry {
                binding: 3,
                resource: ubo.as_entire_binding(),
            },
        ],
    });
    Nv12Textures {
        width,
        height,
        y_tex,
        uv_tex,
        bind_group,
    }
}

pub enum StreamKeyAction {
    ControllerChanged(ControllerState),
    CycleFrame(i8),
    ToggleFrame,
    ToggleFullscreen,
}

#[derive(Default)]
pub struct KeyboardController {
    held: HashSet<KeyCode>,
    mouse_cross: bool,
}

impl KeyboardController {
    pub fn handle_key(&mut self, code: KeyCode, state: ElementState) -> StreamKeyAction {
        let pressed = state == ElementState::Pressed;
        if pressed {
            match code {
                KeyCode::F7 if self.held.insert(code) => return StreamKeyAction::CycleFrame(-1),
                KeyCode::F8 if self.held.insert(code) => return StreamKeyAction::CycleFrame(1),
                KeyCode::F9 => return StreamKeyAction::ToggleFrame,
                KeyCode::F11 => return StreamKeyAction::ToggleFullscreen,
                _ => {
                    self.held.insert(code);
                }
            }
        } else {
            self.held.remove(&code);
        }
        StreamKeyAction::ControllerChanged(self.to_controller_state())
    }

    pub fn handle_primary_mouse(&mut self, state: ElementState) -> ControllerState {
        self.mouse_cross = state == ElementState::Pressed;
        self.to_controller_state()
    }

    pub fn release_all(&mut self) -> Option<ControllerState> {
        if self.held.is_empty() && !self.mouse_cross {
            return None;
        }
        self.held.clear();
        self.mouse_cross = false;
        Some(self.to_controller_state())
    }

    pub fn to_controller_state(&self) -> ControllerState {
        let mut st = ControllerState::default();
        let has = |k: KeyCode| self.held.contains(&k);

        if self.mouse_cross || has(KeyCode::Enter) || has(KeyCode::Space) {
            st.buttons |= btn::CROSS;
        }
        if has(KeyCode::Backspace) || has(KeyCode::KeyC) || has(KeyCode::Escape) {
            st.buttons |= btn::CIRCLE;
        }
        if has(KeyCode::KeyQ) {
            st.buttons |= btn::SQUARE;
        }
        if has(KeyCode::KeyE) {
            st.buttons |= btn::TRIANGLE;
        }
        if has(KeyCode::ArrowUp) {
            st.buttons |= btn::DPAD_UP;
        }
        if has(KeyCode::ArrowDown) {
            st.buttons |= btn::DPAD_DOWN;
        }
        if has(KeyCode::ArrowLeft) {
            st.buttons |= btn::DPAD_LEFT;
        }
        if has(KeyCode::ArrowRight) {
            st.buttons |= btn::DPAD_RIGHT;
        }
        if has(KeyCode::KeyZ) || has(KeyCode::BracketLeft) {
            st.buttons |= btn::L1;
        }
        if has(KeyCode::KeyV) || has(KeyCode::BracketRight) {
            st.buttons |= btn::R1;
        }
        if has(KeyCode::Digit1) {
            st.l2_state = 255;
        }
        if has(KeyCode::Digit3) {
            st.r2_state = 255;
        }
        if has(KeyCode::KeyM) || has(KeyCode::Tab) {
            st.buttons |= btn::OPTIONS;
        }
        if has(KeyCode::KeyN) {
            st.buttons |= btn::SHARE;
        }
        if has(KeyCode::KeyT) {
            st.buttons |= btn::TOUCHPAD;
        }
        if has(KeyCode::Home) || has(KeyCode::KeyP) {
            st.buttons |= btn::PS;
        }

        let lx = (has(KeyCode::KeyD) as i32) - (has(KeyCode::KeyA) as i32);
        let ly = (has(KeyCode::KeyS) as i32) - (has(KeyCode::KeyW) as i32);
        let rx = (has(KeyCode::KeyL) as i32) - (has(KeyCode::KeyJ) as i32);
        let ry = (has(KeyCode::KeyK) as i32) - (has(KeyCode::KeyI) as i32);
        st.left_x = (lx * 32767) as i16;
        st.left_y = (ly * 32767) as i16;
        st.right_x = (rx * 32767) as i16;
        st.right_y = (ry * 32767) as i16;
        st
    }
}

fn deadzone_axis(v: i16, dz: i16) -> i16 {
    if v.abs() < dz {
        0
    } else {
        v
    }
}

fn invert_y(y: i16) -> i16 {
    if y == i16::MIN {
        i16::MAX
    } else {
        -y
    }
}

/// Lanza un hilo ligero (~125 Hz) que lee XInput (mando Xbox/DualSense vía XInput) y actualiza Takion si hay cambios.
pub fn spawn_xinput_poller(handle: ControllerHandle, stop: Arc<AtomicBool>) {
    std::thread::spawn(move || {
        let mut last_sent = ControllerState::default();
        let mut had_pad = false;
        while !stop.load(Ordering::Relaxed) {
            let mut active = None;
            for idx in 0..4u32 {
                let mut xs = XINPUT_STATE::default();
                let rc = unsafe { XInputGetState(idx, &mut xs) };
                if rc == 0 {
                    active = Some(xs.Gamepad);
                    break;
                }
            }
            if let Some(gp) = active {
                had_pad = true;
                let mut st = ControllerState::default();
                let b = gp.wButtons;
                if b.0 & XINPUT_GAMEPAD_A.0 != 0 {
                    st.buttons |= btn::CROSS;
                }
                if b.0 & XINPUT_GAMEPAD_B.0 != 0 {
                    st.buttons |= btn::CIRCLE;
                }
                if b.0 & XINPUT_GAMEPAD_X.0 != 0 {
                    st.buttons |= btn::SQUARE;
                }
                if b.0 & XINPUT_GAMEPAD_Y.0 != 0 {
                    st.buttons |= btn::TRIANGLE;
                }
                if b.0 & XINPUT_GAMEPAD_DPAD_UP.0 != 0 {
                    st.buttons |= btn::DPAD_UP;
                }
                if b.0 & XINPUT_GAMEPAD_DPAD_DOWN.0 != 0 {
                    st.buttons |= btn::DPAD_DOWN;
                }
                if b.0 & XINPUT_GAMEPAD_DPAD_LEFT.0 != 0 {
                    st.buttons |= btn::DPAD_LEFT;
                }
                if b.0 & XINPUT_GAMEPAD_DPAD_RIGHT.0 != 0 {
                    st.buttons |= btn::DPAD_RIGHT;
                }
                if b.0 & XINPUT_GAMEPAD_LEFT_SHOULDER.0 != 0 {
                    st.buttons |= btn::L1;
                }
                if b.0 & XINPUT_GAMEPAD_RIGHT_SHOULDER.0 != 0 {
                    st.buttons |= btn::R1;
                }
                if b.0 & XINPUT_GAMEPAD_LEFT_THUMB.0 != 0 {
                    st.buttons |= btn::L3;
                }
                if b.0 & XINPUT_GAMEPAD_RIGHT_THUMB.0 != 0 {
                    st.buttons |= btn::R3;
                }
                if b.0 & XINPUT_GAMEPAD_START.0 != 0 {
                    st.buttons |= btn::OPTIONS;
                }
                if b.0 & XINPUT_GAMEPAD_BACK.0 != 0 {
                    st.buttons |= btn::TOUCHPAD;
                }
                st.l2_state = gp.bLeftTrigger;
                st.r2_state = gp.bRightTrigger;
                st.left_x = deadzone_axis(gp.sThumbLX, 4000);
                st.left_y = invert_y(deadzone_axis(gp.sThumbLY, 4000));
                st.right_x = deadzone_axis(gp.sThumbRX, 4000);
                st.right_y = invert_y(deadzone_axis(gp.sThumbRY, 4000));

                if st != last_sent {
                    handle.set_state(st);
                    last_sent = st;
                }
            } else if had_pad {
                had_pad = false;
                let zero = ControllerState::default();
                if last_sent != zero {
                    handle.set_state(zero);
                    last_sent = zero;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(8));
        }
    });
}

pub struct StreamWindow {
    pub window: Arc<Window>,
    renderer: Dx12StreamRenderer,
    pub keyboard: KeyboardController,
    pub frame_on: bool,
    pub show_frame_in_fs: bool,
}

impl StreamWindow {
    pub fn open<T>(
        target: &EventLoopWindowTarget<T>,
        title: &str,
        width: u32,
        height: u32,
        sharpness: f32,
        frame_on: bool,
        frame_overlay: Option<&FrameOverlaySpec>,
        icon: Option<Icon>,
    ) -> Result<Self, String> {
        let mut wb = WindowBuilder::new()
            .with_title(title)
            .with_inner_size(tao::dpi::LogicalSize::new(
                width.clamp(960, 1600) as f64,
                height.clamp(540, 900) as f64,
            ));
        if let Some(ic) = icon {
            wb = wb.with_window_icon(Some(ic));
        }
        let window = Arc::new(
            wb.build(target)
                .map_err(|e| format!("No se pudo abrir ventana de vídeo: {e}"))?,
        );
        window.set_visible(true);
        window.set_always_on_top(true);
        window.set_always_on_top(false);
        window.set_focus();
        let renderer =
            Dx12StreamRenderer::new(Arc::clone(&window), width, height, sharpness, frame_overlay)?;
        let mut sw = Self {
            window,
            renderer,
            keyboard: KeyboardController::default(),
            frame_on,
            show_frame_in_fs: false,
        };
        sw.render();
        Ok(sw)
    }

    pub fn id(&self) -> WindowId {
        self.window.id()
    }

    pub fn resize(&mut self, w: u32, h: u32) {
        self.renderer.resize(w, h);
        self.render();
    }

    pub fn push_nv12(&mut self, frame: &Nv12Frame) {
        self.renderer.upload_nv12(frame);
        self.render();
    }

    pub fn set_frame_overlay(&mut self, spec: Option<&FrameOverlaySpec>, enabled: bool) {
        self.frame_on = enabled;
        self.renderer.set_frame_overlay(spec);
        self.render();
    }

    pub fn should_show_frame(&self) -> bool {
        if self.window.fullscreen().is_some() {
            self.show_frame_in_fs
        } else {
            self.frame_on
        }
    }

    pub fn toggle_frame(&mut self) -> bool {
        if self.window.fullscreen().is_some() {
            self.show_frame_in_fs = !self.show_frame_in_fs;
            self.render();
            self.show_frame_in_fs
        } else {
            self.frame_on = !self.frame_on;
            self.render();
            self.frame_on
        }
    }

    pub fn toggle_fullscreen(&mut self) -> bool {
        let on = self.window.fullscreen().is_some();
        self.window.set_fullscreen(if on {
            None
        } else {
            self.show_frame_in_fs = false;
            Some(Fullscreen::Borderless(None))
        });
        self.render();
        !on
    }

    pub fn exit_fullscreen(&mut self) -> bool {
        if self.window.fullscreen().is_some() {
            self.window.set_fullscreen(None);
            self.show_frame_in_fs = false;
            self.render();
            true
        } else {
            false
        }
    }

    pub fn render(&mut self) {
        let show = self.should_show_frame();
        self.renderer.render(show);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detectar_agujero_oscuro_y_aspecto_16_9() {
        let mut img = RgbaImage::from_pixel(100, 100, image::Rgba([220, 40, 40, 255]));
        for y in 20..80 {
            for x in 15..85 {
                img.put_pixel(x, y, image::Rgba([5, 5, 5, 255]));
            }
        }
        let vp = punch_center_hole_if_opaque(&mut img).expect("Debe detectar el hueco oscuro");
        assert!((vp[0] - 0.15).abs() < 0.02);
        assert!((vp[1] - 0.20).abs() < 0.02);
        assert!((vp[2] - 0.70).abs() < 0.02);
        assert!((vp[3] - 0.60).abs() < 0.02);
        assert_eq!(img.get_pixel(50, 50).0[3], 0);
        assert_eq!(img.get_pixel(5, 5).0[3], 255);

        let (vr, fr) = compute_composition_rects(1920, 1080, 1920, 1080, Some((1600, 900)), vp, true);
        assert!(fr.is_some());
        assert!((vr[2] - 0.70).abs() < 0.02);
    }

    #[test]
    fn teclado_mapea_controles_dualsense() {
        let mut kb = KeyboardController::default();
        assert!(matches!(
            kb.handle_key(KeyCode::F9, ElementState::Pressed),
            StreamKeyAction::ToggleFrame
        ));
        assert!(matches!(
            kb.handle_key(KeyCode::Enter, ElementState::Pressed),
            StreamKeyAction::ControllerChanged(st) if (st.buttons & btn::CROSS) != 0
        ));
        assert!(matches!(
            kb.handle_key(KeyCode::KeyW, ElementState::Pressed),
            StreamKeyAction::ControllerChanged(st) if st.left_y < -30000
        ));
    }

    #[test]
    fn primary_click_maps_to_cross_without_sticking_or_clearing_enter() {
        let mut kb = KeyboardController::default();
        assert_ne!(kb.handle_primary_mouse(ElementState::Pressed).buttons & btn::CROSS, 0);
        assert_eq!(kb.handle_primary_mouse(ElementState::Released).buttons & btn::CROSS, 0);
        kb.handle_key(KeyCode::Enter, ElementState::Pressed);
        kb.handle_primary_mouse(ElementState::Pressed);
        assert_ne!(kb.handle_primary_mouse(ElementState::Released).buttons & btn::CROSS, 0);
        kb.handle_primary_mouse(ElementState::Pressed);
        assert!(matches!(kb.handle_key(KeyCode::Enter, ElementState::Released), StreamKeyAction::ControllerChanged(st) if (st.buttons & btn::CROSS) != 0));
        assert_eq!(kb.release_all().unwrap().buttons & btn::CROSS, 0);
        assert!(kb.release_all().is_none());
    }

    #[test]
    fn f7_f8_cycle_frames_once_per_press_without_changing_controller() {
        let mut kb = KeyboardController::default();
        assert!(matches!(kb.handle_key(KeyCode::F7, ElementState::Pressed), StreamKeyAction::CycleFrame(-1)));
        assert!(matches!(kb.handle_key(KeyCode::F7, ElementState::Pressed), StreamKeyAction::ControllerChanged(st) if st.buttons == 0));
        kb.handle_key(KeyCode::F7, ElementState::Released);
        assert!(matches!(kb.handle_key(KeyCode::F7, ElementState::Pressed), StreamKeyAction::CycleFrame(-1)));
        assert!(matches!(kb.handle_key(KeyCode::F8, ElementState::Pressed), StreamKeyAction::CycleFrame(1)));
        assert!(matches!(kb.handle_key(KeyCode::F9, ElementState::Pressed), StreamKeyAction::ToggleFrame));
        assert!(matches!(kb.handle_key(KeyCode::F11, ElementState::Pressed), StreamKeyAction::ToggleFullscreen));
    }

    #[test]
    fn escape_sends_and_releases_circle_without_touching_other_buttons() {
        let mut kb = KeyboardController::default();
        kb.handle_key(KeyCode::Enter, ElementState::Pressed);
        assert!(matches!(
            kb.handle_key(KeyCode::Escape, ElementState::Pressed),
            StreamKeyAction::ControllerChanged(st) if (st.buttons & btn::CIRCLE) != 0 && (st.buttons & btn::CROSS) != 0
        ));
        assert!(matches!(
            kb.handle_key(KeyCode::Escape, ElementState::Released),
            StreamKeyAction::ControllerChanged(st) if (st.buttons & btn::CIRCLE) == 0 && (st.buttons & btn::CROSS) != 0
        ));
        kb.handle_key(KeyCode::Backspace, ElementState::Pressed);
        kb.handle_key(KeyCode::Escape, ElementState::Pressed);
        assert!(matches!(
            kb.handle_key(KeyCode::Escape, ElementState::Released),
            StreamKeyAction::ControllerChanged(st) if (st.buttons & btn::CIRCLE) != 0
        ));
        assert!(matches!(
            kb.handle_key(KeyCode::F11, ElementState::Pressed),
            StreamKeyAction::ToggleFullscreen
        ));
    }

    #[test]
    fn instancia_wgpu_solo_dx12() {
        let inst = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::DX12,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let adapters = pollster::block_on(inst.enumerate_adapters(wgpu::Backends::DX12));
        for a in &adapters {
            assert_eq!(a.get_info().backend, wgpu::Backend::Dx12);
        }
    }

    #[test]
    fn dx12_pipelines_compilan_y_renderizan_nv12() {
        let inst = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::DX12,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let adapter = pollster::block_on(inst.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::HighPerformance,
            compatible_surface: None,
            force_fallback_adapter: false,
            ..Default::default()
        }))
        .expect("Adaptador DX12 requerido");
        assert_eq!(adapter.get_info().backend, wgpu::Backend::Dx12);

        let (device, queue) = pollster::block_on(adapter.request_device(&wgpu::DeviceDescriptor {
            label: Some("NitroPlay Test DX12"),
            ..Default::default()
        }))
        .expect("Device DX12 requerido");

        let format = wgpu::TextureFormat::Bgra8UnormSrgb;
        let sampler = device.create_sampler(&wgpu::SamplerDescriptor {
            address_mode_u: wgpu::AddressMode::ClampToEdge,
            address_mode_v: wgpu::AddressMode::ClampToEdge,
            address_mode_w: wgpu::AddressMode::ClampToEdge,
            mag_filter: wgpu::FilterMode::Linear,
            min_filter: wgpu::FilterMode::Linear,
            ..Default::default()
        });
        let ubo = device.create_buffer(&wgpu::BufferDescriptor {
            label: Some("test-ubo"),
            size: 48,
            usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
            mapped_at_creation: false,
        });
        let (_, color) = video_color_profile(adapter.get_info().vendor, "vivid");
        queue.write_buffer(&ubo, 0, &pack_video_uniform([0.0, 0.0, 1.0, 1.0], [64.0, 64.0, 0.5, 1.0], color));

        let nv12_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[tex_entry(0), tex_entry(1), sampler_entry(2), ubo_entry(3)],
        });
        let ov_bgl = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
            label: None,
            entries: &[tex_entry(0), sampler_entry(1), ubo_entry(2)],
        });
        let nv12_sh = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("nv12-test"),
            source: wgpu::ShaderSource::Wgsl(NV12_WGSL.into()),
        });
        let ov_sh = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("ov-test"),
            source: wgpu::ShaderSource::Wgsl(OVERLAY_WGSL.into()),
        });
        let nv12_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&nv12_bgl)],
            immediate_size: 0,
        });
        let ov_pl = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: None,
            bind_group_layouts: &[Some(&ov_bgl)],
            immediate_size: 0,
        });
        let nv12_pipe = create_quad_pipeline(&device, "nv12-t", &nv12_pl, &nv12_sh, format, wgpu::BlendState::REPLACE);
        let ov_pipe = create_quad_pipeline(&device, "ov-t", &ov_pl, &ov_sh, format, wgpu::BlendState::ALPHA_BLENDING);
        let nv12_tex = create_nv12_textures(&device, &queue, &nv12_bgl, &sampler, &ubo, 64, 64);

        let ov_tex = device.create_texture(&wgpu::TextureDescriptor {
            label: None,
            size: wgpu::Extent3d { width: 4, height: 4, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8UnormSrgb,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let ov_view = ov_tex.create_view(&Default::default());
        let ov_bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: None,
            layout: &ov_bgl,
            entries: &[
                wgpu::BindGroupEntry { binding: 0, resource: wgpu::BindingResource::TextureView(&ov_view) },
                wgpu::BindGroupEntry { binding: 1, resource: wgpu::BindingResource::Sampler(&sampler) },
                wgpu::BindGroupEntry { binding: 2, resource: ubo.as_entire_binding() },
            ],
        });

        let target = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("offscreen"),
            size: wgpu::Extent3d { width: 64, height: 64, depth_or_array_layers: 1 },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
            view_formats: &[],
        });
        let tview = target.create_view(&Default::default());
        let mut enc = device.create_command_encoder(&Default::default());
        {
            let mut rp = enc.begin_render_pass(&wgpu::RenderPassDescriptor {
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &tview,
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu::Operations { load: wgpu::LoadOp::Clear(wgpu::Color::BLACK), store: wgpu::StoreOp::Store },
                })],
                ..Default::default()
            });
            rp.set_pipeline(&nv12_pipe);
            rp.set_bind_group(0, &nv12_tex.bind_group, &[]);
            rp.draw(0..4, 0..1);
            rp.set_pipeline(&ov_pipe);
            rp.set_bind_group(0, &ov_bg, &[]);
            rp.draw(0..4, 0..1);
        }
        queue.submit(std::iter::once(enc.finish()));
        let _ = device.poll(wgpu::PollType::Wait { submission_index: None, timeout: None });
    }
}
