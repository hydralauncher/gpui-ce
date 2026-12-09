//! Hydra patch: damage tracking. The renderer draws into a texture that keeps the last frame
//! (`DirectXResources::canvas`), so a frame only has to redraw the window pixels that changed
//! since then, and DWM only has to compose those (`Present1` dirty rectangles).
//!
//! The window is cut into [`TILE`]-pixel tiles. Every frame each tile gets a hash of the
//! primitives that can paint in it, in draw order (draw-order numbers themselves are left out,
//! so inserting one element doesn't change everything painted after it). The tiles whose hash
//! differs from the last frame's are the damage, gathered into at most [`MAX_RECTS`]
//! rectangles.
//!
//! A scroll moves a whole region's content by the same number of pixels. When most of what
//! moved, moved by one whole-pixel distance inside one unmoved clip (the scroller), that region
//! is shifted in the canvas instead of drawn again ([`Shift`]), and only what didn't simply move
//! is drawn: the strip scrolled into view, anything fixed over the region (scrollbars, shadows,
//! a panel's rounded corners) where it is and where its old pixels moved to, and anything that
//! changed besides moving.
//!
//! A group drawn offscreen (content filter, opacity, mask or transform group) is hashed as one
//! unit over the box it composites into, since its children may paint elsewhere (a transform
//! group's children paint untransformed). A backdrop filter reads what is under it within its
//! blur's reach, so damage touching that reach takes in the whole reach, which is then drawn
//! again in order. Surfaces (video) are damaged every frame: their pixels change without the
//! scene changing, except bitmaps (`WindowsBitmapSlot`), which say which pixels changed.

use std::ops::Range;

use collections::FxHashMap;
use gpui::{
    Bounds, ContentMask, FilterBoundary, FilterRenderTarget, PrimitiveBatch, RenderCommand,
    ScaledFilter, ScaledPixels, Scene, TransformationMatrix,
};
use gpui_render::blur::GAUSSIAN_CUTOFF_STANDARD_DEVIATIONS;
use smallvec::SmallVec;
use windows::Win32::Foundation::RECT;

/// Tile edge, in device pixels.
const TILE: i32 = 64;
/// Pixels added around every primitive's box for antialiased edges.
const EDGE_SLACK: f32 = 2.0;
/// Window pixels a blur pass may read past its kernel's reach (the scissored passes read ahead
/// of each other and round half-resolution coordinates; see `dx_blur_and_composite`).
const BLUR_READ_SLACK: f32 = 12.0;
/// The most rectangles a frame redraws (each one runs the scene's draw calls again).
pub(crate) const MAX_RECTS: usize = 10;
/// Pixels a merge of two rectangles may add before a separate pass is cheaper.
const PASS_COST: f64 = 4096.0;
/// Hydra patch: the same on a software renderer (WARP), where each draw call has a large fixed
/// cost: a scroll frame's thin edge strips, scrollbar and new strip as separate passes took
/// 60-120 ms there (measured on a Core i3-2100-class VM) for 3-5% of the window.
/// `GPUI_SOFTWARE_RECTS` / `GPUI_SOFTWARE_PASS_COST` override them (tuning).
fn software_clustering() -> (usize, f64) {
    static VALUES: std::sync::OnceLock<(usize, f64)> = std::sync::OnceLock::new();
    *VALUES.get_or_init(|| {
        let rects = std::env::var("GPUI_SOFTWARE_RECTS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(MAX_RECTS);
        let cost = std::env::var("GPUI_SOFTWARE_PASS_COST")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(PASS_COST);
        (rects, cost)
    })
}
/// Redrawing more than this share of the window draws it whole (one pass).
const FULL_SHARE: f64 = 0.8;
/// Primitives that must have moved by the same distance before a region counts as scrolled.
const SHIFT_MIN_MATCHES: u32 = 8;
/// Pixels a scrolled region must be taller than the scroll distance (what a shift keeps).
const SHIFT_MIN_KEPT: f32 = 16.0;
/// Rounds of adding the inputs of backdrop filters a redraw reaches (each can reach another
/// one's input); a frame still growing after them is drawn whole.
const BACKDROP_ROUNDS: usize = 8;
/// Past this many boxes, `cluster` first reduces them to the tile runs they touch.
const CLUSTER_TILE_RUNS_ABOVE: usize = 400;
/// Default and smallest side of the tiles `occlusion_pieces` looks for occluders in.
const OCCLUSION_TILE: i32 = 192;
const MIN_OCCLUSION_TILE: i32 = 32;
/// Earlier moved items `shift_damage` compares a moved item with for a changed stacking
/// order before it just redraws the item.
const MAX_ORDER_CHECKS: usize = 256;
/// Pixels an outer shadow's hole keeps clear of its element's rounded corners (the shader's
/// `ELEMENT_HOLE_EDGE_MARGIN`: the shadow's coverage is zero inside).
const ELEMENT_HOLE_EDGE_MARGIN: f32 = 1.5;
/// Pixels the inside of a quad or picture keeps clear of its rounded corners and borders, past
/// their antialiased edge.
const EDGE_CLEARANCE: f32 = 1.0;
/// The same for where a quad paints only its plain fill: the shader's `plain_fill_rect` margin
/// (`PIXEL_ANTIALIAS_RADIUS` plus `PLAIN_FILL_EDGE_MARGIN`).
const PLAIN_FILL_CLEARANCE: f32 = 1.5;

/// What a frame has to draw.
#[derive(Clone, Debug)]
pub(crate) enum Damage {
    /// Nothing on screen changed: skip the frame.
    None,
    /// Shift [`Frame::shift`], then draw [`Frame::rects`].
    Partial(Frame),
    /// Draw the whole window.
    Full,
}

/// A partial frame.
#[derive(Clone, Debug)]
pub(crate) struct Frame {
    /// Rectangles to clear and draw again (device pixels).
    pub(crate) rects: SmallVec<[RECT; MAX_RECTS]>,
    /// A region whose last pixels move first.
    pub(crate) shift: Option<Shift>,
}

/// The canvas pixels landing in `area` (device pixels) are the ones `dy` pixels above it
/// (below it for a negative `dy`): `area` and its source are both inside the scrolled region.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Shift {
    pub(crate) area: RECT,
    pub(crate) dy: i32,
}

impl Frame {
    /// Everything this frame changes on screen (`Present1`'s dirty rectangles).
    pub(crate) fn dirty(&self) -> SmallVec<[RECT; 5]> {
        let mut dirty: SmallVec<[RECT; 5]> = self.rects.iter().copied().collect();
        if let Some(shift) = self.shift {
            dirty.push(shift.area);
        }
        dirty
    }

    /// Pixels redrawn (not counting shifted ones), over the window's.
    pub(crate) fn share(&self, width: u32, height: u32) -> f64 {
        let pixels = |r: &RECT| (r.right - r.left).max(0) as f64 * (r.bottom - r.top).max(0) as f64;
        self.rects.iter().map(pixels).sum::<f64>() / (width as f64 * height as f64).max(1.0)
    }
}

/// A window-space rectangle in device pixels (`x1`/`y1` exclusive).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Area {
    pub(crate) x0: f32,
    pub(crate) y0: f32,
    x1: f32,
    y1: f32,
}

impl Area {
    /// Nothing (what a union starts from).
    const EMPTY: Self = Self {
        x0: 0.0,
        y0: 0.0,
        x1: 0.0,
        y1: 0.0,
    };

    fn new(x0: f32, y0: f32, x1: f32, y1: f32) -> Self {
        Self { x0, y0, x1, y1 }
    }

    pub(crate) fn from_bounds(bounds: Bounds<ScaledPixels>) -> Self {
        Self {
            x0: bounds.origin.x.0,
            y0: bounds.origin.y.0,
            x1: bounds.origin.x.0 + bounds.size.width.0,
            y1: bounds.origin.y.0 + bounds.size.height.0,
        }
    }

    pub(crate) fn from_rect(rect: RECT) -> Self {
        Self {
            x0: rect.left as f32,
            y0: rect.top as f32,
            x1: rect.right as f32,
            y1: rect.bottom as f32,
        }
    }

    fn is_empty(&self) -> bool {
        !(self.x1 > self.x0 && self.y1 > self.y0)
    }

    fn size(&self) -> f64 {
        if self.is_empty() {
            0.0
        } else {
            (self.x1 - self.x0) as f64 * (self.y1 - self.y0) as f64
        }
    }

    fn dilate(self, amount: f32) -> Self {
        Self {
            x0: self.x0 - amount,
            y0: self.y0 - amount,
            x1: self.x1 + amount,
            y1: self.y1 + amount,
        }
    }

    fn offset_y(self, dy: f32) -> Self {
        Self {
            y0: self.y0 + dy,
            y1: self.y1 + dy,
            ..self
        }
    }

    fn intersect(self, other: Self) -> Self {
        Self {
            x0: self.x0.max(other.x0),
            y0: self.y0.max(other.y0),
            x1: self.x1.min(other.x1),
            y1: self.y1.min(other.y1),
        }
    }

    pub(crate) fn intersects(&self, other: &Self) -> bool {
        !self.intersect(*other).is_empty()
    }

    fn union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }

    pub(crate) fn size_f64(&self) -> f64 {
        self.size()
    }

    pub(crate) fn width(&self) -> f32 {
        (self.x1 - self.x0).max(0.0)
    }

    pub(crate) fn height(&self) -> f32 {
        (self.y1 - self.y0).max(0.0)
    }

    pub(crate) fn intersect_with(&self, other: &Self) -> Self {
        self.intersect(*other)
    }

    pub(crate) fn contains(&self, other: &Self) -> bool {
        other.is_empty()
            || (self.x0 <= other.x0
                && self.y0 <= other.y0
                && self.x1 >= other.x1
                && self.y1 >= other.y1)
    }

    /// Equal within a hundredth of a pixel (both empty counts as equal).
    fn same(&self, other: &Self) -> bool {
        (self.is_empty() && other.is_empty())
            || ((self.x0 - other.x0).abs() < 0.01
                && (self.y0 - other.y0).abs() < 0.01
                && (self.x1 - other.x1).abs() < 0.01
                && (self.y1 - other.y1).abs() < 0.01)
    }

    /// The box covering this one after `matrix` (element space to window space).
    fn transformed(self, matrix: &TransformationMatrix) -> Self {
        if *matrix == TransformationMatrix::unit() {
            return self;
        }
        let [[a, b], [c, d]] = matrix.rotation_scale;
        let [tx, ty] = matrix.translation;
        let mut out = Self {
            x0: f32::INFINITY,
            y0: f32::INFINITY,
            x1: f32::NEG_INFINITY,
            y1: f32::NEG_INFINITY,
        };
        for (x, y) in [
            (self.x0, self.y0),
            (self.x1, self.y0),
            (self.x0, self.y1),
            (self.x1, self.y1),
        ] {
            let (wx, wy) = (a * x + b * y + tx, c * x + d * y + ty);
            out.x0 = out.x0.min(wx);
            out.y0 = out.y0.min(wy);
            out.x1 = out.x1.max(wx);
            out.y1 = out.y1.max(wy);
        }
        out
    }

    /// Whole pixels covering this box, inside a `width` x `height` window.
    pub(crate) fn to_rect(self, width: u32, height: u32) -> Option<RECT> {
        let clamp = |v: f32, max: u32| (v.max(0.0) as i64).min(max as i64) as i32;
        let left = clamp(self.x0.floor(), width);
        let top = clamp(self.y0.floor(), height);
        let right = clamp(self.x1.ceil(), width);
        let bottom = clamp(self.y1.ceil(), height);
        (right > left && bottom > top).then_some(RECT {
            left,
            top,
            right,
            bottom,
        })
    }

    /// Whole pixels inside this box.
    fn inner_pixels(self) -> Self {
        Self {
            x0: self.x0.ceil(),
            y0: self.y0.ceil(),
            x1: self.x1.floor(),
            y1: self.y1.floor(),
        }
    }

    /// Whole pixels covering this box.
    fn outer_pixels(self) -> Self {
        Self {
            x0: self.x0.floor(),
            y0: self.y0.floor(),
            x1: self.x1.ceil(),
            y1: self.y1.ceil(),
        }
    }

    /// The parts of this box outside `hole`, as up to four boxes.
    fn minus(self, hole: Self) -> SmallVec<[Self; 4]> {
        let hole = hole.intersect(self);
        let mut out = SmallVec::new();
        if hole.is_empty() {
            out.push(self);
            return out;
        }
        for part in [
            Self::new(self.x0, self.y0, self.x1, hole.y0),
            Self::new(self.x0, hole.y1, self.x1, self.y1),
            Self::new(self.x0, hole.y0, hole.x0, hole.y1),
            Self::new(hole.x1, hole.y0, self.x1, hole.y1),
        ] {
            if !part.is_empty() {
                out.push(part);
            }
        }
        out
    }
}

/// A small fast 64-bit hash (FxHash's mixing step), order-sensitive.
#[derive(Clone, Copy)]
struct Hash(u64);

impl Hash {
    const SEED: u64 = 0x9e37_79b9_7f4a_7c15;

