use std::{
    slice,
    sync::{Arc, OnceLock},
};

use anyhow::{Context, Result};
use collections::FxHashMap;
use gpui_render::{
    InstanceRange, TargetStack,
    artifacts::{Dx11DrawConstants, Dx11DrawConstantsBinding},
    blur::{
        BlurAxis, BlurKernel, BlurUniforms, FilterCompositeClip,
        GAUSSIAN_CUTOFF_STANDARD_DEVIATIONS, downsampled_dimension,
    },
    path_types::{PathRasterizationVertex, PathSprite},
    shaders::{
        common::{FontRasterizationUniforms, GlobalUniforms, ShaderBool, SurfaceColorFormat},
        interface as shader_interface,
        surface::SurfaceUniforms,
    },
};
use gpui_util::ResultExt;
use smallvec::SmallVec;
use wgsl_rs::std::{vec2f, vec4f};
use windows::{
    Win32::{
        Foundation::{FreeLibrary, HMODULE, HWND, RECT},
        Graphics::{
            Direct3D::*,
            Direct3D11::*,
            DirectComposition::*,
            DirectWrite::*,
            Dxgi::{Common::*, *},
        },
        System::LibraryLoader::LoadLibraryA,
    },
    core::{HSTRING, Interface, PCSTR},
};
#[cfg(feature = "screen-capture")]
use windows_061::core::Interface as _;

use crate::damage::{
    Area, Damage, DamageTracker, Frame, MAX_RECTS, QuadCut, ShadowCut, Shift, backdrop_output,
    composited_overlays, group_output, monochrome_area, occluding_order, occlusion_pieces,
    overlay_hash, path_area, polychrome_area, quad_area, quad_cuts, reads_flat_color, shadow_area,
    shadow_cuts, subpixel_area, underline_area, visible_runs, visible_runs_inside,
};
use crate::directx_renderer::shader_resources::ShaderModule;
use crate::*;
use gpui::*;

pub(crate) const DISABLE_DIRECT_COMPOSITION: &str = "GPUI_DISABLE_DIRECT_COMPOSITION";
/// Hydra patch: `GPUI_DISABLE_DAMAGE=1` redraws the whole window every frame (damage tracking
/// off), to tell a damage-tracking artifact from anything else.
const DISABLE_DAMAGE: &str = "GPUI_DISABLE_DAMAGE";
const RENDER_TARGET_FORMAT: DXGI_FORMAT = DXGI_FORMAT_B8G8R8A8_UNORM;
// This configuration is used for MSAA rendering on paths only, and it's guaranteed to be supported by DirectX 11.
const PATH_MULTISAMPLE_COUNT: u32 = 4;
const MAX_INSTANCE_BUFFER_SIZE: usize = 256 * 1024 * 1024;
// Group 0 occupies registers 0 and 1 in native shaders, so generated group-1 bindings start at 2.
const GROUP_1_REGISTER_OFFSET: u32 = 2;
const DATA_REGISTER: u32 = shader_interface::DATA_BUFFER_BINDING + GROUP_1_REGISTER_OFFSET;
const PRIMARY_TEXTURE_REGISTER: u32 =
    shader_interface::PRIMARY_TEXTURE_BINDING + GROUP_1_REGISTER_OFFSET;
const PRIMARY_SAMPLER_REGISTER: u32 =
    shader_interface::PRIMARY_SAMPLER_BINDING + GROUP_1_REGISTER_OFFSET;
const SURFACE_SAMPLER_REGISTER: u32 =
    shader_interface::SURFACE_SAMPLER_BINDING + GROUP_1_REGISTER_OFFSET;

pub(crate) struct FontInfo {
    pub gamma_ratios: [f32; 4],
    pub grayscale_enhanced_contrast: f32,
    pub subpixel_enhanced_contrast: f32,
    pub is_bgr: bool,
}

pub(crate) struct DirectXRenderer {
    hwnd: HWND,
    atlas: Arc<DirectXAtlas>,
    devices: Option<DirectXRendererDevices>,
    resources: Option<DirectXResources>,
    globals: DirectXGlobalElements,
    pipelines: DirectXRenderPipelines,
    direct_composition: Option<DirectComposition>,
    font_info: &'static FontInfo,

    width: u32,
    height: u32,

    /// Whether we want to skip drawing due to device lost events.
    ///
    /// In that case we want to discard the first frame that we draw as we got reset in the middle of a frame
    /// meaning we lost all the allocated gpu textures and scene resources.
    skip_draws: bool,

    /// The render target currently bound for the main scene this frame (the offscreen
    /// `scene_color` when blur filters are present, a content-filter group texture inside such a
    /// group, or the swapchain otherwise). `draw_paths_to_intermediate` restores to this after
    /// its own pass so paths land on the correct target.
    active_render_target: Option<ID3D11RenderTargetView>,
    path_rasterization_vertices: Vec<PathRasterizationVertex>,
    path_sprites: Vec<PathSprite>,

    /// Hydra patch: what changed since the last frame (`damage.rs`).
    damage: DamageTracker,
    /// Hydra patch: frames redraw only their damage (`ClearView` is there and
    /// `GPUI_DISABLE_DAMAGE` isn't set).
    damage_enabled: bool,
    /// Hydra patch: the adapter is WARP (Direct3D on the CPU): backdrop blurs aren't drawn.
    software: bool,
    /// Hydra patch: the window rectangle this frame redraws (device pixels); main-scene draws
    /// are scissored to it.
    frame_scissor: RECT,
    /// Hydra patch: isolated groups open while drawing. Their children draw unscissored into
    /// the group's target (a transform group's children paint untransformed, elsewhere).
    isolated_depth: usize,
    /// Hydra patch: the last frame's background was opaque (it is the canvas' clear color).
    last_opaque: Option<bool>,
    /// Hydra patch: what the last presents changed (newest first, `None`: all of it). The
    /// swap chain's buffers rotate in order, so the one drawn into now last held the frame
    /// `BUFFER_COUNT` presents ago: it misses those presents' changes and this frame's.
    presented: std::collections::VecDeque<Option<SmallVec<[RECT; 5]>>>,
    /// Hydra patch: `GPUI_DAMAGE_STATS=1` prints what frames redrew every 2 seconds.
    stats: Option<DamageStats>,
    /// Hydra patch: `GPUI_WARP_PROFILE=1` times each step of a frame on the device.
    warp_profile: Option<WarpProfile>,
    /// Hydra patch: `GPUI_STARTUP_STATS=1` times the first frames.
    startup: Option<StartupStats>,
    /// Hydra patch: whether a frame was ever presented (a new window waits cloaked for it).
    ever_presented: bool,
    /// Hydra patch: whether the last frame drew composited overlays over the presented frame
    /// (`damage::composited_overlays`), and what they drew.
    overlay_composite: bool,
    /// Hydra patch: whether the last frame had quads marked as overlays at all.
    overlay_marked: bool,
    overlay_hash: u64,
    /// Hydra patch: where the last frame drew them (cleared to the canvas again first).
    overlay_rects: SmallVec<[RECT; 8]>,
    video_scene: Option<VideoScene>,
    last_frame: Option<Frame>,
    is_uploaded: bool,
}

struct VideoScene {
    scene: Scene,
    appearance: WindowBackgroundAppearance,
    frame: Option<Frame>,
}

#[derive(Debug)]
struct LostTile;

impl std::fmt::Display for LostTile {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("an atlas tile of the kept scene was given up")
    }
}

impl std::error::Error for LostTile {}

fn draws_a_removed_tile(scene: &Scene, frame: Option<&Frame>, removed: &[AtlasTile]) -> bool {
    if removed.is_empty() {
        return false;
    }
    let is_redrawn = |area: Area| {
        frame.is_none_or(|frame| {
            let mut rects = frame.rects.iter();
            rects.any(|rect| Area::from_rect(*rect).intersects(&area))
        })
    };
    let has_group = scene
        .filter_boundaries
        .iter()
        .any(|boundary| is_redrawn(group_output(boundary)));
    let is_lost = |area: Area, tile: &AtlasTile| {
        (has_group || is_redrawn(area))
            && removed
                .iter()
                .any(|r| (r.texture_id, r.tile_id) == (tile.texture_id, tile.tile_id))
    };
    let mut monochrome = scene.monochrome_sprites.iter();
    let mut subpixel = scene.subpixel_sprites.iter();
    let mut polychrome = scene.polychrome_sprites.iter();
    monochrome.any(|sprite| is_lost(monochrome_area(sprite), &sprite.tile))
        || subpixel.any(|sprite| is_lost(subpixel_area(sprite), &sprite.tile))
        || polychrome.any(|sprite| is_lost(polychrome_area(sprite), &sprite.tile))
}

/// Hydra patch (measuring only): `GPUI_STARTUP_STATS=1` prints when the renderer was made and
/// when each of the first three frames entered the renderer, was submitted and was finished by
/// the device (it waits for that), in milliseconds since the process started.
struct StartupStats {
    query: ID3D11Query,
    frames: u32,
}

impl StartupStats {
    fn new(device: &ID3D11Device) -> Option<Self> {
        if std::env::var_os("GPUI_STARTUP_STATS").is_none_or(|v| v == "0") {
            return None;
        }
        let desc = D3D11_QUERY_DESC {
            Query: D3D11_QUERY_EVENT,
            MiscFlags: 0,
        };
        let mut query = None;
        unsafe { device.CreateQuery(&desc, Some(&mut query)) }.ok()?;
        Some(Self {
            query: query?,
            frames: 0,
        })
    }

    /// Waits until the device has done everything submitted.
    fn wait(&self, ctx: &ID3D11DeviceContext) {
        unsafe {
            ctx.End(&self.query);
            loop {
                let mut done: i32 = 0;
                let _ = ctx.GetData(
                    &self.query,
                    Some(&mut done as *mut i32 as *mut core::ffi::c_void),
                    std::mem::size_of::<i32>() as u32,
                    0,
                );
                if done != 0 {
                    break;
                }
                std::thread::yield_now();
            }
        }
    }
}

/// Hydra patch (measuring only): milliseconds since this process was created.
pub(crate) fn ms_since_process_start() -> f64 {
    use windows::Win32::{
        Foundation::FILETIME,
        System::{
            SystemInformation::GetSystemTimePreciseAsFileTime,
            Threading::{GetCurrentProcess, GetProcessTimes},
        },
    };
    let ticks = |time: FILETIME| ((time.dwHighDateTime as u64) << 32) | time.dwLowDateTime as u64;
    let (mut created, mut exited, mut kernel, mut user) = Default::default();
    if unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut created,
            &mut exited,
            &mut kernel,
            &mut user,
        )
    }
    .is_err()
    {
        return 0.0;
    }
    let now = unsafe { GetSystemTimePreciseAsFileTime() };
    ticks(now).saturating_sub(ticks(created)) as f64 / 10_000.0
}

/// Hydra patch (measuring only): `GPUI_WARP_PROFILE=1` waits for the device after each step of
/// a frame and books how long the step took, so a software renderer's work (which runs on its
/// own threads, after the calls return) shows per step. Printed every 2 seconds. It stalls the
/// pipeline, so frames take longer overall.
struct WarpProfile {
    query: ID3D11Query,
    since: std::time::Instant,
    last: std::time::Instant,
    frames: u32,
    steps: Vec<(&'static str, f64)>,
    /// The part of each step's time spent in the calls, before waiting for the device.
    submit: Vec<(&'static str, f64)>,
    /// `GPUI_WARP_PROFILE=2`: each render command of a pass is its own step.
    detail: bool,
    /// Instances drawn per step (detail only).
    instances: Vec<(&'static str, f64)>,
}

impl WarpProfile {
    fn new(device: &ID3D11Device) -> Option<Self> {
        let level = std::env::var("GPUI_WARP_PROFILE").unwrap_or_default();
        if level != "1" && level != "2" {
            return None;
        }
        let desc = D3D11_QUERY_DESC {
            Query: D3D11_QUERY_EVENT,
            MiscFlags: 0,
        };
        let mut query = None;
        unsafe { device.CreateQuery(&desc, Some(&mut query)) }.ok()?;
        let now = std::time::Instant::now();
        Some(Self {
            query: query?,
            since: now,
            last: now,
            frames: 0,
            steps: Vec::new(),
            submit: Vec::new(),
            detail: level == "2",
            instances: Vec::new(),
        })
    }

    fn start(&mut self) {
        self.last = std::time::Instant::now();
    }

    /// Waits until the device has done everything submitted, and books the time since the
    /// last mark under `step`.
    fn mark(&mut self, ctx: &ID3D11DeviceContext, step: &'static str) {
        // the calls of the step themselves (the CPU side), before waiting for the device
        let submitted = std::time::Instant::now();
        let submit_ms = submitted.duration_since(self.last).as_secs_f64() * 1000.0;
        match self.submit.iter_mut().find(|(name, _)| *name == step) {
            Some(entry) => entry.1 += submit_ms,
            None => self.submit.push((step, submit_ms)),
        }
        unsafe {
            ctx.End(&self.query);
            loop {
                let mut done: i32 = 0;
                let _ = ctx.GetData(
                    &self.query,
                    Some(&mut done as *mut i32 as *mut core::ffi::c_void),
                    std::mem::size_of::<i32>() as u32,
                    0,
                );
                if done != 0 {
                    break;
                }
                std::thread::yield_now();
            }
        }
        let now = std::time::Instant::now();
        let ms = now.duration_since(self.last).as_secs_f64() * 1000.0;
        self.last = now;
        match self.steps.iter_mut().find(|(name, _)| *name == step) {
            Some(entry) => entry.1 += ms,
            None => self.steps.push((step, ms)),
        }
    }

    fn end_frame(&mut self) {
        self.frames += 1;
        if self.since.elapsed().as_secs_f64() < 2.0 {
            return;
        }
        let frames = self.frames as f64;
        let draws = DRAW_CALLS.swap(0, std::sync::atomic::Ordering::Relaxed) as f64;
        let passes = PASSES.swap(0, std::sync::atomic::Ordering::Relaxed) as f64;
        eprintln!(
            "warp-profile: {} frames, {:.1} passes and {:.0} draw calls each; ms per frame: {}",
            self.frames,
            passes / frames,
            draws / frames,
            self.steps
                .iter()
                .map(|(name, ms)| {
                    let submit = self
                        .submit
                        .iter()
                        .find(|(n, _)| n == name)
                        .map_or(0.0, |(_, ms)| *ms);
                    let instances = self
                        .instances
                        .iter()
                        .find(|(n, _)| n == name)
                        .map(|(_, count)| format!(", {:.0} inst", count / frames))
                        .unwrap_or_default();
                    format!(
                        "{name} {:.1} ({:.1} calls{instances})",
                        ms / frames,
                        submit / frames
                    )
                })
                .collect::<Vec<_>>()
                .join(", ")
        );
        self.steps.clear();
        self.submit.clear();
        self.instances.clear();
        self.frames = 0;
        self.since = std::time::Instant::now();
    }
}

/// Hydra patch: frames drawn over a 2-second window (`GPUI_DAMAGE_STATS=1`).
struct DamageStats {
    since: std::time::Instant,
    skipped: u32,
    partial: u32,
    /// Partial frames that shifted a scrolled region.
    shifted: u32,
    full: u32,
    /// Redrawn pixels over window pixels, summed over drawn frames.
    coverage: f64,
    /// Hydra patch: quad pixels rasterized over window pixels, summed over drawn frames.
    quad_coverage: f64,
    /// Hydra patch: quad instances submitted (vertex-shaded), summed over drawn frames.
    quad_instances: u64,
    /// Wall time of drawing and presenting, summed and the longest.
    total_ms: f64,
    max_ms: f64,
    reasons: std::collections::BTreeMap<&'static str, u32>,
}

impl DamageStats {
    fn new() -> Self {
        Self {
            since: std::time::Instant::now(),
            skipped: 0,
            partial: 0,
            shifted: 0,
            full: 0,
            coverage: 0.0,
            quad_coverage: 0.0,
            quad_instances: 0,
            total_ms: 0.0,
            max_ms: 0.0,
            reasons: Default::default(),
        }
    }

    fn report(&mut self, width: u32, height: u32, software: bool) {
        if self.since.elapsed() < std::time::Duration::from_secs(2) {
            return;
        }
        let drawn = self.partial + self.full;
        if drawn + self.skipped > 0 {
            let reasons = self
                .reasons
                .iter()
                .map(|(reason, count)| format!("{count} {reason}"))
                .collect::<Vec<_>>()
                .join(", ");
            eprintln!(
                "damage {width}x{height}{}: {drawn} drawn ({} full, {} partial, {} of them \
                 shifted), {} skipped; {:.0}% of the window redrawn per drawn frame, quads \
                 {:.2}x that, {:.0} quad instances; draw+present {:.1} ms mean, {:.1} ms max; \
                 full because: {}",
                if software { " WARP" } else { "" },
                self.full,
                self.partial,
                self.shifted,
                self.skipped,
                if drawn > 0 {
                    100.0 * self.coverage / drawn as f64
                } else {
                    0.0
                },
                if self.coverage > 0.0 {
                    self.quad_coverage / self.coverage
                } else {
                    0.0
                },
                if drawn > 0 {
                    self.quad_instances as f64 / drawn as f64
                } else {
                    0.0
                },
                if drawn > 0 {
                    self.total_ms / drawn as f64
                } else {
                    0.0
                },
                self.max_ms,
                if reasons.is_empty() {
                    "-".into()
                } else {
                    reasons
                },
            );
        }
        *self = Self::new();
    }
}

/// Direct3D objects
#[derive(Clone)]
pub(crate) struct DirectXRendererDevices {
    pub(crate) adapter: IDXGIAdapter1,
    pub(crate) dxgi_factory: IDXGIFactory6,
    pub(crate) device: ID3D11Device,
    pub(crate) device_context: ID3D11DeviceContext,
    /// Hydra patch: for `ClearView`, which clears only the redrawn rectangle.
    device_context1: Option<ID3D11DeviceContext1>,
    /// Hydra patch: `CopySubresourceRegion1` may copy a texture onto itself, overlapping
    /// (`D3D11_FEATURE_DATA_D3D11_OPTIONS::CopyWithOverlap`): a scroll moves the canvas in one
    /// copy instead of two through a scratch texture.
    copy_with_overlap: bool,
    dxgi_device: Option<IDXGIDevice>,
    annotation: Option<ID3DUserDefinedAnnotation>,
}

struct DirectXResources {
    // Direct3D rendering objects
    swap_chain: Option<IDXGISwapChain1>,
    // The default rasterizer state, and the same with the scissor test (blur passes).
    rasterizer: ID3D11RasterizerState,
    scissor_rasterizer: ID3D11RasterizerState,
    render_target: Option<ID3D11Texture2D>,
    render_target_view: Option<ID3D11RenderTargetView>,

    // Path intermediates are absent until a scene contains a path batch.
    path: Option<PathResources>,

    // Offscreen targets are absent until a scene actually needs a blur/filter pass.
    blur: Option<BlurResources>,

    // Hydra patch: the frame, kept between frames so the next one redraws only what changed.
    // Scenes draw here and the result is copied into the swap chain's buffer. Absent until the
    // first frame after creation or a resize.
    canvas: Option<ColorTarget>,
    // Hydra patch: where a scrolled region's pixels pass through on their way (`shift_canvas`).
    shift_scratch: Option<ID3D11Texture2D>,

    // Views for capture textures that are referenced by the current scene. Keeping the
    // underlying texture alive makes its COM pointer a stable cache key.
    #[cfg(feature = "screen-capture")]
    surface_views: FxHashMap<usize, CachedSurfaceView>,

    // Hydra patch: shared video textures opened on this device, by `WindowsVideoFrame::id`.
    // A player rotates a small pool, so entries stay while they were drawn recently.
    video_textures: FxHashMap<u64, CachedVideoTexture>,
    // Frames rendered, the clock for `CachedVideoTexture::last_drawn`.
    rendered_frames: u64,

    // Cached viewport
    viewport: D3D11_VIEWPORT,
}

#[cfg(feature = "screen-capture")]
struct CachedSurfaceView {
    #[expect(dead_code)]
    texture: ID3D11Texture2D,
    srv: Option<ID3D11ShaderResourceView>,
}

/// Hydra patch: an NV12 texture another device shares (`SurfaceSource::WindowsVideo`), with a
/// view of each plane.
struct CachedVideoTexture {
    #[expect(dead_code)]
    texture: ID3D11Texture2D,
    mutex: IDXGIKeyedMutex,
    luma: Option<ID3D11ShaderResourceView>,
    chroma: Option<ID3D11ShaderResourceView>,
    last_drawn: u64,
}

/// Window pixels added to a blur kernel's reach (3 sigma) when scissoring its passes, so the
/// rounding of half-resolution coordinates never cuts a tap.
const BLUR_REACH_SLACK: f32 = 4.0;
/// The scissored passes that read past their own output: the vertical pass reads the
/// horizontal one's, which reads the downsample's.
const BLUR_PASSES_READING_AHEAD: f32 = 2.0;
/// Window pixels kept around the scissor for the composite's bilinear taps.
const BLUR_SAMPLE_SLACK: f32 = 4.0;

/// Frames a shared video texture stays open after it was last drawn.
const VIDEO_TEXTURE_IDLE_FRAMES: u64 = 32;
/// How long a draw waits for the decoder to release a video texture.
const VIDEO_TEXTURE_WAIT_MS: u32 = 50;

fn open_video_texture(device: &ID3D11Device, handle: isize) -> Result<CachedVideoTexture> {
    let device1: ID3D11Device1 = device.cast()?;
    let texture: ID3D11Texture2D = unsafe {
        device1.OpenSharedResource1(windows::Win32::Foundation::HANDLE(handle as *mut _))?
    };
    let mutex: IDXGIKeyedMutex = texture.cast()?;
    let plane = |format: DXGI_FORMAT| -> Result<Option<ID3D11ShaderResourceView>> {
        let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
            Format: format,
            ViewDimension: D3D11_SRV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_SRV {
                    MostDetailedMip: 0,
                    MipLevels: 1,
                },
            },
        };
        let mut view = None;
        unsafe { device.CreateShaderResourceView(&texture, Some(&desc), Some(&mut view))? };
        Ok(view)
    };
    // NV12: an R8 view reads the Y plane, an R8G8 view the interleaved CbCr plane.
    let luma = plane(DXGI_FORMAT_R8_UNORM)?;
    let chroma = plane(DXGI_FORMAT_R8G8_UNORM)?;
    Ok(CachedVideoTexture {
        texture,
        mutex,
        luma,
        chroma,
        last_drawn: 0,
    })
}

struct PathResources {
    texture: ID3D11Texture2D,
    srv: Option<ID3D11ShaderResourceView>,
    msaa_texture: ID3D11Texture2D,
    msaa_view: Option<ID3D11RenderTargetView>,
}

impl PathResources {
    fn new(device: &ID3D11Device, width: u32, height: u32) -> Result<Self> {
        let (texture, srv) = create_path_intermediate_texture(device, width, height)?;
        let (msaa_texture, msaa_view) =
            create_path_intermediate_msaa_texture_and_view(device, width, height)?;
        Ok(Self {
            texture,
            srv,
            msaa_texture,
            msaa_view,
        })
    }
}

struct ColorTarget {
    texture: ID3D11Texture2D,
    target: Option<ID3D11RenderTargetView>,
    source: Option<ID3D11ShaderResourceView>,
}

/// Isolated groups use full-resolution targets; blur scratch uses half resolution. (The scene
/// draws into `DirectXResources::canvas`.)
struct BlurResources {
    scratch: Option<[ColorTarget; 2]>,
    snapshot: Option<ColorTarget>,
    groups: Vec<ColorTarget>,
}

struct DirectXRenderPipelines {
    shadow_pipeline: PipelineState<Shadow>,
    quad_pipeline: PipelineState<Quad>,
    path_rasterization_pipeline: PipelineState<PathRasterizationVertex>,
    path_sprite_pipeline: PipelineState<PathSprite>,
    underline_pipeline: PipelineState<Underline>,
    mono_sprites: PipelineState<MonochromeSprite>,
    subpixel_sprites: PipelineState<SubpixelSprite>,
    poly_sprites: PipelineState<PolychromeSprite>,
    surfaces: SurfacePipeline,
    // Blur: not the generic PipelineState, since these sample a texture instead of
    // reading a structured instance buffer; parameters live in a cbuffer at b2.
    blur_downsample_vertex: ID3D11VertexShader,
    blur_downsample_fragment: ID3D11PixelShader,
    blur_vertex: ID3D11VertexShader,
    blur_fragment: ID3D11PixelShader,
    blur_composite_vertex: ID3D11VertexShader,
    blur_composite_fragment: ID3D11PixelShader,
    smoothed_blur_composite_vertex: ID3D11VertexShader,
    smoothed_blur_composite_fragment: ID3D11PixelShader,
    blur_params_buffer: ID3D11Buffer,
    blur_blend_replace: ID3D11BlendState,
    blur_blend_composite: ID3D11BlendState,
}

/// The generated `surfaces` pipeline: one draw per surface, per-draw uniforms.
struct SurfacePipeline {
    vertex: ID3D11VertexShader,
    fragment: ID3D11PixelShader,
    params_buffer: ID3D11Buffer,
    blend: ID3D11BlendState,
}

struct DirectXGlobalElements {
    globals_buffer: Option<ID3D11Buffer>,
    font_buffer: Option<ID3D11Buffer>,
    /// Per-draw [`Dx11DrawConstants`]; rewritten before every instanced draw.
    draw_constants_buffer: ID3D11Buffer,
    sampler: Option<ID3D11SamplerState>,
    /// Hydra patch: linear and clamped to the edge, for blur passes and surfaces. A wrapping
    /// read past one edge would pick up the opposite edge (a video's frame, or texels a
    /// scissored blur pass left stale).
    clamped_sampler: Option<ID3D11SamplerState>,
}

impl DirectXGlobalElements {
    /// Global constant buffers at registers b0 (globals) and b1 (font rasterization).
    fn cbuffers(&self) -> [Option<ID3D11Buffer>; 2] {
        [self.globals_buffer.clone(), self.font_buffer.clone()]
    }
}

/// Frame-wide state that every batch draw binds alongside its own pipeline.
struct FrameBindings<'a> {
    device_context: &'a ID3D11DeviceContext,
    viewport: &'a D3D11_VIEWPORT,
    globals: &'a DirectXGlobalElements,
}

