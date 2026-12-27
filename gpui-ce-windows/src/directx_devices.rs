use anyhow::{Context, Result};
use gpui_util::ResultExt;
use itertools::Itertools;
use windows::Win32::{
    Foundation::HMODULE,
    Graphics::{
        Direct3D::{
            D3D_DRIVER_TYPE_UNKNOWN, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL,
            D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
        },
        Direct3D11::{
            D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_DEBUG, D3D11_CREATE_DEVICE_FLAG,
            D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS, D3D11_SDK_VERSION,
            D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
        },
        Dxgi::{
            CreateDXGIFactory2, DXGI_ADAPTER_DESC1, DXGI_ADAPTER_FLAG_SOFTWARE,
            DXGI_CREATE_FACTORY_DEBUG, DXGI_CREATE_FACTORY_FLAGS, DXGI_ERROR_NOT_FOUND,
            IDXGIAdapter1, IDXGIDevice, IDXGIFactory6,
        },
    },
};
use windows::core::Interface;

use std::sync::atomic::{AtomicU8, Ordering};

use parking_lot::Mutex;

use crate::legacy_amd::is_legacy_amd;

pub(crate) fn try_to_recover_from_device_lost<T>(mut f: impl FnMut() -> Result<T>) -> Result<T> {
    (0..5)
        .map(|i| {
            if i > 0 {
                // Add a small delay before retrying
                std::thread::sleep(std::time::Duration::from_millis(100 + i * 10));
            }
            f()
        })
        .find_or_last(Result::is_ok)
        .unwrap()
        .context("DirectXRenderer failed to recover from lost device after multiple attempts")
}

#[derive(Clone)]
pub(crate) struct DirectXDevices {
    pub(crate) adapter: IDXGIAdapter1,
    pub(crate) dxgi_factory: IDXGIFactory6,
    pub(crate) device: ID3D11Device,
    pub(crate) device_context: ID3D11DeviceContext,
}

impl DirectXDevices {
    pub(crate) fn new() -> Result<Self> {
        let debug_layer_available = check_debug_layer_available();
        let dxgi_factory =
            get_dxgi_factory(debug_layer_available).context("Creating DXGI factory")?;
        let (adapter, device, device_context, feature_level, dxgi_factory) =
            get_adapter(&dxgi_factory, debug_layer_available).context("Getting DXGI adapter")?;
        if is_software_adapter(&adapter) {
            let reason = if force_warp() {
                "GPUI_FORCE_WARP".to_string()
            } else if rendering_mode() == RenderingMode::Software {
                "software rendering was chosen".to_string()
            } else if let Some(gpu) = skipped_legacy_gpu() {
                format!("{gpu} is on AMD's legacy driver")
            } else {
                "no Direct3D 11 GPU".to_string()
            };
            log::warn!("Rendering on WARP (software): {reason}");
        }
        match feature_level {
            D3D_FEATURE_LEVEL_11_1 => {
                log::info!("Created device with Direct3D 11.1 feature level.")
            }
            D3D_FEATURE_LEVEL_11_0 => {
                log::info!("Created device with Direct3D 11.0 feature level.")
            }
            _ => unreachable!(),
        }
        if std::env::var_os("GPUI_STARTUP_STATS").is_some_and(|v| v != "0") {
            eprintln!(
                "startup: Direct3D device ready at {:.0} ms",
                crate::directx_renderer::ms_since_process_start()
            );
        }

        Ok(Self {
            adapter,
            dxgi_factory,
            device,
            device_context,
        })
    }
}

impl DirectXDevices {
    pub(crate) fn on_adapter(luid: windows::Win32::Foundation::LUID) -> Result<Self> {
        let debug_layer_available = check_debug_layer_available();
        let dxgi_factory =
            get_dxgi_factory(debug_layer_available).context("Creating DXGI factory")?;
        let adapter: IDXGIAdapter1 = unsafe { dxgi_factory.EnumAdapterByLuid(luid) }
            .context("Finding the DXGI adapter")?;
        let mut context: Option<ID3D11DeviceContext> = None;
        let device = get_device(&adapter, Some(&mut context), None, debug_layer_available)
            .context("Creating the Direct3D 11 device")?;
        let device_context = context.context("D3D11CreateDevice returned no device context")?;
        Ok(Self {
            adapter,
            dxgi_factory,
            device,
            device_context,
        })
    }
}

#[inline]
fn check_debug_layer_available() -> bool {
    #[cfg(debug_assertions)]
    {
        use windows::Win32::Graphics::Dxgi::{DXGIGetDebugInterface1, IDXGIInfoQueue};

        unsafe { DXGIGetDebugInterface1::<IDXGIInfoQueue>(0) }
            .log_err()
            .is_some()
    }
    #[cfg(not(debug_assertions))]
    {
        false
    }
}

#[inline]
fn get_dxgi_factory(debug_layer_available: bool) -> Result<IDXGIFactory6> {
    let factory_flag = if debug_layer_available {
        DXGI_CREATE_FACTORY_DEBUG
    } else {
        #[cfg(debug_assertions)]
        log::warn!(
            "Failed to get DXGI debug interface. DirectX debugging features will be disabled."
        );
        DXGI_CREATE_FACTORY_FLAGS::default()
    };
    unsafe { Ok(CreateDXGIFactory2(factory_flag)?) }
}