    fn new(kind: u64) -> Self {
        Self(Self::SEED).u64(kind)
    }

    fn u64(self, value: u64) -> Self {
        Self((self.0.rotate_left(5) ^ value).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95))
    }

    fn f32(self, value: f32) -> Self {
        self.u64(value.to_bits() as u64)
    }

    fn bytes(mut self, bytes: &[u8]) -> Self {
        let mut chunks = bytes.chunks_exact(8);
        for chunk in &mut chunks {
            self = self.u64(u64::from_le_bytes(chunk.try_into().unwrap()));
        }
        let rest = chunks.remainder();
        if !rest.is_empty() {
            let mut word = [0u8; 8];
            word[..rest.len()].copy_from_slice(rest);
            self = self.u64(u64::from_le_bytes(word));
        }
        self
    }

    /// `bytes` without the `skip` ranges (sorted by start, not overlapping).
    fn bytes_skipping(mut self, bytes: &[u8], skip: &[Range<usize>]) -> Self {
        let mut at = 0;
        for range in skip {
            self = self.bytes(&bytes[at..range.start]);
            at = range.end;
        }
        self.bytes(&bytes[at..])
    }

    fn bounds(self, bounds: &Bounds<ScaledPixels>) -> Self {
        self.f32(bounds.origin.x.0)
            .f32(bounds.origin.y.0)
            .f32(bounds.size.width.0)
            .f32(bounds.size.height.0)
    }

    fn mask(self, mask: &ContentMask<ScaledPixels>) -> Self {
        let edges = |h: Self, e: &gpui::Edges<ScaledPixels>| {
            h.f32(e.top.0).f32(e.right.0).f32(e.bottom.0).f32(e.left.0)
        };
        edges(
            edges(self.bounds(&mask.bounds), &mask.fade_out),
            &mask.fade_start,
        )
    }

    fn corners(self, corners: &gpui::Corners<ScaledPixels>) -> Self {
        self.f32(corners.top_left.0)
            .f32(corners.top_right.0)
            .f32(corners.bottom_right.0)
            .f32(corners.bottom_left.0)
    }

    fn matrix(self, matrix: &TransformationMatrix) -> Self {
        let [[a, b], [c, d]] = matrix.rotation_scale;
        let [tx, ty] = matrix.translation;
        self.f32(a).f32(b).f32(c).f32(d).f32(tx).f32(ty)
    }

    fn filters(self, filters: &[ScaledFilter]) -> Self {
        filters
            .iter()
            .fold(self.u64(filters.len() as u64), |h, filter| match filter {
                ScaledFilter::Blur(radius) => h.u64(1).f32(radius.0),
            })
    }
}

/// A scene instance type's bytes.
///
/// The instance types read here (`Shadow`, `Quad`, `Underline`, the sprites, `Background`) are
/// `#[repr(C)]` GPU structs of 4-byte scalars with explicit padding fields, uploaded to the GPU
/// byte for byte (gpui_render checks their layout against the shaders), so every byte is
/// initialized.
fn bytes_of<T: Copy>(value: &T) -> &[u8] {
    // SAFETY: see above; the slice covers exactly `value`, which outlives it.
    unsafe { std::slice::from_raw_parts((value as *const T).cast::<u8>(), size_of::<T>()) }
}

/// Each instance type's leading draw order (checked below).
const ORDER: Range<usize> = 0..size_of::<gpui::DrawOrder>();
const F32: usize = size_of::<f32>();
const MASK: usize = size_of::<ContentMask<ScaledPixels>>();

const _: () = {
    assert!(std::mem::offset_of!(gpui::Shadow, order) == 0);
    assert!(std::mem::offset_of!(gpui::Quad, order) == 0);
    assert!(std::mem::offset_of!(gpui::Underline, order) == 0);
    assert!(std::mem::offset_of!(gpui::MonochromeSprite, order) == 0);
    assert!(std::mem::offset_of!(gpui::SubpixelSprite, order) == 0);
    assert!(std::mem::offset_of!(gpui::PolychromeSprite, order) == 0);
};

/// A range of `len` bytes at `start`.
const fn at(start: usize, len: usize) -> Range<usize> {
    start..start + len
}

/// How far a blur of `radius` reads around the box it composites into.
fn blur_read_reach(radius: f32) -> f32 {
    if radius <= 0.0 {
        return 0.0;
    }
    // Hydra patch: the kernel's reach once per axis (the horizontal pass reads that far
    // sideways, the vertical one that far up and down: together a box that far around), plus
    // the texels the downsample, the bilinear samples and the composite add. It was the reach
    // three times over in both axes, so a column of frosted badges a row apart read each
    // other's pixels and every one was blurred again whenever one was.
    GAUSSIAN_CUTOFF_STANDARD_DEVIATIONS * radius + BLUR_READ_SLACK
}

fn max_blur(filters: &[ScaledFilter]) -> f32 {
    filters
        .iter()
        .map(|filter| match filter {
            ScaledFilter::Blur(radius) => radius.0,
        })
        .fold(0.0, f32::max)
}

/// The window box an isolated group composites into (`dx_blur_and_composite` with
/// `clip_rounded: false`: a content blur bleeds 3 sigma past the bounds, inside the mask).
pub(crate) fn group_output(boundary: &FilterBoundary) -> Area {
    let blur = max_blur(&boundary.filters);
    let bleed = GAUSSIAN_CUTOFF_STANDARD_DEVIATIONS * blur;
    Area::from_bounds(boundary.bounds)
        .dilate(bleed)
        .intersect(Area::from_bounds(boundary.content_mask.bounds).dilate(bleed))
        .dilate(EDGE_SLACK)
}

/// The window box a path paints in.
pub(crate) fn path_area(path: &gpui::Path<ScaledPixels>) -> Area {
    Area::from_bounds(path.bounds)
        .dilate(EDGE_SLACK)
        .intersect(Area::from_bounds(path.content_mask.bounds))
}

/// The window box a backdrop filter composites into.
pub(crate) fn backdrop_output(filter: &gpui::BackdropFilter) -> Area {
    Area::from_bounds(filter.bounds)
        .intersect(Area::from_bounds(filter.content_mask.bounds))
        .dilate(EDGE_SLACK)
}

/// The window box a backdrop filter reads.
pub(crate) fn backdrop_input(filter: &gpui::BackdropFilter) -> Area {
    backdrop_output(filter).dilate(blur_read_reach(filter.max_blur_radius()))
}

/// A primitive's window box: its element-space box clipped by its element-space mask, carried
/// through its element transform.
fn element_area(
    bounds: Area,
    mask: &ContentMask<ScaledPixels>,
    element_transform: &TransformationMatrix,
) -> Area {
    bounds
        .intersect(Area::from_bounds(mask.bounds))
        .transformed(element_transform)
}

/// A sprite's box through its own `transformation` (window-space rotation of a spinner icon,
/// for example) and then its element transform.
fn sprite_area(
    bounds: Bounds<ScaledPixels>,
    mask: &ContentMask<ScaledPixels>,
    transformation: &TransformationMatrix,
    element_transform: &TransformationMatrix,
) -> Area {
    let area = Area::from_bounds(bounds).dilate(EDGE_SLACK);
    let area = if *transformation == TransformationMatrix::unit() {
        area
    } else {
        area.transformed(transformation)
    };
    area.intersect(Area::from_bounds(mask.bounds).dilate(EDGE_SLACK))
        .transformed(element_transform)
}

/// Hydra patch: side of the tiles [`occlusion_pieces`] looks for occluders in, in device pixels
/// (`GPUI_OCCLUSION_TILE` overrides it, tuning).
fn occlusion_tile() -> i32 {
    static TILE_SIDE: std::sync::OnceLock<i32> = std::sync::OnceLock::new();
    *TILE_SIDE.get_or_init(|| {
        std::env::var("GPUI_OCCLUSION_TILE")
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|v: &i32| *v >= MIN_OCCLUSION_TILE)
            .unwrap_or(OCCLUSION_TILE)
    })
}

/// The window box a quad paints in (the box the damage tracker hashes it under).
pub(crate) fn quad_area(quad: &gpui::Quad) -> Area {
    element_area(
        Area::from_bounds(quad.bounds).dilate(EDGE_SLACK),
        &quad.content_mask,
        &quad.element_transform,
    )
}

/// The window box a shadow paints in (its blur's reach around its box).
pub(crate) fn shadow_area(shadow: &gpui::Shadow) -> Area {
    element_area(
        Area::from_bounds(shadow.bounds)
            .dilate(GAUSSIAN_CUTOFF_STANDARD_DEVIATIONS * shadow.blur_radius.0 + EDGE_SLACK),
        &shadow.content_mask,
        &shadow.element_transform,
    )
}

/// The window box an underline paints in.
pub(crate) fn underline_area(underline: &gpui::Underline) -> Area {
    element_area(
        Area::from_bounds(underline.bounds).dilate(underline.thickness.0 + EDGE_SLACK),
        &underline.content_mask,
        &underline.element_transform,
    )
}

/// The window box a monochrome sprite (an icon) paints in.
pub(crate) fn monochrome_area(sprite: &gpui::MonochromeSprite) -> Area {
    sprite_area(
        sprite.bounds,
        &sprite.content_mask,
        &sprite.transformation,
        &sprite.element_transform,
    )
}

/// The window box a glyph paints in.
pub(crate) fn subpixel_area(sprite: &gpui::SubpixelSprite) -> Area {
    sprite_area(
        sprite.bounds,
        &sprite.content_mask,
        &sprite.transformation,
        &sprite.element_transform,
    )
}

/// The window box an image paints in.
pub(crate) fn polychrome_area(sprite: &gpui::PolychromeSprite) -> Area {
    element_area(
        Area::from_bounds(sprite.bounds).dilate(EDGE_SLACK),
        &sprite.content_mask,
        &sprite.element_transform,
    )
}

/// Hydra patch: the opaque solid quads drawn straight onto the canvas (not inside an isolated
/// group) whose uniform fill reaches into `target`, as (draw order, uniform fill), the last
/// drawn first. Where one covers a place, everything drawn before it is hidden there.
fn occluders(scene: &Scene, target: &Area) -> Vec<(gpui::DrawOrder, Area)> {
    let mut depth = 0usize;
    let mut occluders = Vec::new();
    for command in scene.render_commands() {
        match command {
            RenderCommand::BeginFilter {
                target: FilterRenderTarget::Isolated(_),
                ..
            } => depth += 1,
            RenderCommand::EndFilter {
                target: FilterRenderTarget::Isolated(_),
                ..
            } => depth = depth.saturating_sub(1),
            RenderCommand::Batch(PrimitiveBatch::Quads { range, .. }) if depth == 0 => {
                for quad in &scene.quads[range.clone()] {
                    if !quad.background.is_opaque() {
                        continue;
                    }
                    if let Some(inside) = opaque_inside(quad)
                        && inside.intersects(target)
                    {
                        occluders.push((quad.order, inside));
                    }
                }
            }
            // Hydra patch: an opaque bitmap (a web page) hides the page and panel
            // backgrounds under it, as an opaque quad does.
            RenderCommand::Batch(PrimitiveBatch::Surfaces(range)) if depth == 0 => {
                for surface in &scene.surfaces[range.clone()] {
                    if let Some(inside) = opaque_surface_inside(surface)
                        && inside.intersects(target)
                    {
                        occluders.push((surface.order, inside));
                    }
                }
            }
            _ => {}
        }
    }
    occluders.sort_by(|a, b| b.0.cmp(&a.0));
    occluders
}

/// Hydra patch: where an opaque bitmap surface hides what is under it: drawn square, unfaded
/// and at full opacity, it fills every pixel whose center is inside its bounds and its
/// content mask (no antialiased edge).
fn opaque_surface_inside(surface: &gpui::PaintSurface) -> Option<Area> {
    let gpui::SurfaceSource::WindowsBitmap(slot) = &surface.source else {
        return None;
    };
    let r = &surface.corner_radii;
    if surface.opacity < 1.0
        || r.top_left.0 + r.top_right.0 + r.bottom_left.0 + r.bottom_right.0 > 0.0
        || fades(&surface.content_mask)
        || !slot.hides_below()
    {
        return None;
    }
    let inside =
        Area::from_bounds(surface.bounds).intersect(Area::from_bounds(surface.content_mask.bounds));
    (!inside.is_empty()).then_some(inside)
}

/// The draw order of the last of `occluders` that covers all of `place`, or 0.
fn hidden_below(occluders: &[(gpui::DrawOrder, Area)], place: &Area) -> gpui::DrawOrder {
    occluders
        .iter()
        .find(|(_, inside)| inside.contains(place))
        .map_or(0, |(order, _)| *order)
}

/// Hydra patch: the draw order below which everything in `target` is hidden by an opaque box
/// drawn later (see [`occluders`]), or 0. A redraw of `target` can leave that out: a software
/// renderer shades every layer of every pixel, and stacked page, panel and card backgrounds
/// multiply that.
pub(crate) fn occluding_order(scene: &Scene, target: &Area) -> gpui::DrawOrder {
    hidden_below(&occluders(scene, target), target)
}