struct Annotation<'a>(&'a ID3DUserDefinedAnnotation);

impl<'a> Annotation<'a> {
    fn new(annotation: &'a ID3DUserDefinedAnnotation, label: HSTRING) -> Self {
        unsafe { annotation.BeginEvent(&label) };
        Self(annotation)
    }
}

impl Drop for Annotation<'_> {
    fn drop(&mut self) {
        unsafe { self.0.EndEvent() };
    }
}

struct DirectComposition {
    comp_device: IDCompositionDevice,
    comp_target: IDCompositionTarget,
    comp_visual: IDCompositionVisual,
    _root: IDCompositionVisual,
    hwnd: HWND,
    generation: u64,
}

/// Hydra patch: a window's DirectComposition device and the visual under its swap chain,
/// where native content (a web view's visual) goes. Pixels a `SurfaceSource::WindowsHole`
/// clears show it. `generation` changes when the renderer recreates its device, and the
/// content must then be added again to the new visual.
#[derive(Clone)]
pub struct NativeLayer {
    pub device: IDCompositionDevice,
    pub visual: IDCompositionVisual,
    pub generation: u64,
}

thread_local! {
    static NATIVE_LAYERS: std::cell::RefCell<FxHashMap<isize, NativeLayer>> =
        std::cell::RefCell::new(FxHashMap::default());
}

static NATIVE_LAYER_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Hydra patch: the native layer of the window `hwnd`, while it renders with
/// DirectComposition.
pub fn native_layer(hwnd: HWND) -> Option<NativeLayer> {
    NATIVE_LAYERS.with(|layers| layers.borrow().get(&(hwnd.0 as isize)).cloned())
}

impl DirectXRendererDevices {
    pub(crate) fn new(
        directx_devices: &DirectXDevices,
        disable_direct_composition: bool,
    ) -> Result<Self> {
        let DirectXDevices {
            adapter,
            dxgi_factory,
            device,
            device_context,
        } = directx_devices;
        let dxgi_device = if disable_direct_composition {
            None
        } else {
            Some(device.cast().context("Creating DXGI device")?)
        };
        let annotation = device_context.cast().ok();
        let device_context1: Option<ID3D11DeviceContext1> = device_context.cast().ok();
        let copy_with_overlap = device_context1.is_some() && {
            let mut options = D3D11_FEATURE_DATA_D3D11_OPTIONS::default();
            unsafe {
                device.CheckFeatureSupport(
                    D3D11_FEATURE_D3D11_OPTIONS,
                    &mut options as *mut _ as *mut _,
                    std::mem::size_of::<D3D11_FEATURE_DATA_D3D11_OPTIONS>() as u32,
                )
            }
            .is_ok()
                && options.CopyWithOverlap.as_bool()
        };
        log::info!("Direct3D copies with overlap: {copy_with_overlap}");

        Ok(Self {
            adapter: adapter.clone(),
            dxgi_factory: dxgi_factory.clone(),
            device: device.clone(),
            device_context: device_context.clone(),
            device_context1,
            copy_with_overlap,
            dxgi_device,
            annotation,
        })
    }
}

impl DirectXRenderer {
    pub(crate) fn new(
        hwnd: HWND,
        directx_devices: &DirectXDevices,
        disable_direct_composition: bool,
    ) -> Result<Self> {
        if disable_direct_composition {
            log::info!("Direct Composition is disabled.");
        }

        let begun = std::time::Instant::now();
        let devices = DirectXRendererDevices::new(directx_devices, disable_direct_composition)
            .context("Creating DirectX devices")?;
        let atlas = Arc::new(DirectXAtlas::new(&devices.device, &devices.device_context));

        let resources = DirectXResources::new(&devices, 1, 1, hwnd, disable_direct_composition)
            .context("Creating DirectX resources")?;
        let globals = DirectXGlobalElements::new(&devices.device)
            .context("Creating DirectX global elements")?;
        let before_pipelines = begun.elapsed();
        let pipelines = DirectXRenderPipelines::new(&devices.device)
            .context("Creating DirectX render pipelines")?;
        let pipelines_took = begun.elapsed() - before_pipelines;

        let direct_composition = if disable_direct_composition {
            None
        } else {
            let composition = DirectComposition::new(devices.dxgi_device.as_ref().unwrap(), hwnd)
                .context("Creating DirectComposition")?;
            composition
                .set_swap_chain(resources.swap_chain()?)
                .context("Setting swap chain for DirectComposition")?;
            Some(composition)
        };

        let software = is_software_adapter(&devices.adapter);
        let damage_enabled = damage_enabled(&devices);
        let warp_profile = WarpProfile::new(&devices.device);
        let startup = StartupStats::new(&devices.device);
        if startup.is_some() {
            eprintln!(
                "startup: renderer ready at {:.0} ms ({:.0} ms: swap chain and buffers {:.0}, pipelines {:.0})",
                ms_since_process_start(),
                begun.elapsed().as_secs_f64() * 1000.0,
                before_pipelines.as_secs_f64() * 1000.0,
                pipelines_took.as_secs_f64() * 1000.0,
            );
        }
        Ok(DirectXRenderer {
            hwnd,
            atlas,
            devices: Some(devices),
            resources: Some(resources),
            globals,
            pipelines,
            direct_composition,
            font_info: Self::get_font_info(),
            width: 1,
            height: 1,
            skip_draws: false,
            active_render_target: None,
            path_rasterization_vertices: Vec::new(),
            path_sprites: Vec::new(),
            damage: DamageTracker::new(),
            damage_enabled,
            software,
            frame_scissor: RECT::default(),
            isolated_depth: 0,
            last_opaque: None,
            presented: std::collections::VecDeque::new(),
            stats: std::env::var_os("GPUI_DAMAGE_STATS")
                .is_some_and(|value| !value.is_empty() && value != "0")
                .then(DamageStats::new),
            warp_profile,
            startup,
            ever_presented: false,
            overlay_composite: false,
            overlay_marked: false,
            overlay_hash: 0,
            overlay_rects: SmallVec::new(),
            video_scene: None,
            last_frame: None,
            is_uploaded: false,
        })
    }

    pub(crate) fn new_offscreen(directx_devices: &DirectXDevices) -> Result<Self> {
        let devices = DirectXRendererDevices::new(directx_devices, true)
            .context("Creating DirectX devices")?;
        let atlas = Arc::new(DirectXAtlas::new(&devices.device, &devices.device_context));
        let resources = DirectXResources::new_offscreen(&devices, 1, 1)
            .context("Creating DirectX resources")?;
        let globals = DirectXGlobalElements::new(&devices.device)
            .context("Creating DirectX global elements")?;
        let pipelines = DirectXRenderPipelines::new(&devices.device)
            .context("Creating DirectX render pipelines")?;
        let software = is_software_adapter(&devices.adapter);
        let warp_profile = WarpProfile::new(&devices.device);
        Ok(DirectXRenderer {
            hwnd: HWND::default(),
            atlas,
            devices: Some(devices),
            resources: Some(resources),
            globals,
            pipelines,
            direct_composition: None,
            font_info: Self::get_font_info(),
            width: 1,
            height: 1,
            skip_draws: false,
            active_render_target: None,
            path_rasterization_vertices: Vec::new(),
            path_sprites: Vec::new(),
            // its owner reads the whole target each frame: drawn whole
            damage: DamageTracker::new(),
            damage_enabled: false,
            software,
            frame_scissor: RECT::default(),
            isolated_depth: 0,
            last_opaque: None,
            presented: std::collections::VecDeque::new(),
            stats: None,
            warp_profile,
            startup: None,
            ever_presented: false,
            overlay_composite: false,
            overlay_marked: false,
            overlay_hash: 0,
            overlay_rects: SmallVec::new(),
            video_scene: None,
            last_frame: None,
            is_uploaded: false,
        })
    }

    pub(crate) fn draw_offscreen(&mut self, scene: &Scene) -> Result<()> {
        let device = &self.devices.as_ref().context("devices missing")?.device;
        unsafe { device.GetDeviceRemovedReason() }.context("The device was removed")?;
        // drawn whole into the canvas, then copied into the target its owner reads
        self.render_frame(
            scene,
            WindowBackgroundAppearance::Transparent,
            None,
            &[],
            &[],
        )
    }

    pub(crate) fn offscreen_target(&self) -> Option<ID3D11Texture2D> {
        self.resources.as_ref()?.render_target.clone()
    }

    pub(crate) fn offscreen_device(&self) -> Option<(ID3D11Device, ID3D11DeviceContext)> {
        let devices = self.devices.as_ref()?;
        Some((devices.device.clone(), devices.device_context.clone()))
    }

