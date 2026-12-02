use std::sync::Arc;

#[cfg(feature = "offscreen-renderer")]
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};

/// How long a readback waits for the GPU before it gives up, in milliseconds.
#[cfg(feature = "offscreen-renderer")]
const READBACK_TIMEOUT_MS: u64 = 250;
#[cfg(feature = "offscreen-renderer")]
const READBACK_TIMEOUT: Duration = Duration::from_millis(READBACK_TIMEOUT_MS);

#[cfg(feature = "offscreen-renderer")]
struct PendingReadback {
    ready: mpsc::Receiver<Result<(), wgpu::BufferAsyncError>>,
    requested_at: Instant,
}

use gpui::{DevicePixels, Scene, Size};

use crate::{WgpuAtlas, WgpuContext};

use super::{WgpuRenderer, WgpuSurfaceConfig};

struct OffscreenTarget {
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    readback: wgpu::Buffer,
    padded_bytes_per_row: u32,
    size: Size<DevicePixels>,
}

impl WgpuRenderer {
    pub(super) fn new_headless(
        context: &WgpuContext,
        size: Size<DevicePixels>,
    ) -> anyhow::Result<Self> {
        let mut renderer = Self::new_internal(
            None,
            context,
            None,
            WgpuSurfaceConfig {
                size,
                transparent: false,
                preferred_present_mode: None,
            },
            None,
            None,
            Arc::new(WgpuAtlas::from_context(context)),
        )?;

        renderer.target.clear_color = wgpu::Color::BLACK;

        Ok(renderer)
    }

    fn create_offscreen_target(&self) -> OffscreenTarget {
        let width = self.target.width();
        let height = self.target.height();
        let padded_bytes_per_row = (width * 4).next_multiple_of(wgpu::COPY_BYTES_PER_ROW_ALIGNMENT);
        let texture = self
            .resources()
            .device
            .create_texture(&wgpu::TextureDescriptor {
                label: Some("gpui_offscreen_target"),
                size: wgpu::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format: self.target.format(),
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT | wgpu::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        let readback = self
            .resources()
            .device
            .create_buffer(&wgpu::BufferDescriptor {
                label: Some("gpui_offscreen_readback"),
                size: u64::from(padded_bytes_per_row) * u64::from(height),
                usage: wgpu::BufferUsages::COPY_DST | wgpu::BufferUsages::MAP_READ,
                mapped_at_creation: false,
            });
        OffscreenTarget {
            texture,
            view,
            readback,
            padded_bytes_per_row,
            size: self.viewport_size(),
        }
    }

    #[cfg(feature = "test-support")]
    fn read_offscreen_target(
        &self,
        target: &OffscreenTarget,
        submission: wgpu::SubmissionIndex,
    ) -> anyhow::Result<image::RgbaImage> {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        target
            .readback
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = sender.send(result);
            });
        self.resources()
            .device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: None,
            })
            .map_err(|error| anyhow::anyhow!("failed to poll offscreen readback: {error}"))?;
        receiver
            .recv()
            .map_err(|error| anyhow::anyhow!("offscreen readback callback dropped: {error}"))?
            .map_err(|error| anyhow::anyhow!("failed to map offscreen readback: {error}"))?;

        self.copy_offscreen_target(target)
    }

    fn copy_offscreen_target(&self, target: &OffscreenTarget) -> anyhow::Result<image::RgbaImage> {
        let width = target.size.width.0 as u32;
        let height = target.size.height.0 as u32;
        let bytes_per_row = width * 4;
        let output_len = (bytes_per_row as usize)
            .checked_mul(height as usize)
            .ok_or_else(|| anyhow::anyhow!("offscreen image size overflowed host memory"))?;
        let mut pixels = Vec::new();
        if let Err(error) = pixels.try_reserve_exact(output_len) {
            target.readback.unmap();
            anyhow::bail!("failed to allocate offscreen image pixels: {error}");
        }
        let mapped = target.readback.slice(..).get_mapped_range();
        for row in mapped.chunks_exact(target.padded_bytes_per_row as usize) {
            pixels.extend_from_slice(&row[..bytes_per_row as usize]);
        }
        drop(mapped);
        target.readback.unmap();
        if self.target.format() == wgpu::TextureFormat::Bgra8Unorm {
            for pixel in pixels.chunks_exact_mut(4) {
                pixel.swap(0, 2);
            }
        }
        image::RgbaImage::from_raw(width, height, pixels)
            .ok_or_else(|| anyhow::anyhow!("offscreen readback dimensions did not match its data"))
    }

    /// Renders through the normal scene path and reads back without presenting.
    #[cfg(feature = "test-support")]
    pub fn render_to_image(&mut self, scene: &Scene) -> anyhow::Result<image::RgbaImage> {
        let target = self.create_offscreen_target();
        let submission = self
            .render_to_view_with_readback(scene, &target.view, target.readback_copy())
            .ok_or_else(|| anyhow::anyhow!("failed to render scene into the offscreen target"))?;
        self.read_offscreen_target(&target, submission)
    }
}