/// Hydra patch: `target` cut into pieces that each have their own hidden draw order (see
/// [`occluding_order`]): a scrolled-in strip spans several cards, and no single box covers it,
/// but each card hides the page and panel backgrounds under its own part. Tiles of
/// [`OCCLUSION_TILE`] pixels; along a row, neighbors with the same order merge, and so do rows
/// cut the same way. The whole `target` with its own order when that isn't worth it: small,
/// nothing to gain, too many pieces, or it holds what a piece costs more than once (a vector
/// path batch resolves a window-sized MSAA target; isolated groups and backdrop filters
/// composite whole).
pub(crate) fn occlusion_pieces(
    scene: &Scene,
    target: RECT,
) -> SmallVec<[(RECT, gpui::DrawOrder); 16]> {
    const MAX_PIECES: usize = 8;
    let tile = occlusion_tile();
    let area = Area::from_rect(target);
    let occluders = occluders(scene, &area);
    let whole = hidden_below(&occluders, &area);
    let single = || SmallVec::from_slice(&[(target, whole)]);
    let width = target.right - target.left;
    let height = target.bottom - target.top;
    // each piece is a pass over the scene's draw calls: only a large rectangle gains
    if occluders.is_empty()
        || (width as f64) * (height as f64) < 3.0 * (tile * tile) as f64
        || scene
            .paths
            .iter()
            .any(|path| path_area(path).intersects(&area))
        || scene
            .filter_boundaries
            .iter()
            .any(|boundary| group_output(boundary).intersects(&area))
        || scene
            .backdrop_filters
            .iter()
            .any(|filter| backdrop_output(filter).intersects(&area))
    {
        return single();
    }
    // rows of (left, right, order) runs
    let mut rows: Vec<(i32, i32, SmallVec<[(i32, i32, gpui::DrawOrder); 16]>)> = Vec::new();
    let mut top = target.top;
    while top < target.bottom {
        let bottom = (top + tile).min(target.bottom);
        let mut runs: SmallVec<[(i32, i32, gpui::DrawOrder); 16]> = SmallVec::new();
        let mut left = target.left;
        while left < target.right {
            let right = (left + tile).min(target.right);
            let tile = Area::from_rect(RECT {
                left,
                top,
                right,
                bottom,
            });
            let order = hidden_below(&occluders, &tile);
            match runs.last_mut() {
                Some(last) if last.2 == order => last.1 = right,
                _ => runs.push((left, right, order)),
            }
            left = right;
        }
        match rows.last_mut() {
            Some(last) if last.2 == runs => last.1 = bottom,
            _ => rows.push((top, bottom, runs)),
        }
        top = bottom;
    }
    let pieces: SmallVec<[(RECT, gpui::DrawOrder); 16]> = rows
        .iter()
        .flat_map(|(top, bottom, runs)| {
            runs.iter().map(move |(left, right, order)| {
                (
                    RECT {
                        left: *left,
                        top: *top,
                        right: *right,
                        bottom: *bottom,
                    },
                    *order,
                )
            })
        })
        .collect();
    if pieces.len() > MAX_PIECES || pieces.iter().all(|(_, order)| *order == whole) {
        return single();
    }
    pieces
}

/// Hydra patch: the parts of a batch's `range` to draw (`keep` of an index), as instance ranges.
/// Runs closer than a few instances merge: a draw call costs more than a handful of instances
/// outside the scissor. WARP (Direct3D on the CPU) shades every submitted instance's vertices
/// and sets up its triangles before clipping them, so redrawing a small rectangle with the
/// whole scene costs as much as redrawing the window.
pub(crate) fn visible_runs(
    range: &std::ops::Range<usize>,
    keep: impl Fn(usize) -> bool,
) -> SmallVec<[std::ops::Range<usize>; 8]> {
    const GAP: usize = 8;
    let mut runs: SmallVec<[std::ops::Range<usize>; 8]> = SmallVec::new();
    for index in range.clone() {
        if !keep(index) {
            continue;
        }
        match runs.last_mut() {
            Some(last) if index <= last.end + GAP => last.end = index + 1,
            _ => runs.push(index..index + 1),
        }
    }
    runs
}

/// Hydra patch: [`visible_runs`] that never merges across a left-out instance inside the redrawn
/// rectangle (`inside`): with quads rasterized only where they can show, one outside costs next
/// to nothing, but one hidden inside would be drawn whole.
pub(crate) fn visible_runs_inside(
    range: &std::ops::Range<usize>,
    keep: impl Fn(usize) -> bool,
    inside: impl Fn(usize) -> bool,
) -> SmallVec<[std::ops::Range<usize>; 8]> {
    const GAP: usize = 8;
    let mut runs: SmallVec<[std::ops::Range<usize>; 8]> = SmallVec::new();
    let mut blocked = false;
    for index in range.clone() {
        if !keep(index) {
            blocked |= inside(index);
            continue;
        }
        match runs.last_mut() {
            Some(last) if !blocked && index <= last.end + GAP => last.end = index + 1,
            _ => runs.push(index..index + 1),
        }
        blocked = false;
    }
    runs
}

/// Hydra patch: what a redraw pass does with a quad that opaque boxes drawn after it partly hide.
pub(crate) enum QuadCut {
    /// Hidden wherever the pass redraws: leave it out.
    Hidden,
    /// Draw it only in these window rectangles: `edges` as it is (its content mask narrowed to
    /// each), `interior` where it is its plain fill (a copy without corners or borders, which the
    /// single-color shader draws).
    Visible {
        edges: SmallVec<[Area; 8]>,
        interior: SmallVec<[Area; 8]>,
    },
}

/// Hydra patch: the quads of `scene` (by index) that opaque boxes drawn after them hide in part of
/// `target`, with what still shows. A software renderer (WARP) shades every layer of every pixel,
/// and a page's background under its cards and panels was most of a scrolled strip's layers.
/// What each backdrop filter reads, by draw order: a primitive is only cut where a later opaque
/// one covers it if no backdrop filter drawn between the two reads there (it would read the
/// cleared canvas instead of the cut primitive).
fn backdrop_reads(scene: &Scene) -> Vec<(gpui::DrawOrder, Area)> {
    scene
        .backdrop_filters
        .iter()
        .map(|filter| (filter.order, backdrop_input(filter)))
        .collect()
}

/// Whether a backdrop filter drawn after `below` and before `above` reads any of `hole`.
fn read_between(
    reads: &[(gpui::DrawOrder, Area)],
    below: gpui::DrawOrder,
    above: gpui::DrawOrder,
    hole: &Area,
) -> bool {
    reads
        .iter()
        .any(|(order, input)| *order > below && *order < above && input.intersects(hole))
}

/// Only upright, unfaded quads covering a fair area, outside isolated groups (the caller asks for
/// them only there), and only when at least a fifth of them is hidden.
pub(crate) fn quad_cuts(
    scene: &Scene,
    target: &Area,
    hidden_below: gpui::DrawOrder,
    opaque_picture: impl Fn(&gpui::AtlasTile) -> bool,
) -> Vec<(usize, QuadCut)> {
    const MIN_AREA: f64 = 4096.0;
    const MAX_PIECES: usize = 12;
    let mut occluders = occluders(scene, target);
    occluders.extend(picture_occluders(scene, target, opaque_picture));
    occluders.sort_by(|a, b| b.0.cmp(&a.0));
    let reads = backdrop_reads(scene);
    let mut cuts = Vec::new();
    for (index, quad) in scene.quads.iter().enumerate() {
        if quad.order < hidden_below
            || quad.element_transform != TransformationMatrix::unit()
            || fades(&quad.content_mask)
        {
            continue;
        }
        let area = Area::from_bounds(quad.bounds)
            .intersect(Area::from_bounds(quad.content_mask.bounds))
            .intersect(*target);
        let size = area.size();
        if size < MIN_AREA {
            continue;
        }
        let mut holes: SmallVec<[Area; 16]> = occluders
            .iter()
            .take_while(|(order, _)| *order > quad.order)
            .map(|(order, inside)| (*order, inside.intersect(area)))
            .filter(|(order, hole)| {
                !hole.is_empty() && !read_between(&reads, quad.order, *order, hole)
            })
            .map(|(_, hole)| hole)
            .collect();
        // a border around a transparent fill (a divider line on one side of a box) paints
        // nothing inside its borders and rounded corners
        if quad.background.is_transparent() {
            let r = &quad.corner_radii;
            let w = &quad.border_widths;
            let reach = 1.0 + quad.corner_smoothing;
            let top = (r.top_left.0.max(r.top_right.0) * reach).max(w.top.0) + EDGE_CLEARANCE;
            let bottom =
                (r.bottom_left.0.max(r.bottom_right.0) * reach).max(w.bottom.0) + EDGE_CLEARANCE;
            let left = (r.top_left.0.max(r.bottom_left.0) * reach).max(w.left.0) + EDGE_CLEARANCE;
            let right =
                (r.top_right.0.max(r.bottom_right.0) * reach).max(w.right.0) + EDGE_CLEARANCE;
            let b = Area::from_bounds(quad.bounds);
            let interior =
                Area::new(b.x0 + left, b.y0 + top, b.x1 - right, b.y1 - bottom).intersect(area);
            if !interior.is_empty() {
                holes.push(interior);
            }
        }
        // a solid quad with rounded corners or borders (a card) is its plain fill inside them
        let interior = solid_interior(quad).map(|inner| inner.intersect(area));
        let interior = interior.filter(|inner| inner.size() >= 0.5 * size);
        let (pieces, worth_cutting) = if holes.is_empty() {
            (SmallVec::from_slice(&[area]), false)
        } else {
            match subtract(area, &holes, MAX_PIECES) {
                Some(pieces) if pieces.is_empty() => {
                    cuts.push((index, QuadCut::Hidden));
                    continue;
                }
                Some(pieces) => {
                    let shown: f64 = pieces.iter().map(Area::size).sum();
                    (pieces, shown < 0.8 * size)
                }
                None => (SmallVec::from_slice(&[area]), false),
            }
        };
        match interior {
            Some(inner) => {
                let mut edges: SmallVec<[Area; 8]> = SmallVec::new();
                let mut plain: SmallVec<[Area; 8]> = SmallVec::new();
                for piece in &pieces {
                    let middle = piece.intersect(inner);
                    if middle.is_empty() {
                        edges.push(*piece);
                        continue;
                    }
                    plain.push(middle);
                    match subtract(*piece, &[middle], MAX_PIECES) {
                        Some(rest) => edges.extend(rest),
                        None => {
                            plain.pop();
                            edges.push(*piece);
                        }
                    }
                }
                cuts.push((
                    index,
                    QuadCut::Visible {
                        edges,
                        interior: plain,
                    },
                ));
            }
            None if worth_cutting => cuts.push((
                index,
                QuadCut::Visible {
                    edges: pieces,
                    interior: SmallVec::new(),
                },
            )),
            None => {}
        }
    }
    cuts
}

/// Hydra patch: pictures without a transparent pixel (`opaque_picture` of their tile) drawn
/// straight onto the canvas, upright, unfaded and fully opaque, as (draw order, the part they
/// cover whole: inside their rounded corners, a pixel in from their edges).
fn picture_occluders(
    scene: &Scene,
    target: &Area,
    opaque_picture: impl Fn(&gpui::AtlasTile) -> bool,
) -> Vec<(gpui::DrawOrder, Area)> {
    let mut depth = 0usize;
    let mut found = Vec::new();
    for command in scene.render_commands() {
        match command {
            RenderCommand::BeginFilter {
                target: FilterRenderTarget::Isolated(_),
                ..
            } => depth += 1,
            RenderCommand::EndFilter {
                target: FilterRenderTarget::Isolated(_),
                ..
            } => depth = depth.saturating_sub(1),
            RenderCommand::Batch(PrimitiveBatch::PolychromeSprites { range, .. }) if depth == 0 => {
                for sprite in &scene.polychrome_sprites[range.clone()] {
                    if sprite.opacity < 1.0
                        || sprite.element_transform != TransformationMatrix::unit()
                        || fades(&sprite.content_mask)
                    {
                        continue;
                    }
                    let r = &sprite.corner_radii;
                    let inset = r
                        .top_left
                        .0
                        .max(r.top_right.0)
                        .max(r.bottom_left.0)
                        .max(r.bottom_right.0)
                        * (1.0 + sprite.corner_smoothing)
                        + EDGE_CLEARANCE;
                    let inside = Area::from_bounds(sprite.bounds)
                        .dilate(-inset)
                        .intersect(Area::from_bounds(sprite.content_mask.bounds));
                    if inside.intersects(target) && opaque_picture(&sprite.tile) {
                        found.push((sprite.order, inside));
                    }
                }
            }
            _ => {}
        }
    }
    found
}

