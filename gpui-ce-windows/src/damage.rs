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
//! scene changing.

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
const BLUR_READ_SLACK: f32 = 16.0;
/// The most rectangles a frame redraws (each one runs the scene's draw calls again).
pub(crate) const MAX_RECTS: usize = 4;
/// Redrawing more than this share of the window draws it whole (one pass).
const FULL_SHARE: f64 = 0.8;
/// Primitives that must have moved by the same distance before a region counts as scrolled.
const SHIFT_MIN_MATCHES: u32 = 8;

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
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
}

impl Area {
    fn new(x0: f32, y0: f32, x1: f32, y1: f32) -> Self {
        Self { x0, y0, x1, y1 }
    }

    fn from_bounds(bounds: Bounds<ScaledPixels>) -> Self {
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

    fn contains(&self, other: &Self) -> bool {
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
    fn to_rect(self, width: u32, height: u32) -> Option<RECT> {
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
    // the kernel's reach (3 sigma), three times: the downsample, horizontal and vertical passes
    // each read that far past the previous one's output
    let reach = GAUSSIAN_CUTOFF_STANDARD_DEVIATIONS * radius;
    3.0 * reach + BLUR_READ_SLACK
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
}

impl Item {
    fn fixed(key: u64, area: Area) -> Self {
        Self {
            key,
            y: 0.0,
            area,
            mask: area,
            fades: false,
            movable: false,
            uniform: None,
        }
    }

    /// The parts of its box outside its uniform inside (corners and borders).
    fn edges(&self) -> SmallVec<[Area; 4]> {
        match self.uniform {
            Some(inside) => self.area.minus(inside),
            None => SmallVec::from_slice(&[self.area]),
        }
    }
}

struct OpenGroup {
    hash: Hash,
    /// A backdrop filter inside reads the layers under the group (a snapshot), which partial
    /// redraws don't keep in draw order.
    reads_backdrop: bool,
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
    /// Atlas tiles removed since the last frame (texture index, texture kind, tile id).
    removed_tiles: collections::FxHashSet<(u32, u32, u32)>,
    /// Scratch, reused across frames.
    backdrops: Vec<(Area, Area)>,
    groups_reading_backdrop: Vec<Area>,
    stack: Vec<OpenGroup>,
    /// Why the last [`Damage::Full`] was full (`GPUI_DAMAGE_STATS`).
    pub(crate) full_reason: &'static str,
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
            removed_tiles: Default::default(),
            backdrops: Vec::new(),
            groups_reading_backdrop: Vec::new(),
            stack: Vec::new(),
            full_reason: "",
        }
    }

    /// The canvas no longer holds the last frame (resized, recreated, a failed draw).
    pub(crate) fn invalidate(&mut self) {
        self.valid = false;
    }

    /// The damage of `scene` against the last frame computed here. `atlas_removals`: times the
    /// atlas was cleared; `removed_tiles`: atlas tiles removed since the last frame (a sprite
    /// drawing one of their ids may show other pixels). `skip_backdrops`: backdrop filters
    /// aren't drawn (software rendering), so they read nothing.
    pub(crate) fn compute(
        &mut self,
        scene: &Scene,
        width: u32,
        height: u32,
        atlas_removals: u64,
        removed_tiles: &[gpui::AtlasTile],
        skip_backdrops: bool,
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
        self.removed_tiles.clear();
        self.removed_tiles.extend(removed_tiles.iter().map(tile_id));
        self.frame = self.frame.wrapping_add(1);
        self.current.fill(Hash::SEED);
        self.items.clear();
        self.backdrops.clear();
        self.groups_reading_backdrop.clear();
        self.stack.clear();

        self.hash_scene(scene, skip_backdrops);

        let valid = std::mem::replace(&mut self.valid, true);
        std::mem::swap(&mut self.previous, &mut self.current);
        let damage = if valid {
            self.diff(skip_backdrops)
        } else {
            self.full_reason = reason;
            Damage::Full
        };
        std::mem::swap(&mut self.previous_items, &mut self.items);
        damage
    }

    /// The damage against the last frame. Tiles: `previous` holds this frame's now, `current`
    /// the last frame's. Items: `items` this frame's, `previous_items` the last frame's.
    fn diff(&mut self, skip_backdrops: bool) -> Damage {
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
        let mut areas = match self.find_shift(window, skip_backdrops) {
            Some((dy, region)) => {
                let shifted = region
                    .offset_y(-(dy as f32))
                    .intersect(region)
                    .offset_y(dy as f32);
                match shifted.to_rect(self.width, self.height) {
                    Some(area) => {
                        shift = Some(Shift { area, dy });
                        let mut areas = self.shift_damage(dy, region, shifted);
                        // changes outside the scrolled region, as without a scroll
                        for run in &dirty {
                            areas.extend(run.minus(region));
                        }
                        areas
                    }
                    None => dirty,
                }
            }
            None => dirty,
        };

        // A backdrop filter whose input changed is drawn again over everything it reads, so
        // what it reads is this frame's, in draw order. That can reach another one's input.
        for _ in 0..8 {
            let before = areas.len();
            for (_, input) in &self.backdrops {
                if areas.iter().any(|area| area.intersects(input))
                    && !areas.iter().any(|area| area.contains(input))
                {
                    areas.push(*input);
                }
            }
            if areas.len() == before {
                break;
            }
        }
        if self
            .groups_reading_backdrop
            .iter()
            .any(|group| areas.iter().any(|area| area.intersects(group)))
        {
            self.full_reason = "group reading a backdrop";
            return Damage::Full;
        }

        let areas = cluster(
            areas
                .into_iter()
                .map(|area| area.intersect(window))
                .filter(|area| !area.is_empty())
                .collect(),
            MAX_RECTS,
        );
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
            self.full_reason = "changes cover the window";
            return Damage::Full;
        }
        Damage::Partial(Frame { rects, shift })
    }