impl OffscreenTarget {
    fn readback_copy(&self) -> super::frame::ReadbackCopy<'_> {
        super::frame::ReadbackCopy {
            texture: &self.texture,
            buffer: &self.readback,
            bytes_per_row: self.padded_bytes_per_row,
            width: self.size.width.0 as u32,
            height: self.size.height.0 as u32,
        }
    }
}

/// Surface-free renderer used by GPUI visual tests and benchmarks.
pub struct WgpuHeadlessRenderer {
    renderer: WgpuRenderer,
    target: Option<OffscreenTarget>,
    #[cfg(feature = "offscreen-renderer")]
    pending: Option<PendingReadback>,
}

impl WgpuHeadlessRenderer {
    /// Returns the active adapter's maximum 2D texture dimension.
    pub fn max_texture_size(&self) -> u32 {
        self.renderer.max_texture_size()
    }

    pub fn new() -> anyhow::Result<Self> {
        let context = WgpuContext::new_headless(None)?;
        let renderer = WgpuRenderer::new_headless(
            &context,
            Size {
                width: DevicePixels(1),
                height: DevicePixels(1),
            },
        )?;
        Ok(Self {
            renderer,
            target: None,
            #[cfg(feature = "offscreen-renderer")]
            pending: None,
        })
    }

    fn ensure_target(&mut self, size: Size<DevicePixels>) -> anyhow::Result<()> {
        anyhow::ensure!(
            size.width.0 > 0 && size.height.0 > 0,
            "headless render target must have positive dimensions"
        );
        if self
            .target
            .as_ref()
            .is_some_and(|target| target.size == size)
        {
            return Ok(());
        }
        self.renderer.update_drawable_size(size);
        self.target = Some(self.renderer.create_offscreen_target());
        Ok(())
    }

    /// Renders through the normal submission path and waits for that work to finish.
    #[cfg(feature = "test-support")]
    pub fn render_scene_and_wait(
        &mut self,
        scene: &Scene,
        size: Size<DevicePixels>,
    ) -> anyhow::Result<()> {
        self.ensure_target(size)?;
        let target = self.target.as_ref().expect("target was just ensured");
        let submission =
            super::frame::render_to_view(&mut self.renderer, scene, &target.view, None)
                .ok_or_else(|| anyhow::anyhow!("failed to render headless scene"))?;
        self.renderer
            .resources()
            .device
            .poll(wgpu::PollType::Wait {
                submission_index: Some(submission),
                timeout: None,
            })
            .map_err(|error| anyhow::anyhow!("failed to wait for headless render: {error}"))?;
        Ok(())
    }
}

#[cfg(feature = "offscreen-renderer")]
impl WgpuHeadlessRenderer {
    pub fn new_transparent() -> anyhow::Result<Self> {
        let mut renderer = Self::new()?;
        // (rebuilds the pipelines too: they blend for the target's alpha mode)
        renderer.renderer.update_transparency(true);
        Ok(renderer)
    }

    pub fn read_pending(&mut self) -> anyhow::Result<Option<image::RgbaImage>> {
        let Some(pending) = self.pending.as_ref() else {
            return Ok(None);
        };
        let target = self
            .target
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing readback target"))?;
        if let Err(error) = self.renderer.resources().device.poll(wgpu::PollType::Poll) {
            target.readback.unmap();
            self.pending = None;
            return Err(error.into());
        }
        match pending.ready.try_recv() {
            Ok(Ok(())) => {
                self.pending = None;
                self.renderer.copy_offscreen_target(target).map(Some)
            }
            Err(mpsc::TryRecvError::Empty) if pending.requested_at.elapsed() < READBACK_TIMEOUT => {
                Ok(None)
            }
            result => {
                target.readback.unmap();
                self.pending = None;
                anyhow::bail!("offscreen readback did not complete: {result:?}");
            }
        }
    }
}