    pub(crate) fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        self.atlas.clone()
    }

    /// Hydra patch: whether this window has presented a frame yet.
    pub(crate) fn has_presented(&self) -> bool {
        self.ever_presented
    }

    /// Hydra patch: the window rectangle the following draws redraw (`None`: anywhere, such as
    /// inside an isolated group), which upright quads are rasterized within.
    fn set_pass_clip(&self, clip: Option<RECT>) -> Result<()> {
        let resources = self.resources.as_ref().context("resources missing")?;
        let device_context = &self
            .devices
            .as_ref()
            .context("devices missing")?
            .device_context;
        let pass_clip = clip.map_or(vec4f(0.0, 0.0, 0.0, 0.0), |rect| {
            vec4f(
                rect.left as f32,
                rect.top as f32,
                rect.right as f32,
                rect.bottom as f32,
            )
        });
        update_buffer(
            device_context,
            self.globals.globals_buffer.as_ref().unwrap(),
            &[GlobalUniforms {
                viewport_size: vec2f(resources.viewport.Width, resources.viewport.Height),
                premultiplied_alpha: ShaderBool::Disabled,
                padding: 0,
                pass_clip,
            }],
        )
    }

    fn pre_draw(&self) -> Result<()> {
        let resources = self.resources.as_ref().expect("resources missing");
        let device_context = &self
            .devices
            .as_ref()
            .expect("devices missing")
            .device_context;
        update_buffer(
            device_context,
            self.globals.globals_buffer.as_ref().unwrap(),
            &[GlobalUniforms {
                viewport_size: vec2f(resources.viewport.Width, resources.viewport.Height),
                // DirectComposition wants premultiplied output, but path rasterization
                // premultiplies in-shader; scene geometry blends straight alpha as before.
                premultiplied_alpha: ShaderBool::Disabled,
                padding: 0,
                pass_clip: vec4f(0.0, 0.0, 0.0, 0.0),
            }],
        )?;
        update_buffer(
            device_context,
            self.globals.font_buffer.as_ref().unwrap(),
            &[FontRasterizationUniforms {
                gamma_ratios: vec4f(
                    self.font_info.gamma_ratios[0],
                    self.font_info.gamma_ratios[1],
                    self.font_info.gamma_ratios[2],
                    self.font_info.gamma_ratios[3],
                ),
                grayscale_enhanced_contrast: self.font_info.grayscale_enhanced_contrast,
                subpixel_enhanced_contrast: self.font_info.subpixel_enhanced_contrast,
                uses_blue_green_red_subpixel_order: ShaderBool::from(self.font_info.is_bgr),
                padding: 0,
            }],
        )?;
        unsafe {
            device_context.RSSetViewports(Some(slice::from_ref(&resources.viewport)));
        }
        Ok(())
    }

    /// Hydra patch: `GPUI_WARP_PROFILE` step boundary (no-op when off).
    fn profile_mark(&mut self, step: &'static str) {
        if let (Some(profile), Some(devices)) = (&mut self.warp_profile, &self.devices) {
            profile.mark(&devices.device_context, step);
        }
    }

    /// Hydra patch (measuring only): `GPUI_WARP_PROFILE=2` books a render command of a pass and
    /// the instances it drew under its primitive kind.
    fn profile_detail(&mut self, step: &'static str, instances: u32) {
        self.profile_mark(step);
        if let Some(profile) = &mut self.warp_profile {
            match profile.instances.iter_mut().find(|(name, _)| *name == step) {
                Some(entry) => entry.1 += instances as f64,
                None => profile.instances.push((step, instances as f64)),
            }
        }
    }

    /// Hydra patch: `dirty` (device pixels) is all that changed since the last present, so DWM
    /// composes only that; `None` presents the whole buffer.
    #[inline]
    fn present(&mut self, dirty: Option<&[RECT]>) -> Result<()> {
        // an offscreen renderer has no swap chain: its owner reads the render target
        let Some(swap_chain) = self
            .resources
            .as_ref()
            .expect("resources missing")
            .swap_chain
            .as_ref()
        else {
            return Ok(());
        };
        let result = unsafe {
            match dirty {
                Some(rects) if !rects.is_empty() => {
                    let mut rects: SmallVec<[RECT; 5]> = rects.iter().copied().collect();
                    let parameters = DXGI_PRESENT_PARAMETERS {
                        DirtyRectsCount: rects.len() as u32,
                        pDirtyRects: rects.as_mut_ptr(),
                        pScrollRect: std::ptr::null_mut(),
                        pScrollOffset: std::ptr::null_mut(),
                    };
                    swap_chain.Present1(0, DXGI_PRESENT(0), &parameters)
                }
                _ => swap_chain.Present(0, DXGI_PRESENT(0)),
            }
        };
        result.ok().context("Presenting swap chain failed")
    }

    /// Hydra patch: a scroll: the canvas pixels `shift.dy` above `shift.area` move into it, in
    /// one overlapping copy where the device allows it (`copy_with_overlap`), else through a
    /// scratch texture.
    fn shift_canvas(
        &mut self,
        ctx: &ID3D11DeviceContext,
        canvas: &ID3D11Texture2D,
        shift: Shift,
    ) -> Result<()> {
        let devices = self.devices.as_ref().context("devices missing")?;
        let area = shift.area;
        let source = D3D11_BOX {
            left: area.left as u32,
            top: (area.top - shift.dy) as u32,
            front: 0,
            right: area.right as u32,
            bottom: (area.bottom - shift.dy) as u32,
            back: 1,
        };
        if devices.copy_with_overlap
            && let Some(ctx1) = devices.device_context1.as_ref()
        {
            unsafe {
                ctx.OMSetRenderTargets(None, None);
                ctx1.CopySubresourceRegion1(
                    canvas,
                    0,
                    area.left as u32,
                    area.top as u32,
                    0,
                    canvas,
                    0,
                    Some(&source),
                    0,
                );
            }
            return Ok(());
        }
        let device = &devices.device;
        let resources = self.resources.as_mut().context("resources missing")?;
        if resources.shift_scratch.is_none() {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { canvas.GetDesc(&mut desc) };
            desc.BindFlags = 0;
            let mut texture = None;
            unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
            resources.shift_scratch = texture;
        }
        let scratch = resources
            .shift_scratch
            .as_ref()
            .context("shift scratch missing")?;
        let moved = D3D11_BOX {
            left: area.left as u32,
            top: area.top as u32,
            front: 0,
            right: area.right as u32,
            bottom: area.bottom as u32,
            back: 1,
        };
        unsafe {
            ctx.OMSetRenderTargets(None, None);
            ctx.CopySubresourceRegion(
                scratch,
                0,
                area.left as u32,
                area.top as u32,
                0,
                canvas,
                0,
                Some(&source),
            );
            ctx.CopySubresourceRegion(
                canvas,
                0,
                area.left as u32,
                area.top as u32,
                0,
                scratch,
                0,
                Some(&moved),
            );
        }
        Ok(())
    }

    /// Hydra patch: the canvas rectangles the swap chain's current buffer misses: this frame's
    /// changes and those of the presents since that buffer was last presented. `None`: copy the
    /// whole canvas (a full frame, an unknown history, or too much to copy piece by piece).
    fn back_buffer_rects(&self, frame: Option<&Frame>) -> Option<SmallVec<[RECT; 48]>> {
        let frame = frame?;
        if self.presented.len() < BUFFER_COUNT - 1 {
            return None;
        }
        let mut all: SmallVec<[RECT; 48]> = frame.dirty().into_iter().collect();
        for presented in self.presented.iter().take(BUFFER_COUNT - 1) {
            all.extend(presented.as_ref()?.iter().copied());
        }
        // A scroll's shifted region comes back from each of those presents: copy it once.
        all.sort_by_key(|r| {
            std::cmp::Reverse((r.right - r.left) as i64 * (r.bottom - r.top) as i64)
        });
        let mut rects: SmallVec<[RECT; 48]> = SmallVec::new();
        for r in all {
            if !rects.iter().any(|k| {
                k.left <= r.left && k.top <= r.top && k.right >= r.right && k.bottom >= r.bottom
            }) {
                rects.push(r);
            }
        }
        let pixels = rects
            .iter()
            .map(|r| (r.right - r.left).max(0) as f64 * (r.bottom - r.top).max(0) as f64)
            .sum::<f64>();
        if rects.len() > 48 || pixels > 0.6 * self.width as f64 * self.height as f64 {
            return None;
        }
        Some(rects)
    }

    /// Hydra patch: scissor main-scene draws to this frame's rectangle; inside an isolated group,
    /// draw unscissored into the group's target.
    fn apply_scissor(&self, ctx: &ID3D11DeviceContext) {
        let Some(resources) = self.resources.as_ref() else {
            return;
        };
        unsafe {
            if self.isolated_depth == 0 {
                ctx.RSSetState(&resources.scissor_rasterizer);
                ctx.RSSetScissorRects(Some(&[self.frame_scissor]));
            } else {
                ctx.RSSetState(&resources.rasterizer);
            }
        }
    }

    pub(crate) fn handle_device_lost(&mut self, directx_devices: &DirectXDevices) -> Result<()> {
        try_to_recover_from_device_lost(|| {
            self.handle_device_lost_impl(directx_devices)
                .context("DirectXRenderer handling device lost")
        })
    }

    fn handle_device_lost_impl(&mut self, directx_devices: &DirectXDevices) -> Result<()> {
        anyhow::ensure!(
            !self.hwnd.is_invalid(),
            "an offscreen renderer is rebuilt by its owner"
        );
        let disable_direct_composition = self.direct_composition.is_none();

        unsafe {
            #[cfg(debug_assertions)]
            if let Some(devices) = &self.devices {
                report_live_objects(&devices.device)
                    .context("Failed to report live objects after device lost")
                    .log_err();
            }

            self.resources.take();
            if let Some(devices) = &self.devices {
                devices.device_context.OMSetRenderTargets(None, None);
                devices.device_context.ClearState();
                devices.device_context.Flush();
                #[cfg(debug_assertions)]
                report_live_objects(&devices.device)
                    .context("Failed to report live objects after device lost")
                    .log_err();
            }

            self.direct_composition.take();
            self.devices.take();
        }

        let devices = DirectXRendererDevices::new(directx_devices, disable_direct_composition)
            .context("Recreating DirectX devices")?;
        let resources = DirectXResources::new(
            &devices,
            self.width,
            self.height,
            self.hwnd,
            disable_direct_composition,
        )
        .context("Creating DirectX resources")?;
        let globals = DirectXGlobalElements::new(&devices.device)
            .context("Creating DirectXGlobalElements")?;
        let pipelines = DirectXRenderPipelines::new(&devices.device)
            .context("Creating DirectXRenderPipelines")?;

        let direct_composition = if disable_direct_composition {
            None
        } else {
            let composition =
                DirectComposition::new(devices.dxgi_device.as_ref().unwrap(), self.hwnd)?;
            composition.set_swap_chain(resources.swap_chain()?)?;
            Some(composition)
        };

        self.atlas
            .handle_device_lost(&devices.device, &devices.device_context);

        unsafe {
            devices
                .device_context
                .OMSetRenderTargets(Some(slice::from_ref(&resources.render_target_view)), None);
        }
        self.software = is_software_adapter(&devices.adapter);
        self.damage_enabled = damage_enabled(&devices);
        self.warp_profile = WarpProfile::new(&devices.device);
        self.damage.invalidate();
        self.presented.clear();
        self.devices = Some(devices);
        self.resources = Some(resources);
        self.globals = globals;
        self.pipelines = pipelines;
        self.direct_composition = direct_composition;
        self.skip_draws = true;
        Ok(())
    }

    pub(crate) fn can_present_video(&self) -> bool {
        self.damage_enabled && !self.software
    }

    pub(crate) fn is_multithread_protected(&self) -> bool {
        self.devices
            .as_ref()
            .is_some_and(|devices| is_multithread_protected(&devices.device))
    }

    pub(crate) fn keep_for_video(&mut self, drawn: Option<(&Scene, WindowBackgroundAppearance)>) {
        let drawn = drawn.filter(|(scene, _)| {
            scene
                .surfaces
                .iter()
                .any(|surface| matches!(surface.source, gpui::SurfaceSource::WindowsVideoSlot(_)))
        });
        let Some((scene, appearance)) = drawn else {
            self.video_scene = None;
            return;
        };
        let kept = self.video_scene.get_or_insert_with(|| VideoScene {
            scene: Scene::default(),
            appearance,
            frame: None,
        });
        scene.copy_drawn_into(&mut kept.scene);
        kept.appearance = appearance;
        kept.frame = None;
    }

    pub(crate) fn present_video(&mut self) -> bool {
        if self.skip_draws || !self.damage.is_valid() || !self.can_present_video() {
            return false;
        }
        let Some(mut video) = self.video_scene.take() else {
            return false;
        };
        let is_drawn = match self.draw_video(&mut video) {
            Err(error) if error.is::<LostTile>() => false,
            result => result.context("Presenting a video").log_err().is_some(),
        };
        self.video_scene = Some(video);
        is_drawn
    }

    fn draw_video(&mut self, video: &mut VideoScene) -> Result<()> {
        let Some(frame) = &video.frame else {
            self.draw_with(&video.scene, video.appearance, None)?;
            video.frame = self.last_frame.take();
            return Ok(());
        };
        self.check_tiles(&video.scene, Some(frame))?;
        let dirty = frame.dirty();
        self.is_uploaded = true;
        let result = self
            .render_frame(&video.scene, video.appearance, Some(frame), &[], &[])
            .and_then(|()| self.check_tiles(&video.scene, Some(frame)))
            .and_then(|()| self.present(Some(&dirty)));
        self.is_uploaded = false;
        if result.is_ok() {
            self.presented.push_front(Some(dirty));
            self.presented.truncate(BUFFER_COUNT - 1);
        } else {
            self.damage.invalidate();
            self.presented.clear();
        }
        result
    }

    fn check_tiles(&self, scene: &Scene, frame: Option<&Frame>) -> Result<()> {
        let is_lost = self
            .atlas
            .with_removed_tiles(|removed| draws_a_removed_tile(scene, frame, removed));
        if is_lost {
            return Err(LostTile.into());
        }
        Ok(())
    }

    pub(crate) fn draw(
        &mut self,
        scene: &Scene,
        background_appearance: WindowBackgroundAppearance,
    ) -> Result<()> {
        let removed_tiles = match self.skip_draws {
            true => Vec::new(),
            false => self.atlas.take_removed_tiles(),
        };
        self.draw_with(scene, background_appearance, Some(&removed_tiles))
    }

    fn draw_with(
        &mut self,
        scene: &Scene,
        background_appearance: WindowBackgroundAppearance,
        removed_tiles: Option<&[AtlasTile]>,
    ) -> Result<()> {
        if self.skip_draws {
            // skip drawing this frame, we just recovered from a device lost event
            // and so likely do not have the textures anymore that are required for drawing
            self.damage.invalidate();
            self.presented.clear();
            self.presented.clear();
            return Ok(());
        }
        self.last_frame = None;
        let opaque = background_appearance.is_opaque();
        if self.last_opaque != Some(opaque) {
            self.last_opaque = Some(opaque);
            self.damage.invalidate();
            self.presented.clear();
            self.presented.clear();
        }
        if let Some(profile) = &mut self.warp_profile {
            profile.start();
        }
        // Hydra patch: on a software renderer, translucent overlays fixed over moving content
        // stay out of the canvas and are drawn over each presented frame (`overlays`), so a
        // scroll moves the canvas under them. Switching that on or off redraws everything.
        let overlays: SmallVec<[usize; 8]> = if self.software && self.damage_enabled {
            composited_overlays(scene).unwrap_or_default()
        } else {
            SmallVec::new()
        };
        // (an overlay that comes or goes needs nothing redrawn: the canvas never held it)
        let marked = scene.quads.iter().any(|quad| quad.padding == 1);
        if !overlays.is_empty() != self.overlay_composite {
            if marked && self.overlay_marked {
                self.damage.invalidate();
            }
            self.overlay_composite = !overlays.is_empty();
        }
        self.overlay_marked = marked;
        let overlay_drawn = if overlays.is_empty() {
            0
        } else {
            overlay_hash(scene, &overlays)
        };
        let overlay_changed =
            std::mem::replace(&mut self.overlay_hash, overlay_drawn) != overlay_drawn;
        // Hydra patch: redraw and present only what changed since the last frame.
        let damage = if self.damage_enabled {
            self.damage.compute(
                scene,
                self.width,
                self.height,
                self.atlas.removals(),
                removed_tiles.unwrap_or_default(),
                self.software,
                self.software && !warp_backdrops(),
                &overlays,
            )
        } else {
            Damage::Full
        };
        let frame = match damage {
            // the canvas holds, but the overlays drawn over it changed (or all went away:
            // their old pixels are copied over from the canvas)
            Damage::None if overlay_changed => Some(Frame {
                rects: SmallVec::new(),
                shift: None,
            }),
            Damage::None => {
                if let Some(stats) = &mut self.stats {
                    stats.skipped += 1;
                    stats.report(self.width, self.height, self.software);
                }
                return Ok(());
            }
            Damage::Partial(frame) => Some(frame),
            Damage::Full => None,
        };
        let started = std::time::Instant::now();
        let startup_at = self
            .startup
            .as_ref()
            .filter(|startup| startup.frames < 3)
            .map(|_| ms_since_process_start());
        self.profile_mark("damage");
        let mut dirty = frame.as_ref().map(Frame::dirty);
        // the overlays are drawn over the presented frame every time, after the canvas is
        // copied again where they are and where the last frame drew them
        let overlay_rects: SmallVec<[RECT; 8]> = overlays
            .iter()
            .filter_map(|&index| quad_area(&scene.quads[index]).to_rect(self.width, self.height))
            .collect();
        let mut overlay_clears = std::mem::replace(&mut self.overlay_rects, overlay_rects.clone());
        overlay_clears.extend(overlay_rects.iter().copied());
        if let Some(dirty) = &mut dirty {
            dirty.extend(overlay_clears.iter().copied());
        }
        let result = self
            .render_frame(
                scene,
                background_appearance,
                frame.as_ref(),
                &overlays,
                &overlay_clears,
            )
            .and_then(|()| match removed_tiles {
                Some(_) => Ok(()),
                None => self.check_tiles(scene, frame.as_ref()),
            })
            .and_then(|()| self.present(dirty.as_deref()));
        self.profile_mark("present");
        if let Some(profile) = &mut self.warp_profile {
            profile.end_frame();
        }
        if let (Some(at), Some(startup), Some(devices)) =
            (startup_at, &mut self.startup, &self.devices)
        {
            startup.frames += 1;
            let submitted = ms_since_process_start();
            startup.wait(&devices.device_context);
            eprintln!(
                "startup: frame {} ({}x{}, {}) entered at {at:.0} ms, submitted at {submitted:.0} ms, finished on the device at {:.0} ms",
                startup.frames,
                self.width,
                self.height,
                if frame.is_some() { "partial" } else { "full" },
                ms_since_process_start(),
            );
        }
        if result.is_ok() {
            self.presented.push_front(dirty.clone());
            self.presented.truncate(BUFFER_COUNT - 1);
            self.ever_presented = true;
        }
        if result.is_err() {
            self.damage.invalidate();
            self.presented.clear();
            self.presented.clear();
        }
        if let Some(stats) = &mut self.stats {
            let ms = started.elapsed().as_secs_f64() * 1000.0;
            stats.total_ms += ms;
            stats.max_ms = stats.max_ms.max(ms);
            match &frame {
                Some(frame) => {
                    stats.partial += 1;
                    stats.shifted += frame.shift.is_some() as u32;
                    stats.coverage += frame.share(self.width, self.height);
                }
                None => {
                    stats.full += 1;
                    stats.coverage += 1.0;
                    let reason = if self.damage_enabled {
                        self.damage.full_reason
                    } else {
                        "damage tracking off"
                    };
                    *stats.reasons.entry(reason).or_default() += 1;
                }
            }
            stats.report(self.width, self.height, self.software);
        }
        self.last_frame = frame.filter(|frame| frame.shift.is_none());
        result
    }

    /// Encodes a complete frame without presenting it. Window drawing and test readback share
    /// this path so batching, filters, and resource-retention behavior cannot diverge.
    #[cfg(any(test, feature = "test-support"))]
    fn render(
        &mut self,
        scene: &Scene,
        background_appearance: WindowBackgroundAppearance,
    ) -> Result<()> {
        self.render_frame(scene, background_appearance, None, &[], &[])
    }

    /// Hydra patch: [`Self::render`] redrawing only `frame`'s rectangles of the canvas (after
    /// shifting its scrolled region), which holds the last frame everywhere else; `None` redraws
    /// all of it. Each rectangle runs the scene again under its scissor; groups and backdrop
    /// blurs that touch nothing redrawn are skipped. The canvas is then copied into the swap
    /// chain.
    fn render_frame(
        &mut self,
        scene: &Scene,
        background_appearance: WindowBackgroundAppearance,
        frame: Option<&Frame>,
        overlays: &[usize],
        overlay_clears: &[RECT],
    ) -> Result<()> {
        let clear_color = match background_appearance {
            appearance if appearance.is_opaque() => [1.0f32; 4],
            _ => [0.0f32; 4],
        };
        self.pre_draw()?;

        if !self.is_uploaded {
            self.upload_scene_buffers(scene)?;
        }
        self.profile_mark("upload");

        let requirements = scene.render_plan().requirements();
        let device = &self.devices.as_ref().context("devices missing")?.device;
        let resources = self.resources.as_mut().context("resources missing")?;
        resources.retain_surface_views(&scene.surfaces);

        if requirements.uses_path_target {
            resources.ensure_path_resources(device)?;
        }

        if requirements.uses_offscreen_target {
            resources.ensure_blur_resources(device, requirements)?;
        }
        resources.ensure_canvas(device)?;

        // Clone the views we need (AddRef) so the loop can rebind render targets without holding a
        // borrow of `self` across the `&mut self` draw_* calls.
        let (canvas, canvas_rtv, canvas_srv, groups, swapchain) = {
            let resources = self.resources.as_ref().context("resources missing")?;
            let canvas = resources.canvas.as_ref().context("canvas missing")?;
            let groups = resources
                .blur
                .as_ref()
                .map(|blur| {
                    blur.groups
                        .iter()
                        .map(|group| (group.target.clone(), group.source.clone()))
                        .collect::<SmallVec<[_; MAX_FILTER_GROUP_DEPTH]>>()
                })
                .unwrap_or_default();

            (
                canvas.texture.clone(),
                canvas.target.clone(),
                canvas.source.clone(),
                groups,
                resources
                    .render_target
                    .clone()
                    .context("render target missing")?,
            )
        };
        let ctx = self
            .devices
            .as_ref()
            .context("devices missing")?
            .device_context
            .clone();
        let ctx1 = self
            .devices
            .as_ref()
            .and_then(|devices| devices.device_context1.clone());

        // A scroll: the region's last pixels move first.
        if let Some(shift) = frame.and_then(|frame| frame.shift)
            && !warp_skip().iter().any(|kind| kind == "shift")
        {
            self.shift_canvas(&ctx, &canvas, shift)?;
        }
        self.profile_mark("shift");
        let window = RECT {
            left: 0,
            top: 0,
            right: self.width as i32,
            bottom: self.height as i32,
        };
        let partial = frame.is_some();
        let rects: SmallVec<[RECT; MAX_RECTS]> = match frame {
            Some(frame) => frame.rects.clone(),
            None => SmallVec::from_slice(&[window]),
        };
        let skip_backdrops = self.software && !warp_backdrops();
        let skip_shadows = self.software && !warp_shadows();
        if std::env::var_os("GPUI_DAMAGE_STATS").is_some_and(|v| v == "2") {
            let (mut paths, mut groups, mut batches) = (0, 0, 0);
            for command in scene.render_commands() {
                match command {
                    RenderCommand::Batch(PrimitiveBatch::Paths { .. }) => paths += 1,
                    RenderCommand::BeginFilter {
                        target: FilterRenderTarget::Isolated(_),
                        ..
                    } => groups += 1,
                    RenderCommand::Batch(_) => batches += 1,
                    _ => {}
                }
            }
            eprintln!(
                "scene: {} passes, {paths} path batches, {groups} isolated groups, {batches} other batches, {} quads {} shadows {} mono {} poly",
                rects.len(),
                scene.quads.len(),
                scene.shadows.len(),
                scene.monochrome_sprites.len(),
                scene.polychrome_sprites.len(),
            );
        }
        // Hydra patch: each redrawn rectangle with the draw order an opaque box hides below in
        // it; on a software renderer, cut where different boxes hide different layers.
        let software = self.software;
        let passes: SmallVec<[(RECT, gpui::DrawOrder); 32]> = rects
            .iter()
            .flat_map(|rect| -> SmallVec<[(RECT, gpui::DrawOrder); 16]> {
                if occlusion_level() == 0 {
                    SmallVec::from_slice(&[(*rect, 0)])
                } else if partial && software && occlusion_level() >= 2 {
                    occlusion_pieces(scene, *rect)
                } else {
                    SmallVec::from_slice(&[(
                        *rect,
                        occluding_order(scene, &Area::from_rect(*rect)),
                    )])
                }
            })
            .collect();
        // Hydra patch: on a software renderer, each pass leaves out the parts of quads that
        // opaque boxes drawn after them hide (a page background under its cards): copies of
        // such a quad, each with its content mask narrowed to a visible piece, are appended to
        // the quad buffer and drawn in its place.
        let mut cuts: SmallVec<
            [std::collections::HashMap<usize, Option<std::ops::Range<usize>>>; 32],
        > = SmallVec::new();
        let mut extra: Vec<gpui::Quad> = Vec::new();
        if software && occlusion_level() >= 1 && !scene.quads.is_empty() {
            let atlas = self.atlas.clone();
            for (rect, hidden_below) in &passes {
                let mut pass_cuts = std::collections::HashMap::new();
                for (index, cut) in
                    quad_cuts(scene, &Area::from_rect(*rect), *hidden_below, |tile| {
                        atlas.is_opaque(tile)
                    })
                {
                    match cut {
                        QuadCut::Hidden => {
                            pass_cuts.insert(index, None);
                        }
                        QuadCut::Visible { edges, interior } => {
                            let start = scene.quads.len() + extra.len();
                            let quad = &scene.quads[index];
                            for piece in edges {
                                let mut copy = *quad;
                                copy.content_mask.bounds =
                                    quad.content_mask.bounds.intersect(&piece.to_bounds());
                                extra.push(copy);
                            }
                            // its plain fill there: no corners or borders (the single-color
                            // shader draws it)
                            for piece in interior {
                                let mut copy = *quad;
                                copy.content_mask.bounds =
                                    quad.content_mask.bounds.intersect(&piece.to_bounds());
                                copy.corner_radii = Default::default();
                                copy.border_widths = Default::default();
                                copy.corner_smoothing = 0.0;
                                extra.push(copy);
                            }
                            pass_cuts.insert(index, Some(start..scene.quads.len() + extra.len()));
                        }
                    }
                }
                cuts.push(pass_cuts);
            }
            if !extra.is_empty() {
                let mut all = Vec::with_capacity(scene.quads.len() + extra.len());
                all.extend_from_slice(&scene.quads);
                all.extend_from_slice(&extra);
                let devices = self.devices.as_ref().context("devices missing")?;
                self.pipelines.quad_pipeline.update_buffer(
                    &devices.device,
                    &devices.device_context,
                    &all,
                )?;
            }
        }
        // Hydra patch: the same for shadows, against the opaque boxes drawn after them and their
        // own element (an outer shadow stops at its border box): copies narrowed to the pieces
        // that can show are appended to the shadow buffer.
        let mut shadow_pass_cuts: SmallVec<
            [std::collections::HashMap<usize, Option<std::ops::Range<usize>>>; 32],
        > = SmallVec::new();
        if software && occlusion_level() >= 1 && !scene.shadows.is_empty() {
            let atlas = self.atlas.clone();
            let mut shadow_extra: Vec<gpui::Shadow> = Vec::new();
            for (rect, hidden_below) in &passes {
                let mut pass_cuts = std::collections::HashMap::new();
                for (index, cut) in
                    shadow_cuts(scene, &Area::from_rect(*rect), *hidden_below, |tile| {
                        atlas.is_opaque(tile)
                    })
                {
                    match cut {
                        ShadowCut::Hidden => {
                            pass_cuts.insert(index, None);
                        }
                        ShadowCut::Visible(pieces) => {
                            let start = scene.shadows.len() + shadow_extra.len();
                            let shadow = &scene.shadows[index];
                            for piece in pieces {
                                let mut copy = *shadow;
                                copy.content_mask.bounds =
                                    shadow.content_mask.bounds.intersect(&piece.to_bounds());
                                shadow_extra.push(copy);
                            }
                            pass_cuts.insert(
                                index,
                                Some(start..scene.shadows.len() + shadow_extra.len()),
                            );
                        }
                    }
                }
                shadow_pass_cuts.push(pass_cuts);
            }
            if !shadow_extra.is_empty() {
                let mut all = Vec::with_capacity(scene.shadows.len() + shadow_extra.len());
                all.extend_from_slice(&scene.shadows);
                all.extend_from_slice(&shadow_extra);
                let devices = self.devices.as_ref().context("devices missing")?;
                self.pipelines.shadow_pipeline.update_buffer(
                    &devices.device,
                    &devices.device_context,
                    &all,
                )?;
            }
        }
        let detail = self
            .warp_profile
            .as_ref()
            .is_some_and(|profile| profile.detail);
        let use_plain = software && plain_quads_enabled();
        for (pass_index, (rect, hidden_below)) in passes.into_iter().enumerate() {
            let pass_cuts = cuts.get(pass_index);
            let shadow_cuts_here = shadow_pass_cuts.get(pass_index);
            // Clear what is redrawn; the rest of the canvas keeps the last frame.
            unsafe {
                let rtv = canvas_rtv.as_ref().context("canvas view missing")?;
                match (partial, ctx1.as_ref()) {
                    (true, Some(ctx1)) => ctx1.ClearView(rtv, &clear_color, Some(&[rect])),
                    _ => ctx.ClearRenderTargetView(rtv, &clear_color),
                }
                ctx.OMSetRenderTargets(Some(slice::from_ref(&canvas_rtv)), None);
            }
            self.frame_scissor = rect;
            self.isolated_depth = 0;
            self.apply_scissor(&ctx);
            if self.software {
                self.set_pass_clip(Some(rect))?;
            }
            if detail {
                INSTANCES.store(0, std::sync::atomic::Ordering::Relaxed);
                self.profile_mark("clear");
            }
            let frame_area = Area::from_rect(rect);
            if std::env::var_os("GPUI_DAMAGE_STATS").is_some_and(|v| v == "3" || v == "4") {
                report_quad_layers(scene, &frame_area, hidden_below);
            }
            // Hydra patch: nesting depth of a group being skipped whole.
            let mut skipping = 0usize;
            self.active_render_target = canvas_rtv.clone();

            let mut targets = TargetStack::new((canvas_rtv.clone(), canvas_srv.clone()));

            let annotation = self
                .devices
                .as_ref()
                .and_then(|devices| devices.annotation.clone())
                .filter(|annotation| unsafe { annotation.GetStatus().as_bool() });
            for command in scene.render_commands() {
                // Hydra patch: a group composited outside the redrawn rectangle is skipped whole;
                // the canvas keeps its last composite there.
                if skipping > 0 {
                    match command {
                        RenderCommand::BeginFilter { .. } => skipping += 1,
                        RenderCommand::EndFilter { .. } => skipping -= 1,
                        RenderCommand::Batch(_) => {}
                    }
                    continue;
                }
                let _annotation = annotation
                    .as_ref()
                    .map(|annotation| Annotation::new(annotation, HSTRING::from(command.label())));
                // Hydra patch (measuring only): `GPUI_WARP_SKIP` leaves out the listed kinds.
                if warp_skip().iter().any(|kind| kind == command_step(command)) {
                    continue;
                }
                // Hydra patch: on the canvas, only the primitives that touch the redrawn
                // rectangle are submitted (see `visible_runs`).
                let cull = self.isolated_depth == 0;
                match command {
                // Hydra patch (measuring): `GPUI_WARP_SHADOWS=0` leaves shadows out on WARP.
                    RenderCommand::Batch(PrimitiveBatch::Shadows { .. }) if skip_shadows => Ok(()),
                // Hydra patch: on the canvas, the shadows that reach the redrawn rectangle, each
                // cut one as its visible copies.
                RenderCommand::Batch(PrimitiveBatch::Shadows { range, smoothed }) if cull => {
                    let cut = |i: usize| shadow_cuts_here.and_then(|cuts| cuts.get(&i));
                    let uncut = |start: usize, end: usize| {
                        visible_runs(&(start..end), |i| {
                            let shadow = &scene.shadows[i];
                            shadow.order >= hidden_below
                                && shadow_area(shadow).intersects(&frame_area)
                        })
                    };
                    let mut runs: SmallVec<[std::ops::Range<usize>; 8]> = SmallVec::new();
                    let mut start = range.start;
                    for i in range.clone() {
                        if let Some(copies) = cut(i) {
                            runs.extend(uncut(start, i));
                            start = i + 1;
                            if let Some(copies) = copies {
                                runs.push(copies.clone());
                            }
                        }
                    }
                    runs.extend(uncut(start, range.end));
                    for run in &runs {
                        self.draw_shadows(instance_range(run)?, *smoothed)?;
                    }
                    Ok(())
                }
                RenderCommand::Batch(PrimitiveBatch::Shadows { range, smoothed }) => {
                    self.draw_shadows(instance_range(range)?, *smoothed)
                }
                RenderCommand::Batch(PrimitiveBatch::Quads { range, smoothed }) if cull => {
                    let cut = |i: usize| pass_cuts.and_then(|cuts| cuts.get(&i));
                    let mut runs: SmallVec<[std::ops::Range<usize>; 8]> = SmallVec::new();
                    // the runs between cut quads, then each cut quad's visible copies
                    let uncut = |start: usize, end: usize| {
                        visible_runs_inside(
                            &(start..end),
                            |i| {
                                let quad = &scene.quads[i];
                                quad.order >= hidden_below
                                    && !paints_nothing(quad)
                                    && !overlays.contains(&i)
                                    && quad_area(quad).intersects(&frame_area)
                            },
                            |i| quad_area(&scene.quads[i]).intersects(&frame_area),
                        )
                    };
                    let mut start = range.start;
                    for i in range.clone() {
                        if let Some(copies) = cut(i) {
                            runs.extend(uncut(start, i));
                            start = i + 1;
                            if let Some(copies) = copies
                                && !paints_nothing(&scene.quads[i])
                                && !overlays.contains(&i)
                            {
                                runs.push(copies.clone());
                            }
                        }
                    }
                    runs.extend(uncut(start, range.end));
                    if self.stats.is_some() {
                        let window = self.width as f64 * self.height as f64;
                        let mut pixels = 0.0;
                        for run in &runs {
                            for i in run.clone() {
                                let quad = scene
                                    .quads
                                    .get(i)
                                    .unwrap_or_else(|| &extra[i - scene.quads.len()]);
                                pixels += Area::from_bounds(quad.bounds)
                                    .intersect_with(&Area::from_bounds(quad.content_mask.bounds))
                                    .intersect_with(&frame_area)
                                    .size_f64();
                            }
                        }
                        let instances: usize = runs.iter().map(|run| run.len()).sum();
                        if let Some(stats) = &mut self.stats {
                            stats.quad_coverage += pixels / window.max(1.0);
                            stats.quad_instances += instances as u64;
                        }
                    }
                    // Hydra patch: square, borderless, solid quads with the single-color shader
                    let all_quads = |i: usize| {
                        scene
                            .quads
                            .get(i)
                            .unwrap_or_else(|| &extra[i - scene.quads.len()])
                    };
                    for run in &runs {
                        let mut start = run.start;
                        while start < run.end {
                            let plain = use_plain && is_plain_quad(all_quads(start));
                            let mut end = start + 1;
                            while end < run.end
                                && (use_plain && is_plain_quad(all_quads(end))) == plain
                            {
                                end += 1;
                            }
                            let instances = instance_range(&(start..end))?;
                            if plain {
                                self.pipelines
                                    .quad_pipeline
                                    .draw_plain(&self.frame_bindings()?, instances)?;
                            } else {
                                self.draw_quads(instances, *smoothed)?;
                            }
                            start = end;
                        }
                    }
                    Ok(())
                }
                RenderCommand::Batch(PrimitiveBatch::Quads { range, smoothed }) => {
                    self.draw_quads(instance_range(range)?, *smoothed)
                }
                RenderCommand::Batch(PrimitiveBatch::Paths {
                    range,
                    rasterization_vertex_count,
                    sprite_count,
                }) => {
                    if *rasterization_vertex_count == 0 {
                        continue;
                    }
                    let paths = &scene.paths[range.clone()];
                    // Hydra patch: a batch with no path in the redrawn rectangle is skipped
                    // (it costs a clear and a resolve of the window-sized MSAA target).
                    if partial
                        && self.isolated_depth == 0
                        && !paths.iter().any(|path| {
                            path.order >= hidden_below
                                && path_area(path).intersects(&frame_area)
                        })
                    {
                        continue;
                    }
                    self.draw_paths_to_intermediate(paths, *rasterization_vertex_count)?;
                    self.draw_paths_from_intermediate(paths, *sprite_count)
                }
                RenderCommand::Batch(PrimitiveBatch::Underlines(range)) if cull => {
                    visible_runs(range, |i| {
                        let underline = &scene.underlines[i];
                        underline.order >= hidden_below
                            && underline_area(underline).intersects(&frame_area)
                    })
                    .iter()
                    .try_for_each(|run| self.draw_underlines(instance_range(run)?))
                }
                RenderCommand::Batch(PrimitiveBatch::Underlines(range)) => {
                    self.draw_underlines(instance_range(range)?)
                }
                RenderCommand::Batch(PrimitiveBatch::MonochromeSprites {
                    texture_id,
                    range,
                }) if cull => visible_runs(range, |i| {
                    let sprite = &scene.monochrome_sprites[i];
                    sprite.order >= hidden_below
                        && monochrome_area(sprite).intersects(&frame_area)
                })
                .iter()
                .try_for_each(|run| {
                    self.draw_monochrome_sprites(*texture_id, instance_range(run)?)
                }),
                RenderCommand::Batch(PrimitiveBatch::MonochromeSprites {
                    texture_id,
                    range,
                }) => self.draw_monochrome_sprites(*texture_id, instance_range(range)?),
                RenderCommand::Batch(PrimitiveBatch::SubpixelSprites {
                    texture_id,
                    range,
                }) if cull => visible_runs(range, |i| {
                    let sprite = &scene.subpixel_sprites[i];
                    sprite.order >= hidden_below && subpixel_area(sprite).intersects(&frame_area)
                })
                .iter()
                .try_for_each(|run| self.draw_subpixel_sprites(*texture_id, instance_range(run)?)),
                RenderCommand::Batch(PrimitiveBatch::SubpixelSprites {
                    texture_id,
                    range,
                }) => self.draw_subpixel_sprites(*texture_id, instance_range(range)?),
                RenderCommand::Batch(PrimitiveBatch::PolychromeSprites {
                    texture_id,
                    range,
                    smoothed,
                }) if cull => visible_runs(range, |i| {
                    let sprite = &scene.polychrome_sprites[i];
                    sprite.order >= hidden_below
                        && polychrome_area(sprite).intersects(&frame_area)
                })
                .iter()
                .try_for_each(|run| {
                    self.draw_polychrome_sprites(*texture_id, instance_range(run)?, *smoothed)
                }),
                RenderCommand::Batch(PrimitiveBatch::PolychromeSprites {
                    texture_id,
                    range,
                    smoothed,
                }) => self.draw_polychrome_sprites(
                    *texture_id,
                    instance_range(range)?,
                    *smoothed,
                ),
                RenderCommand::Batch(PrimitiveBatch::Surfaces(range)) => {
                    self.draw_surfaces(&scene.surfaces[range.clone()])
                }
                // Hydra patch (measuring): `GPUI_WARP_BACKDROPS=0` leaves backdrop blurs out on
                // WARP (the element's own background still is drawn).
                RenderCommand::Batch(PrimitiveBatch::BackdropFilters(_)) if skip_backdrops => {
                    Ok(())
                }
                RenderCommand::Batch(PrimitiveBatch::BackdropFilters(range)) => {
                    let (current_rtv, current_srv) = targets.current();
                    let result = (|| {
                        for filter in &scene.backdrop_filters[range.clone()] {
                            // Hydra patch: one whose box this pass doesn't reach keeps its
                            // composite (the composite is scissored to the pass; a pass that
                            // reaches the box holds all the filter reads, see `damage`).
                            if partial
                                && self.isolated_depth == 0
                                && !backdrop_output(filter).intersects(&frame_area)
                            {
                                continue;
                            }
                            // Hydra patch: one over a single flat color changes no pixel.
                            if self.isolated_depth == 0 && reads_flat_color(scene, filter) {
                                continue;
                            }
                            let source = if targets.inherits_backdrop() {
                                self.dx_snapshot_backdrop(
                                    targets.backdrop_layers().map(|(_, source)| source),
                                )?
                            } else {
                                current_srv.clone()
                            };
                            self.dx_blur_and_composite(
                                &source,
                                current_rtv,
                                filter.bounds,
                                filter.content_mask.bounds,
                                filter.corner_radii,
                                filter.corner_smoothing,
                                filter.max_blur_radius(),
                                filter.opacity,
                                true,
                                None,
                                None,
                            )?;
                        }
                        Ok::<(), anyhow::Error>(())
                    })();
                    // Restore the current target for subsequent batches.
                    unsafe {
                        ctx.OMSetRenderTargets(Some(slice::from_ref(current_rtv)), None);
                    }

                    result
                }
                RenderCommand::BeginFilter {
                    boundary_index,
                    target: FilterRenderTarget::Isolated(target_index),
                } => {
                    if partial
                        && self.isolated_depth == 0
                        && !group_output(&scene.filter_boundaries[*boundary_index])
                            .intersects(&frame_area)
                    {
                        skipping = 1;
                        continue;
                    }
                    targets.enter(
                        groups[target_index.as_usize()].clone(),
                        scene.filter_boundaries[*boundary_index].filters.is_empty(),
                    );
                    let (current_rtv, _) = targets.current();
                    self.active_render_target = current_rtv.clone();
                    unsafe {
                        if let Some(rtv) = current_rtv.as_ref() {
                            ctx.ClearRenderTargetView(rtv, &[0.0; 4]);
                        }

                        ctx.OMSetRenderTargets(Some(slice::from_ref(current_rtv)), None);
                    }
                    self.isolated_depth += 1;
                    self.apply_scissor(&ctx);
                    if self.software && self.isolated_depth == 1 {
                        self.set_pass_clip(None)?;
                    }

                    Ok(())
                }
                RenderCommand::EndFilter {
                    boundary_index,
                    target: FilterRenderTarget::Isolated(_),
                    ..
                } => {
                    let boundary = &scene.filter_boundaries[*boundary_index];
                    let ((_, source), (parent_rtv, _)) = targets.exit();
                    // Hydra patch: the composite lands in the parent, under its scissor.
                    self.isolated_depth = self.isolated_depth.saturating_sub(1);
                    self.apply_scissor(&ctx);
                    if self.software && self.isolated_depth == 0 {
                        self.set_pass_clip(Some(self.frame_scissor))?;
                    }
                    let result = self.dx_blur_and_composite(
                        &source,
                        parent_rtv,
                        boundary.bounds,
                        boundary.content_mask.bounds,
                        boundary.corner_radii,
                        boundary.corner_smoothing,
                        boundary.max_blur_radius(),
                        boundary.opacity,
                        false,
                        Some(&boundary.content_mask),
                        boundary.transform.as_ref(),
                    );
                    self.active_render_target = parent_rtv.clone();
                    unsafe {
                        ctx.OMSetRenderTargets(Some(slice::from_ref(parent_rtv)), None);
                    }

                    result
                }
                RenderCommand::BeginFilter {
                    target: FilterRenderTarget::Inline,
                    ..
                }
                | RenderCommand::EndFilter {
                    target: FilterRenderTarget::Inline,
                    ..
                } => Ok(()),
                RenderCommand::Batch(PrimitiveBatch::FilterBoundary(_)) => {
                    unreachable!("filter boundaries are resolved by the render plan")
                }
            }
            .with_context(|| {
                format!(
                    "scene too large:\
                    {} paths, {} shadows, {} quads, {} underlines, {} mono, {} subpixel, {} poly, {} surfaces",
                    scene.paths.len(),
                    scene.shadows.len(),
                    scene.quads.len(),
                    scene.underlines.len(),
                    scene.monochrome_sprites.len(),
                    scene.subpixel_sprites.len(),
                    scene.polychrome_sprites.len(),
                    scene.surfaces.len(),
                )
            })?;
                if detail {
                    let drawn = INSTANCES.swap(0, std::sync::atomic::Ordering::Relaxed);
                    self.profile_detail(command_step(command), drawn);
                }
            }

            targets.assert_balanced();
            if self.software {
                self.set_pass_clip(None)?;
            }
            PASSES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.profile_mark("passes");
        }

        // Hydra patch: the swap chain's buffer gets what changed since it was last presented
        // (the whole canvas when that isn't known).
        let copy = self.back_buffer_rects(frame);
        let skip_copy = warp_skip().iter().any(|kind| kind == "copy");
        unsafe {
            if let Some(resources) = self.resources.as_ref() {
                ctx.RSSetState(&resources.rasterizer);
            }
            ctx.OMSetRenderTargets(None, None);
            match copy {
                _ if skip_copy => {}
                Some(rects) => {
                    for rect in rects {
                        let area = D3D11_BOX {
                            left: rect.left as u32,
                            top: rect.top as u32,
                            front: 0,
                            right: rect.right as u32,
                            bottom: rect.bottom as u32,
                            back: 1,
                        };
                        ctx.CopySubresourceRegion(
                            &swapchain,
                            0,
                            rect.left as u32,
                            rect.top as u32,
                            0,
                            &canvas,
                            0,
                            Some(&area),
                        );
                    }
                }
                None => ctx.CopyResource(&swapchain, &canvas),
            }
        }
        // Hydra patch: the composited overlays over the copy: the canvas under each one first
        // (this buffer may hold an older frame's overlay there), then the overlay.
        for rect in overlay_clears {
            let area = D3D11_BOX {
                left: rect.left as u32,
                top: rect.top as u32,
                front: 0,
                right: rect.right as u32,
                bottom: rect.bottom as u32,
                back: 1,
            };
            unsafe {
                ctx.CopySubresourceRegion(
                    &swapchain,
                    0,
                    rect.left as u32,
                    rect.top as u32,
                    0,
                    &canvas,
                    0,
                    Some(&area),
                );
            }
        }
        if !overlays.is_empty() {
            let resources = self.resources.as_ref().context("resources missing")?;
            let target_view = resources.render_target_view.clone();
            unsafe { ctx.OMSetRenderTargets(Some(slice::from_ref(&target_view)), None) };
            self.isolated_depth = 0;
            if self.software {
                self.set_pass_clip(None)?;
            }
            for &index in overlays {
                let quad = &scene.quads[index];
                let Some(rect) = quad_area(quad).to_rect(self.width, self.height) else {
                    continue;
                };
                self.frame_scissor = rect;
                self.apply_scissor(&ctx);
                self.draw_quads(
                    instance_range(&(index..index + 1))?,
                    quad.corner_smoothing > 0.0,
                )?;
            }
            unsafe { ctx.OMSetRenderTargets(None, None) };
        }
        self.profile_mark("copy");
        self.active_render_target = None;
        Ok(())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn render_to_image(
        &mut self,
        scene: &Scene,
        background_appearance: WindowBackgroundAppearance,
    ) -> Result<image::RgbaImage> {
        anyhow::ensure!(
            !self.skip_draws,
            "render_to_image unavailable while recovering from a lost device"
        );
        self.render(scene, background_appearance)?;

        let devices = self.devices.as_ref().context("devices missing")?;
        let resources = self.resources.as_ref().context("resources missing")?;
        let render_target = resources
            .render_target
            .as_ref()
            .context("render target missing")?;

        let mut source_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { render_target.GetDesc(&mut source_desc) };
        let width = source_desc.Width;
        let height = source_desc.Height;
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
            MipLevels: 1,
            ArraySize: 1,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            ..source_desc
        };
        let mut staging = None;
        unsafe {
            devices
                .device
                .CreateTexture2D(&staging_desc, None, Some(&mut staging))?
        };
        let staging = staging.context("creating staging texture")?;
        unsafe {
            devices.device_context.CopyResource(&staging, render_target);
        }

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            devices
                .device_context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?
        };
        let row_bytes = width as usize * 4;
        let mut pixels = vec![0u8; row_bytes * height as usize];
        // SAFETY: a successful `Map` exposes `RowPitch * height` readable bytes until `Unmap`.
        // D3D11 guarantees RowPitch is at least the logical row width, and each destination row
        // is disjoint within the exactly-sized output allocation.
        unsafe {
            let source = mapped.pData.cast::<u8>();
            for row in 0..height as usize {
                std::ptr::copy_nonoverlapping(
                    source.add(row * mapped.RowPitch as usize),
                    pixels.as_mut_ptr().add(row * row_bytes),
                    row_bytes,
                );
            }
            devices.device_context.Unmap(&staging, 0);
        }
        for pixel in pixels.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
        image::RgbaImage::from_raw(width, height, pixels)
            .context("failed to build RGBA image from DirectX staging readback")
    }

    pub(crate) fn resize(&mut self, new_size: Size<DevicePixels>) -> Result<()> {
        let width = new_size.width.0.max(1) as u32;
        let height = new_size.height.0.max(1) as u32;
        if self.width == width && self.height == height {
            return Ok(());
        }
        self.width = width;
        self.height = height;
        self.damage.invalidate();
        self.presented.clear();

        // Clear the render target before resizing
        let devices = self.devices.as_ref().context("devices missing")?;
        unsafe { devices.device_context.OMSetRenderTargets(None, None) };
        let resources = self.resources.as_mut().context("resources missing")?;
        resources.render_target.take();
        resources.render_target_view.take();

        // Resizing the swap chain requires a call to the underlying DXGI adapter, which can return the device removed error.
        // The app might have moved to a monitor that's attached to a different graphics device.
        // When a graphics device is removed or reset, the desktop resolution often changes, resulting in a window size change.
        // But here we just return the error, because we are handling device lost scenarios elsewhere.
        if let Some(swap_chain) = resources.swap_chain.as_ref() {
            unsafe {
                swap_chain
                    .ResizeBuffers(
                        BUFFER_COUNT as u32,
                        width,
                        height,
                        RENDER_TARGET_FORMAT,
                        DXGI_SWAP_CHAIN_FLAG(0),
                    )
                    .context("Failed to resize swap chain")?;
            }
        }

        resources.recreate_resources(devices, width, height)?;

        unsafe {
            devices
                .device_context
                .OMSetRenderTargets(Some(slice::from_ref(&resources.render_target_view)), None);
        }

        Ok(())
    }

    fn upload_scene_buffers(&mut self, scene: &Scene) -> Result<()> {
        if let Some(video) = &mut self.video_scene {
            video.frame = None;
        }
        let devices = self.devices.as_ref().context("devices missing")?;

        if !scene.shadows.is_empty() {
            self.pipelines.shadow_pipeline.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.shadows,
            )?;
        }

        if !scene.quads.is_empty() {
            self.pipelines.quad_pipeline.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.quads,
            )?;
        }

        if !scene.underlines.is_empty() {
            self.pipelines.underline_pipeline.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.underlines,
            )?;
        }

        if !scene.monochrome_sprites.is_empty() {
            self.pipelines.mono_sprites.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.monochrome_sprites,
            )?;
        }

        if !scene.subpixel_sprites.is_empty() {
            self.pipelines.subpixel_sprites.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.subpixel_sprites,
            )?;
        }

        if !scene.polychrome_sprites.is_empty() {
            self.pipelines.poly_sprites.update_buffer(
                &devices.device,
                &devices.device_context,
                &scene.polychrome_sprites,
            )?;
        }

        Ok(())
    }

    /// Frame-wide bindings for the batch draws of the current frame.
    fn frame_bindings(&self) -> Result<FrameBindings<'_>> {
        Ok(FrameBindings {
            device_context: &self
                .devices
                .as_ref()
                .context("devices missing")?
                .device_context,
            viewport: &self
                .resources
                .as_ref()
                .context("resources missing")?
                .viewport,
            globals: &self.globals,
        })
    }

    fn draw_shadows(&mut self, instances: InstanceRange, smoothed: bool) -> Result<()> {
        self.pipelines.shadow_pipeline.draw_instances_variant(
            &self.frame_bindings()?,
            None,
            instances,
            smoothed,
        )
    }

    fn draw_quads(&mut self, instances: InstanceRange, smoothed: bool) -> Result<()> {
        self.pipelines.quad_pipeline.draw_instances_variant(
            &self.frame_bindings()?,
            None,
            instances,
            smoothed,
        )
    }

    fn draw_paths_to_intermediate(
        &mut self,
        paths: &[Path<ScaledPixels>],
        rasterization_vertex_count: usize,
    ) -> Result<()> {
        if paths.is_empty() {
            return Ok(());
        }

        self.path_rasterization_vertices.clear();
        self.path_rasterization_vertices
            .reserve(rasterization_vertex_count);
        for path in paths {
            self.path_rasterization_vertices
                .extend(path.vertices.iter().map(|vertex| PathRasterizationVertex {
                    xy_position: vertex.xy_position,
                    curve_position: vertex.st_position,
                    color: path.color,
                    bounds: path.clipped_bounds(),
                }));
        }
        debug_assert_eq!(
            self.path_rasterization_vertices.len(),
            rasterization_vertex_count
        );

        let devices = self.devices.as_ref().context("devices missing")?;
        let resources = self.resources.as_ref().context("resources missing")?;
        let path = resources
            .path
            .as_ref()
            .context("path resources were not prepared")?;
        // Clear intermediate MSAA texture
        unsafe {
            let view = path.msaa_view.as_ref().context("path MSAA view missing")?;
            // Hydra patch: only the redrawn rectangle is drawn (under its scissor), so only it
            // is cleared.
            match devices.device_context1.as_ref() {
                Some(ctx1) if self.isolated_depth == 0 => {
                    ctx1.ClearView(view, &[0.0; 4], Some(&[self.frame_scissor]))
                }
                _ => devices
                    .device_context
                    .ClearRenderTargetView(view, &[0.0; 4]),
            }
            // Set intermediate MSAA texture as render target
            devices
                .device_context
                .OMSetRenderTargets(Some(slice::from_ref(&path.msaa_view)), None);
        }

        self.pipelines.path_rasterization_pipeline.update_buffer(
            &devices.device,
            &devices.device_context,
            &self.path_rasterization_vertices,
        )?;
        self.pipelines.path_rasterization_pipeline.draw_vertices(
            &self.frame_bindings()?,
            u32::try_from(rasterization_vertex_count)
                .context("path rasterization vertex count exceeds the D3D11 draw limit")?,
        )?;

        // Resolve MSAA to non-MSAA intermediate texture
        unsafe {
            devices.device_context.ResolveSubresource(
                &path.texture,
                0,
                &path.msaa_texture,
                0,
                RENDER_TARGET_FORMAT,
            );
            // Restore the active render target (the offscreen scene/group target when blurring,
            // otherwise the swapchain) so the path sprites land on the correct surface.
            let restore_target = if self.active_render_target.is_some() {
                &self.active_render_target
            } else {
                &resources.render_target_view
            };
            devices
                .device_context
                .OMSetRenderTargets(Some(slice::from_ref(restore_target)), None);
        }

        Ok(())
    }

    fn draw_paths_from_intermediate(
        &mut self,
        paths: &[Path<ScaledPixels>],
        sprite_count: usize,
    ) -> Result<()> {
        let Some(first_path) = paths.first() else {
            return Ok(());
        };

        // When copying paths from the intermediate texture to the drawable,
        // each pixel must only be copied once, in case of transparent paths.
        //
        // If all paths have the same draw order, then their bounds are all
        // disjoint, so we can copy each path's bounds individually. If this
        // batch combines different draw orders, we perform a single copy
        // for a minimal spanning rect.
        self.path_sprites.clear();
        self.path_sprites.reserve(sprite_count);
        if paths.last().unwrap().order == first_path.order {
            self.path_sprites
                .extend(paths.iter().map(|path| PathSprite {
                    bounds: path.clipped_bounds(),
                }));
        } else {
            let mut bounds = first_path.clipped_bounds();
            for path in paths.iter().skip(1) {
                bounds = bounds.union(&path.clipped_bounds());
            }
            self.path_sprites.push(PathSprite { bounds });
        }
        debug_assert_eq!(self.path_sprites.len(), sprite_count);

        let devices = self.devices.as_ref().context("devices missing")?;
        let resources = self.resources.as_ref().context("resources missing")?;
        let path = resources
            .path
            .as_ref()
            .context("path resources were not prepared")?;
        self.pipelines.path_sprite_pipeline.update_buffer(
            &devices.device,
            &devices.device_context,
            &self.path_sprites,
        )?;
        let instances = InstanceRange::from_start(sprite_count)
            .context("path sprite count exceeds the D3D11 instance limit")?;
        self.pipelines.path_sprite_pipeline.draw_instances(
            &self.frame_bindings()?,
            Some(slice::from_ref(&path.srv)),
            instances,
        )
    }

    fn draw_underlines(&mut self, instances: InstanceRange) -> Result<()> {
        self.pipelines
            .underline_pipeline
            .draw_instances(&self.frame_bindings()?, None, instances)
    }

    fn draw_monochrome_sprites(
        &mut self,
        texture_id: AtlasTextureId,
        instances: InstanceRange,
    ) -> Result<()> {
        let Some(texture_view) = self.atlas.get_texture_view(texture_id) else {
            return Ok(());
        };
        self.pipelines.mono_sprites.draw_instances(
            &self.frame_bindings()?,
            Some(&texture_view),
            instances,
        )
    }

    fn draw_subpixel_sprites(
        &mut self,
        texture_id: AtlasTextureId,
        instances: InstanceRange,
    ) -> Result<()> {
        let Some(texture_view) = self.atlas.get_texture_view(texture_id) else {
            return Ok(());
        };
        self.pipelines.subpixel_sprites.draw_instances(
            &self.frame_bindings()?,
            Some(&texture_view),
            instances,
        )
    }

    fn draw_polychrome_sprites(
        &mut self,
        texture_id: AtlasTextureId,
        instances: InstanceRange,
        smoothed: bool,
    ) -> Result<()> {
        let Some(texture_view) = self.atlas.get_texture_view(texture_id) else {
            return Ok(());
        };
        self.pipelines.poly_sprites.draw_instances_variant(
            &self.frame_bindings()?,
            Some(&texture_view),
            instances,
            smoothed,
        )
    }

    fn draw_surfaces(&mut self, surfaces: &[PaintSurface]) -> Result<()> {
        if surfaces.is_empty() {
            return Ok(());
        }
        let devices = self.devices.as_ref().context("devices missing")?;
        let resources = self.resources.as_mut().context("resources missing")?;
        let ctx = &devices.device_context;
        let cbuffers = self.globals.cbuffers();
        let surface_cb = [Some(self.pipelines.surfaces.params_buffer.clone())];
        let sampler = [self.globals.clamped_sampler.clone()];

        let rendered_frame = resources.rendered_frames;
        for surface in surfaces {
            if let gpui::SurfaceSource::WindowsHole = surface.source {
                if self.isolated_depth == 0
                    && let (Some(ctx1), Some(target)) = (
                        devices.device_context1.as_ref(),
                        self.active_render_target.as_ref(),
                    )
                {
                    clear_hole(ctx1, target, self.frame_scissor, surface);
                }
                continue;
            }
            let (texture_srvs, color_format, mutex) = match &surface.source {
                #[cfg(feature = "screen-capture")]
                gpui::SurfaceSource::WindowsCapture(frame) => {
                    let key = frame.texture().as_raw() as usize;
                    if let std::collections::hash_map::Entry::Vacant(entry) =
                        resources.surface_views.entry(key)
                    {
                        let mut srv = None;
                        // Screen capture uses windows 0.61 while this renderer uses 0.62. COM
                        // interface pointers are ABI-stable; transferring an owned clone keeps
                        // the texture alive.
                        let texture = unsafe {
                            ID3D11Texture2D::from_raw(frame.texture().clone().into_raw())
                        };
                        unsafe {
                            devices.device.CreateShaderResourceView(
                                &texture,
                                None,
                                Some(&mut srv),
                            )?
                        };
                        entry.insert(CachedSurfaceView { texture, srv });
                    }
                    let texture_srv = &resources
                        .surface_views
                        .get(&key)
                        .context("capture surface view cache insertion failed")?
                        .srv;
                    // The surface shader declares both planes; RGBA captures bind one view to
                    // both.
                    (
                        [texture_srv.clone(), texture_srv.clone()],
                        SurfaceColorFormat::Rgba,
                        None,
                    )
                }
                gpui::SurfaceSource::WindowsVideo(_) | gpui::SurfaceSource::WindowsVideoSlot(_) => {
                    let current;
                    let frame = match &surface.source {
                        gpui::SurfaceSource::WindowsVideoSlot(slot) => {
                            current = slot.current();
                            match &current {
                                Some(frame) => frame,
                                None => continue,
                            }
                        }
                        gpui::SurfaceSource::WindowsVideo(frame) => frame,
                        _ => unreachable!(),
                    };
                    let video = match resources.video_textures.entry(frame.id()) {
                        std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                        std::collections::hash_map::Entry::Vacant(entry) => {
                            match open_video_texture(&devices.device, frame.handle()) {
                                Ok(video) => entry.insert(video),
                                Err(error) => {
                                    log::error!("can't open a shared video texture: {error:#}");
                                    continue;
                                }
                            }
                        }
                    };
                    video.last_drawn = rendered_frame;
                    let color_format = match frame.color_space() {
                        gpui::VideoColorSpace::Bt709Limited => SurfaceColorFormat::Yuv709Limited,
                        gpui::VideoColorSpace::Bt601Limited => SurfaceColorFormat::Yuv601Limited,
                        gpui::VideoColorSpace::Bt601Full => SurfaceColorFormat::Yuv,
                    };
                    (
                        [video.luma.clone(), video.chroma.clone()],
                        color_format,
                        Some(video.mutex.clone()),
                    )
                }
                _ => {
                    log::error!("DirectX renderer cannot import this surface source");
                    anyhow::bail!("unsupported surface source");
                }
            };
            // The decoder writes the texture under key 0; drawing holds the same key, and the
            // keyed mutex orders the two devices' GPU work. A frame still being written is
            // skipped rather than stalling the UI thread.
            if let Some(mutex) = &mutex {
                let acquired = unsafe {
                    (Interface::vtable(mutex).AcquireSync)(
                        Interface::as_raw(mutex),
                        0,
                        VIDEO_TEXTURE_WAIT_MS,
                    )
                };
                if acquired != windows::Win32::Foundation::S_OK {
                    log::warn!("video texture busy, frame not drawn: {acquired:?}");
                    continue;
                }
            }

            let uniforms = SurfaceUniforms {
                bounds: surface.bounds.into(),
                content_mask: surface.content_mask.into(),
                color_format,
                opacity: surface.opacity,
                padding0: 0,
                padding1: 0,
                corner_radii: surface.corner_radii.into(),
            };
            let updated = update_buffer(ctx, &self.pipelines.surfaces.params_buffer, &[uniforms]);
            if updated.is_err() {
                if let Some(mutex) = &mutex {
                    unsafe { mutex.ReleaseSync(0).log_err() };
                }
                updated?;
            }

            unsafe {
                ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
                ctx.RSSetViewports(Some(slice::from_ref(&resources.viewport)));
                ctx.VSSetShader(&self.pipelines.surfaces.vertex, None);
                ctx.PSSetShader(&self.pipelines.surfaces.fragment, None);
                ctx.VSSetConstantBuffers(0, Some(&cbuffers));
                ctx.PSSetConstantBuffers(0, Some(&cbuffers));
                ctx.VSSetConstantBuffers(DATA_REGISTER, Some(&surface_cb));
                ctx.PSSetConstantBuffers(DATA_REGISTER, Some(&surface_cb));
                ctx.PSSetShaderResources(PRIMARY_TEXTURE_REGISTER, Some(&texture_srvs));
                ctx.PSSetSamplers(SURFACE_SAMPLER_REGISTER, Some(&sampler));
                ctx.OMSetBlendState(&self.pipelines.surfaces.blend, None, 0xFFFFFFFF);
                ctx.DrawInstanced(4, 1, 0, 0);
            }
            if let Some(mutex) = &mutex {
                unsafe { mutex.ReleaseSync(0).log_err() };
            }
        }
        Ok(())
    }

    /// Run a single blur pass: a full-screen (or composite) draw sampling `source_srv` into
    /// `target_rtv`, with `params` in the blur constant buffer (register b2).
    #[allow(clippy::too_many_arguments)]
    fn dx_blur_pass(
        &self,
        vertex: &ID3D11VertexShader,
        fragment: &ID3D11PixelShader,
        blend: &ID3D11BlendState,
        target_rtv: &Option<ID3D11RenderTargetView>,
        source_srv: &Option<ID3D11ShaderResourceView>,
        params: BlurUniforms,
        viewport: &D3D11_VIEWPORT,
        topology: D3D_PRIMITIVE_TOPOLOGY,
        vertex_count: u32,
        clear: bool,
    ) -> Result<()> {
        let devices = self.devices.as_ref().context("devices missing")?;
        let ctx = &devices.device_context;
        update_buffer(ctx, &self.pipelines.blur_params_buffer, &[params])?;
        let null_srv: [Option<ID3D11ShaderResourceView>; 1] = [None];
        let cbuffers = self.globals.cbuffers();
        let blur_params = [Some(self.pipelines.blur_params_buffer.clone())];
        unsafe {
            // Unbind any SRV at the blur slot; the target must not be bound as input.
            ctx.PSSetShaderResources(PRIMARY_TEXTURE_REGISTER, Some(&null_srv));
            if clear {
                ctx.ClearRenderTargetView(
                    target_rtv.as_ref().context("blur target view missing")?,
                    &[0.0; 4],
                );
            }
            ctx.OMSetRenderTargets(Some(slice::from_ref(target_rtv)), None);
            ctx.RSSetViewports(Some(slice::from_ref(viewport)));
            ctx.IASetPrimitiveTopology(topology);
            ctx.VSSetShader(vertex, None);
            ctx.PSSetShader(fragment, None);
            ctx.VSSetConstantBuffers(0, Some(&cbuffers));
            ctx.PSSetConstantBuffers(0, Some(&cbuffers));
            ctx.VSSetConstantBuffers(DATA_REGISTER, Some(&blur_params));
            ctx.PSSetConstantBuffers(DATA_REGISTER, Some(&blur_params));
            ctx.PSSetSamplers(
                PRIMARY_SAMPLER_REGISTER,
                Some(slice::from_ref(&self.globals.clamped_sampler)),
            );
            ctx.PSSetShaderResources(PRIMARY_TEXTURE_REGISTER, Some(slice::from_ref(source_srv)));
            ctx.OMSetBlendState(blend, None, 0xFFFFFFFF);
            ctx.DrawInstanced(vertex_count, 1, 0, 0);
            // Unbind the source so the target can be rebound as a render target next.
            ctx.PSSetShaderResources(PRIMARY_TEXTURE_REGISTER, Some(&null_srv));
        }
        Ok(())
    }

    /// Blur `source_srv` (full-resolution) using the half-res ping/pong textures and composite the
    /// result into `target_rtv`, clipped to `bounds`/`corner_radii`/`content_mask` and modulated
    /// by `opacity`. Shared by the backdrop and content-filter paths.
    #[allow(clippy::too_many_arguments)]
    fn dx_blur_and_composite(
        &self,
        source_srv: &Option<ID3D11ShaderResourceView>,
        target_rtv: &Option<ID3D11RenderTargetView>,
        bounds: Bounds<ScaledPixels>,
        content_mask: Bounds<ScaledPixels>,
        corner_radii: Corners<ScaledPixels>,
        corner_smoothing: f32,
        blur_radius: f32,
        opacity: f32,
        // Backdrop clips to the rounded rect; content (`filter`) bleeds past its bounds.
        clip_rounded: bool,
        // Hydra patch: a mask group's own mask (window space), faded at the composite.
        edge_fade: Option<&ContentMask<ScaledPixels>>,
        // Hydra patch: a transform group, composited through its transform.
        group_transform: Option<&gpui::GroupTransform>,
    ) -> Result<()> {
        if clip_rounded && blur_radius <= 0.0 {
            return Ok(());
        }

        let full_width = self.width;
        let full_height = self.height;
        let blur_size = [
            downsampled_dimension(full_width) as f32,
            downsampled_dimension(full_height) as f32,
        ];
        let clip = if clip_rounded {
            FilterCompositeClip::RoundedBounds
        } else {
            FilterCompositeClip::ContentShape
        };
        let half_vp = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: blur_size[0],
            Height: blur_size[1],
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        let resources = self.resources.as_ref().context("resources missing")?;

        let full_size = [full_width as f32, full_height as f32];
        let (composite_source, source_size) = if let Some(kernel) =
            BlurKernel::for_radius(blur_radius)
        {
            let [ping, pong] = resources
                .blur
                .as_ref()
                .and_then(|blur| blur.scratch.as_ref())
                .context("blur resources were not prepared")?;
            // Hydra patch: the passes write only the half-res region the composite reads
            // (its bounds, dilated by the kernel's reach twice: the vertical pass reads
            // the horizontal one's output that far out, which reads the downsample that
            // far again), not the whole window, once per blur.
            let reach = GAUSSIAN_CUTOFF_STANDARD_DEVIATIONS * blur_radius + BLUR_REACH_SLACK;
            let read = if clip_rounded {
                bounds
            } else {
                bounds.dilate(ScaledPixels(
                    GAUSSIAN_CUTOFF_STANDARD_DEVIATIONS * blur_radius,
                ))
            }
            .intersect(&content_mask.dilate(ScaledPixels(reach)))
            .dilate(ScaledPixels(
                BLUR_PASSES_READING_AHEAD * reach + BLUR_SAMPLE_SLACK,
            ));
            // window pixels to the half-resolution scratch textures' pixels, per axis
            // (each dimension is rounded up on its own)
            let to_scratch = [
                blur_size[0] / full_width as f32,
                blur_size[1] / full_height as f32,
            ];
            let half =
                |value: f32, axis: usize| (value * to_scratch[axis]).clamp(0.0, blur_size[axis]);
            let scissor = windows::Win32::Foundation::RECT {
                left: half(read.origin.x.0, 0).floor() as i32,
                top: half(read.origin.y.0, 1).floor() as i32,
                right: half((read.origin.x + read.size.width).0, 0).ceil() as i32,
                bottom: half((read.origin.y + read.size.height).0, 1).ceil() as i32,
            };
            if scissor.right <= scissor.left || scissor.bottom <= scissor.top {
                return Ok(());
            }
            // the passes draw only over their scissor (`BlurUniforms::within`)
            let region = [
                scissor.left as f32,
                scissor.top as f32,
                scissor.right as f32,
                scissor.bottom as f32,
            ];
            let ctx = &self
                .devices
                .as_ref()
                .context("devices missing")?
                .device_context;
            unsafe {
                ctx.RSSetState(&resources.scissor_rasterizer);
                ctx.RSSetScissorRects(Some(&[scissor]));
            }
            // Downsample source -> ping, then separable gaussian ping -> pong -> ping.
            let passes = (|| -> Result<()> {
                self.dx_blur_pass(
                    &self.pipelines.blur_downsample_vertex,
                    &self.pipelines.blur_downsample_fragment,
                    &self.pipelines.blur_blend_replace,
                    &ping.target,
                    source_srv,
                    BlurUniforms::downsample([full_width as f32, full_height as f32], blur_size)
                        .within(region),
                    &half_vp,
                    D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
                    3,
                    // The scissored passes overwrite every texel the next one reads.
                    false,
                )?;

                for (axis, source, target) in [
                    (BlurAxis::Horizontal, &ping.source, &pong.target),
                    (BlurAxis::Vertical, &pong.source, &ping.target),
                ] {
                    self.dx_blur_pass(
                        &self.pipelines.blur_vertex,
                        &self.pipelines.blur_fragment,
                        &self.pipelines.blur_blend_replace,
                        target,
                        source,
                        BlurUniforms::gaussian(axis, blur_size, kernel).within(region),
                        &half_vp,
                        D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST,
                        3,
                        false,
                    )?;
                }
                Ok(())
            })();
            // Hydra patch: back to the frame's scissor (or none inside a group).
            self.apply_scissor(ctx);
            passes?;

            (&ping.source, blur_size)
        } else {
            (source_srv, full_size)
        };

        // Content blur bleeds ~3·radius past the box; composite over a dilated rect.
        let composite_bounds = if clip_rounded {
            bounds
        } else {
            bounds.dilate(ScaledPixels(
                GAUSSIAN_CUTOFF_STANDARD_DEVIATIONS * blur_radius,
            ))
        };
        let mut composite_uniforms = BlurUniforms::composite(
            composite_bounds,
            content_mask,
            corner_radii,
            corner_smoothing,
            opacity,
            clip,
            source_size,
            full_size,
        );
        if let Some(mask) = edge_fade.filter(|mask| mask_fades(mask)) {
            let (start, fade) = (mask.fade_start, mask.fade_out);
            let inner = Bounds::from_corners(
                point(
                    mask.bounds.left() + start.left.max(ScaledPixels(0.)),
                    mask.bounds.top() + start.top.max(ScaledPixels(0.)),
                ),
                point(
                    mask.bounds.right() - start.right.max(ScaledPixels(0.)),
                    mask.bounds.bottom() - start.bottom.max(ScaledPixels(0.)),
                ),
            );
            composite_uniforms = composite_uniforms.with_edge_fade(
                inner,
                [fade.left.0, fade.right.0, fade.top.0, fade.bottom.0],
            );
        }
        if let Some(group) = group_transform
            && let Some(inverse) = group.matrix.inverse()
        {
            let [tx, ty] = inverse.translation;
            composite_uniforms =
                composite_uniforms.with_transform(inverse.rotation_scale, [tx, ty], group.source);
        }
        let (composite_vertex, composite_fragment) = if composite_uniforms.corner_smoothing > 0.0 {
            (
                &self.pipelines.smoothed_blur_composite_vertex,
                &self.pipelines.smoothed_blur_composite_fragment,
            )
        } else {
            (
                &self.pipelines.blur_composite_vertex,
                &self.pipelines.blur_composite_fragment,
            )
        };
        // Composite the blurred result into the target (preserving its contents).
        self.dx_blur_pass(
            composite_vertex,
            composite_fragment,
            &self.pipelines.blur_blend_composite,
            target_rtv,
            composite_source,
            composite_uniforms,
            &resources.viewport,
            D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
            4,
            false,
        )?;
        Ok(())
    }

    fn dx_snapshot_backdrop<'a>(
        &self,
        sources: impl Iterator<Item = &'a Option<ID3D11ShaderResourceView>>,
    ) -> Result<Option<ID3D11ShaderResourceView>> {
        let resources = self.resources.as_ref().context("resources missing")?;
        let snapshot = resources
            .blur
            .as_ref()
            .and_then(|blur| blur.snapshot.as_ref())
            .context("backdrop snapshot missing")?;
        let target = &snapshot.target;
        let bounds = Bounds::new(
            point(ScaledPixels(0.0), ScaledPixels(0.0)),
            size(
                ScaledPixels(self.width as f32),
                ScaledPixels(self.height as f32),
            ),
        );
        let ctx = &self
            .devices
            .as_ref()
            .context("devices missing")?
            .device_context;
        unsafe {
            ctx.ClearRenderTargetView(
                target.as_ref().context("backdrop snapshot missing")?,
                &[0.0; 4],
            );
        }

        for source in sources {
            self.dx_blur_and_composite(
                source,
                target,
                bounds,
                bounds,
                Corners::default(),
                0.0,
                0.0,
                1.0,
                false,
                None,
                None,
            )?;
        }

        Ok(snapshot.source.clone())
    }

    pub(crate) fn gpu_specs(&self) -> Result<GpuSpecs> {
        let devices = self.devices.as_ref().context("devices missing")?;
        let desc = unsafe { devices.adapter.GetDesc1() }?;
        let is_software_emulated = crate::directx_devices::is_software_desc(&desc);
        let device_name = String::from_utf16_lossy(&desc.Description)
            .trim_matches(char::from(0))
            .to_string();
        let driver_name = match desc.VendorId {
            0x10DE => "NVIDIA Corporation".to_string(),
            0x1002 => "AMD Corporation".to_string(),
            0x8086 => "Intel Corporation".to_string(),
            id => format!("Unknown Vendor (ID: {:#X})", id),
        };
        let driver_version = match desc.VendorId {
            0x10DE => nvidia::get_driver_version(),
            0x1002 => amd::get_driver_version(),
            // For Intel and other vendors, we use the DXGI API to get the driver version.
            _ => dxgi::get_driver_version(&devices.adapter),
        }
        .context("Failed to get gpu driver info")
        .log_err()
        .unwrap_or("Unknown Driver".to_string());
        Ok(GpuSpecs {
            is_software_emulated,
            device_name,
            driver_name,
            driver_info: driver_version,
        })
    }

    pub(crate) fn get_font_info() -> &'static FontInfo {
        static CACHED_FONT_INFO: OnceLock<FontInfo> = OnceLock::new();
        CACHED_FONT_INFO.get_or_init(|| unsafe {
            let factory: IDWriteFactory5 = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).unwrap();
            let render_params: IDWriteRenderingParams1 =
                factory.CreateRenderingParams().unwrap().cast().unwrap();
            FontInfo {
                gamma_ratios: gpui::get_gamma_correction_ratios(render_params.GetGamma()),
                grayscale_enhanced_contrast: render_params.GetGrayscaleEnhancedContrast(),
                subpixel_enhanced_contrast: render_params.GetEnhancedContrast(),
                is_bgr: render_params.GetPixelGeometry() == DWRITE_PIXEL_GEOMETRY_BGR,
            }
        })
    }

    pub(crate) fn mark_drawable(&mut self) {
        self.skip_draws = false;
    }
}