/// Hydra patch: where a solid quad with rounded corners or borders is its plain fill: inside its
/// borders and corners, half a pixel and a pixel of slack in. `None` for a square, borderless
/// quad (its plain fill already) and for any that isn't solid, upright and unfaded.
fn solid_interior(quad: &gpui::Quad) -> Option<Area> {
    let r = &quad.corner_radii;
    let w = &quad.border_widths;
    let square = r.top_left.0 + r.top_right.0 + r.bottom_left.0 + r.bottom_right.0 <= 0.0
        && w.top.0 + w.right.0 + w.bottom.0 + w.left.0 <= 0.0;
    if square
        || quad.background.as_solid().is_none()
        || quad.background.is_transparent()
        || quad.element_transform != TransformationMatrix::unit()
        || fades(&quad.content_mask)
    {
        return None;
    }
    let reach = 1.0 + quad.corner_smoothing;
    let top = (r.top_left.0.max(r.top_right.0) * reach).max(w.top.0) + PLAIN_FILL_CLEARANCE;
    let bottom =
        (r.bottom_left.0.max(r.bottom_right.0) * reach).max(w.bottom.0) + PLAIN_FILL_CLEARANCE;
    let left = (r.top_left.0.max(r.bottom_left.0) * reach).max(w.left.0) + PLAIN_FILL_CLEARANCE;
    let right = (r.top_right.0.max(r.bottom_right.0) * reach).max(w.right.0) + PLAIN_FILL_CLEARANCE;
    let b = Area::from_bounds(quad.bounds);
    let inner = Area::new(b.x0 + left, b.y0 + top, b.x1 - right, b.y1 - bottom)
        .intersect(Area::from_bounds(quad.content_mask.bounds));
    (!inner.is_empty()).then_some(inner)
}

/// Hydra patch: the composited overlays of `scene` (quads `Window::paint_composited_overlay`
/// marked, `padding == 1`) by index, when each can be drawn over the presented frame instead of
/// into the canvas: upright, unfaded, outside isolated groups, and with nothing but overlays drawn
/// above it where it paints. `None` when there are none, or when one can't (they all draw in place
/// then).
pub(crate) fn composited_overlays(scene: &Scene) -> Option<SmallVec<[usize; 8]>> {
    let overlays: SmallVec<[usize; 8]> = scene
        .quads
        .iter()
        .enumerate()
        .filter(|(_, quad)| quad.padding == 1)
        .map(|(index, _)| index)
        .collect();
    if overlays.is_empty() {
        return None;
    }
    let mut groups: SmallVec<[(gpui::DrawOrder, gpui::DrawOrder); 8]> = SmallVec::new();
    let mut open: SmallVec<[gpui::DrawOrder; 8]> = SmallVec::new();
    for boundary in &scene.filter_boundaries {
        if boundary.is_start {
            open.push(boundary.order);
        } else if let Some(start) = open.pop() {
            groups.push((start, boundary.order));
        }
    }
    // anything but an overlay drawn after `order` that paints in `area`
    let above = |order: gpui::DrawOrder, area: &Area| -> bool {
        drawn_between(scene, order, gpui::DrawOrder::MAX, area, true)
    };
    for &index in &overlays {
        let quad = &scene.quads[index];
        if quad.element_transform != TransformationMatrix::unit()
            || fades(&quad.content_mask)
            || groups
                .iter()
                .any(|(start, end)| *start < quad.order && quad.order < *end)
            || above(
                quad.order,
                // its own box, not the antialiasing slack around it (the others' areas keep
                // theirs): a scrollbar beside a fade only touches it
                &Area::from_bounds(quad.bounds)
                    .intersect(Area::from_bounds(quad.content_mask.bounds))
                    .dilate(-(EDGE_SLACK + 1.0)),
            )
        {
            return None;
        }
    }
    Some(overlays)
}

/// Hydra patch: whether a primitive drawn after `low` and before `high` paints in `area` (composited
/// overlays left out when `skip_overlays`).
fn drawn_between(
    scene: &Scene,
    low: gpui::DrawOrder,
    high: gpui::DrawOrder,
    area: &Area,
    skip_overlays: bool,
) -> bool {
    fn between<T>(
        items: &[T],
        low: gpui::DrawOrder,
        high: gpui::DrawOrder,
        of: impl Fn(&T) -> gpui::DrawOrder,
    ) -> &[T] {
        let start = items.partition_point(|item| of(item) <= low);
        let end = items.partition_point(|item| of(item) < high);
        &items[start..end.max(start)]
    }
    between(&scene.quads, low, high, |q| q.order)
        .iter()
        .any(|q| !(skip_overlays && q.padding == 1) && quad_area(q).intersects(area))
        || between(&scene.shadows, low, high, |s| s.order)
            .iter()
            .any(|s| shadow_area(s).intersects(area))
        || between(&scene.underlines, low, high, |u| u.order)
            .iter()
            .any(|u| underline_area(u).intersects(area))
        || between(&scene.monochrome_sprites, low, high, |s| s.order)
            .iter()
            .any(|s| monochrome_area(s).intersects(area))
        || between(&scene.subpixel_sprites, low, high, |s| s.order)
            .iter()
            .any(|s| subpixel_area(s).intersects(area))
        || between(&scene.polychrome_sprites, low, high, |s| s.order)
            .iter()
            .any(|s| polychrome_area(s).intersects(area))
        || between(&scene.paths, low, high, |p| p.order)
            .iter()
            .any(|p| path_area(p).intersects(area))
        || between(&scene.surfaces, low, high, |s| s.order)
            .iter()
            .any(|s| {
                Area::from_bounds(s.bounds)
                    .intersect(Area::from_bounds(s.content_mask.bounds))
                    .intersects(area)
            })
        || between(&scene.backdrop_filters, low, high, |f| f.order)
            .iter()
            .any(|f| backdrop_output(f).intersects(area))
        || between(&scene.filter_boundaries, low, high, |b| b.order)
            .iter()
            .any(|b| Area::from_bounds(b.bounds).intersects(area))
}

/// Hydra patch: whether a backdrop filter reads one flat color: all it reads lies inside the
/// plain fill of an opaque solid quad drawn before it, with nothing drawn between them there.
/// A blur of one color is that color, so the filter changes no pixel and is left out (a frosted
/// badge on a plain panel).
pub(crate) fn reads_flat_color(scene: &Scene, filter: &gpui::BackdropFilter) -> bool {
    if filter.content_mask.fade_out != Default::default() {
        return false;
    }
    let input = backdrop_input(filter);
    let before = scene.quads.partition_point(|q| q.order < filter.order);
    let Some(under) = scene.quads[..before]
        .iter()
        .rev()
        .find(|q| q.padding != 1 && opaque_inside(q).is_some_and(|inside| inside.contains(&input)))
    else {
        return false;
    };
    !drawn_between(scene, under.order, filter.order, &input, false)
}

/// Hydra patch: what the composited overlays draw (everything but their draw order), to tell
/// when the presented frame needs them drawn again.
pub(crate) fn overlay_hash(scene: &Scene, overlays: &[usize]) -> u64 {
    let mut hash = Hash::new(11);
    for &index in overlays {
        hash = hash.bytes(&bytes_of(&scene.quads[index])[ORDER.end..]);
    }
    hash.0
}

/// Hydra patch: what a redraw pass does with a shadow that opaque boxes drawn after it partly
/// hide (`shadow_cuts`).
pub(crate) enum ShadowCut {
    /// Hidden wherever the pass redraws: leave it out.
    Hidden,
    /// Draw it only in these window rectangles (copies with their content mask narrowed).
    Visible(SmallVec<[Area; 8]>),
}

/// Hydra patch: the shadows of `scene` (by index) that opaque boxes drawn after them, or their
/// own element, hide in part of `target`, with what still shows. A shadow's blur is the costliest
/// pixel work on a software renderer, and a card's shadow is mostly under the card (an outer
/// shadow stops at its element's border box) and the cards drawn after it. Only upright, unfaded
/// outer shadows, outside isolated groups, and only when at least a fifth of them is hidden.
pub(crate) fn shadow_cuts(
    scene: &Scene,
    target: &Area,
    hidden_below: gpui::DrawOrder,
    opaque_picture: impl Fn(&gpui::AtlasTile) -> bool,
) -> Vec<(usize, ShadowCut)> {
    const MAX_PIECES: usize = 12;
    if scene.shadows.is_empty() {
        return Vec::new();
    }
    let mut occluders = occluders(scene, target);
    occluders.extend(picture_occluders(scene, target, opaque_picture));
    occluders.sort_by(|a, b| b.0.cmp(&a.0));
    let reads = backdrop_reads(scene);
    let mut cuts = Vec::new();
    for (index, shadow) in scene.shadows.iter().enumerate() {
        if shadow.element_transform != TransformationMatrix::unit()
            || shadow.inset.is_enabled()
            || fades(&shadow.content_mask)
        {
            continue;
        }
        let area = Area::from_bounds(shadow.bounds)
            .dilate(GAUSSIAN_CUTOFF_STANDARD_DEVIATIONS * shadow.blur_radius.0 + EDGE_SLACK)
            .intersect(Area::from_bounds(shadow.content_mask.bounds))
            .intersect(*target);
        if area.is_empty() {
            continue;
        }
        if shadow.order < hidden_below {
            cuts.push((index, ShadowCut::Hidden));
            continue;
        }
        let size = area.size();
        let mut holes: SmallVec<[Area; 16]> = occluders
            .iter()
            .take_while(|(order, _)| *order > shadow.order)
            .map(|(order, inside)| (*order, inside.intersect(area)))
            .filter(|(order, hole)| {
                !hole.is_empty() && !read_between(&reads, shadow.order, *order, hole)
            })
            .map(|(_, hole)| hole)
            .collect();
        // its own element, clear of the corners and the antialiased edge: the shadow's
        // coverage is zero there
        let r = &shadow.element_corner_radii;
        let radius = r
            .top_left
            .0
            .max(r.top_right.0)
            .max(r.bottom_right.0)
            .max(r.bottom_left.0);
        let inset = radius * (1.0 + shadow.corner_smoothing) + ELEMENT_HOLE_EDGE_MARGIN;
        let e = Area::from_bounds(shadow.element_bounds);
        let hole =
            Area::new(e.x0 + inset, e.y0 + inset, e.x1 - inset, e.y1 - inset).intersect(area);
        if !hole.is_empty() {
            holes.push(hole);
        }
        if holes.is_empty() {
            continue;
        }
        match subtract(area, &holes, MAX_PIECES) {
            Some(pieces) if pieces.is_empty() => cuts.push((index, ShadowCut::Hidden)),
            Some(pieces) => {
                let shown: f64 = pieces.iter().map(Area::size).sum();
                if shown < 0.8 * size {
                    cuts.push((index, ShadowCut::Visible(pieces)));
                }
            }
            None => {}
        }
    }
    cuts
}

/// `area`, less `hole` (where the primitive paints nothing) when that leaves a few pieces.
fn push_painted(areas: &mut Vec<Area>, area: Area, hole: Option<Area>) {
    if area.is_empty() {
        return;
    }
    if let Some(hole) = hole
        .map(|hole| hole.intersect(area))
        .filter(|hole| !hole.is_empty())
        && let Some(pieces) = subtract(area, &[hole], 8)
    {
        areas.extend(pieces);
        return;
    }
    areas.push(area);
}

/// `area` less the union of `holes`, as rectangles in bands from top to bottom (a band's pieces
/// grow down while the next band is cut the same way); `None` beyond `max` pieces.
fn subtract(area: Area, holes: &[Area], max: usize) -> Option<SmallVec<[Area; 8]>> {
    let mut ys: SmallVec<[f32; 32]> = SmallVec::new();
    ys.push(area.y0);
    ys.push(area.y1);
    for hole in holes {
        for y in [hole.y0, hole.y1] {
            if y > area.y0 && y < area.y1 {
                ys.push(y);
            }
        }
    }
    ys.sort_by(f32::total_cmp);
    ys.dedup();
    let mut pieces: SmallVec<[Area; 8]> = SmallVec::new();
    let mut last_free: SmallVec<[(f32, f32); 8]> = SmallVec::new();
    let mut last_pieces: SmallVec<[usize; 8]> = SmallVec::new();
    for band in ys.windows(2) {
        let (top, bottom) = (band[0], band[1]);
        let mut covered: SmallVec<[(f32, f32); 16]> = holes
            .iter()
            .filter(|hole| hole.y0 <= top && hole.y1 >= bottom)
            .map(|hole| (hole.x0.max(area.x0), hole.x1.min(area.x1)))
            .filter(|(left, right)| left < right)
            .collect();
        covered.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut free: SmallVec<[(f32, f32); 8]> = SmallVec::new();
        let mut x = area.x0;
        for (left, right) in covered {
            if left > x {
                free.push((x, left));
            }
            x = x.max(right);
        }
        if x < area.x1 {
            free.push((x, area.x1));
        }
        if !last_pieces.is_empty() && free == last_free {
            for &piece in &last_pieces {
                pieces[piece].y1 = bottom;
            }
            continue;
        }
        last_pieces.clear();
        for &(left, right) in &free {
            last_pieces.push(pieces.len());
            pieces.push(Area::new(left, top, right, bottom));
        }
        last_free = free;
        if pieces.len() > max {
            return None;
        }
    }
    Some(pieces)
}