#[cfg(feature = "offscreen-renderer")]
impl gpui::OffscreenRenderer for WgpuHeadlessRenderer {
    fn draw(&mut self, scene: &Scene, size: Size<DevicePixels>) -> anyhow::Result<()> {
        anyhow::ensure!(
            self.pending.is_none(),
            "offscreen readback is still pending"
        );
        self.ensure_target(size)?;
        let target = self
            .target
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing readback target"))?;
        self.renderer
            .render_to_view_with_readback(scene, &target.view, target.readback_copy())
            .ok_or_else(|| anyhow::anyhow!("failed to render offscreen scene"))?;
        let (sender, ready) = mpsc::sync_channel(1);
        target
            .readback
            .slice(..)
            .map_async(wgpu::MapMode::Read, move |result| {
                let _ = sender.send(result);
            });
        self.pending = Some(PendingReadback {
            ready,
            requested_at: Instant::now(),
        });
        Ok(())
    }

    fn sprite_atlas(&self) -> Arc<dyn gpui::PlatformAtlas> {
        self.renderer.sprite_atlas().clone()
    }
}

#[cfg(feature = "test-support")]
impl gpui::PlatformHeadlessRenderer for WgpuHeadlessRenderer {
    fn render_scene_to_image(
        &mut self,
        scene: &Scene,
        size: Size<DevicePixels>,
    ) -> anyhow::Result<image::RgbaImage> {
        self.ensure_target(size)?;
        let target = self.target.as_ref().expect("target was just ensured");
        let submission = self
            .renderer
            .render_to_view_with_readback(scene, &target.view, target.readback_copy())
            .ok_or_else(|| anyhow::anyhow!("failed to render headless scene"))?;
        self.renderer.read_offscreen_target(target, submission)
    }

    fn render_scene(&mut self, scene: &Scene, size: Size<DevicePixels>) -> anyhow::Result<()> {
        self.ensure_target(size)?;
        let target = self.target.as_ref().expect("target was just ensured");
        anyhow::ensure!(
            self.renderer.render_to_view(scene, &target.view),
            "failed to render headless scene"
        );
        Ok(())
    }

    fn sprite_atlas(&self) -> Arc<dyn gpui::PlatformAtlas> {
        self.renderer.sprite_atlas().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::WgpuHeadlessRenderer;
    use gpui::{
        AtlasKey, Bounds, ContentMask, Corners, DevicePixels, ImageId, PlatformAtlas,
        PolychromeSprite, RenderImageParams, ScaledPixels, Scene, ShaderBool, Size,
    };
    use std::borrow::Cow;

    #[test]
    fn skips_sprites_with_released_atlas_textures() -> anyhow::Result<()> {
        let mut renderer = WgpuHeadlessRenderer::new()?;
        let atlas = renderer.renderer.sprite_atlas().clone();
        let key = AtlasKey::Image(RenderImageParams {
            image_id: ImageId(1),
            frame_index: 0,
        });
        let tile_size = Size {
            width: DevicePixels(1),
            height: DevicePixels(1),
        };
        let mut build = || Ok(Some((tile_size, Cow::Owned(vec![255, 255, 255, 255]))));
        let tile = atlas
            .get_or_insert_with(key.clone(), &mut build)?
            .expect("test image should be inserted");
        assert!(atlas.get_texture_info(tile.texture_id).is_some());
        atlas.remove(&key);
        assert!(atlas.get_texture_info(tile.texture_id).is_none());

        let bounds = Bounds {
            origin: gpui::Point {
                x: ScaledPixels(0.0),
                y: ScaledPixels(0.0),
            },
            size: Size {
                width: ScaledPixels(8.0),
                height: ScaledPixels(8.0),
            },
        };
        let mut scene = Scene::default();
        scene.insert_primitive(PolychromeSprite {
            order: 0,
            grayscale: ShaderBool::default(),
            opacity: 1.0,
            corner_smoothing: 0.0,
            bounds,
            content_mask: ContentMask {
                bounds,
                ..ContentMask::default()
            },
            corner_radii: Corners::default(),
            tile,
        });
        scene.finish();

        let image = renderer.renderer.render_to_image(&scene)?;

        assert!(image.pixels().all(|pixel| pixel.0 == [0, 0, 0, 255]));
        Ok(())
    }
}