impl DirectXResources {
    pub fn new(
        devices: &DirectXRendererDevices,
        width: u32,
        height: u32,
        hwnd: HWND,
        disable_direct_composition: bool,
    ) -> Result<Self> {
        let swap_chain = if disable_direct_composition {
            create_swap_chain(&devices.dxgi_factory, &devices.device, hwnd, width, height)?
        } else {
            create_swap_chain_for_composition(
                &devices.dxgi_factory,
                &devices.device,
                width,
                height,
            )?
        };

        Self::with_swap_chain(devices, Some(swap_chain), width, height)
    }

    fn new_offscreen(devices: &DirectXRendererDevices, width: u32, height: u32) -> Result<Self> {
        Self::with_swap_chain(devices, None, width, height)
    }

    fn swap_chain(&self) -> Result<&IDXGISwapChain1> {
        self.swap_chain.as_ref().context("no swap chain")
    }

    fn with_swap_chain(
        devices: &DirectXRendererDevices,
        swap_chain: Option<IDXGISwapChain1>,
        width: u32,
        height: u32,
    ) -> Result<Self> {
        let (render_target, render_target_view, viewport) =
            create_resources(devices, swap_chain.as_ref(), width, height)?;
        let (rasterizer, scissor_rasterizer) =
            set_rasterizer_state(&devices.device, &devices.device_context)?;
        Ok(Self {
            swap_chain,
            rasterizer,
            scissor_rasterizer,
            render_target: Some(render_target),
            render_target_view,
            path: None,
            blur: None,
            canvas: None,
            shift_scratch: None,
            #[cfg(feature = "screen-capture")]
            surface_views: FxHashMap::default(),
            video_textures: FxHashMap::default(),
            rendered_frames: 0,
            viewport,
        })
    }