impl Area {
    /// Hydra patch: as scene bounds.
    pub(crate) fn to_bounds(self) -> Bounds<ScaledPixels> {
        Bounds {
            origin: gpui::point(ScaledPixels(self.x0), ScaledPixels(self.y0)),
            size: gpui::size(
                ScaledPixels((self.x1 - self.x0).max(0.0)),
                ScaledPixels((self.y1 - self.y0).max(0.0)),
            ),
        }
    }
}

fn fades(mask: &ContentMask<ScaledPixels>) -> bool {
    let any = |e: &gpui::Edges<ScaledPixels>| {
        e.top.0 != 0.0 || e.right.0 != 0.0 || e.bottom.0 != 0.0 || e.left.0 != 0.0
    };
    any(&mask.fade_out) || any(&mask.fade_start)
}

/// One top-level primitive (or isolated group) of a frame, for finding and checking a scroll.
#[derive(Clone, Copy)]
struct Item {
    /// Everything but its vertical position and its clip when `movable`; everything otherwise.
    key: u64,
    /// Everything about it.
    hash: u64,
    /// Its box's top (scaled pixels).
    y: f32,
    /// Where it can paint (window space).
    area: Area,
    /// Its clip (window space).
    mask: Area,
    /// Its clip fades at an edge.
    fades: bool,
    /// Moving it vertically by whole pixels moves its pixels the same (no transform).
    movable: bool,
    /// A solid fill: where its pixels are all the fill (inside its corners and borders).
    uniform: Option<Area>,
    /// Where it paints nothing (inside the element of an outer shadow).
    hole: Option<Area>,
    /// What it reads (a backdrop filter): it moves with a scroll only when all of that moved.
    reads: Option<Area>,
}

impl Item {
    fn fixed(key: u64, area: Area) -> Self {
        Self {
            key,
            hash: key,
            y: 0.0,
            area,
            mask: area,
            fades: false,
            movable: false,
            uniform: None,
            hole: None,
            reads: None,
        }
    }
}

struct OpenGroup {
    hash: Hash,
    /// What the backdrop filters inside read of the layers under the group (a snapshot),
    /// which partial redraws don't keep in draw order. Empty when none reads any.
    backdrop_reads: Area,
}

/// One frame's damage bookkeeping, per window.
pub(crate) struct DamageTracker {
    width: u32,
    height: u32,
    columns: usize,
    rows: usize,
    previous: Vec<u64>,
    current: Vec<u64>,
    /// `previous` describes what the canvas holds.
    valid: bool,
    /// The atlas' removal count when `previous` was taken: a removed tile's id can come back
    /// for other pixels.
    atlas_removals: u64,
    /// Bumped every frame, hashed into surfaces so they are always damaged.
    frame: u64,
    /// The last frame's and this frame's top-level items (scroll detection).
    previous_items: Vec<Item>,
    items: Vec<Item>,
    /// Hydra patch: atlas tiles (texture index, texture kind, tile id) whose pixels changed:
    /// removed (the id can come back for other pixels) or rewritten in place
    /// (`PlatformAtlas::rewrite`). Each holds the frame it changed in, hashed into the
    /// sprites drawing it, and the last frame that drew it (kept while drawn). A sprite
    /// whose tile changed hashes differently from then on, so it is redrawn in that frame
    /// only: salting only the frame of the change redrew it again in the next one, twice
    /// per frame of an animation.
    changed_tiles: collections::FxHashMap<(u32, u32, u32), (u64, std::cell::Cell<u64>)>,
    /// Scratch, reused across frames.
    backdrops: Vec<(Area, Area)>,
    groups_reading_backdrop: Vec<Area>,
    stack: Vec<OpenGroup>,
    /// Quads left out of this frame's hashing: composited overlays (`composited_overlays`),
    /// drawn over the presented frame, not into the canvas.
    skip_quads: SmallVec<[usize; 8]>,
    /// Why the last [`Damage::Full`] was full (`GPUI_DAMAGE_STATS`).
    pub(crate) full_reason: &'static str,
    /// Hydra patch: why the last frame found no scroll to shift (damage statistics).
    shift_miss: std::cell::Cell<&'static str>,
}

impl DamageTracker {
    pub(crate) fn new() -> Self {
        Self {
            width: 0,
            height: 0,
            columns: 0,
            rows: 0,
            previous: Vec::new(),
            current: Vec::new(),
            valid: false,
            atlas_removals: 0,
            frame: 0,
            previous_items: Vec::new(),
            items: Vec::new(),
            changed_tiles: Default::default(),
            backdrops: Vec::new(),
            groups_reading_backdrop: Vec::new(),
            stack: Vec::new(),
            skip_quads: SmallVec::new(),
            full_reason: "",
            shift_miss: std::cell::Cell::new(""),
        }
    }

    /// The canvas no longer holds the last frame (resized, recreated, a failed draw).
    pub(crate) fn invalidate(&mut self) {
        self.valid = false;
    }

    /// The damage of `scene` against the last frame computed here. `atlas_removals`: times the
    /// atlas was cleared; `removed_tiles`: atlas tiles removed or rewritten since the last
    /// frame (a sprite drawing one of their ids may show other pixels). `software`: WARP (rectangles merge
    /// sooner). `skip_backdrops`: backdrop filters aren't drawn, so they read nothing.
    pub(crate) fn compute(
        &mut self,
        scene: &Scene,
        width: u32,
        height: u32,
        atlas_removals: u64,
        removed_tiles: &[gpui::AtlasTile],
        software: bool,
        skip_backdrops: bool,
        overlays: &[usize],
    ) -> Damage {
        let width = width.max(1);
        let height = height.max(1);
        let was_valid = self.valid;
        let mut reason = "first frame or invalidated";
        if width != self.width || height != self.height {
            self.width = width;
            self.height = height;
            self.columns = width.div_ceil(TILE as u32) as usize;
            self.rows = height.div_ceil(TILE as u32) as usize;
            self.previous = vec![0; self.columns * self.rows];
            self.current = vec![0; self.columns * self.rows];
            self.valid = false;
        }
        if atlas_removals != self.atlas_removals {
            self.atlas_removals = atlas_removals;
            if self.valid {
                reason = "atlas tile removed";
            }
            self.valid = false;
        }
        if was_valid && !self.valid && reason == "first frame or invalidated" {
            reason = "resized";
        }
        self.frame = self.frame.wrapping_add(1);
        for tile in removed_tiles {
            self.changed_tiles.insert(
                tile_id(tile),
                (self.frame, std::cell::Cell::new(self.frame)),
            );
        }
        self.current.fill(Hash::SEED);
        self.items.clear();
        self.backdrops.clear();
        self.groups_reading_backdrop.clear();
        self.stack.clear();
        self.skip_quads.clear();
        self.skip_quads.extend_from_slice(overlays);

        self.hash_scene(scene, skip_backdrops);
        // a changed tile no sprite drew this frame is forgotten: when one draws it again, its
        // area changes anyway
        let frame = self.frame;
        self.changed_tiles
            .retain(|_, (_, drawn)| drawn.get() == frame);

        let valid = std::mem::replace(&mut self.valid, true);
        std::mem::swap(&mut self.previous, &mut self.current);
        let damage = if valid {
            self.diff(software, skip_backdrops)
        } else {
            self.full_reason = reason;
            Damage::Full
        };
        std::mem::swap(&mut self.previous_items, &mut self.items);
        damage
    }

    /// The damage against the last frame. Tiles: `previous` holds this frame's now, `current`
    /// the last frame's. Items: `items` this frame's, `previous_items` the last frame's.
    fn diff(&mut self, software: bool, skip_backdrops: bool) -> Damage {
        let window = Area::new(0.0, 0.0, self.width as f32, self.height as f32);
        // the changed tiles, as runs along each row
        let mut dirty: Vec<Area> = Vec::new();
        for row in 0..self.rows {
            let mut run: Option<usize> = None;
            for column in 0..=self.columns {
                let changed = column < self.columns && {
                    let index = row * self.columns + column;
                    self.previous[index] != self.current[index]
                };
                match (changed, run) {
                    (true, None) => run = Some(column),
                    (false, Some(start)) => {
                        dirty.push(Area::new(
                            (start as i32 * TILE) as f32,
                            (row as i32 * TILE) as f32,
                            (column as i32 * TILE) as f32,
                            ((row as i32 + 1) * TILE) as f32,
                        ));
                        run = None;
                    }
                    _ => {}
                }
            }
        }
        if dirty.is_empty() {
            return Damage::None;
        }

        // A scroll: shift the region, then draw what didn't just move.
        let mut shift = None;
        let areas = match self.find_shift(window, skip_backdrops) {
            Some((dy, region, moved_clip)) => {
                let shifted = region
                    .offset_y(-(dy as f32))
                    .intersect(region)
                    .offset_y(dy as f32);
                match shifted.to_rect(self.width, self.height) {
                    Some(area) => {
                        shift = Some(Shift { area, dy });
                        let mut areas = self.shift_damage(dy, region, shifted);
                        areas.extend(self.damage_outside(region));
                        // Hydra patch: the scroller's clip itself moved or grew. What the
                        // content drew between the clip's old and new edges lies outside the
                        // shifted region, and `damage_outside` misses it while the clip moves
                        // less than its antialiasing slack: a toolbar easing back above a
                        // list moved the list's clip a pixel or two a frame and left a row of
                        // the cards' old pixels behind on each frame.
                        if let Some(clips) = moved_clip {
                            areas.extend(clips.intersect(window).outer_pixels().minus(region));
                        }
                        areas
                    }
                    None => dirty,
                }
            }
            None => dirty,
        };

        // On a software renderer a pass costs as much as tens of thousands of pixels (every
        // draw call of the scene again), so rectangles merge much sooner there.
        let (max, pass_cost) = if software {
            software_clustering()
        } else {
            (MAX_RECTS, PASS_COST)
        };
        // A backdrop filter whose input changed is drawn again over everything it reads, so
        // what it reads is this frame's, in draw order. That can reach another one's input,
        // and so can the boxes merging the redraw rectangles adds: the inputs are checked
        // against the merged rectangles until none is left half drawn.
        //
        // Hydra patch: and every rectangle that reaches a filter's box holds all its input.
        // Each pass that reaches the box composites the filter there again, and its blur reads
        // the whole input from the canvas, which outside the pass's rectangle holds finished
        // pixels (the last frame's, or a pass drawn before it), the filter's own composite on
        // top. A tooltip's rectangle over a corner of a frosted menu was a second pass beside
        // the menu's input: it blurred the menu's finished pixels around it again, a darker box
        // inside the menu. A rectangle that only reaches the input (a scrolled-in strip beside
        // the box) composites nothing there and stays apart.
        let clip_and_cluster = |areas: Vec<Area>| {
            cluster(
                areas
                    .into_iter()
                    .map(|area| area.intersect(window))
                    .filter(|area| !area.is_empty())
                    .collect(),
                max,
                pass_cost,
            )
        };
        let mut areas = clip_and_cluster(areas);
        let mut settled = false;
        for _ in 0..BACKDROP_ROUNDS {
            let mut grew = false;
            for (output, input) in &self.backdrops {
                let input = input.intersect(window);
                if !areas.iter().any(|area| area.intersects(&input)) {
                    continue;
                }
                let held = areas.iter().any(|area| area.contains(&input));
                let split = areas
                    .iter()
                    .any(|area| area.intersects(output) && !area.contains(&input));
                if held && !split {
                    continue;
                }
                // the input and every rectangle reaching the box, drawn as one
                let mut whole = input;
                areas.retain(|area| {
                    let reaches = area.intersects(output);
                    if reaches {
                        whole = whole.union(*area);
                    }
                    !reaches
                });
                areas.push(whole);
                grew = true;
            }
            if !grew {
                settled = true;
                break;
            }
            areas = clip_and_cluster(areas);
        }
        if !settled {
            self.full_reason = "backdrop inputs keep growing";
            return Damage::Full;
        }
        if self
            .groups_reading_backdrop
            .iter()
            .any(|group| areas.iter().any(|area| area.intersects(group)))
        {
            self.full_reason = "group reading a backdrop";
            return Damage::Full;
        }
        let rects: SmallVec<[RECT; MAX_RECTS]> = areas
            .iter()
            .filter_map(|area| area.to_rect(self.width, self.height))
            .collect();
        if rects.is_empty() && shift.is_none() {
            return Damage::None;
        }
        let redrawn = rects
            .iter()
            .map(|r| (r.right - r.left) as f64 * (r.bottom - r.top) as f64)
            .sum::<f64>();
        if redrawn >= FULL_SHARE * window.size() {
            if std::env::var_os("GPUI_DAMAGE_STATS").is_some_and(|v| v == "2") {
                eprintln!(
                    "rects shift={:?} (too much, whole): {}",
                    shift.map(|s| s.dy),
                    rects
                        .iter()
                        .map(|r| format!(
                            "[{},{} {}x{}]",
                            r.left,
                            r.top,
                            r.right - r.left,
                            r.bottom - r.top
                        ))
                        .collect::<Vec<_>>()
                        .join(" ")
                );
            }
            self.full_reason = match self.shift_miss.get() {
                "" => "changes cover the window",
                miss => miss,
            };
            return Damage::Full;
        }
        if std::env::var_os("GPUI_DAMAGE_STATS").is_some_and(|v| v == "2") {
            eprintln!(
                "rects shift={:?}{}: {}",
                shift.map(|s| s.dy),
                if shift.is_none() {
                    format!(" ({})", self.shift_miss.get())
                } else {
                    String::new()
                },
                rects
                    .iter()
                    .map(|r| format!(
                        "[{},{} {}x{}]",
                        r.left,
                        r.top,
                        r.right - r.left,
                        r.bottom - r.top
                    ))
                    .collect::<Vec<_>>()
                    .join(" ")
            );
        }
        Damage::Partial(Frame { rects, shift })
    }