    /// A region whose content moved by one whole-pixel distance: the distance most moved
    /// primitives share, and the unmoved clip most of them are in.
    fn find_shift(&self, window: Area, skip_backdrops: bool) -> Option<(i32, Area)> {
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
        let (&dy, &count) = distances.iter().max_by_key(|(_, count)| **count)?;
        if count < SHIFT_MIN_MATCHES {
            return None;
        }

        // the scroller: the clip that stayed put around the most of what moved by `dy`
        let mut clips: FxHashMap<[i32; 4], u32> = FxHashMap::default();
        for item in self.items.iter().filter(|item| item.movable) {
            let Some(previous) = by_key.get(&item.key) else {
                continue;
            };
            let moved = previous.iter().any(|&index| {
                let old = &self.previous_items[index];
                (item.y - old.y - dy as f32).abs() < 0.01 && old.mask.same(&item.mask)
            });
            if moved {
                let m = item.mask;
                *clips
                    .entry([
                        m.x0.round() as i32,
                        m.y0.round() as i32,
                        m.x1.round() as i32,
                        m.y1.round() as i32,
                    ])
                    .or_default() += 1;
            }
        }
        let (clip, &count) = clips.iter().max_by_key(|(_, count)| **count)?;
        if count < SHIFT_MIN_MATCHES {
            return None;
        }
        let region = Area::new(
            clip[0] as f32,
            clip[1] as f32,
            clip[2] as f32,
            clip[3] as f32,
        )
        .intersect(window)
        .inner_pixels();
        if region.x1 - region.x0 < TILE as f32 || region.y1 - region.y0 <= dy.abs() as f32 + 16.0 {
            return None;
        }
        // more of what is in the region moved than stayed
        let (mut moved, mut stayed) = (0u32, 0u32);
        for item in self
            .items
            .iter()
            .filter(|item| item.movable && item.area.intersects(&region))
        {
            let Some(previous) = by_key.get(&item.key) else {
                continue;
            };
            let distance = |index: &usize| item.y - self.previous_items[*index].y;
            if previous.iter().any(|index| distance(index).abs() < 0.01) {
                stayed += 1;
            } else if previous
                .iter()
                .any(|index| (distance(index) - dy as f32).abs() < 0.01)
            {
                moved += 1;
            }
        }
        if moved < SHIFT_MIN_MATCHES || moved < stayed {
            return None;
        }
        // what a backdrop filter over the region reads isn't a plain move
        if !skip_backdrops
            && self
                .backdrops
                .iter()
                .any(|(_, input)| input.intersects(&region))
        {
            return None;
        }
        if self
            .groups_reading_backdrop
            .iter()
            .any(|group| group.intersects(&region))
        {
            return None;
        }
        Some((dy, region))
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

        for item in &self.items {
            if !item.area.intersects(&region) {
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
                        })
                    });
                if let Some(found) = found {
                    used[found] = true;
                    continue;
                }
            }
            // a fill that stayed put: only its corners and borders differ from shifted pixels
            if item.uniform.is_some() {
                let found = by_place.get(&place(item.key, item.y)).and_then(|list| {
                    list.iter()
                        .copied()
                        .find(|&index| !used[index] && self.previous_items[index].uniform.is_some())
                });
                if let Some(found) = found {
                    used[found] = true;
                    let old = &self.previous_items[found];
                    areas.extend(item.edges().into_iter().map(|edge| edge.intersect(shifted)));
                    areas.extend(
                        old.edges()
                            .into_iter()
                            .map(|edge| edge.offset_y(dy).intersect(shifted)),
                    );
                    continue;
                }
            }
            areas.push(item.area.intersect(region));
        }
        // what didn't move with the content left its old pixels behind, shifted
        for (index, old) in self.previous_items.iter().enumerate() {
            if !used[index] {
                areas.push(old.area.offset_y(dy).intersect(shifted));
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
                        reads_backdrop: false,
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
                    if group.reads_backdrop {
                        self.groups_reading_backdrop.push(output);
                    }
                    match self.stack.last_mut() {
                        Some(parent) => {
                            parent.hash = parent.hash.u64(group.hash.0);
                            parent.reads_backdrop |= group.reads_backdrop;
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
                    let area = Area::from_bounds(shadow.bounds)
                        .dilate(
                            GAUSSIAN_CUTOFF_STANDARD_DEVIATIONS * shadow.blur_radius.0 + EDGE_SLACK,
                        )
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
                    let item = movable_item(
                        key,
                        shadow.bounds.origin.y.0,
                        area,
                        &shadow.content_mask,
                        &shadow.element_transform,
                    );
                    self.add(hash, area, item);
                }
            }
            PrimitiveBatch::Quads { range, .. } => {
                type T = gpui::Quad;
                for quad in &scene.quads[range.clone()] {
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
                    for vertex in &path.vertices {
                        hash = hash
                            .f32(vertex.xy_position.x.0)
                            .f32(vertex.xy_position.y.0)
                            .f32(vertex.st_position.x)
                            .f32(vertex.st_position.y)
                            .bounds(&vertex.content_mask.bounds);
                    }
                    self.add(hash, area, Item::fixed(hash.0, area));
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
                            Some(group) => group.reads_backdrop = true,
                            None => self.backdrops.push((output, backdrop_input(filter))),
                        }
                    }
                    self.add(hash, output, Item::fixed(hash.0, output));
                }
            }
            PrimitiveBatch::FilterBoundary(_) => {}
        }
    }

    /// A sprite drawing an atlas tile removed since the last frame hashes differently every
    /// frame: its id may now hold other pixels.
    fn salt(&self, hash: Hash, tile: &gpui::AtlasTile) -> Hash {
        if self.removed_tiles.contains(&tile_id(tile)) {
            hash.u64(self.frame)
        } else {
            hash
        }
    }

    /// Hash a primitive into the open group, or into the tiles it paints (and the frame's
    /// top-level items).
    fn add(&mut self, hash: Hash, area: Area, item: Item) {
        match self.stack.last_mut() {
            Some(group) => group.hash = group.hash.u64(hash.0),
            None => {
                self.paint(hash, area);
                if !area.is_empty() {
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
        y,
        area,
        mask: Area::from_bounds(mask.bounds),
        fades: fades(mask),
        movable: *element_transform == TransformationMatrix::unit(),
        uniform: None,
    }
}

/// Where a solid quad's pixels are all its fill: inside its borders and its corners' reach,
/// in its clip (none with a transform, a gradient or a fading clip).
fn uniform_inside(quad: &gpui::Quad) -> Option<Area> {
    if quad.element_transform != TransformationMatrix::unit()
        || quad.background.as_solid().is_none()
        || fades(&quad.content_mask)
    {
        return None;
    }
    let r = &quad.corner_radii;
    let w = &quad.border_widths;
    let reach = 1.0 + quad.corner_smoothing;
    let top = (r.top_left.0.max(r.top_right.0) * reach).max(w.top.0) + 1.0;
    let bottom = (r.bottom_left.0.max(r.bottom_right.0) * reach).max(w.bottom.0) + 1.0;
    let left = (r.top_left.0.max(r.bottom_left.0) * reach).max(w.left.0) + 1.0;
    let right = (r.top_right.0.max(r.bottom_right.0) * reach).max(w.right.0) + 1.0;
    let b = Area::from_bounds(quad.bounds);
    let inside = Area::new(b.x0 + left, b.y0 + top, b.x1 - right, b.y1 - bottom)
        .intersect(Area::from_bounds(quad.content_mask.bounds).dilate(-1.0));
    (!inside.is_empty()).then_some(inside)
}

/// At most `max` boxes covering `areas`: boxes inside others go, overlapping ones merge, then
/// the pair whose union adds the least merges until few enough are left.
fn cluster(areas: Vec<Area>, max: usize) -> Vec<Area> {
    // many boxes (a scroll past a long list): their tiles' runs along each row first, so the
    // merging below stays cheap
    let mut sorted = if areas.len() > 32 {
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
                let cost = if areas[i].intersects(&areas[j]) {
                    -1.0
                } else {
                    areas[i].union(areas[j]).size() - areas[i].size() - areas[j].size()
                };
                if best.is_none_or(|(_, _, best)| cost < best) {
                    best = Some((i, j, cost));
                }
            }
        }
        let Some((i, j, cost)) = best else {
            break;
        };
        if areas.len() <= max && cost > 0.0 {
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