    #[inline]
    fn recreate_resources(
        &mut self,
        devices: &DirectXRendererDevices,
        width: u32,
        height: u32,
    ) -> Result<()> {
        let (render_target, render_target_view, viewport) =
            create_resources(devices, self.swap_chain.as_ref(), width, height)?;
        self.render_target = Some(render_target);
        self.render_target_view = render_target_view;
        // Intermediate textures are size-dependent and recreated lazily if a later scene needs
        // them. Ordinary scenes therefore pay neither the allocation nor resize cost.
        self.path = None;
        self.blur = None;
        self.canvas = None;
        self.shift_scratch = None;
        self.viewport = viewport;
        Ok(())
    }

    /// Hydra patch: the canvas the scene draws into, created at the window's size.
    fn ensure_canvas(&mut self, device: &ID3D11Device) -> Result<()> {
        if self.canvas.is_none() {
            self.canvas = Some(create_color_target(
                device,
                self.viewport.Width as u32,
                self.viewport.Height as u32,
            )?);
        }
        Ok(())
    }

    fn ensure_blur_resources(
        &mut self,
        device: &ID3D11Device,
        requirements: &ScenePlanRequirements,
    ) -> Result<()> {
        let width = self.viewport.Width as u32;
        let height = self.viewport.Height as u32;

        if self.blur.is_none() {
            self.blur = Some(BlurResources {
                scratch: None,
                snapshot: None,
                groups: Vec::with_capacity(requirements.isolated_target_count),
            });
        }

        let blur = self
            .blur
            .as_mut()
            .expect("blur resources were inserted above");

        if requirements.uses_blur_target && blur.scratch.is_none() {
            let half_width = downsampled_dimension(width);
            let half_height = downsampled_dimension(height);
            blur.scratch = Some([
                create_color_target(device, half_width, half_height)?,
                create_color_target(device, half_width, half_height)?,
            ]);
        }

        if requirements.backdrop_filter_count > 0
            && requirements.isolated_target_count > 0
            && blur.snapshot.is_none()
        {
            blur.snapshot = Some(create_color_target(device, width, height)?);
        }

        while blur.groups.len() < requirements.isolated_target_count {
            blur.groups
                .push(create_color_target(device, width, height)?);
        }

        Ok(())
    }