    /// A region whose content moved by one whole-pixel distance: the distance most moved
    /// primitives share, and the unmoved clip most of them are in. When that clip moved or grew
    /// (the region is what its old and new boxes share), also both boxes together.
    fn find_shift(&self, window: Area, skip_backdrops: bool) -> Option<(i32, Area, Option<Area>)> {
        let mut by_key: FxHashMap<u64, SmallVec<[usize; 2]>> = FxHashMap::default();
        for (index, item) in self.previous_items.iter().enumerate() {
            if item.movable {
                by_key.entry(item.key).or_default().push(index);
            }
        }
        let mut distances: FxHashMap<i32, u32> = FxHashMap::default();
        for item in self.items.iter().filter(|item| item.movable) {
            let Some(previous) = by_key.get(&item.key) else {
                continue;
            };
            // one still where it was didn't move (identical cards in a column match each other
            // a row apart)
            if previous
                .iter()
                .any(|&index| (item.y - self.previous_items[index].y).abs() < 0.01)
            {
                continue;
            }
            for &index in previous.iter().take(3) {
                let dy = item.y - self.previous_items[index].y;
                let whole = dy.round();
                if whole.abs() >= 1.0 && (dy - whole).abs() < 0.01 {
                    *distances.entry(whole as i32).or_default() += 1;
                }
            }
        }
        self.shift_miss
            .set("no scroll: nothing moved by whole pixels");
        let (&dy, &count) = distances.iter().max_by_key(|(_, count)| **count)?;
        if count < SHIFT_MIN_MATCHES {
            self.shift_miss.set("no scroll: too few moved alike");
            return None;
        }

        // the scroller: the clip that stayed put around the most of what moved by `dy`. Hydra
        // patch: failing that, the part of it that stayed when the clip itself moved or grew (a
        // toolbar folding away above a list moves the list and its clip; their overlap still
        // shifts). A clip moving with the content (a box inside the scroller) is neither.
        let mut clips: FxHashMap<[i32; 4], u32> = FxHashMap::default();
        let mut overlaps: FxHashMap<[i32; 4], u32> = FxHashMap::default();
        // each overlap's old and new clips together
        let mut overlap_clips: FxHashMap<[i32; 4], Area> = FxHashMap::default();
        let mut carried: SmallVec<[Area; 64]> = SmallVec::new();
        let key = |m: Area| {
            [
                m.x0.round() as i32,
                m.y0.round() as i32,
                m.x1.round() as i32,
                m.y1.round() as i32,
            ]
        };
        for item in self.items.iter().filter(|item| item.movable) {
            let Some(previous) = by_key.get(&item.key) else {
                continue;
            };
            let mut overlap = None;
            let mut stayed_put = false;
            let mut moved_with = false;
            for &index in previous.iter() {
                let old = &self.previous_items[index];
                if (item.y - old.y - dy as f32).abs() >= 0.01 {
                    continue;
                }
                if old.mask.same(&item.mask) {
                    stayed_put = true;
                    break;
                }
                if old.mask.offset_y(dy as f32).same(&item.mask) {
                    moved_with = true;
                } else if overlap.is_none() {
                    let both = old.mask.intersect(item.mask);
                    overlap = (!both.is_empty()).then_some((both, old.mask.union(item.mask)));
                }
            }
            if stayed_put {
                *clips.entry(key(item.mask)).or_default() += 1;
            } else if let Some((both, either)) = overlap {
                *overlaps.entry(key(both)).or_default() += 1;
                overlap_clips
                    .entry(key(both))
                    .and_modify(|all| *all = all.union(either))
                    .or_insert(either);
            } else if moved_with {
                carried.push(item.mask);
            }
        }
        // Hydra patch: what moved inside a box that moved with the content (a card clipped to
        // its rounded corners) backs the smallest unmoved clip around that box. A page of such
        // cards has few primitives straight under the scroller's clip, too few on some frames.
        if !clips.is_empty() {
            for mask in carried {
                let inside = |clip: &[i32; 4]| {
                    mask.x0 >= clip[0] as f32 - 0.5
                        && mask.y0 >= clip[1] as f32 - 0.5
                        && mask.x1 <= clip[2] as f32 + 0.5
                        && mask.y1 <= clip[3] as f32 + 0.5
                };
                let smallest = clips
                    .keys()
                    .filter(|clip| inside(clip))
                    .min_by_key(|clip| (clip[2] - clip[0]) as i64 * (clip[3] - clip[1]) as i64)
                    .copied();
                if let Some(clip) = smallest
                    && let Some(count) = clips.get_mut(&clip)
                {
                    *count += 1;
                }
            }
        }
        self.shift_miss.set("no scroll: no clip around what moved");
        let best = |clips: &FxHashMap<[i32; 4], u32>| {
            clips
                .iter()
                .max_by_key(|(_, count)| **count)
                .filter(|(_, count)| **count >= SHIFT_MIN_MATCHES)
                .map(|(clip, count)| (*clip, *count))
        };
        let Some((clip, moved_clip)) = best(&clips)
            .map(|(clip, _)| (clip, None))
            .or_else(|| best(&overlaps).map(|(clip, _)| (clip, overlap_clips.get(&clip).copied())))
        else {
            self.shift_miss.set("no scroll: too few moved in one clip");
            return None;
        };
        let region = Area::new(
            clip[0] as f32,
            clip[1] as f32,
            clip[2] as f32,
            clip[3] as f32,
        )
        .intersect(window)
        .inner_pixels();
        if region.x1 - region.x0 < TILE as f32
            || region.y1 - region.y0 <= dy.abs() as f32 + SHIFT_MIN_KEPT
        {
            self.shift_miss
                .set("no scroll: region too small for the distance");
            return None;
        }
        // more of what is in the region moved than stayed. Hydra patch: by area, not count: a
        // still column of text beside the scrolled one counts a glyph as much as a card, but a
        // shift redraws only what stayed, and no shift redraws all that moved.
        let (mut moved, mut stayed) = (0u32, 0u32);
        let (mut moved_area, mut stayed_area) = (0.0f64, 0.0f64);
        let shift = dy as f32;
        let shifted = region.offset_y(-shift).intersect(region).offset_y(shift);
        for item in self
            .items
            .iter()
            .filter(|item| item.movable && item.area.intersects(&region))
        {
            let Some(previous) = by_key.get(&item.key) else {
                continue;
            };
            let distance = |index: &usize| item.y - self.previous_items[*index].y;
            let size = item.area.intersect(region).size();
            // Hydra patch: moved first, as `shift_damage` matches it: identical cards a whole
            // number of rows apart also match the one that was where this one is now, and
            // counted as staying when the scroll covered whole rows
            if previous
                .iter()
                .any(|index| (distance(index) - shift).abs() < 0.01)
            {
                moved += 1;
                moved_area += size;
            } else if previous.iter().any(|index| distance(index).abs() < 0.01) {
                stayed += 1;
                // what a shift draws of it again: a solid fill its box and that box `dy` away,
                // but where its plain inside overlaps itself `dy` away, in the shifted pixels
                // (`shift_damage`); an outer shadow only outside its element
                stayed_area += match item.uniform {
                    Some(inside) => {
                        let away = item.area.offset_y(shift);
                        let kept = inside.intersect(inside.offset_y(shift));
                        let painted = item.area.intersect(shifted).size()
                            + away.intersect(shifted).size()
                            - item.area.intersect(away).intersect(shifted).size();
                        (painted - kept.intersect(shifted).size()).max(0.0)
                    }
                    None => {
                        let hidden = item.hole.map_or(0.0, |hole| {
                            hole.intersect(item.area).intersect(region).size()
                        });
                        (size - hidden).max(0.0)
                    }
                };
            }
        }
        let _ = stayed;
        if moved < SHIFT_MIN_MATCHES || moved_area < stayed_area {
            self.shift_miss.set("no scroll: more stayed than moved");
            return None;
        }
        // A backdrop filter over the region doesn't stop the shift: it is a fixed item, drawn
        // again where it is and where its old pixels moved, and `diff` then redraws everything
        // it reads (in draw order) before it blurs that again.
        let _ = skip_backdrops;
        if self
            .groups_reading_backdrop
            .iter()
            .any(|group| group.intersects(&region))
        {
            self.shift_miss
                .set("no scroll: a group reads the backdrop there");
            return None;
        }
        self.shift_miss.set("");
        Some((dy, region, moved_clip))
    }

    /// The changed tiles' parts outside the scrolled `region`. A tile the region's edge crosses
    /// changed because of what scrolled in it; its outside part is damaged only if what paints
    /// there (in order) differs from the last frame.
    fn damage_outside(&self, region: Area) -> Vec<Area> {
        let tile = TILE as f32;
        let mut areas = Vec::new();
        // (tile box, last frame's hash, this frame's hash) of the changed tiles on the edge
        let mut edge: Vec<(Area, Hash, Hash)> = Vec::new();
        for row in 0..self.rows {
            for column in 0..self.columns {
                let index = row * self.columns + column;
                if self.previous[index] == self.current[index] {
                    continue;
                }
                let area = Area::new(
                    column as f32 * tile,
                    row as f32 * tile,
                    (column + 1) as f32 * tile,
                    (row + 1) as f32 * tile,
                );
                if !area.intersects(&region) {
                    areas.push(area);
                } else if !region.contains(&area) {
                    edge.push((area, Hash::new(0), Hash::new(0)));
                }
            }
        }
        if edge.is_empty() {
            return areas;
        }
        let grown = region.dilate(EDGE_SLACK + 1.0);
        let ring = edge
            .iter()
            .fold(edge[0].0, |all, (area, _, _)| all.union(*area));
        for (items, current) in [(&self.previous_items, false), (&self.items, true)] {
            for item in items.iter() {
                // (boxes carry a couple of pixels of antialiasing slack past their clip)
                if !item.area.intersects(&ring) || grown.contains(&item.area) {
                    continue;
                }
                let outside = item.area.minus(grown);
                for (area, before, now) in &mut edge {
                    if outside.iter().any(|part| part.intersects(area)) {
                        let hash = if current { now } else { before };
                        *hash = hash.u64(item.hash);
                    }
                }
            }
        }
        for (area, before, now) in edge {
            if before.0 != now.0 {
                areas.extend(area.minus(region));
            }
        }
        areas
    }

