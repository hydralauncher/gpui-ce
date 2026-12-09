use crate::{DevicePixels, Size};
use std::any::Any;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

/// A rectangle of a [`WindowsBitmapSlot`], in its pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BitmapRect {
    /// Left edge.
    pub x: u32,
    /// Top edge.
    pub y: u32,
    /// Width.
    pub width: u32,
    /// Height.
    pub height: u32,
}

impl BitmapRect {
    /// The smallest rectangle holding both.
    pub fn union(self, other: BitmapRect) -> BitmapRect {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        let right = (self.x + self.width).max(other.x + other.width);
        let bottom = (self.y + self.height).max(other.y + other.height);
        BitmapRect {
            x,
            y,
            width: right - x,
            height: bottom - y,
        }
    }

    fn clamp(self, width: u32, height: u32) -> Option<BitmapRect> {
        let x = self.x.min(width);
        let y = self.y.min(height);
        let right = (self.x.saturating_add(self.width)).min(width);
        let bottom = (self.y.saturating_add(self.height)).min(height);
        (right > x && bottom > y).then_some(BitmapRect {
            x,
            y,
            width: right - x,
            height: bottom - y,
        })
    }
}

fn union(a: Option<BitmapRect>, b: BitmapRect) -> Option<BitmapRect> {
    Some(match a {
        Some(a) => a.union(b),
        None => b,
    })
}

/// Hydra patch: where a [`WindowsBitmapSlot`]'s picture is when the GPU made it.
///
/// A texture another device made with `D3D11_RESOURCE_MISC_SHARED_NTHANDLE` and
/// `D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX` (like [`crate::WindowsVideoFrame`]'s): the
/// renderer opens `handle` on its own device and copies the changed rectangles into the
/// texture it draws, holding the keyed mutex (key 0) around the copy; the producer holds
/// the same key around its writes. No pixels pass through the CPU.
#[derive(Clone)]
pub struct SharedBitmap {
    /// The texture's NT handle.
    pub handle: isize,
    /// Names the texture for the renderer's cache: unique for its lifetime, never reused.
    pub id: u64,
    /// Its `DXGI_FORMAT`: `B8G8R8A8_UNORM` (87) or `R8G8B8A8_UNORM` (28).
    pub format: u32,
    /// Keeps the texture and its handle open while the slot shows it.
    pub keepalive: Arc<dyn Any + Send + Sync>,
}

/// What a [`WindowsBitmapSlot`] holds.
#[derive(Default)]
pub struct BitmapState {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// BGRA, premultiplied, `width * 4` bytes a row.
    pub pixels: Vec<u8>,
    /// Bumped on every update.
    pub generation: u64,
    /// Changed since the renderer last uploaded (`None`: nothing).
    pub upload: Option<BitmapRect>,
    /// Changed since the damage tracker last looked (`None`: nothing).
    pub damage: Option<BitmapRect>,
    /// The size changed since the renderer last uploaded: it makes a new texture.
    pub resized: bool,
    /// The picture is in this texture, not in `pixels` (empty then).
    pub shared: Option<SharedBitmap>,
    /// Every pixel is opaque: drawn upright, unfaded and square, the picture hides what is
    /// under it, which a redraw then leaves out (see [`WindowsBitmapSlot::set_opaque`]).
    pub opaque: bool,
}

struct Shared {
    id: u64,
    state: Mutex<BitmapState>,
}

/// Hydra patch: a BGRA picture another thread paints into, such as an offscreen web page.
///
/// The producer calls [`WindowsBitmapSlot::update`] with each new frame and the rectangles
/// that changed, then [`crate::Window::request_present`]. The renderer keeps a texture per
/// slot and uploads only the changed rectangles; the damage tracker redraws only the window
/// pixels under them. Paint it with [`crate::Window::paint_surface`].
#[derive(Clone)]
pub struct WindowsBitmapSlot(Arc<Shared>);

impl Default for WindowsBitmapSlot {
    fn default() -> Self {
        Self::new()
    }
}