    fn ensure_path_resources(&mut self, device: &ID3D11Device) -> Result<()> {
        if self.path.is_none() {
            self.path = Some(PathResources::new(
                device,
                self.viewport.Width as u32,
                self.viewport.Height as u32,
            )?);
        }
        Ok(())
    }

    fn retain_surface_views(&mut self, surfaces: &[PaintSurface]) {
        #[cfg(feature = "screen-capture")]
        {
            let active_keys = surfaces
                .iter()
                .filter_map(|surface| match &surface.source {
                    gpui::SurfaceSource::WindowsCapture(frame) => {
                        Some(frame.texture().as_raw() as usize)
                    }
                    _ => None,
                })
                .collect::<SmallVec<[usize; 4]>>();
            self.surface_views
                .retain(|key, _| active_keys.contains(key));
        }
        #[cfg(not(feature = "screen-capture"))]
        let _ = surfaces;
        // Hydra patch: shared video textures close once unused for a while.
        self.rendered_frames += 1;
        let now = self.rendered_frames;
        self.video_textures
            .retain(|_, video| now - video.last_drawn <= VIDEO_TEXTURE_IDLE_FRAMES);
    }
}

impl DirectXRenderPipelines {
    pub fn new(device: &ID3D11Device) -> Result<Self> {
        let shadow_pipeline = PipelineState::new(
            device,
            "shadow_pipeline",
            ShaderModule::Shadow,
            4,
            create_blend_state(device)?,
        )?
        .with_variant(device, ShaderModule::SmoothedShadow)?;
        let quad_pipeline = PipelineState::new(
            device,
            "quad_pipeline",
            ShaderModule::Quad,
            64,
            create_blend_state(device)?,
        )?
        .with_variant(device, ShaderModule::SmoothedQuad)?
        .with_plain_variant(device, ShaderModule::PlainQuad)?;
        let path_rasterization_pipeline = PipelineState::new(
            device,
            "path_rasterization_pipeline",
            ShaderModule::PathRasterization,
            32,
            create_premultiplied_blend_state(device)?,
        )?;
        let path_sprite_pipeline = PipelineState::new(
            device,
            "path_sprite_pipeline",
            ShaderModule::PathSprite,
            4,
            create_premultiplied_blend_state(device)?,
        )?;
        let underline_pipeline = PipelineState::new(
            device,
            "underline_pipeline",
            ShaderModule::Underline,
            4,
            create_blend_state(device)?,
        )?;
        let mono_sprites = PipelineState::new(
            device,
            "monochrome_sprite_pipeline",
            ShaderModule::MonochromeSprite,
            512,
            create_blend_state(device)?,
        )?;
        let subpixel_sprites = PipelineState::new(
            device,
            "subpixel_sprite_pipeline",
            ShaderModule::SubpixelSprite,
            512,
            create_blend_state_for_subpixel_rendering(device)?,
        )?;
        let poly_sprites = PipelineState::new(
            device,
            "polychrome_sprite_pipeline",
            ShaderModule::PolychromeSprite,
            16,
            create_blend_state(device)?,
        )?
        .with_variant(device, ShaderModule::SmoothedPolychromeSprite)?;

        let blur_downsample = ShaderModule::BlurDownsample.bytecode()?;
        let blur_downsample_vertex = create_vertex_shader(device, blur_downsample.vertex)?;
        let blur_downsample_fragment = create_fragment_shader(device, blur_downsample.fragment)?;
        let blur = ShaderModule::Blur.bytecode()?;
        let blur_vertex = create_vertex_shader(device, blur.vertex)?;
        let blur_fragment = create_fragment_shader(device, blur.fragment)?;
        let blur_composite = ShaderModule::BlurComposite.bytecode()?;
        let blur_composite_vertex = create_vertex_shader(device, blur_composite.vertex)?;
        let blur_composite_fragment = create_fragment_shader(device, blur_composite.fragment)?;
        let smoothed_blur_composite = ShaderModule::SmoothedBlurComposite.bytecode()?;
        let smoothed_blur_composite_vertex =
            create_vertex_shader(device, smoothed_blur_composite.vertex)?;
        let smoothed_blur_composite_fragment =
            create_fragment_shader(device, smoothed_blur_composite.fragment)?;
        let blur_params_buffer =
            create_constant_buffer(device, std::mem::size_of::<BlurUniforms>())?;
        let blur_blend_replace = create_blend_state_no_blend(device)?;
        // Premultiplied (One / InvSrcAlpha) — the composite outputs a premultiplied blurred sample;
        // straight-alpha blending would darken the faded edges.
        let blur_blend_composite = create_premultiplied_blend_state(device)?;

        let surface = ShaderModule::Surface.bytecode()?;
        let surfaces = SurfacePipeline {
            vertex: create_vertex_shader(device, surface.vertex)?,
            fragment: create_fragment_shader(device, surface.fragment)?,
            params_buffer: create_constant_buffer(device, std::mem::size_of::<SurfaceUniforms>())?,
            blend: create_premultiplied_blend_state(device)?,
        };

        Ok(Self {
            shadow_pipeline,
            quad_pipeline,
            path_rasterization_pipeline,
            path_sprite_pipeline,
            underline_pipeline,
            mono_sprites,
            subpixel_sprites,
            poly_sprites,
            surfaces,
            blur_downsample_vertex,
            blur_downsample_fragment,
            blur_vertex,
            blur_fragment,
            blur_composite_vertex,
            blur_composite_fragment,
            smoothed_blur_composite_vertex,
            smoothed_blur_composite_fragment,
            blur_params_buffer,
            blur_blend_replace,
            blur_blend_composite,
        })
    }
}

impl DirectComposition {
    pub fn new(dxgi_device: &IDXGIDevice, hwnd: HWND) -> Result<Self> {
        let comp_device = get_comp_device(dxgi_device)?;
        let comp_target = unsafe { comp_device.CreateTargetForHwnd(hwnd, true) }?;
        let comp_visual = unsafe { comp_device.CreateVisual() }?;
        let root = unsafe { comp_device.CreateVisual() }?;
        let native = unsafe { comp_device.CreateVisual() }?;
        unsafe {
            root.AddVisual(&comp_visual, true, None)?;
            root.AddVisual(&native, false, &comp_visual)?;
        }
        let generation =
            NATIVE_LAYER_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        NATIVE_LAYERS.with(|layers| {
            layers.borrow_mut().insert(
                hwnd.0 as isize,
                NativeLayer {
                    device: comp_device.clone(),
                    visual: native,
                    generation,
                },
            )
        });

        Ok(Self {
            comp_device,
            comp_target,
            comp_visual,
            _root: root,
            hwnd,
            generation,
        })
    }

    pub fn set_swap_chain(&self, swap_chain: &IDXGISwapChain1) -> Result<()> {
        unsafe {
            self.comp_visual.SetContent(swap_chain)?;
            self.comp_target.SetRoot(&self._root)?;
            self.comp_device.Commit()?;
        }
        Ok(())
    }
}

impl Drop for DirectComposition {
    fn drop(&mut self) {
        NATIVE_LAYERS.with(|layers| {
            let mut layers = layers.borrow_mut();
            let key = self.hwnd.0 as isize;
            if layers
                .get(&key)
                .is_some_and(|layer| layer.generation == self.generation)
            {
                layers.remove(&key);
            }
        });
    }
}

impl DirectXGlobalElements {
    pub fn new(device: &ID3D11Device) -> Result<Self> {
        let globals_buffer = create_constant_buffer(device, std::mem::size_of::<GlobalUniforms>())?;
        let font_buffer =
            create_constant_buffer(device, std::mem::size_of::<FontRasterizationUniforms>())?;
        let draw_constants_buffer =
            create_constant_buffer(device, std::mem::size_of::<Dx11DrawConstants>())?;

        let linear_sampler = |address: D3D11_TEXTURE_ADDRESS_MODE| -> Result<_> {
            let desc = D3D11_SAMPLER_DESC {
                Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                AddressU: address,
                AddressV: address,
                AddressW: address,
                MipLODBias: 0.0,
                MaxAnisotropy: 1,
                ComparisonFunc: D3D11_COMPARISON_ALWAYS,
                BorderColor: [0.0; 4],
                MinLOD: 0.0,
                MaxLOD: D3D11_FLOAT32_MAX,
            };
            let mut output = None;
            unsafe { device.CreateSamplerState(&desc, Some(&mut output))? };
            Ok(output)
        };
        let sampler = linear_sampler(D3D11_TEXTURE_ADDRESS_WRAP)?;
        let clamped_sampler = linear_sampler(D3D11_TEXTURE_ADDRESS_CLAMP)?;

        Ok(Self {
            globals_buffer: Some(globals_buffer),
            font_buffer: Some(font_buffer),
            draw_constants_buffer,
            sampler,
            clamped_sampler,
        })
    }
}

/// One generated instanced pipeline plus its whole-frame instance buffer.
///
/// The scene uploads every `T` of the frame once; batches then address sub-ranges of that
/// buffer. Direct3D 11 leaves `SV_InstanceID` zero-based for every draw regardless of
/// `StartInstanceLocation`, so the batch base reaches the shader through the draw-constants
/// cbuffer instead. [`PipelineState::draw`] is the single place that issues a draw, and it
/// always writes those constants first.
struct PipelineState<T> {
    label: &'static str,
    specification: &'static shader_interface::Pipeline,
    vertex: ID3D11VertexShader,
    fragment: ID3D11PixelShader,
    variant: Option<PipelineVariant>,
    /// Hydra patch: the quads' single-color shader (`ShaderModule::PlainQuad`).
    plain: Option<PipelineVariant>,
    draw_constants: Dx11DrawConstantsBinding,
    buffer: ID3D11Buffer,
    buffer_size: usize,
    view: Option<ID3D11ShaderResourceView>,
    blend_state: ID3D11BlendState,
    _marker: std::marker::PhantomData<T>,
}

struct PipelineVariant {
    specification: &'static shader_interface::Pipeline,
    vertex: ID3D11VertexShader,
    fragment: ID3D11PixelShader,
}

impl<T> PipelineState<T> {
    fn new(
        device: &ID3D11Device,
        label: &'static str,
        shader_module: ShaderModule,
        buffer_size: usize,
        blend_state: ID3D11BlendState,
    ) -> Result<Self> {
        let shader = shader_module.shader();
        let bytecode = shader_module.bytecode()?;
        let draw_constants = bytecode.draw_constants.with_context(|| {
            format!("{label} was generated without DX11 draw constants and cannot draw batches")
        })?;
        let vertex = create_vertex_shader(device, bytecode.vertex)?;
        let fragment = create_fragment_shader(device, bytecode.fragment)?;
        let buffer = create_buffer(device, std::mem::size_of::<T>(), buffer_size)?;
        let view = create_buffer_view(device, &buffer)?;

        Ok(PipelineState {
            label,
            specification: shader.pipeline,
            vertex,
            fragment,
            variant: None,
            plain: None,
            draw_constants,
            buffer,
            buffer_size,
            view,
            blend_state,
            _marker: std::marker::PhantomData,
        })
    }

    fn with_variant(mut self, device: &ID3D11Device, shader_module: ShaderModule) -> Result<Self> {
        let shader = shader_module.shader();
        let bytecode = shader_module.bytecode()?;
        anyhow::ensure!(
            shader.pipeline.data_layout == self.specification.data_layout
                && shader.pipeline.topology == self.specification.topology
                && shader.pipeline.vertex_count == self.specification.vertex_count,
            "{} variant has an incompatible pipeline layout",
            self.label,
        );
        let draw_constants = bytecode.draw_constants.with_context(|| {
            format!(
                "{} variant was generated without DX11 draw constants",
                self.label
            )
        })?;
        anyhow::ensure!(
            draw_constants == self.draw_constants,
            "{} variant uses a different DX11 draw-constants register",
            self.label,
        );
        self.variant = Some(PipelineVariant {
            specification: shader.pipeline,
            vertex: create_vertex_shader(device, bytecode.vertex)?,
            fragment: create_fragment_shader(device, bytecode.fragment)?,
        });
        Ok(self)
    }

    /// Hydra patch: a second variant drawn with [`Self::draw_plain`].
    fn with_plain_variant(
        mut self,
        device: &ID3D11Device,
        shader_module: ShaderModule,
    ) -> Result<Self> {
        let variant = std::mem::take(&mut self.variant);
        let mut with = self.with_variant(device, shader_module)?;
        with.plain = std::mem::replace(&mut with.variant, variant);
        Ok(with)
    }

    /// Hydra patch: `instances` with the plain variant.
    fn draw_plain(&self, frame: &FrameBindings<'_>, instances: InstanceRange) -> Result<()> {
        let variant = self.plain.as_ref().context("no plain variant")?;
        let vertex_count = variant
            .specification
            .vertex_count
            .fixed()
            .with_context(|| format!("{} has no fixed vertex count", self.label))?;
        self.draw_with_variant(frame, None, vertex_count, instances, Some(variant))
    }

    fn update_buffer(
        &mut self,
        device: &ID3D11Device,
        device_context: &ID3D11DeviceContext,
        data: &[T],
    ) -> Result<()> {
        if self.buffer_size < data.len() {
            let element_size = std::mem::size_of::<T>();
            anyhow::ensure!(
                element_size > 0,
                "{} cannot store zero-sized instances",
                self.label
            );
            let required_size = element_size
                .checked_mul(data.len())
                .context("instance-buffer byte size overflow")?;
            anyhow::ensure!(
                required_size <= MAX_INSTANCE_BUFFER_SIZE,
                "{} buffer needs {required_size} bytes, above the {MAX_INSTANCE_BUFFER_SIZE}-byte limit",
                self.label,
            );
            let max_elements = MAX_INSTANCE_BUFFER_SIZE / element_size;
            let new_buffer_size = data
                .len()
                .checked_next_power_of_two()
                .unwrap_or(max_elements)
                .min(max_elements);
            anyhow::ensure!(
                new_buffer_size >= data.len(),
                "instance-buffer capacity overflow"
            );
            log::debug!(
                "Updating {} buffer size from {} to {}",
                self.label,
                self.buffer_size,
                new_buffer_size
            );
            let buffer = create_buffer(device, std::mem::size_of::<T>(), new_buffer_size)?;
            let view = create_buffer_view(device, &buffer)?;
            self.buffer = buffer;
            self.view = view;
            self.buffer_size = new_buffer_size;
        }
        update_buffer(device_context, &self.buffer, data)
    }

    /// Draws `instances` of the uploaded frame data as the pipeline's fixed rectangle,
    /// optionally sampling `texture` from the primary texture slot.
    fn draw_instances(
        &self,
        frame: &FrameBindings<'_>,
        texture: Option<&[Option<ID3D11ShaderResourceView>]>,
        instances: InstanceRange,
    ) -> Result<()> {
        let vertex_count = self
            .specification
            .vertex_count
            .fixed()
            .with_context(|| format!("{} has no fixed vertex count", self.label))?;
        self.draw(frame, texture, vertex_count, instances)
    }

    fn draw_instances_variant(
        &self,
        frame: &FrameBindings<'_>,
        texture: Option<&[Option<ID3D11ShaderResourceView>]>,
        instances: InstanceRange,
        use_variant: bool,
    ) -> Result<()> {
        let variant = use_variant.then(|| {
            self.variant
                .as_ref()
                .unwrap_or_else(|| panic!("{} has no shader variant", self.label))
        });
        let specification = variant
            .map(|variant| variant.specification)
            .unwrap_or(self.specification);
        let vertex_count = specification
            .vertex_count
            .fixed()
            .with_context(|| format!("{} has no fixed vertex count", self.label))?;
        self.draw_with_variant(frame, texture, vertex_count, instances, variant)
    }

    /// Draws `vertex_count` vertex-pulled vertices as a single instance.
    fn draw_vertices(&self, frame: &FrameBindings<'_>, vertex_count: u32) -> Result<()> {
        anyhow::ensure!(
            self.specification.vertex_count.fixed().is_none(),
            "{} draws a fixed vertex count per instance",
            self.label
        );
        self.draw(frame, None, vertex_count, InstanceRange::SINGLE)
    }

    fn draw(
        &self,
        frame: &FrameBindings<'_>,
        texture: Option<&[Option<ID3D11ShaderResourceView>]>,
        vertex_count: u32,
        instances: InstanceRange,
    ) -> Result<()> {
        self.draw_with_variant(frame, texture, vertex_count, instances, None)
    }

    fn draw_with_variant(
        &self,
        frame: &FrameBindings<'_>,
        texture: Option<&[Option<ID3D11ShaderResourceView>]>,
        vertex_count: u32,
        instances: InstanceRange,
        variant: Option<&PipelineVariant>,
    ) -> Result<()> {
        if instances.is_empty() || vertex_count == 0 {
            return Ok(());
        }
        anyhow::ensure!(
            instances.end() as usize <= self.buffer_size,
            "DirectX instance range {}..{} exceeds the {} buffer of {} elements",
            instances.first(),
            instances.end(),
            self.label,
            self.buffer_size,
        );
        let ctx = frame.device_context;
        update_buffer(
            ctx,
            &frame.globals.draw_constants_buffer,
            &[Dx11DrawConstants::for_instances(instances.first())],
        )?;
        let draw_constants = [Some(frame.globals.draw_constants_buffer.clone())];
        let specification = variant
            .map(|variant| variant.specification)
            .unwrap_or(self.specification);
        let topology = match specification.topology {
            shader_interface::PrimitiveTopology::TriangleList => {
                D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST
            }
            shader_interface::PrimitiveTopology::TriangleStrip => {
                D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP
            }
        };
        unsafe {
            ctx.VSSetShaderResources(DATA_REGISTER, Some(slice::from_ref(&self.view)));
            ctx.PSSetShaderResources(DATA_REGISTER, Some(slice::from_ref(&self.view)));
            ctx.IASetPrimitiveTopology(topology);
            ctx.RSSetViewports(Some(slice::from_ref(frame.viewport)));
            ctx.VSSetShader(
                variant
                    .map(|variant| &variant.vertex)
                    .unwrap_or(&self.vertex),
                None,
            );
            ctx.PSSetShader(
                variant
                    .map(|variant| &variant.fragment)
                    .unwrap_or(&self.fragment),
                None,
            );
            ctx.VSSetConstantBuffers(0, Some(&frame.globals.cbuffers()));
            ctx.PSSetConstantBuffers(0, Some(&frame.globals.cbuffers()));
            ctx.VSSetConstantBuffers(self.draw_constants.register, Some(&draw_constants));
            ctx.OMSetBlendState(&self.blend_state, None, 0xFFFFFFFF);
            if let Some(texture) = texture {
                ctx.PSSetSamplers(
                    PRIMARY_SAMPLER_REGISTER,
                    Some(slice::from_ref(&frame.globals.sampler)),
                );
                // The vertex stage reads the atlas dimensions for tile coordinates.
                ctx.VSSetShaderResources(PRIMARY_TEXTURE_REGISTER, Some(texture));
                ctx.PSSetShaderResources(PRIMARY_TEXTURE_REGISTER, Some(texture));
            }
            // `StartInstanceLocation` stays zero: the shader adds the base itself.
            ctx.DrawInstanced(vertex_count, instances.count(), 0, 0);
        }
        DRAW_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        INSTANCES.fetch_add(instances.count(), std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
}

impl Drop for DirectXRenderer {
    fn drop(&mut self) {
        #[cfg(debug_assertions)]
        if let Some(devices) = &self.devices {
            report_live_objects(&devices.device).ok();
        }
    }
}

#[inline]
/// Hydra patch: frames redraw only their damage unless `GPUI_DISABLE_DAMAGE` is set or the
/// device can't clear a rectangle (`ClearView`, Direct3D 11.1).
fn damage_enabled(devices: &DirectXRendererDevices) -> bool {
    let disabled =
        std::env::var_os(DISABLE_DAMAGE).is_some_and(|value| !value.is_empty() && value != "0");
    !disabled && devices.device_context1.is_some()
}

/// Hydra patch: a `SurfaceSource::WindowsHole` clears its bounds, within its content mask and
/// the redrawn rectangle, so the native layer below the swap chain shows.
fn clear_hole(
    ctx1: &ID3D11DeviceContext1,
    target: &ID3D11RenderTargetView,
    scissor: RECT,
    surface: &PaintSurface,
) {
    let bounds = surface.bounds.intersect(&surface.content_mask.bounds);
    let rect = RECT {
        left: (bounds.origin.x.0.round() as i32).max(scissor.left),
        top: (bounds.origin.y.0.round() as i32).max(scissor.top),
        right: ((bounds.origin.x.0 + bounds.size.width.0).round() as i32).min(scissor.right),
        bottom: ((bounds.origin.y.0 + bounds.size.height.0).round() as i32).min(scissor.bottom),
    };
    if rect.right > rect.left && rect.bottom > rect.top {
        unsafe { ctx1.ClearView(target, &[0.0; 4], Some(&[rect])) };
    }
}

fn get_comp_device(dxgi_device: &IDXGIDevice) -> Result<IDCompositionDevice> {
    Ok(unsafe { DCompositionCreateDevice(dxgi_device)? })
}

fn create_swap_chain_for_composition(
    dxgi_factory: &IDXGIFactory6,
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<IDXGISwapChain1> {
    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: width,
        Height: height,
        Format: RENDER_TARGET_FORMAT,
        Stereo: false.into(),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: BUFFER_COUNT as u32,
        // Composition SwapChains only support the DXGI_SCALING_STRETCH Scaling.
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
        Flags: 0,
    };
    Ok(unsafe { dxgi_factory.CreateSwapChainForComposition(device, &desc, None)? })
}

fn create_swap_chain(
    dxgi_factory: &IDXGIFactory6,
    device: &ID3D11Device,
    hwnd: HWND,
    width: u32,
    height: u32,
) -> Result<IDXGISwapChain1> {
    use windows::Win32::Graphics::Dxgi::DXGI_MWA_NO_ALT_ENTER;

    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: width,
        Height: height,
        Format: RENDER_TARGET_FORMAT,
        Stereo: false.into(),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: BUFFER_COUNT as u32,
        Scaling: DXGI_SCALING_NONE,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        AlphaMode: DXGI_ALPHA_MODE_IGNORE,
        Flags: 0,
    };
    let swap_chain =
        unsafe { dxgi_factory.CreateSwapChainForHwnd(device, hwnd, &desc, None, None) }?;
    unsafe { dxgi_factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER) }?;
    Ok(swap_chain)
}

