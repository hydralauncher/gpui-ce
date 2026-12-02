use std::{cell::RefCell, rc::Rc, sync::Arc};

use anyhow::{Context, Result};
use gpui::{DevicePixels, OffscreenRenderer, PlatformAtlas, Scene, Size};
use windows::Win32::{
    Foundation::LUID,
    Graphics::{
        Direct3D11::{
            D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC,
            D3D11_USAGE_STAGING, ID3D11Texture2D,
        },
        Dxgi::Common::DXGI_SAMPLE_DESC,
    },
};
use windows::core::Interface;

use crate::{DirectXDevices, DirectXRenderer};

/// One mapped readback of the offscreen target: BGRA, premultiplied alpha, `row_pitch` bytes
/// per row.
pub struct ReadbackView<'a> {
    /// The width in pixels.
    pub width: u32,
    /// The height in pixels.
    pub height: u32,
    /// The distance between two rows, in bytes.
    pub row_pitch: usize,
    /// The mapped bytes, `row_pitch * height` of them.
    pub pixels: &'a [u8],
}

struct Staging {
    texture: ID3D11Texture2D,
    width: u32,
    height: u32,
}

struct Inner {
    renderer: DirectXRenderer,
    adapter_luid: u64,
    size: (u32, u32),
    staging: Option<Staging>,
    pending: bool,
}

/// Draws GPUI scenes into a Direct3D 11 texture on a chosen adapter, with no window and no
/// swap chain. Cloning shares the renderer: give one clone to
/// [`gpui::App::open_offscreen_window`] and keep another to read the frames.
#[derive(Clone)]
pub struct DirectXOffscreenRenderer {
    inner: Rc<RefCell<Inner>>,
}

impl DirectXOffscreenRenderer {
    /// Creates a renderer on the adapter with `adapter_luid` (`HighPart << 32 | LowPart`), or on
    /// the default adapter when it is `None`.
    pub fn new(adapter_luid: Option<u64>) -> Result<Self> {
        let devices = match adapter_luid {
            Some(luid) => DirectXDevices::on_adapter(LUID {
                LowPart: luid as u32,
                HighPart: (luid >> 32) as i32,
            })?,
            None => DirectXDevices::new()?,
        };
        let luid = unsafe { devices.adapter.GetDesc1() }
            .map(|desc| {
                (u64::from(desc.AdapterLuid.HighPart as u32) << 32)
                    | u64::from(desc.AdapterLuid.LowPart)
            })
            .context("Reading the adapter description")?;
        let renderer = DirectXRenderer::new_offscreen(&devices)?;
        Ok(Self {
            inner: Rc::new(RefCell::new(Inner {
                renderer,
                adapter_luid: luid,
                size: (1, 1),
                staging: None,
                pending: false,
            })),
        })
    }

    /// The adapter the renderer draws on, as `HighPart << 32 | LowPart`.
    pub fn adapter_luid(&self) -> u64 {
        self.inner.borrow().adapter_luid
    }

    /// Copies the frame just drawn into a staging texture; [`Self::read_pending`] maps it later,
    /// so the caller never waits for the GPU in the same call.
    pub fn queue_readback(&self) -> Result<()> {
        let mut inner = self.inner.borrow_mut();
        let target = inner
            .renderer
            .offscreen_target()
            .context("The offscreen target is missing")?;
        let (device, context) = inner
            .renderer
            .offscreen_device()
            .context("The offscreen device is missing")?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { target.GetDesc(&mut desc) };
        let reusable = inner
            .staging
            .as_ref()
            .is_some_and(|staging| staging.width == desc.Width && staging.height == desc.Height);
        if !reusable {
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
                ..desc
            };
            let mut texture = None;
            unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut texture))? };
            inner.staging = Some(Staging {
                texture: texture.context("CreateTexture2D returned no texture")?,
                width: desc.Width,
                height: desc.Height,
            });
        }
        let staging = inner
            .staging
            .as_ref()
            .context("The staging texture is missing")?;
        unsafe { context.CopyResource(&staging.texture, &target) };
        inner.pending = true;
        Ok(())
    }

    /// Maps the frame queued by [`Self::queue_readback`] and hands it to `read`. Returns false
    /// when nothing is queued.
    pub fn read_pending(&self, read: impl FnOnce(ReadbackView<'_>)) -> Result<bool> {
        let mut inner = self.inner.borrow_mut();
        if !inner.pending {
            return Ok(false);
        }
        let (_, context) = inner
            .renderer
            .offscreen_device()
            .context("The offscreen device is missing")?;
        let staging = inner
            .staging
            .as_ref()
            .context("The staging texture is missing")?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { context.Map(&staging.texture, 0, D3D11_MAP_READ, 0, Some(&mut mapped))? };
        let row_pitch = mapped.RowPitch as usize;
        let (width, height) = (staging.width, staging.height);
        let pixels = unsafe {
            std::slice::from_raw_parts(mapped.pData.cast::<u8>(), row_pitch * height as usize)
        };
        read(ReadbackView {
            width,
            height,
            row_pitch,
            pixels,
        });
        unsafe { context.Unmap(&staging.texture, 0) };
        inner.pending = false;
        Ok(true)
    }

    /// The `ID3D11Texture2D*` of the frame just drawn, valid while the renderer lives.
    pub fn target_raw(&self) -> Option<*mut std::ffi::c_void> {
        self.inner
            .borrow()
            .renderer
            .offscreen_target()
            .map(|target| target.as_raw())
    }

    /// The `ID3D11Device*` and `ID3D11DeviceContext*` the renderer draws with.
    pub fn device_raw(&self) -> Option<(*mut std::ffi::c_void, *mut std::ffi::c_void)> {
        self.inner
            .borrow()
            .renderer
            .offscreen_device()
            .map(|(device, context)| (device.as_raw(), context.as_raw()))
    }
}

impl OffscreenRenderer for DirectXOffscreenRenderer {
    fn draw(&mut self, scene: &Scene, size: Size<DevicePixels>) -> Result<()> {
        let mut inner = self.inner.borrow_mut();
        let wanted = (size.width.0.max(1) as u32, size.height.0.max(1) as u32);
        if inner.size != wanted {
            inner.renderer.resize(size)?;
            inner.size = wanted;
        }
        inner.renderer.draw_offscreen(scene)
    }

    fn sprite_atlas(&self) -> Arc<dyn PlatformAtlas> {
        self.inner.borrow().renderer.sprite_atlas()
    }
}