/// Hydra patch: whether `adapter` is WARP ("Microsoft Basic Render Driver"), Direct3D 11 on the
/// CPU. It is what's left on a PC whose GPU has no Direct3D 11 driver (an i3-2100's HD 2000 tops
/// out at 10.1); the renderer draws less there (no backdrop blurs or shadows, 20 frames a second).
pub(crate) fn is_software_adapter(adapter: &IDXGIAdapter1) -> bool {
    unsafe { adapter.GetDesc1() }.is_ok_and(|desc| is_software_desc(&desc))
}

/// WARP as DXGI lists it on a PC (or VM) with no Direct3D 11 GPU doesn't carry
/// `DXGI_ADAPTER_FLAG_SOFTWARE`, only Microsoft's vendor id and the Basic Render Driver's device
/// id; the flag is set on the adapter of a device created with `D3D_DRIVER_TYPE_WARP`.
pub(crate) fn is_software_desc(desc: &DXGI_ADAPTER_DESC1) -> bool {
    const MICROSOFT: u32 = 0x1414;
    const BASIC_RENDER_DRIVER: u32 = 0x8c;
    desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0
        || (desc.VendorId == MICROSOFT && desc.DeviceId == BASIC_RENDER_DRIVER)
}

/// Hydra patch: `GPUI_FORCE_WARP=1` renders on WARP even with a GPU, to reproduce a PC without
/// a Direct3D 11 GPU.
fn force_warp() -> bool {
    std::env::var_os("GPUI_FORCE_WARP").is_some_and(|value| !value.is_empty() && value != "0")
}

/// Hydra patch: which adapter windows draw with. Set it before the platform starts (the devices
/// are created then, and again after a device loss).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RenderingMode {
    /// The first adapter that takes Direct3D 11, unless it is an AMD GPU on AMD's legacy driver
    /// (`legacy_amd`), which draws GPUI wrong: then WARP, Direct3D 11 on the CPU.
    #[default]
    Auto,
    /// The first adapter that takes Direct3D 11, a legacy AMD GPU too.
    Hardware,
    /// WARP, as with `GPUI_FORCE_WARP=1` (which wins over any mode).
    Software,
}

static RENDERING_MODE: AtomicU8 = AtomicU8::new(0);
/// The legacy AMD GPU `RenderingMode::Auto` passed over, by name.
static SKIPPED_LEGACY_GPU: Mutex<Option<String>> = Mutex::new(None);

/// Hydra patch: chooses how the devices created from now on pick their adapter.
pub fn set_rendering_mode(mode: RenderingMode) {
    let value = match mode {
        RenderingMode::Auto => 0,
        RenderingMode::Hardware => 1,
        RenderingMode::Software => 2,
    };
    RENDERING_MODE.store(value, Ordering::Relaxed);
}

fn rendering_mode() -> RenderingMode {
    match RENDERING_MODE.load(Ordering::Relaxed) {
        1 => RenderingMode::Hardware,
        2 => RenderingMode::Software,
        _ => RenderingMode::Auto,
    }
}

/// Hydra patch (testing): `GPUI_SIMULATE_LEGACY_AMD=1` treats every GPU as one on AMD's legacy
/// driver, to walk `RenderingMode::Auto`'s fallback without one.
fn simulate_legacy_amd() -> bool {
    std::env::var_os("GPUI_SIMULATE_LEGACY_AMD")
        .is_some_and(|value| !value.is_empty() && value != "0")
}

/// Hydra patch: the name of the GPU the devices passed over for WARP because it is on AMD's
/// legacy driver (`RenderingMode::Auto`), if they did.
pub fn skipped_legacy_gpu() -> Option<String> {
    SKIPPED_LEGACY_GPU.lock().clone()
}