#[inline]
fn create_resources(
    devices: &DirectXRendererDevices,
    swap_chain: Option<&IDXGISwapChain1>,
    width: u32,
    height: u32,
) -> Result<(
    ID3D11Texture2D,
    Option<ID3D11RenderTargetView>,
    D3D11_VIEWPORT,
)> {
    let (render_target, render_target_view) =
        create_render_target_and_its_view(swap_chain, &devices.device, width, height)?;
    let viewport = set_viewport(&devices.device_context, width as f32, height as f32);
    Ok((render_target, render_target_view, viewport))
}

fn create_render_target_and_its_view(
    swap_chain: Option<&IDXGISwapChain1>,
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<(ID3D11Texture2D, Option<ID3D11RenderTargetView>)> {
    let render_target: ID3D11Texture2D = match swap_chain {
        Some(swap_chain) => unsafe { swap_chain.GetBuffer(0) }?,
        None => create_offscreen_target(device, width, height)?,
    };
    let mut render_target_view = None;
    unsafe { device.CreateRenderTargetView(&render_target, None, Some(&mut render_target_view))? };
    Ok((render_target, render_target_view))
}

fn create_offscreen_target(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width.max(1),
        Height: height.max(1),
        MipLevels: 1,
        ArraySize: 1,
        Format: RENDER_TARGET_FORMAT,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture))? };
    texture.context("CreateTexture2D returned no texture")
}

#[inline]
fn create_path_intermediate_texture(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<(ID3D11Texture2D, Option<ID3D11ShaderResourceView>)> {
    let texture = unsafe {
        let mut output = None;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: RENDER_TARGET_FORMAT,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        device.CreateTexture2D(&desc, None, Some(&mut output))?;
        output.unwrap()
    };

    let mut shader_resource_view = None;
    unsafe { device.CreateShaderResourceView(&texture, None, Some(&mut shader_resource_view))? };

    Ok((texture, Some(shader_resource_view.unwrap())))
}

/// Create a color texture usable as both a render target and a shader resource, returning both
/// views. Used for the blur offscreen targets.
#[inline]
fn create_color_target(device: &ID3D11Device, width: u32, height: u32) -> Result<ColorTarget> {
    let texture = unsafe {
        let mut output = None;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width.max(1),
            Height: height.max(1),
            MipLevels: 1,
            ArraySize: 1,
            Format: RENDER_TARGET_FORMAT,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        device.CreateTexture2D(&desc, None, Some(&mut output))?;
        output.unwrap()
    };
    let mut rtv = None;
    unsafe { device.CreateRenderTargetView(&texture, None, Some(&mut rtv))? };
    let mut srv = None;
    unsafe { device.CreateShaderResourceView(&texture, None, Some(&mut srv))? };

    Ok(ColorTarget {
        texture,
        target: rtv,
        source: srv,
    })
}

#[inline]
fn create_path_intermediate_msaa_texture_and_view(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<(ID3D11Texture2D, Option<ID3D11RenderTargetView>)> {
    let msaa_texture = unsafe {
        let mut output = None;
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: RENDER_TARGET_FORMAT,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: PATH_MULTISAMPLE_COUNT,
                Quality: D3D11_STANDARD_MULTISAMPLE_PATTERN.0 as u32,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        device.CreateTexture2D(&desc, None, Some(&mut output))?;
        output.unwrap()
    };
    let mut msaa_view = None;
    unsafe { device.CreateRenderTargetView(&msaa_texture, None, Some(&mut msaa_view))? };
    Ok((msaa_texture, Some(msaa_view.unwrap())))
}

#[inline]
fn set_viewport(device_context: &ID3D11DeviceContext, width: f32, height: f32) -> D3D11_VIEWPORT {
    let viewport = [D3D11_VIEWPORT {
        TopLeftX: 0.0,
        TopLeftY: 0.0,
        Width: width,
        Height: height,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    }];
    unsafe { device_context.RSSetViewports(Some(&viewport)) };
    viewport[0]
}

#[inline]
/// Sets the default rasterizer state and returns it with a scissored copy (Hydra patch: blur
/// passes run only over the region their composite reads).
fn set_rasterizer_state(
    device: &ID3D11Device,
    device_context: &ID3D11DeviceContext,
) -> Result<(ID3D11RasterizerState, ID3D11RasterizerState)> {
    let mut desc = D3D11_RASTERIZER_DESC {
        FillMode: D3D11_FILL_SOLID,
        CullMode: D3D11_CULL_NONE,
        FrontCounterClockwise: false.into(),
        DepthBias: 0,
        DepthBiasClamp: 0.0,
        SlopeScaledDepthBias: 0.0,
        DepthClipEnable: true.into(),
        ScissorEnable: false.into(),
        MultisampleEnable: true.into(),
        AntialiasedLineEnable: false.into(),
    };
    let rasterizer_state = unsafe {
        let mut state = None;
        device.CreateRasterizerState(&desc, Some(&mut state))?;
        state.unwrap()
    };
    desc.ScissorEnable = true.into();
    let scissor_state = unsafe {
        let mut state = None;
        device.CreateRasterizerState(&desc, Some(&mut state))?;
        state.unwrap()
    };
    unsafe { device_context.RSSetState(&rasterizer_state) };
    Ok((rasterizer_state, scissor_state))
}

// https://learn.microsoft.com/en-us/windows/win32/api/d3d11/ns-d3d11-d3d11_blend_desc
#[inline]
fn create_blend_state(device: &ID3D11Device) -> Result<ID3D11BlendState> {
    let mut desc = D3D11_BLEND_DESC::default();
    desc.RenderTarget[0].BlendEnable = true.into();
    desc.RenderTarget[0].BlendOp = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].BlendOpAlpha = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].SrcBlend = D3D11_BLEND_SRC_ALPHA;
    desc.RenderTarget[0].SrcBlendAlpha = D3D11_BLEND_ONE;
    desc.RenderTarget[0].DestBlend = D3D11_BLEND_INV_SRC_ALPHA;
    desc.RenderTarget[0].DestBlendAlpha = D3D11_BLEND_INV_SRC_ALPHA;
    desc.RenderTarget[0].RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8;
    unsafe {
        let mut state = None;
        device.CreateBlendState(&desc, Some(&mut state))?;
        Ok(state.unwrap())
    }
}

#[inline]
fn create_blend_state_for_subpixel_rendering(device: &ID3D11Device) -> Result<ID3D11BlendState> {
    let mut desc = D3D11_BLEND_DESC::default();
    desc.RenderTarget[0].BlendEnable = true.into();
    desc.RenderTarget[0].BlendOp = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].BlendOpAlpha = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].SrcBlend = D3D11_BLEND_SRC1_COLOR;
    desc.RenderTarget[0].DestBlend = D3D11_BLEND_INV_SRC1_COLOR;
    // It does not make sense to draw transparent subpixel-rendered text, since it cannot be meaningfully alpha-blended onto anything else.
    desc.RenderTarget[0].SrcBlendAlpha = D3D11_BLEND_ONE;
    desc.RenderTarget[0].DestBlendAlpha = D3D11_BLEND_ZERO;
    desc.RenderTarget[0].RenderTargetWriteMask =
        D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8 & !D3D11_COLOR_WRITE_ENABLE_ALPHA.0 as u8;

    unsafe {
        let mut state = None;
        device.CreateBlendState(&desc, Some(&mut state))?;
        Ok(state.unwrap())
    }
}

#[inline]
pub(crate) fn create_premultiplied_blend_state(device: &ID3D11Device) -> Result<ID3D11BlendState> {
    // If the feature level is set to greater than D3D_FEATURE_LEVEL_9_3, the display
    // device performs the blend in linear space, which is ideal.
    let mut desc = D3D11_BLEND_DESC::default();
    desc.RenderTarget[0].BlendEnable = true.into();
    desc.RenderTarget[0].BlendOp = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].BlendOpAlpha = D3D11_BLEND_OP_ADD;
    desc.RenderTarget[0].SrcBlend = D3D11_BLEND_ONE;
    desc.RenderTarget[0].SrcBlendAlpha = D3D11_BLEND_ONE;
    desc.RenderTarget[0].DestBlend = D3D11_BLEND_INV_SRC_ALPHA;
    desc.RenderTarget[0].DestBlendAlpha = D3D11_BLEND_INV_SRC_ALPHA;
    desc.RenderTarget[0].RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8;
    unsafe {
        let mut state = None;
        device.CreateBlendState(&desc, Some(&mut state))?;
        Ok(state.unwrap())
    }
}

/// Create a CPU-writable dynamic constant buffer of the given byte size (rounded up to 16).
#[inline]
pub(crate) fn create_constant_buffer(
    device: &ID3D11Device,
    byte_size: usize,
) -> Result<ID3D11Buffer> {
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: byte_size.next_multiple_of(16) as u32,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        ..Default::default()
    };
    let mut buffer = None;
    unsafe { device.CreateBuffer(&desc, None, Some(&mut buffer)) }?;
    Ok(buffer.unwrap())
}

/// A blend state that overwrites the target (no blending) — used for the blur downsample and
/// gaussian passes.
#[inline]
fn create_blend_state_no_blend(device: &ID3D11Device) -> Result<ID3D11BlendState> {
    let mut desc = D3D11_BLEND_DESC::default();
    desc.RenderTarget[0].BlendEnable = false.into();
    desc.RenderTarget[0].RenderTargetWriteMask = D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8;
    unsafe {
        let mut state = None;
        device.CreateBlendState(&desc, Some(&mut state))?;
        Ok(state.unwrap())
    }
}

/// Create a CPU-writable dynamic constant buffer of the given byte size (rounded up to 16).
#[inline]
pub(crate) fn create_vertex_shader(
    device: &ID3D11Device,
    bytes: &[u8],
) -> Result<ID3D11VertexShader> {
    unsafe {
        let mut shader = None;
        device.CreateVertexShader(bytes, None, Some(&mut shader))?;
        Ok(shader.unwrap())
    }
}

#[inline]
pub(crate) fn create_fragment_shader(
    device: &ID3D11Device,
    bytes: &[u8],
) -> Result<ID3D11PixelShader> {
    unsafe {
        let mut shader = None;
        device.CreatePixelShader(bytes, None, Some(&mut shader))?;
        Ok(shader.unwrap())
    }
}

#[inline]
fn create_buffer(
    device: &ID3D11Device,
    element_size: usize,
    buffer_size: usize,
) -> Result<ID3D11Buffer> {
    anyhow::ensure!(
        element_size > 0,
        "cannot create a buffer for zero-sized elements"
    );
    let byte_width = element_size
        .checked_mul(buffer_size)
        .context("instance-buffer byte size overflow")?;
    anyhow::ensure!(
        byte_width <= u32::MAX as usize,
        "instance-buffer byte size exceeds the D3D11 buffer limit"
    );
    anyhow::ensure!(
        byte_width % 4 == 0,
        "instance-buffer byte size must be four-byte aligned"
    );
    let desc = D3D11_BUFFER_DESC {
        // The HLSL reads instances through a raw `ByteAddressBuffer` view, which needs
        // a raw-view-enabled buffer with 4-byte-aligned contents.
        ByteWidth: byte_width as u32,
        Usage: D3D11_USAGE_DYNAMIC,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
        MiscFlags: D3D11_RESOURCE_MISC_BUFFER_ALLOW_RAW_VIEWS.0 as u32,
        ..Default::default()
    };
    let mut buffer = None;
    unsafe { device.CreateBuffer(&desc, None, Some(&mut buffer)) }?;
    Ok(buffer.unwrap())
}

#[inline]
fn create_buffer_view(
    device: &ID3D11Device,
    buffer: &ID3D11Buffer,
) -> Result<Option<ID3D11ShaderResourceView>> {
    let mut buffer_desc = D3D11_BUFFER_DESC::default();
    unsafe { buffer.GetDesc(&mut buffer_desc) };
    let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: DXGI_FORMAT_R32_TYPELESS,
        ViewDimension: D3D11_SRV_DIMENSION_BUFFEREX,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            BufferEx: D3D11_BUFFEREX_SRV {
                FirstElement: 0,
                NumElements: buffer_desc.ByteWidth / 4,
                Flags: D3D11_BUFFEREX_SRV_FLAG_RAW.0 as u32,
            },
        },
    };
    let mut view = None;
    unsafe { device.CreateShaderResourceView(buffer, Some(&desc), Some(&mut view)) }?;
    Ok(view)
}

#[inline]
fn update_buffer<T>(
    device_context: &ID3D11DeviceContext,
    buffer: &ID3D11Buffer,
    data: &[T],
) -> Result<()> {
    unsafe {
        let mut dest = std::mem::zeroed();
        device_context.Map(buffer, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut dest))?;
        std::ptr::copy_nonoverlapping(data.as_ptr(), dest.pData as _, data.len());
        device_context.Unmap(buffer, 0);
    }
    Ok(())
}

/// Converts a render-plan slice into draw arguments, refusing ranges D3D11 cannot address.
/// Hydra patch: occlusion culling of redrawn rectangles (`GPUI_OCCLUSION=0` turns it off).
/// Hydra patch: `GPUI_OCCLUSION`: 0 off, 1 per redrawn rectangle, 2 also per tile of a large
/// one on a software renderer (see `occlusion_pieces`).
fn occlusion_level() -> u8 {
    static LEVEL: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *LEVEL.get_or_init(|| {
        std::env::var("GPUI_OCCLUSION")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(2)
    })
}

/// Hydra patch: draw calls issued since the last `GPUI_WARP_PROFILE` frame report.
static DRAW_CALLS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// Hydra patch: redraw passes since the last `GPUI_WARP_PROFILE` frame report.
static PASSES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// Hydra patch: instances drawn (`GPUI_WARP_PROFILE=2` books them per primitive kind).
static INSTANCES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Hydra patch: a quad with a transparent background and no visible border (such as a hover
/// tint at rest) draws nothing; on WARP its pixels would still be shaded.
fn paints_nothing(quad: &gpui::Quad) -> bool {
    let w = &quad.border_widths;
    quad.background.is_transparent()
        && (w.top.0 + w.right.0 + w.bottom.0 + w.left.0 <= 0.0
            || quad.border_color.is_transparent())
}

/// Hydra patch: a quad the single-color shader draws exactly: a solid fill, no border, square
/// corners, upright, its content mask unfaded.
fn is_plain_quad(quad: &gpui::Quad) -> bool {
    let r = &quad.corner_radii;
    let w = &quad.border_widths;
    quad.background.as_solid().is_some()
        && r.top_left.0 + r.top_right.0 + r.bottom_left.0 + r.bottom_right.0 <= 0.0
        && w.top.0 + w.right.0 + w.bottom.0 + w.left.0 <= 0.0
        && quad.element_transform == TransformationMatrix::unit()
        && quad.content_mask.fade_out == Default::default()
}

/// Hydra patch: `GPUI_PLAIN_QUADS=0` turns the single-color quad shader off (measuring).
fn plain_quads_enabled() -> bool {
    static VALUE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *VALUE.get_or_init(|| !std::env::var_os("GPUI_PLAIN_QUADS").is_some_and(|v| v == "0"))
}

/// Hydra patch (measuring only): `GPUI_WARP_SKIP=quads,mono,...` (the [`command_step`] names)
/// leaves those primitive kinds out of every frame, to weigh what each costs; `shift` and
/// `copy` leave out a scroll's move in the canvas and the copy into the swap chain.
fn warp_skip() -> &'static [String] {
    static SKIP: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    SKIP.get_or_init(|| {
        std::env::var("GPUI_WARP_SKIP")
            .unwrap_or_default()
            .split(',')
            .map(|kind| kind.trim().to_string())
            .filter(|kind| !kind.is_empty())
            .collect()
    })
}

/// Hydra patch (measuring): `GPUI_WARP_SHADOWS=0` leaves shadows out on WARP.
fn warp_shadows() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("GPUI_WARP_SHADOWS").is_none_or(|v| v != "0"))
}

/// Hydra patch (measuring): `GPUI_WARP_BACKDROPS=0` leaves backdrop blurs out on WARP.
fn warp_backdrops() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("GPUI_WARP_BACKDROPS").is_none_or(|v| v != "0"))
}

/// Hydra patch (measuring only): the `GPUI_WARP_PROFILE=2` step a render command is booked under.
fn command_step(command: &RenderCommand) -> &'static str {
    match command {
        RenderCommand::Batch(PrimitiveBatch::Quads { .. }) => "quads",
        RenderCommand::Batch(PrimitiveBatch::Shadows { .. }) => "shadows",
        RenderCommand::Batch(PrimitiveBatch::Paths { .. }) => "paths",
        RenderCommand::Batch(PrimitiveBatch::Underlines(_)) => "underlines",
        RenderCommand::Batch(PrimitiveBatch::MonochromeSprites { .. }) => "mono",
        RenderCommand::Batch(PrimitiveBatch::SubpixelSprites { .. }) => "subpixel",
        RenderCommand::Batch(PrimitiveBatch::PolychromeSprites { .. }) => "poly",
        RenderCommand::Batch(PrimitiveBatch::Surfaces(_)) => "surfaces",
        RenderCommand::Batch(PrimitiveBatch::BackdropFilters(_)) => "backdrops",
        _ => "groups",
    }
}

/// `GPUI_DAMAGE_STATS=3` (Hydra patch): the quads layered in a redrawn rectangle — how many,
/// how many an opaque box hides, and how many times over they cover it.
fn report_quad_layers(scene: &Scene, target: &Area, hidden_below: gpui::DrawOrder) {
    let target_size = target.size_f64();
    if target_size <= 0.0 {
        return;
    }
    let (mut count, mut hidden, mut cover, mut hidden_cover) = (0, 0, 0.0, 0.0);
    let (mut rounded, mut gradient, mut faded, mut smoothed) = (0, 0, 0, 0);
    for quad in &scene.quads {
        let area = quad_area(quad).intersect_with(target);
        let size = area.size_f64();
        if size <= 0.0 {
            continue;
        }
        count += 1;
        cover += size;
        if quad.order < hidden_below {
            hidden += 1;
            hidden_cover += size;
            continue;
        }
        let r = &quad.corner_radii;
        let w = &quad.border_widths;
        if r.top_left.0 + r.top_right.0 + r.bottom_left.0 + r.bottom_right.0 > 0.0
            || w.top.0 + w.right.0 + w.bottom.0 + w.left.0 > 0.0
        {
            rounded += 1;
        }
        if quad.background.as_solid().is_none() {
            gradient += 1;
        }
        let fade = &quad.content_mask.fade_out;
        if fade.top.0 + fade.right.0 + fade.bottom.0 + fade.left.0 > 0.0 {
            faded += 1;
        }
        if quad.corner_smoothing > 0.0 {
            smoothed += 1;
        }
    }
    eprintln!(
        "layers {:.0}x{:.0} at {:.0},{:.0}: {count} quads, {hidden} hidden; cover {:.1}x ({:.1}x hidden); drawn: {rounded} rounded/bordered, {gradient} gradient, {faded} faded, {smoothed} smoothed",
        target.width(),
        target.height(),
        target.x0,
        target.y0,
        cover / target_size,
        hidden_cover / target_size,
    );
    // `GPUI_DAMAGE_STATS=4`: each quad covering a tenth of the rectangle or more
    if std::env::var_os("GPUI_DAMAGE_STATS").is_some_and(|v| v == "4") && target_size > 20_000.0 {
        for quad in &scene.quads {
            let area = quad_area(quad).intersect_with(target);
            let share = area.size_f64() / target_size;
            if share < 0.1 {
                continue;
            }
            let b = &quad.bounds;
            let r = &quad.corner_radii;
            let w = &quad.border_widths;
            eprintln!(
                "   quad order {} {}{:.0},{:.0} {:.0}x{:.0} covers {:.0}%: bg {} radius {:.0} border {:.0} {}",
                quad.order,
                if quad.order < hidden_below {
                    "(hidden) "
                } else {
                    ""
                },
                b.origin.x.0,
                b.origin.y.0,
                b.size.width.0,
                b.size.height.0,
                share * 100.0,
                match quad.background.as_solid() {
                    Some(color) => format!("solid a={:.2}", color.alpha),
                    None => format!("{:?}", quad.background.kind()),
                },
                r.top_left
                    .0
                    .max(r.top_right.0)
                    .max(r.bottom_left.0)
                    .max(r.bottom_right.0),
                w.top.0.max(w.right.0).max(w.bottom.0).max(w.left.0),
                if paints_nothing(quad) {
                    "(paints nothing)"
                } else {
                    ""
                },
            );
        }
    }
}

fn instance_range(range: &std::ops::Range<usize>) -> Result<InstanceRange> {
    InstanceRange::new(range.clone())
        .with_context(|| format!("batch {range:?} exceeds the D3D11 instance limit"))
}

#[cfg(debug_assertions)]
fn report_live_objects(device: &ID3D11Device) -> Result<()> {
    let debug_device: ID3D11Debug = device.cast()?;
    unsafe {
        debug_device.ReportLiveDeviceObjects(D3D11_RLDO_DETAIL)?;
    }
    Ok(())
}

const BUFFER_COUNT: usize = 3;

pub(crate) mod shader_resources {
    //! D3D11 bytecode generated from the shared Rust shader sources at build time.

    use anyhow::Result;
    use gpui_render::artifacts::{Dx11Bytecode, Dx11Shader, NATIVE_SHADERS, NativeShader};