impl WindowsBitmapSlot {
    /// An empty slot (nothing is drawn until the first update).
    pub fn new() -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Self(Arc::new(Shared {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            state: Mutex::new(BitmapState::default()),
        }))
    }

    /// The slot's cache key, unique for the process.
    pub fn id(&self) -> u64 {
        self.0.id
    }

    /// Hydra patch: the producer promises every pixel is opaque (a web page with an opaque
    /// background): the renderer skips what the picture hides.
    pub fn set_opaque(&self, opaque: bool) {
        self.lock().opaque = opaque;
    }

    /// Whether the slot has a picture that hides what is under it.
    pub fn hides_below(&self) -> bool {
        let state = self.lock();
        state.opaque
            && state.width > 0
            && state.height > 0
            && (state.shared.is_some() || !state.pixels.is_empty())
    }

    /// Copies `dirty` (all of it when empty) from `buffer`, a `width` x `height` BGRA frame
    /// with `width * 4` bytes a row.
    pub fn update(&self, buffer: &[u8], width: u32, height: u32, dirty: &[BitmapRect]) {
        let row = width as usize * 4;
        if width == 0 || height == 0 || buffer.len() < row * height as usize {
            return;
        }
        let mut state = self.lock();
        let full = BitmapRect {
            x: 0,
            y: 0,
            width,
            height,
        };
        // back from a shared texture: all of it again, from the CPU
        let resized = state.width != width || state.height != height || state.shared.is_some();
        let rects: smallvec::SmallVec<[BitmapRect; 4]> = if resized || dirty.is_empty() {
            smallvec::smallvec![full]
        } else {
            dirty
                .iter()
                .filter_map(|r| r.clamp(width, height))
                .collect()
        };
        if resized {
            state.width = width;
            state.height = height;
            state.pixels = vec![0; row * height as usize];
            state.resized = true;
            state.shared = None;
        }
        for rect in &rects {
            let start = rect.x as usize * 4;
            let len = rect.width as usize * 4;
            for y in rect.y..rect.y + rect.height {
                let offset = y as usize * row + start;
                state.pixels[offset..offset + len].copy_from_slice(&buffer[offset..offset + len]);
            }
            state.upload = union(state.upload, *rect);
            state.damage = union(state.damage, *rect);
        }
        state.generation = state.generation.wrapping_add(1);
    }

    /// Copies `buffer`, a `width` x `height` BGRA picture with `width * 4` bytes a row,
    /// over the slot with its top-left corner at (`x`, `y`), such as a web page's open
    /// dropdown over the page. What falls outside the slot is dropped.
    pub fn blit(&self, buffer: &[u8], width: u32, height: u32, x: i32, y: i32) {
        let src_row = width as usize * 4;
        if width == 0 || height == 0 || buffer.len() < src_row * height as usize {
            return;
        }
        let mut state = self.lock();
        // a shared texture's producer draws its popups itself
        if state.shared.is_some() || state.pixels.is_empty() {
            return;
        }
        let (slot_width, slot_height) = (state.width as i64, state.height as i64);
        let left = (x as i64).max(0);
        let top = (y as i64).max(0);
        let right = (x as i64 + width as i64).min(slot_width);
        let bottom = (y as i64 + height as i64).min(slot_height);
        if right <= left || bottom <= top {
            return;
        }
        let row = state.width as usize * 4;
        let len = (right - left) as usize * 4;
        let src_x = (left - x as i64) as usize * 4;
        for slot_y in top..bottom {
            let src_y = (slot_y - y as i64) as usize;
            let from = src_y * src_row + src_x;
            let to = slot_y as usize * row + left as usize * 4;
            state.pixels[to..to + len].copy_from_slice(&buffer[from..from + len]);
        }
        let rect = BitmapRect {
            x: left as u32,
            y: top as u32,
            width: (right - left) as u32,
            height: (bottom - top) as u32,
        };
        state.upload = union(state.upload, rect);
        state.damage = union(state.damage, rect);
        state.generation = state.generation.wrapping_add(1);
    }

    /// Hydra patch: the picture is now `texture`, `width` x `height`, where `dirty` changed
    /// since its last update (all of it when `None`, or when the texture or its size is
    /// new). See [`SharedBitmap`].
    pub fn update_shared(
        &self,
        texture: SharedBitmap,
        width: u32,
        height: u32,
        dirty: Option<BitmapRect>,
    ) {
        if width == 0 || height == 0 {
            return;
        }
        let mut state = self.lock();
        let full = BitmapRect {
            x: 0,
            y: 0,
            width,
            height,
        };
        let fresh = state.width != width
            || state.height != height
            || state.shared.as_ref().is_none_or(|s| s.id != texture.id);
        let rect = if fresh {
            Some(full)
        } else {
            dirty.map_or(Some(full), |r| r.clamp(width, height))
        };
        if fresh {
            state.width = width;
            state.height = height;
            state.pixels = Vec::new();
            state.resized = true;
        }
        state.shared = Some(texture);
        if let Some(rect) = rect {
            state.upload = union(state.upload, rect);
            state.damage = union(state.damage, rect);
        }
        state.generation = state.generation.wrapping_add(1);
    }

    /// The picture's size in device pixels.
    pub fn size(&self) -> Size<DevicePixels> {
        let state = self.lock();
        crate::size(
            DevicePixels(state.width as i32),
            DevicePixels(state.height as i32),
        )
    }

    /// The renderer's view of the slot, locked.
    pub fn lock(&self) -> MutexGuard<'_, BitmapState> {
        self.0.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The damage tracker: what changed since it last asked (and the picture's size).
    pub fn take_damage(&self) -> (u64, Option<BitmapRect>, u32, u32) {
        let mut state = self.lock();
        (
            state.generation,
            state.damage.take(),
            state.width,
            state.height,
        )
    }
}

impl std::fmt::Debug for WindowsBitmapSlot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WindowsBitmapSlot")
            .field("id", &self.0.id)
            .finish_non_exhaustive()
    }
}