#[inline]
fn get_adapter(
    dxgi_factory: &IDXGIFactory6,
    debug_layer_available: bool,
) -> Result<(
    IDXGIAdapter1,
    ID3D11Device,
    ID3D11DeviceContext,
    D3D_FEATURE_LEVEL,
    IDXGIFactory6,
)> {
    let mode = rendering_mode();
    let mut software_only = force_warp() || mode == RenderingMode::Software;
    *SKIPPED_LEGACY_GPU.lock() = None;
    for adapter_index in 0.. {
        let adapter: IDXGIAdapter1 = match unsafe { dxgi_factory.EnumAdapters(adapter_index) } {
            Ok(adapter) => adapter.cast()?,
            Err(error) if error.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(error) => return Err(error.into()),
        };
        if software_only && !is_software_adapter(&adapter) {
            continue;
        }
        if let Ok(desc) = unsafe { adapter.GetDesc1() } {
            let gpu_name = String::from_utf16_lossy(&desc.Description)
                .trim_matches(char::from(0))
                .to_string();
            // Hydra patch: a legacy AMD GPU is passed over for WARP (the adapters after it are
            // too: WARP is what fixed it, hydralauncher/hydra#3273).
            if mode == RenderingMode::Auto
                && (is_legacy_amd(desc.VendorId, desc.DeviceId)
                    || (simulate_legacy_amd() && !is_software_desc(&desc)))
            {
                log::warn!(
                    "Not using GPU: {gpu_name} ({:#06x}) is on AMD's legacy driver",
                    desc.DeviceId
                );
                *SKIPPED_LEGACY_GPU.lock() = Some(gpu_name);
                software_only = true;
                continue;
            }
            log::info!("Using GPU: {}", gpu_name);
        }
        // Check to see whether the adapter supports Direct3D 11 and create
        // the device if it does.
        let mut context: Option<ID3D11DeviceContext> = None;
        let mut feature_level = D3D_FEATURE_LEVEL::default();
        if let Some(device) = get_device(
            &adapter,
            Some(&mut context),
            Some(&mut feature_level),
            debug_layer_available,
        )
        .log_err()
        {
            let context = context.context("D3D11CreateDevice returned no device context")?;
            return Ok((
                adapter,
                device,
                context,
                feature_level,
                dxgi_factory.clone(),
            ));
        }
    }

    // Hydra patch: no listed adapter took Direct3D 11 (or WARP isn't listed): ask for WARP by
    // driver type. Its swap chains come from the factory that owns its adapter.
    warp_device(debug_layer_available).context("No compatible Direct3D 11 adapter found")
}

/// Hydra patch: a WARP device created by driver type, with its adapter and that adapter's
/// factory.
fn warp_device(
    debug_layer_available: bool,
) -> Result<(
    IDXGIAdapter1,
    ID3D11Device,
    ID3D11DeviceContext,
    D3D_FEATURE_LEVEL,
    IDXGIFactory6,
)> {
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    let mut feature_level = D3D_FEATURE_LEVEL::default();
    let flags = if debug_layer_available {
        D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_DEBUG
    } else {
        D3D11_CREATE_DEVICE_BGRA_SUPPORT
    } | extra_device_flags(true);
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_WARP,
            HMODULE::default(),
            flags,
            Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            Some(&mut feature_level),
            Some(&mut context),
        )?;
    }
    let device = device.context("D3D11CreateDevice (WARP) returned no device")?;
    let context = context.context("D3D11CreateDevice (WARP) returned no device context")?;
    let adapter: IDXGIAdapter1 = unsafe { device.cast::<IDXGIDevice>()?.GetAdapter()? }.cast()?;
    let factory: IDXGIFactory6 = unsafe { adapter.GetParent()? };
    Ok((adapter, device, context, feature_level, factory))
}

/// Hydra patch: `GPUI_D3D_FLAGS` (a number, `0x` for hex) replaces the extra device flags.
fn extra_device_flags(is_software: bool) -> D3D11_CREATE_DEVICE_FLAG {
    let value = std::env::var("GPUI_D3D_FLAGS").ok().and_then(|v| {
        let v = v.trim();
        match v.strip_prefix("0x") {
            Some(hex) => u32::from_str_radix(hex, 16).ok(),
            None => v.parse().ok(),
        }
    });
    match value {
        Some(value) => D3D11_CREATE_DEVICE_FLAG(value as _),
        None if is_software => D3D11_CREATE_DEVICE_FLAG(0),
        None => D3D11_CREATE_DEVICE_PREVENT_INTERNAL_THREADING_OPTIMIZATIONS,
    }
}

fn multithread(device: &ID3D11Device) -> Option<ID3D11Multithread> {
    unsafe { device.GetImmediateContext() }.ok()?.cast().ok()
}

pub(crate) fn is_multithread_protected(device: &ID3D11Device) -> bool {
    multithread(device)
        .is_some_and(|multithread| unsafe { multithread.GetMultithreadProtected() }.as_bool())
}

#[inline]
fn get_device(
    adapter: &IDXGIAdapter1,
    context: Option<*mut Option<ID3D11DeviceContext>>,
    feature_level: Option<*mut D3D_FEATURE_LEVEL>,
    debug_layer_available: bool,
) -> Result<ID3D11Device> {
    let mut device: Option<ID3D11Device> = None;
    let device_flags = if debug_layer_available {
        D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_DEBUG
    } else {
        D3D11_CREATE_DEVICE_BGRA_SUPPORT
    } | extra_device_flags(is_software_adapter(adapter));
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            device_flags,
            // The generated shader corpus is Shader Model 5.0. Restrict device creation to
            // feature levels that can execute it instead of accepting FL10.1 and failing later
            // while constructing the renderer's first pipeline.
            Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            feature_level,
            context,
        )?;
    }
    let device = device.context("D3D11CreateDevice returned no device")?;
    if !is_software_adapter(adapter)
        && let Some(multithread) = multithread(&device)
    {
        unsafe {
            let _ = multithread.SetMultithreadProtected(true);
        }
    }
    // FL11.0/11.1 guarantees the compute/raw-buffer capabilities required by the SM5 DXBC
    // artifacts, so no legacy D3D10.x optional-feature probe is needed here.
    Ok(device)
}