    #[derive(Copy, Clone, Debug, Eq, PartialEq)]
    pub(crate) enum ShaderModule {
        Quad,
        SmoothedQuad,
        PlainQuad,
        Shadow,
        SmoothedShadow,
        Underline,
        PathRasterization,
        PathSprite,
        MonochromeSprite,
        SubpixelSprite,
        PolychromeSprite,
        SmoothedPolychromeSprite,
        Surface,
        BlurDownsample,
        Blur,
        BlurComposite,
        SmoothedBlurComposite,
    }

    impl ShaderModule {
        pub(crate) fn shader(self) -> &'static NativeShader {
            let label = match self {
                Self::Quad => "quads",
                Self::SmoothedQuad => "smoothed_quads",
                Self::PlainQuad => "plain_quads",
                Self::Shadow => "shadows",
                Self::SmoothedShadow => "smoothed_shadows",
                Self::Underline => "underlines",
                Self::PathRasterization => "path_rasterization",
                Self::PathSprite => "paths",
                Self::MonochromeSprite => "monochrome_sprites",
                Self::SubpixelSprite => "subpixel_sprites",
                Self::PolychromeSprite => "polychrome_sprites",
                Self::SmoothedPolychromeSprite => "smoothed_polychrome_sprites",
                Self::Surface => "surfaces",
                Self::BlurDownsample => "blur_downsample",
                Self::Blur => "blur",
                Self::BlurComposite => "blur_composite",
                Self::SmoothedBlurComposite => "smoothed_blur_composite",
            };
            NATIVE_SHADERS
                .iter()
                .find(|shader| shader.label == label)
                .unwrap_or_else(|| panic!("missing generated native shader {label}"))
        }

        /// Both compiled stages plus the draw-constants contract the vertex stage expects.
        pub(crate) fn bytecode(self) -> Result<Dx11Bytecode> {
            dx11_bytecode(self.shader())
        }
    }

    fn dx11_bytecode(shader: &NativeShader) -> Result<Dx11Bytecode> {
        match shader.dx11 {
            Dx11Shader::Sm50(bytecode) => Ok(bytecode),
            Dx11Shader::NativeWindowsBuildRequired => anyhow::bail!(
                "{} has no DX11 bytecode: build the Windows target on a Windows host; runtime HLSL compilation is intentionally unsupported",
                shader.label,
            ),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use gpui_render::shaders::interface::DataLayout;

        #[test]
        fn every_generated_dx11_artifact_is_available() {
            for shader in NATIVE_SHADERS {
                dx11_bytecode(shader).unwrap_or_else(|error| {
                    panic!("missing bytecode for {}: {error:#}", shader.label)
                });
            }
        }

        /// Instanced pipelines index a whole-frame buffer, so they must carry the base.
        #[test]
        fn instanced_pipelines_declare_draw_constants() {
            for shader in NATIVE_SHADERS {
                let instanced = matches!(
                    shader.pipeline.data_layout,
                    DataLayout::Instances
                        | DataLayout::TexturedInstances
                        | DataLayout::MonochromeSprites
                        | DataLayout::SubpixelSprites
                );
                let bytecode = dx11_bytecode(shader).unwrap();
                assert_eq!(
                    bytecode.draw_constants.is_some(),
                    instanced,
                    "{} draw-constants contract does not match its data layout",
                    shader.label,
                );
            }
        }
    }
}

fn with_dll_library<R>(dll_name: PCSTR, f: impl FnOnce(HMODULE) -> Result<R>) -> Result<R> {
    let library = unsafe {
        LoadLibraryA(dll_name).with_context(|| format!("Loading DLL: {}", dll_name.display()))?
    };
    let result = f(library);
    unsafe {
        FreeLibrary(library)
            .with_context(|| format!("Freeing DLL: {}", dll_name.display()))
            .log_err();
    }
    result
}

mod nvidia {
    use std::{
        ffi::CStr,
        os::raw::{c_char, c_int, c_uint},
    };

    use anyhow::Result;
    use windows::{Win32::System::LibraryLoader::GetProcAddress, core::s};

    use super::with_dll_library;

    // https://github.com/NVIDIA/nvapi/blob/7cb76fce2f52de818b3da497af646af1ec16ce27/nvapi_lite_common.h#L180
    const NVAPI_SHORT_STRING_MAX: usize = 64;

    // https://github.com/NVIDIA/nvapi/blob/7cb76fce2f52de818b3da497af646af1ec16ce27/nvapi_lite_common.h#L235
    #[allow(non_camel_case_types)]
    type NvAPI_ShortString = [c_char; NVAPI_SHORT_STRING_MAX];

    // https://github.com/NVIDIA/nvapi/blob/7cb76fce2f52de818b3da497af646af1ec16ce27/nvapi_lite_common.h#L447
    #[allow(non_camel_case_types)]
    type NvAPI_SYS_GetDriverAndBranchVersion_t = unsafe extern "C" fn(
        driver_version: *mut c_uint,
        build_branch_string: *mut NvAPI_ShortString,
    ) -> c_int;

    pub(super) fn get_driver_version() -> Result<String> {
        #[cfg(target_pointer_width = "64")]
        let nvidia_dll_name = s!("nvapi64.dll");
        #[cfg(target_pointer_width = "32")]
        let nvidia_dll_name = s!("nvapi.dll");

        with_dll_library(nvidia_dll_name, |nvidia_dll| unsafe {
            let nvapi_query_addr = GetProcAddress(nvidia_dll, s!("nvapi_QueryInterface"))
                .ok_or_else(|| anyhow::anyhow!("Failed to get nvapi_QueryInterface address"))?;
            let nvapi_query: extern "C" fn(u32) -> *mut () = std::mem::transmute(nvapi_query_addr);

            // https://github.com/NVIDIA/nvapi/blob/7cb76fce2f52de818b3da497af646af1ec16ce27/nvapi_interface.h#L41
            let nvapi_get_driver_version_ptr = nvapi_query(0x2926aaad);
            if nvapi_get_driver_version_ptr.is_null() {
                anyhow::bail!("Failed to get NVIDIA driver version function pointer");
            }
            let nvapi_get_driver_version: NvAPI_SYS_GetDriverAndBranchVersion_t =
                std::mem::transmute(nvapi_get_driver_version_ptr);

            let mut driver_version: c_uint = 0;
            let mut build_branch_string: NvAPI_ShortString = [0; NVAPI_SHORT_STRING_MAX];
            let result = nvapi_get_driver_version(
                &mut driver_version as *mut c_uint,
                &mut build_branch_string as *mut NvAPI_ShortString,
            );

            if result != 0 {
                anyhow::bail!(
                    "Failed to get NVIDIA driver version, error code: {}",
                    result
                );
            }
            let major = driver_version / 100;
            let minor = driver_version % 100;
            let branch_string = CStr::from_ptr(build_branch_string.as_ptr());
            Ok(format!(
                "{}.{} {}",
                major,
                minor,
                branch_string.to_string_lossy()
            ))
        })
    }
}

mod amd {
    use std::os::raw::{c_char, c_int, c_void};

    use anyhow::Result;
    use windows::{Win32::System::LibraryLoader::GetProcAddress, core::s};

    use super::with_dll_library;

    // https://github.com/GPUOpen-LibrariesAndSDKs/AGS_SDK/blob/5d8812d703d0335741b6f7ffc37838eeb8b967f7/ags_lib/inc/amd_ags.h#L145
    const AGS_CURRENT_VERSION: i32 = (6 << 22) | (3 << 12);

    // https://github.com/GPUOpen-LibrariesAndSDKs/AGS_SDK/blob/5d8812d703d0335741b6f7ffc37838eeb8b967f7/ags_lib/inc/amd_ags.h#L204
    // This is an opaque type, using struct to represent it properly for FFI
    #[repr(C)]
    struct AGSContext {
        _private: [u8; 0],
    }

    #[repr(C)]
    pub struct AGSGPUInfo {
        pub driver_version: *const c_char,
        pub radeon_software_version: *const c_char,
        pub num_devices: c_int,
        pub devices: *mut c_void,
    }

    // https://github.com/GPUOpen-LibrariesAndSDKs/AGS_SDK/blob/5d8812d703d0335741b6f7ffc37838eeb8b967f7/ags_lib/inc/amd_ags.h#L429
    #[allow(non_camel_case_types)]
    type agsInitialize_t = unsafe extern "C" fn(
        version: c_int,
        config: *const c_void,
        context: *mut *mut AGSContext,
        gpu_info: *mut AGSGPUInfo,
    ) -> c_int;

    // https://github.com/GPUOpen-LibrariesAndSDKs/AGS_SDK/blob/5d8812d703d0335741b6f7ffc37838eeb8b967f7/ags_lib/inc/amd_ags.h#L436
    #[allow(non_camel_case_types)]
    type agsDeInitialize_t = unsafe extern "C" fn(context: *mut AGSContext) -> c_int;

    pub(super) fn get_driver_version() -> Result<String> {
        #[cfg(target_pointer_width = "64")]
        let amd_dll_name = s!("amd_ags_x64.dll");
        #[cfg(target_pointer_width = "32")]
        let amd_dll_name = s!("amd_ags_x86.dll");

        with_dll_library(amd_dll_name, |amd_dll| unsafe {
            let ags_initialize_addr = GetProcAddress(amd_dll, s!("agsInitialize"))
                .ok_or_else(|| anyhow::anyhow!("Failed to get agsInitialize address"))?;
            let ags_deinitialize_addr = GetProcAddress(amd_dll, s!("agsDeInitialize"))
                .ok_or_else(|| anyhow::anyhow!("Failed to get agsDeInitialize address"))?;

            let ags_initialize: agsInitialize_t = std::mem::transmute(ags_initialize_addr);
            let ags_deinitialize: agsDeInitialize_t = std::mem::transmute(ags_deinitialize_addr);

            let mut context: *mut AGSContext = std::ptr::null_mut();
            let mut gpu_info: AGSGPUInfo = AGSGPUInfo {
                driver_version: std::ptr::null(),
                radeon_software_version: std::ptr::null(),
                num_devices: 0,
                devices: std::ptr::null_mut(),
            };

            let result = ags_initialize(
                AGS_CURRENT_VERSION,
                std::ptr::null(),
                &mut context,
                &mut gpu_info,
            );
            if result != 0 {
                anyhow::bail!("Failed to initialize AMD AGS, error code: {}", result);
            }

            // Vulkan actually returns this as the driver version
            let software_version = if !gpu_info.radeon_software_version.is_null() {
                std::ffi::CStr::from_ptr(gpu_info.radeon_software_version)
                    .to_string_lossy()
                    .into_owned()
            } else {
                "Unknown Radeon Software Version".to_string()
            };

            let driver_version = if !gpu_info.driver_version.is_null() {
                std::ffi::CStr::from_ptr(gpu_info.driver_version)
                    .to_string_lossy()
                    .into_owned()
            } else {
                "Unknown Radeon Driver Version".to_string()
            };

            ags_deinitialize(context);
            Ok(format!("{} ({})", software_version, driver_version))
        })
    }
}

mod dxgi {
    use windows::{
        Win32::Graphics::Dxgi::{IDXGIAdapter1, IDXGIDevice},
        core::Interface,
    };

    pub(super) fn get_driver_version(adapter: &IDXGIAdapter1) -> anyhow::Result<String> {
        let number = unsafe { adapter.CheckInterfaceSupport(&IDXGIDevice::IID as _) }?;
        Ok(format!(
            "{}.{}.{}.{}",
            number >> 48,
            (number >> 32) & 0xFFFF,
            (number >> 16) & 0xFFFF,
            number & 0xFFFF
        ))
    }
}

#[cfg(test)]
mod tests {
    //! Draws through the real Direct3D 11 renderer on a hidden window and reads pixels back.
    //! The scene deliberately splits one primitive kind across two batches so the second
    //! batch starts past the beginning of the frame's instance buffer.

    // Explicit imports: a glob of `super` would also pull in gpui's `#[test]` proc macro.
    use super::DirectXRenderer;
    use crate::directx_devices::DirectXDevices;
    use anyhow::Result;
    use gpui::{
        AtlasKey, AtlasTile, BackdropFilter, BorderStyle, Bounds, ContentMask, Corners,
        DevicePixels, Edges, FilterBoundary, ImageId, MonochromeSprite, PlatformAtlas, Point,
        PolychromeSprite, PrimitiveBatch, Quad, RenderCommand, RenderImageParams, RenderSvgParams,
        ScaledFilter, ScaledPixels, Scene, ShaderBool, Size, WindowBackgroundAppearance, hsla, rgb,
        rgb_to_hsla, solid_background, white,
    };
    use smallvec::{SmallVec, smallvec};
    use std::borrow::Cow;
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, WINDOW_EX_STYLE, WS_OVERLAPPED,
    };
    use windows::core::w;

    struct HiddenWindow(HWND);

    impl HiddenWindow {
        fn new() -> Result<Self> {
            let hwnd = unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    w!("STATIC"),
                    w!("gpui directx renderer test"),
                    WS_OVERLAPPED,
                    0,
                    0,
                    200,
                    100,
                    None,
                    None,
                    None,
                    None,
                )
            }?;
            Ok(Self(hwnd))
        }
    }

    impl Drop for HiddenWindow {
        fn drop(&mut self) {
            unsafe { DestroyWindow(self.0) }.ok();
        }
    }

    fn scaled(x: f32, y: f32, width: f32, height: f32) -> Bounds<ScaledPixels> {
        Bounds {
            origin: Point {
                x: ScaledPixels(x),
                y: ScaledPixels(y),
            },
            size: Size {
                width: ScaledPixels(width),
                height: ScaledPixels(height),
            },
        }
    }

    fn full_mask() -> ContentMask<ScaledPixels> {
        ContentMask {
            bounds: scaled(0.0, 0.0, 200.0, 100.0),
            ..Default::default()
        }
    }

    fn dashed_border_scene(dash_length: f32, dash_gap: f32) -> Scene {
        let mut scene = Scene::default();

        for (bounds, corner_smoothing) in [
            (scaled(4.0, 4.0, 12.0, 12.0), 0.0),
            (scaled(24.0, 4.0, 12.0, 12.0), 0.6),
        ] {
            scene.insert_primitive(Quad {
                bounds,
                content_mask: full_mask(),
                background: solid_background(hsla(0.05, 0.8, 0.45, 1.0)),
                border_style: BorderStyle::Dashed,
                border_dashed_length: dash_length,
                border_dashed_gap: dash_gap,
                border_color: hsla(0.6, 0.9, 0.7, 1.0).into(),
                corner_radii: Corners::all(ScaledPixels(4.0)),
                border_widths: Edges::all(ScaledPixels(2.0)),
                corner_smoothing,
                ..Default::default()
            });
        }

        scene.finish();

        scene
    }

    fn images_differ_in_region(
        first: &image::RgbaImage,
        second: &image::RgbaImage,
        left: u32,
        right: u32,
    ) -> bool {
        (4..16).any(|y| (left..right).any(|x| first.get_pixel(x, y) != second.get_pixel(x, y)))
    }

    fn tile(atlas: &dyn PlatformAtlas, key: AtlasKey, bytes: Vec<u8>) -> AtlasTile {
        atlas
            .get_or_insert_with(&key, &mut || {
                Ok(Some((
                    Size {
                        width: DevicePixels(8),
                        height: DevicePixels(8),
                    },
                    Cow::Owned(bytes.clone()),
                )))
            })
            .expect("atlas insert must succeed")
            .expect("atlas insert must produce a tile")
    }

    fn opacity_group(
        scene: &mut Scene,
        bounds: Bounds<ScaledPixels>,
        opacity: f32,
        paint: impl FnOnce(&mut Scene),
    ) {
        let boundary = FilterBoundary {
            order: 0,
            bounds,
            content_mask: ContentMask {
                bounds,
                ..Default::default()
            },
            corner_radii: Corners::default(),
            corner_smoothing: 0.0,
            filters: SmallVec::new(),
            opacity,
            is_start: true,
            transform: None,
        };
        scene.insert_primitive(boundary.clone());
        paint(scene);
        scene.insert_primitive(FilterBoundary {
            is_start: false,
            ..boundary
        });
    }

    #[test]
    fn configurable_dashes_reach_both_directx_quad_pipelines() -> Result<()> {
        let window = HiddenWindow::new()?;
        let devices = DirectXDevices::new()?;
        let mut renderer = DirectXRenderer::new(window.0, &devices, true)?;
        renderer.resize(Size {
            width: DevicePixels(40),
            height: DevicePixels(20),
        })?;

        let default_image = renderer.render_to_image(
            &dashed_border_scene(2.0, 1.0),
            WindowBackgroundAppearance::Opaque,
        )?;
        let custom_image = renderer.render_to_image(
            &dashed_border_scene(4.0, 0.5),
            WindowBackgroundAppearance::Opaque,
        )?;

        assert!(
            images_differ_in_region(&default_image, &custom_image, 4, 16),
            "custom dash length and gap must change the ordinary quad pipeline"
        );
        assert!(
            images_differ_in_region(&default_image, &custom_image, 24, 36),
            "custom dash length and gap must change the smoothed quad pipeline"
        );

        Ok(())
    }

    #[test]
    fn every_batch_reads_its_own_instances() -> Result<()> {
        let window = HiddenWindow::new()?;
        let devices = DirectXDevices::new()?;
        let mut renderer = DirectXRenderer::new(window.0, &devices, true)?;
        renderer.resize(Size {
            width: DevicePixels(200),
            height: DevicePixels(100),
        })?;
        let atlas = renderer.sprite_atlas();
        let mono = tile(
            atlas.as_ref(),
            AtlasKey::Svg(RenderSvgParams {
                path: "test-mono".into(),
                size: Size {
                    width: DevicePixels(8),
                    height: DevicePixels(8),
                },
            }),
            vec![255; 64],
        );
        let poly = tile(
            atlas.as_ref(),
            AtlasKey::Image(RenderImageParams {
                image_id: ImageId(1),
                frame_index: 0,
            }),
            // BGRA red, opaque.
            (0..64).flat_map(|_| [0u8, 0, 255, 255]).collect(),
        );

        let green = rgb_to_hsla(rgb(0x00ff00));
        let blue = rgb_to_hsla(rgb(0x0000ff));
        let mut scene = Scene::default();
        scene.insert_primitive(Quad {
            order: 0,
            bounds: scaled(10.0, 10.0, 30.0, 30.0),
            content_mask: full_mask(),
            background: solid_background(green),
            ..Default::default()
        });
        scene.insert_primitive(MonochromeSprite {
            order: 0,
            padding: 0,
            bounds: scaled(10.0, 60.0, 30.0, 30.0),
            content_mask: full_mask(),
            color: green.into(),
            tile: mono,
            transformation: Default::default(),
        });
        scene.insert_primitive(PolychromeSprite {
            order: 0,
            grayscale: ShaderBool::Disabled,
            opacity: 1.0,
            corner_smoothing: 0.0,
            bounds: scaled(50.0, 60.0, 30.0, 30.0),
            content_mask: full_mask(),
            corner_radii: Default::default(),
            tile: poly,
        });
        // Overlapping the image lifts this quad above it, splitting the quads into two
        // batches. The second one starts at instance 1 of the frame's quad buffer.
        scene.insert_primitive(Quad {
            order: 0,
            bounds: scaled(60.0, 70.0, 30.0, 30.0),
            content_mask: full_mask(),
            background: solid_background(blue),
            ..Default::default()
        });
        scene.finish();
        let quad_batches: Vec<_> = scene
            .render_commands()
            .iter()
            .filter_map(|command| match command {
                RenderCommand::Batch(PrimitiveBatch::Quads { range, .. }) => Some(range.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(quad_batches, vec![0..1, 1..2]);

        let image = renderer.render_to_image(&scene, WindowBackgroundAppearance::Opaque)?;
        let expect = |name: &str, x: u32, y: u32, expected: [u8; 3]| {
            let [r, g, b, _] = image.get_pixel(x, y).0;
            let close = |actual: u8, wanted: u8| actual.abs_diff(wanted) <= 8;
            assert!(
                close(r, expected[0]) && close(g, expected[1]) && close(b, expected[2]),
                "{name} at ({x},{y}) rendered ({r},{g},{b}), expected {expected:?}"
            );
        };
        expect("first quad batch", 25, 25, [0, 255, 0]);
        expect("monochrome sprite", 25, 75, [0, 255, 0]);
        expect("polychrome sprite", 55, 65, [255, 0, 0]);
        expect("second quad batch", 85, 85, [0, 0, 255]);
        expect("background", 190, 20, [255, 255, 255]);
        Ok(())
    }

    #[test]
    fn filter_targets_are_allocated_on_demand_and_reset_on_resize() -> Result<()> {
        let window = HiddenWindow::new()?;
        let devices = DirectXDevices::new()?;
        let mut renderer = DirectXRenderer::new(window.0, &devices, true)?;
        renderer.resize(Size {
            width: DevicePixels(16),
            height: DevicePixels(8),
        })?;

        let allocations = |renderer: &DirectXRenderer| {
            renderer
                .resources
                .as_ref()
                .unwrap()
                .blur
                .as_ref()
                .map(|blur| {
                    (
                        blur.groups.len(),
                        blur.scratch.is_some(),
                        blur.snapshot.is_some(),
                    )
                })
        };
        let bounds = scaled(0.0, 0.0, 16.0, 8.0);
        let mut ordinary = Scene::default();
        ordinary.insert_primitive(Quad {
            bounds,
            content_mask: full_mask(),
            background: solid_background(white()),
            ..Default::default()
        });
        ordinary.finish();
        renderer.render(&ordinary, WindowBackgroundAppearance::Opaque)?;
        assert_eq!(allocations(&renderer), None);

        let mut nested = Scene::default();
        opacity_group(&mut nested, bounds, 0.5, |scene| {
            opacity_group(scene, bounds, 0.5, |scene| {
                opacity_group(scene, bounds, 0.5, |scene| {
                    scene.insert_primitive(ordinary.quads[0]);
                });
            });
        });
        nested.finish();
        renderer.render(&nested, WindowBackgroundAppearance::Opaque)?;
        assert_eq!(allocations(&renderer), Some((3, false, false)));

        let mut filtered = Scene::default();
        opacity_group(&mut filtered, bounds, 0.5, |scene| {
            scene.insert_primitive(BackdropFilter {
                bounds,
                content_mask: ContentMask {
                    bounds,
                    ..Default::default()
                },
                filters: smallvec![ScaledFilter::Blur(ScaledPixels(2.0))],
                opacity: 1.0,
                ..Default::default()
            });
        });
        filtered.finish();
        renderer.render(&filtered, WindowBackgroundAppearance::Opaque)?;
        assert_eq!(allocations(&renderer), Some((3, true, true)));

        renderer.resize(Size {
            width: DevicePixels(20),
            height: DevicePixels(10),
        })?;
        assert_eq!(allocations(&renderer), None);

        renderer.render(&ordinary, WindowBackgroundAppearance::Opaque)?;
        assert_eq!(allocations(&renderer), None);

        Ok(())
    }
}

/// Hydra patch: whether a mask group's content mask fades an edge.
fn mask_fades(mask: &ContentMask<ScaledPixels>) -> bool {
    let fade = mask.fade_out;
    fade.left.0 > 0.0 || fade.right.0 > 0.0 || fade.top.0 > 0.0 || fade.bottom.0 > 0.0
}