    /// What to draw in `region` after its pixels moved by `dy` (`shifted`: where the moved
    /// pixels landed): the strip scrolled into view, and every item that didn't just move by
    /// `dy`, where it is now and where its old pixels went.
    fn shift_damage(&self, dy: i32, region: Area, shifted: Area) -> Vec<Area> {
        let dy = dy as f32;
        let mut areas: Vec<Area> = region.minus(shifted).into_iter().collect();
        let place = |key: u64, y: f32| (key, (y * 100.0).round() as i64);
        let mut by_place: FxHashMap<(u64, i64), SmallVec<[usize; 2]>> = FxHashMap::default();
        for (index, item) in self.previous_items.iter().enumerate() {
            by_place
                .entry(place(item.key, item.y))
                .or_default()
                .push(index);
        }
        let mut used = vec![false; self.previous_items.len()];
        // the moved items matched so far, in draw order: (index last frame, area)
        let mut moved: Vec<(usize, Area)> = Vec::new();
        let mut latest_old = 0usize;

        for item in &self.items {
            if !item.area.intersects(&region) {
                // Hydra patch: a backdrop filter beside the region that reads into it (a
                // frosted panel next to a scrolled list) blurs pixels that just moved: draw it
                // again (`diff` adds what it reads). Its blur kept the list's old pixels.
                if item.reads.is_some_and(|reads| reads.intersects(&region)) {
                    areas.push(item.area);
                }
                continue;
            }
            // moved with the content: its pixels are the shifted ones
            if item.movable {
                let found = by_place
                    .get(&place(item.key, item.y - dy))
                    .and_then(|list| {
                        list.iter().copied().find(|&index| {
                            let old = &self.previous_items[index];
                            !used[index]
                                && old.movable
                                && old
                                    .area
                                    .offset_y(dy)
                                    .intersect(shifted)
                                    .same(&item.area.intersect(shifted))
                                && (!(item.fades || old.fades)
                                    || old.mask.offset_y(dy).same(&item.mask))
                                // a backdrop filter reads only pixels that moved with it
                                && item.reads.is_none_or(|reads| shifted.contains(&reads))
                                && old
                                    .reads
                                    .is_none_or(|reads| shifted.contains(&reads.offset_y(dy)))
                        })
                    });
                if let Some(found) = found {
                    used[found] = true;
                    // Drawn after an overlapping item it was drawn before last frame: the
                    // shifted pixels stack them the old way, so draw it again (with what
                    // it overlaps, in this frame's order).
                    let mut reordered = false;
                    if found < latest_old {
                        let mut checks = 0;
                        for (old, area) in moved.iter().rev() {
                            if *old <= found {
                                continue;
                            }
                            checks += 1;
                            if checks > MAX_ORDER_CHECKS || area.intersects(&item.area) {
                                reordered = true;
                                break;
                            }
                        }
                    }
                    latest_old = latest_old.max(found);
                    moved.push((found, item.area));
                    if !reordered {
                        continue;
                    }
                    push_painted(&mut areas, item.area.intersect(region), None);
                    continue;
                }
            }
            // a fill that stayed put: a shifted pixel is right where it is the fill's plain inside
            // both now and `dy` away last frame. Hydra patch: the rest of its box and its old box
            // is drawn again, not only its corners and borders: where a fill's top or bottom edge
            // lies inside the region (a toolbar over a list), the pixels a shift moves across
            // that edge are the fill's on one side and the content's on the other. Each scroll
            // frame carried a strip of the toolbar's pixels down the list.
            if let Some(inside) = item.uniform {
                let found = by_place.get(&place(item.key, item.y)).and_then(|list| {
                    list.iter()
                        .copied()
                        .find(|&index| !used[index] && self.previous_items[index].uniform.is_some())
                });
                if let Some(found) = found {
                    used[found] = true;
                    let old = &self.previous_items[found];
                    let kept = old.uniform.map_or(Area::EMPTY, |old_inside| {
                        inside.intersect(old_inside.offset_y(dy))
                    });
                    for painted in [item.area, old.area.offset_y(dy)] {
                        areas.extend(
                            painted
                                .minus(kept)
                                .into_iter()
                                .map(|part| part.intersect(shifted)),
                        );
                    }
                    continue;
                }
            }
            push_painted(&mut areas, item.area.intersect(region), item.hole);
        }
        // what didn't move with the content left its old pixels behind, shifted
        for (index, old) in self.previous_items.iter().enumerate() {
            if !used[index] {
                push_painted(
                    &mut areas,
                    old.area.offset_y(dy).intersect(shifted),
                    old.hole.map(|hole| hole.offset_y(dy)),
                );
            }
        }
        areas.retain(|area| !area.is_empty());
        areas
    }

    fn hash_scene(&mut self, scene: &Scene, skip_backdrops: bool) {
        for command in scene.render_commands() {
            match command {
                RenderCommand::Batch(batch) => self.hash_batch(scene, batch, skip_backdrops),
                RenderCommand::BeginFilter {
                    boundary_index,
                    target: FilterRenderTarget::Isolated(_),
                } => {
                    let boundary = &scene.filter_boundaries[*boundary_index];
                    let mut hash = Hash::new(100)
                        .bounds(&boundary.bounds)
                        .mask(&boundary.content_mask)
                        .corners(&boundary.corner_radii)
                        .f32(boundary.corner_smoothing)
                        .filters(&boundary.filters)
                        .f32(boundary.opacity);
                    if let Some(transform) = &boundary.transform {
                        hash = hash.matrix(&transform.matrix).bounds(&transform.source);
                    }
                    self.stack.push(OpenGroup {
                        hash,
                        backdrop_reads: Area::EMPTY,
                    });
                }
                RenderCommand::EndFilter {
                    boundary_index,
                    target: FilterRenderTarget::Isolated(_),
                    ..
                } => {
                    let Some(group) = self.stack.pop() else {
                        continue;
                    };
                    let output = group_output(&scene.filter_boundaries[*boundary_index]);
                    if !group.backdrop_reads.is_empty() {
                        // a change anywhere it reads or draws
                        self.groups_reading_backdrop
                            .push(output.union(group.backdrop_reads));
                    }
                    match self.stack.last_mut() {
                        Some(parent) => {
                            parent.hash = parent.hash.u64(group.hash.0);
                            parent.backdrop_reads =
                                parent.backdrop_reads.union(group.backdrop_reads);
                        }
                        None => {
                            self.paint(group.hash, output);
                            if !output.is_empty() {
                                self.items.push(Item::fixed(group.hash.0, output));
                            }
                        }
                    }
                }
                // an unmatched group draws inline: its children are hashed as they come
                RenderCommand::BeginFilter { .. } | RenderCommand::EndFilter { .. } => {}
            }
        }
    }

    fn hash_batch(&mut self, scene: &Scene, batch: &PrimitiveBatch, skip_backdrops: bool) {
        use std::mem::offset_of;
        match batch {
            PrimitiveBatch::Shadows { range, .. } => {
                type T = gpui::Shadow;
                for shadow in &scene.shadows[range.clone()] {
                    // where the shader draws it (`shadow_geometry`): an inset one across its
                    // element, whatever its spread and offset
                    let painted = if shadow.inset.is_enabled() {
                        Area::from_bounds(shadow.element_bounds).dilate(EDGE_SLACK)
                    } else {
                        Area::from_bounds(shadow.bounds).dilate(
                            GAUSSIAN_CUTOFF_STANDARD_DEVIATIONS * shadow.blur_radius.0 + EDGE_SLACK,
                        )
                    };
                    let area = painted
                        .intersect(Area::from_bounds(shadow.content_mask.bounds))
                        .transformed(&shadow.element_transform);
                    let bytes = bytes_of(shadow);
                    let hash = Hash::new(1).bytes(&bytes[ORDER.end..]);
                    let mut skip = [
                        ORDER,
                        at(offset_of!(T, bounds.origin.y), F32),
                        at(offset_of!(T, content_mask), MASK),
                        at(offset_of!(T, element_bounds.origin.y), F32),
                    ];
                    skip.sort_by_key(|range| range.start);
                    // where the element sits against its shadow stays in the key
                    let key = Hash::new(1)
                        .bytes_skipping(bytes, &skip)
                        .f32(shadow.element_bounds.origin.y.0 - shadow.bounds.origin.y.0);
                    let mut item = movable_item(
                        key,
                        shadow.bounds.origin.y.0,
                        area,
                        &shadow.content_mask,
                        &shadow.element_transform,
                    );
                    // an outer shadow paints nothing well inside its element
                    if !shadow.inset.is_enabled() {
                        let r = &shadow.element_corner_radii;
                        let radius = r
                            .top_left
                            .0
                            .max(r.top_right.0)
                            .max(r.bottom_right.0)
                            .max(r.bottom_left.0);
                        let inset =
                            radius * (1.0 + shadow.corner_smoothing) + ELEMENT_HOLE_EDGE_MARGIN;
                        let e = Area::from_bounds(shadow.element_bounds);
                        let hole =
                            Area::new(e.x0 + inset, e.y0 + inset, e.x1 - inset, e.y1 - inset)
                                .transformed(&shadow.element_transform);
                        if !hole.is_empty()
                            && shadow.element_transform == TransformationMatrix::unit()
                        {
                            item.hole = Some(hole);
                        }
                    }
                    self.add(hash, area, item);
                }
            }
            PrimitiveBatch::Quads { range, .. } => {
                type T = gpui::Quad;
                for (index, quad) in scene.quads[range.clone()].iter().enumerate() {
                    if self.skip_quads.contains(&(range.start + index)) {
                        continue;
                    }
                    let area = element_area(
                        Area::from_bounds(quad.bounds).dilate(EDGE_SLACK),
                        &quad.content_mask,
                        &quad.element_transform,
                    );
                    let bytes = bytes_of(quad);
                    let hash = Hash::new(2).bytes(&bytes[ORDER.end..]);
                    let mut skip = [
                        ORDER,
                        at(offset_of!(T, bounds.origin.y), F32),
                        at(offset_of!(T, content_mask), MASK),
                    ];
                    skip.sort_by_key(|range| range.start);
                    let key = Hash::new(2).bytes_skipping(bytes, &skip);
                    let mut item = movable_item(
                        key,
                        quad.bounds.origin.y.0,
                        area,
                        &quad.content_mask,
                        &quad.element_transform,
                    );
                    item.uniform = uniform_inside(quad).map(|inside| inside.intersect(area));
                    self.add(hash, area, item);
                }
            }
            PrimitiveBatch::Paths { range, .. } => {
                for path in &scene.paths[range.clone()] {
                    // paths are moved into window space vertex by vertex
                    let area = Area::from_bounds(path.bounds)
                        .dilate(EDGE_SLACK)
                        .intersect(Area::from_bounds(path.content_mask.bounds));
                    let mut hash = Hash::new(3)
                        .bounds(&path.bounds)
                        .mask(&path.content_mask)
                        .bytes(bytes_of(&path.color))
                        .u64(path.vertices.len() as u64);
                    // Hydra patch: everything but its vertical position and clips, its vertices
                    // taken from its box's top: moved down by whole pixels, a path rasterizes
                    // to the same pixels moved, so a scroll shifts it like any primitive.
                    let top = path.bounds.origin.y.0;
                    let mut key = Hash::new(3)
                        .f32(path.bounds.origin.x.0)
                        .f32(path.bounds.size.width.0)
                        .f32(path.bounds.size.height.0)
                        .bytes(bytes_of(&path.color))
                        .u64(path.vertices.len() as u64);
                    for vertex in &path.vertices {
                        hash = hash
                            .f32(vertex.xy_position.x.0)
                            .f32(vertex.xy_position.y.0)
                            .f32(vertex.st_position.x)
                            .f32(vertex.st_position.y)
                            .bounds(&vertex.content_mask.bounds);
                        key = key
                            .f32(vertex.xy_position.x.0)
                            .f32(vertex.xy_position.y.0 - top)
                            .f32(vertex.st_position.x)
                            .f32(vertex.st_position.y);
                    }
                    let item = Item {
                        key: key.0,
                        hash: 0,
                        y: top,
                        area,
                        mask: Area::from_bounds(path.content_mask.bounds),
                        fades: fades(&path.content_mask),
                        movable: true,
                        uniform: None,
                        hole: None,
                        reads: None,
                    };
                    self.add(hash, area, item);
                }
            }
            PrimitiveBatch::Underlines(range) => {
                for underline in &scene.underlines[range.clone()] {
                    let area = element_area(
                        Area::from_bounds(underline.bounds)
                            .dilate(underline.thickness.0 + EDGE_SLACK),
                        &underline.content_mask,
                        &underline.element_transform,
                    );
                    let hash = Hash::new(4).bytes(&bytes_of(underline)[ORDER.end..]);
                    self.add(hash, area, Item::fixed(hash.0, area));
                }
            }
            PrimitiveBatch::MonochromeSprites { range, .. } => {
                type T = gpui::MonochromeSprite;
                for sprite in &scene.monochrome_sprites[range.clone()] {
                    let area = sprite_area(
                        sprite.bounds,
                        &sprite.content_mask,
                        &sprite.transformation,
                        &sprite.element_transform,
                    );
                    let bytes = bytes_of(sprite);
                    let hash = self.salt(Hash::new(5).bytes(&bytes[ORDER.end..]), &sprite.tile);
                    let mut skip = [
                        ORDER,
                        at(offset_of!(T, bounds.origin.y), F32),
                        at(offset_of!(T, content_mask), MASK),
                    ];
                    skip.sort_by_key(|range| range.start);
                    let key = self.salt(Hash::new(5).bytes_skipping(bytes, &skip), &sprite.tile);
                    let mut item = movable_item(
                        key,
                        sprite.bounds.origin.y.0,
                        area,
                        &sprite.content_mask,
                        &sprite.element_transform,
                    );
                    item.movable &= sprite.transformation == TransformationMatrix::unit();
                    self.add(hash, area, item);
                }
            }
            PrimitiveBatch::SubpixelSprites { range, .. } => {
                type T = gpui::SubpixelSprite;
                for sprite in &scene.subpixel_sprites[range.clone()] {
                    let area = sprite_area(
                        sprite.bounds,
                        &sprite.content_mask,
                        &sprite.transformation,
                        &sprite.element_transform,
                    );
                    let bytes = bytes_of(sprite);
                    let hash = self.salt(Hash::new(6).bytes(&bytes[ORDER.end..]), &sprite.tile);
                    let mut skip = [
                        ORDER,
                        at(offset_of!(T, bounds.origin.y), F32),
                        at(offset_of!(T, content_mask), MASK),
                    ];
                    skip.sort_by_key(|range| range.start);
                    let key = self.salt(Hash::new(6).bytes_skipping(bytes, &skip), &sprite.tile);
                    let mut item = movable_item(
                        key,
                        sprite.bounds.origin.y.0,
                        area,
                        &sprite.content_mask,
                        &sprite.element_transform,
                    );
                    item.movable &= sprite.transformation == TransformationMatrix::unit();
                    self.add(hash, area, item);
                }
            }
            PrimitiveBatch::PolychromeSprites { range, .. } => {
                type T = gpui::PolychromeSprite;
                for sprite in &scene.polychrome_sprites[range.clone()] {
                    let area = element_area(
                        Area::from_bounds(sprite.bounds).dilate(EDGE_SLACK),
                        &sprite.content_mask,
                        &sprite.element_transform,
                    );
                    let bytes = bytes_of(sprite);
                    let hash = self.salt(Hash::new(7).bytes(&bytes[ORDER.end..]), &sprite.tile);
                    let mut skip = [
                        ORDER,
                        at(offset_of!(T, bounds.origin.y), F32),
                        at(offset_of!(T, content_mask), MASK),
                    ];
                    skip.sort_by_key(|range| range.start);
                    let key = self.salt(Hash::new(7).bytes_skipping(bytes, &skip), &sprite.tile);
                    let item = movable_item(
                        key,
                        sprite.bounds.origin.y.0,
                        area,
                        &sprite.content_mask,
                        &sprite.element_transform,
                    );
                    self.add(hash, area, item);
                }
            }
            PrimitiveBatch::Surfaces(range) => {
                for surface in &scene.surfaces[range.clone()] {
                    let area = Area::from_bounds(surface.bounds)
                        .dilate(EDGE_SLACK)
                        .intersect(Area::from_bounds(surface.content_mask.bounds));
                    // Hydra patch: a bitmap says what changed. The picture is one item that
                    // changes only with its size and place; what changed since the last frame
                    // is a second item, over just those pixels.
                    if let gpui::SurfaceSource::WindowsBitmap(slot) = &surface.source {
                        let (generation, changed, width, height) = slot.take_damage();
                        let hash = Hash::new(8)
                            .u64(slot.id())
                            .u64(((width as u64) << 32) | height as u64)
                            .bounds(&surface.bounds)
                            .f32(surface.opacity);
                        self.add(hash, area, Item::fixed(hash.0, area));
                        if let Some(rect) = changed.filter(|_| width > 0 && height > 0) {
                            let sx = surface.bounds.size.width.0 / width as f32;
                            let sy = surface.bounds.size.height.0 / height as f32;
                            let x0 = surface.bounds.origin.x.0 + rect.x as f32 * sx;
                            let y0 = surface.bounds.origin.y.0 + rect.y as f32 * sy;
                            let changed = Area::new(
                                x0,
                                y0,
                                x0 + rect.width as f32 * sx,
                                y0 + rect.height as f32 * sy,
                            )
                            .dilate(EDGE_SLACK)
                            .intersect(area);
                            let hash = Hash::new(12).u64(slot.id()).u64(generation);
                            self.add(hash, changed, Item::fixed(hash.0, changed));
                        }
                        continue;
                    }
                    // the frame counter: a surface's pixels change without the scene changing
                    let hash = Hash::new(8)
                        .u64(self.frame)
                        .bounds(&surface.bounds)
                        .f32(surface.opacity);
                    self.add(hash, area, Item::fixed(hash.0, area));
                }
            }
            PrimitiveBatch::BackdropFilters(range) => {
                for filter in &scene.backdrop_filters[range.clone()] {
                    // one over a single flat color draws nothing (`reads_flat_color`)
                    if self.stack.is_empty() && reads_flat_color(scene, filter) {
                        continue;
                    }
                    let output = backdrop_output(filter);
                    let hash = Hash::new(9)
                        .bounds(&filter.bounds)
                        .mask(&filter.content_mask)
                        .corners(&filter.corner_radii)
                        .f32(filter.corner_smoothing)
                        .filters(&filter.filters)
                        .f32(filter.opacity);
                    if !skip_backdrops {
                        match self.stack.last_mut() {
                            Some(group) => {
                                group.backdrop_reads = group
                                    .backdrop_reads
                                    .union(backdrop_input(filter))
                                    .union(output)
                            }
                            None => self.backdrops.push((output, backdrop_input(filter))),
                        }
                    }
                    // Hydra patch: it moves with a scroll like any primitive, when all it reads
                    // moved with it (`shift_damage`): the blurred pixels then moved too.
                    let key = Hash::new(9)
                        .f32(filter.bounds.origin.x.0)
                        .f32(filter.bounds.size.width.0)
                        .f32(filter.bounds.size.height.0)
                        .corners(&filter.corner_radii)
                        .f32(filter.corner_smoothing)
                        .filters(&filter.filters)
                        .f32(filter.opacity);
                    let item = Item {
                        key: key.0,
                        hash: 0,
                        y: filter.bounds.origin.y.0,
                        area: output,
                        mask: Area::from_bounds(filter.content_mask.bounds),
                        fades: fades(&filter.content_mask),
                        movable: !skip_backdrops,
                        uniform: None,
                        hole: None,
                        reads: Some(backdrop_input(filter)),
                    };
                    self.add(hash, output, item);
                }
            }
            PrimitiveBatch::FilterBoundary(_) => {}
        }
    }

    /// A sprite drawing an atlas tile removed since the last frame hashes differently every
    /// frame: its id may now hold other pixels.
    fn salt(&self, hash: Hash, tile: &gpui::AtlasTile) -> Hash {
        match self.changed_tiles.get(&tile_id(tile)) {
            Some((changed, drawn)) => {
                drawn.set(self.frame);
                hash.u64(*changed)
            }
            None => hash,
        }
    }

    /// Hash a primitive into the open group, or into the tiles it paints (and the frame's
    /// top-level items).
    fn add(&mut self, hash: Hash, area: Area, mut item: Item) {
        match self.stack.last_mut() {
            Some(group) => group.hash = group.hash.u64(hash.0),
            None => {
                self.paint(hash, area);
                if !area.is_empty() {
                    item.hash = hash.0;
                    self.items.push(item);
                }
            }
        }
    }

    fn paint(&mut self, hash: Hash, area: Area) {
        if area.is_empty() || !area.x0.is_finite() || !area.y0.is_finite() {
            return;
        }
        let tiles = |lo: f32, hi: f32, count: usize| {
            let first = ((lo / TILE as f32).floor().max(0.0) as usize).min(count);
            let last = ((hi / TILE as f32).ceil().max(0.0) as usize).min(count);
            first..last
        };
        let columns = tiles(area.x0, area.x1, self.columns);
        for row in tiles(area.y0, area.y1, self.rows) {
            let start = row * self.columns;
            for tile in &mut self.current[start + columns.start..start + columns.end] {
                *tile = Hash(*tile).u64(hash.0).0;
            }
        }
    }
}

fn tile_id(tile: &gpui::AtlasTile) -> (u32, u32, u32) {
    (
        tile.texture_id.index,
        tile.texture_id.kind as u32,
        tile.tile_id.0,
    )
}

/// An item that can move with a scroll unless it is transformed.
fn movable_item(
    key: Hash,
    y: f32,
    area: Area,
    mask: &ContentMask<ScaledPixels>,
    element_transform: &TransformationMatrix,
) -> Item {
    Item {
        key: key.0,
        hash: 0,
        y,
        area,
        mask: Area::from_bounds(mask.bounds),
        fades: fades(mask),
        movable: *element_transform == TransformationMatrix::unit(),
        uniform: None,
        hole: None,
        reads: None,
    }
}

/// Where a solid quad's pixels are all its fill: inside its borders and its corners' reach,
/// in its clip (none with a transform, a gradient or a fading clip).
fn uniform_inside(quad: &gpui::Quad) -> Option<Area> {
    if quad.background.as_solid().is_none() {
        return None;
    }
    fill_inside(quad)
}

/// Hydra patch: where `quad`'s fill hides what is under it: an opaque solid fill, inside its
/// borders and rounded corners. Not a gradient: its dither adds a little noise to its alpha, so
/// what is under it still shows by a level or two.
fn opaque_inside(quad: &gpui::Quad) -> Option<Area> {
    if !quad.background.is_opaque() || quad.background.as_solid().is_none() {
        return None;
    }
    fill_inside(quad)
}

/// Where `quad` paints its fill alone (inside its borders and rounded corners), when drawn
/// upright and unfaded.
fn fill_inside(quad: &gpui::Quad) -> Option<Area> {
    if quad.element_transform != TransformationMatrix::unit() || fades(&quad.content_mask) {
        return None;
    }
    let r = &quad.corner_radii;
    let w = &quad.border_widths;
    // Hydra patch: a square, borderless quad fills every pixel whose center is inside its bounds
    // and its content mask (no antialiased edge), so it hides exactly those.
    let square = r.top_left.0 + r.top_right.0 + r.bottom_left.0 + r.bottom_right.0 <= 0.0
        && w.top.0 + w.right.0 + w.bottom.0 + w.left.0 <= 0.0;
    if square {
        let inside =
            Area::from_bounds(quad.bounds).intersect(Area::from_bounds(quad.content_mask.bounds));
        return (!inside.is_empty()).then_some(inside);
    }
    let reach = 1.0 + quad.corner_smoothing;
    let top = (r.top_left.0.max(r.top_right.0) * reach).max(w.top.0) + EDGE_CLEARANCE;
    let bottom = (r.bottom_left.0.max(r.bottom_right.0) * reach).max(w.bottom.0) + EDGE_CLEARANCE;
    let left = (r.top_left.0.max(r.bottom_left.0) * reach).max(w.left.0) + EDGE_CLEARANCE;
    let right = (r.top_right.0.max(r.bottom_right.0) * reach).max(w.right.0) + EDGE_CLEARANCE;
    let b = Area::from_bounds(quad.bounds);
    let inside = Area::new(b.x0 + left, b.y0 + top, b.x1 - right, b.y1 - bottom)
        .intersect(Area::from_bounds(quad.content_mask.bounds).dilate(-EDGE_CLEARANCE));
    (!inside.is_empty()).then_some(inside)
}

/// At most `max` boxes covering `areas`: boxes inside others go, overlapping ones merge, then
/// the pair whose union adds the least merges until few enough are left.
fn cluster(areas: Vec<Area>, max: usize, pass_cost: f64) -> Vec<Area> {
    // many boxes (a scroll past a long list): their tiles' runs along each row first, so the
    // merging below stays cheap
    let mut sorted = if areas.len() > CLUSTER_TILE_RUNS_ABOVE {
        tile_runs(&areas)
    } else {
        areas
    };
    sorted.sort_by(|a, b| b.size().total_cmp(&a.size()));
    let mut areas: Vec<Area> = Vec::with_capacity(sorted.len());
    for area in sorted {
        if !areas.iter().any(|kept| kept.contains(&area)) {
            areas.push(area);
        }
    }
    while areas.len() > 1 {
        let mut best: Option<(usize, usize, f64)> = None;
        for i in 0..areas.len() {
            for j in i + 1..areas.len() {
                // pixels the union adds over drawing both (their overlap counted once)
                let overlap = areas[i].intersect(areas[j]).size();
                let cost =
                    areas[i].union(areas[j]).size() - (areas[i].size() + areas[j].size() - overlap);
                if best.is_none_or(|(_, _, best)| cost < best) {
                    best = Some((i, j, cost));
                }
            }
        }
        let Some((i, j, cost)) = best else {
            break;
        };
        // merging is free below what a pass over the scene costs in pixels
        if areas.len() <= max && cost > pass_cost {
            break;
        }
        let merged = areas[i].union(areas[j]);
        areas.swap_remove(j);
        areas[i] = merged;
    }
    areas
}

/// The tiles `areas` touch, as runs along each tile row.
fn tile_runs(areas: &[Area]) -> Vec<Area> {
    let tile = TILE as f32;
    let mut rows: std::collections::BTreeMap<i32, Vec<(i32, i32)>> = Default::default();
    for area in areas.iter().filter(|area| !area.is_empty()) {
        let (c0, c1) = (
            (area.x0 / tile).floor() as i32,
            (area.x1 / tile).ceil() as i32,
        );
        for row in (area.y0 / tile).floor() as i32..(area.y1 / tile).ceil() as i32 {
            rows.entry(row).or_default().push((c0, c1));
        }
    }
    let mut runs = Vec::new();
    for (row, mut spans) in rows {
        spans.sort_unstable();
        let mut current: Option<(i32, i32)> = None;
        for (c0, c1) in spans {
            current = match current {
                Some((s0, s1)) if c0 <= s1 => Some((s0, s1.max(c1))),
                Some((s0, s1)) => {
                    runs.push((row, s0, s1));
                    Some((c0, c1))
                }
                None => Some((c0, c1)),
            };
        }
        if let Some((s0, s1)) = current {
            runs.push((row, s0, s1));
        }
    }
    // rows with the same run stack into one box
    let mut boxes: Vec<Area> = Vec::new();
    for (row, c0, c1) in runs {
        let area = Area::new(
            c0 as f32 * tile,
            row as f32 * tile,
            c1 as f32 * tile,
            (row + 1) as f32 * tile,
        );
        match boxes
            .iter_mut()
            .find(|b| b.x0 == area.x0 && b.x1 == area.x1 && b.y1 == area.y0)
        {
            Some(b) => b.y1 = area.y1,
            None => boxes.push(area),
        }
    }
    boxes
}
