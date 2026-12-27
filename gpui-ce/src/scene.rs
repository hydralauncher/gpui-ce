// todo("windows"): remove
#![cfg_attr(windows, allow(dead_code))]

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    AtlasTextureId, AtlasTile, Background, Bounds, ContentMask, Corners, Edges, Pixels, Point,
    Radians, ScaledFilter, ScaledPixels, Size, bounds_tree::BoundsTree, point,
};
use smallvec::SmallVec;
use std::{
    fmt::Debug,
    iter::Peekable,
    ops::{Add, Range, Sub},
    slice,
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};

mod plan;
pub use plan::*;
mod abi;
#[doc(hidden)]
pub use abi::{SCENE_BUFFER_LAYOUTS, SceneBufferLayout};

/// A [`PathVertex`] in scaled pixels.
#[allow(non_camel_case_types, unused)]
pub type PathVertex_ScaledPixels = PathVertex<ScaledPixels>;

/// The order in which primitives are drawn. Lower values are drawn first.
pub type DrawOrder = u32;

pub(crate) const DEFAULT_BORDER_DASHED_LENGTH: f32 = 2.0;
pub(crate) const DEFAULT_BORDER_DASHED_GAP: f32 = 1.0;

/// A `bool` stored as a four-byte integer, so its layout matches the GPU's view of it.
///
/// Scene structs use this instead of [`bool`] for flags that the shaders read. Convert with
/// [`ShaderBool::from`]. [`Underline::wavy`], [`Shadow::inset`] and [`PolychromeSprite::grayscale`]
/// are `ShaderBool`s.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(u32)]
pub enum ShaderBool {
    /// The flag is disabled.
    #[default]
    Disabled = 0,
    /// The flag is enabled.
    Enabled = 1,
}

impl ShaderBool {
    /// Returns `true` if this flag is [`ShaderBool::Enabled`].
    pub fn is_enabled(self) -> bool {
        self == Self::Enabled
    }
}

impl From<bool> for ShaderBool {
    fn from(value: bool) -> Self {
        if value { Self::Enabled } else { Self::Disabled }
    }
}

/// The primitives painted for one frame, ready for a renderer to consume.
///
/// [`crate::Window`] fills a scene while it paints. You rarely create one yourself, but it is
/// public so tests and custom renderers can inspect the result. Add primitives with
/// [`Scene::insert_primitive`] in paint order, then call [`Scene::finish`] before reading the
/// renderer-facing vectors: `finish` sorts them by draw order and compiles the render plan.
///
/// # Examples
///
/// ```
/// # use gpui::{Bounds, ContentMask, Quad, Scene, ScaledPixels, point, rgb, size};
/// let bounds = Bounds {
///     origin: point(ScaledPixels(0.), ScaledPixels(0.)),
///     size: size(ScaledPixels(100.), ScaledPixels(40.)),
/// };
/// let mut scene = Scene::default();
/// scene.insert_primitive(Quad {
///     bounds,
///     content_mask: ContentMask { bounds, ..Default::default() },
///     background: rgb(0x2563eb).into(),
///     ..Default::default()
/// });
/// scene.finish();
/// assert_eq!(scene.quads.len(), 1);
/// ```
#[derive(Default)]
pub struct Scene {
    pub(crate) paint_operations: Vec<PaintOperation>,
    primitive_bounds: BoundsTree<ScaledPixels>,
    layer_stack: Vec<Option<DrawOrder>>,
    filter_depth: usize,
    /// [`Shadow`] primitives. Sorted by draw order after [`Scene::finish`].
    pub shadows: Vec<Shadow>,
    /// [`Quad`] primitives. Sorted by draw order after [`Scene::finish`].
    pub quads: Vec<Quad>,
    /// [`Path`] primitives. A [`PathId`] is the index the path had when it was inserted, which
    /// [`Scene::finish`] can change by sorting this vector.
    pub paths: Vec<Path<ScaledPixels>>,
    /// [`Underline`] primitives. Sorted by draw order after [`Scene::finish`].
    pub underlines: Vec<Underline>,
    /// Single-color sprites, such as icons and glyph masks.
    pub monochrome_sprites: Vec<MonochromeSprite>,
    /// Glyphs drawn with subpixel anti-aliasing.
    pub subpixel_sprites: Vec<SubpixelSprite>,
    /// Full-color sprites, such as images and color emoji.
    pub polychrome_sprites: Vec<PolychromeSprite>,
    /// [`crate::PaintSurface`] primitives, such as video frames.
    pub surfaces: Vec<PaintSurface>,
    surface_opacities: Vec<f32>,
    /// [`crate::BackdropFilter`] primitives.
    pub backdrop_filters: Vec<BackdropFilter>,
    /// Start and end markers of content-filter groups. They always come in matched pairs.
    pub filter_boundaries: Vec<FilterBoundary>,
    render_plan: ScenePlan,
    is_finished: bool,
    /// Hydra patch: element opacity multiplied into every primitive painted
    /// inside it (cumulative values, innermost last).
    opacity_stack: Vec<f32>,
    /// Hydra patch: the element transforms around what is being painted
    /// (window-space totals in scaled pixels, innermost last).
    transform_stack: Vec<TransformationMatrix>,
    /// Hydra patch: the opacity groups being painted
    /// ([`Scene::push_opacity_group`]), innermost last.
    opacity_groups: Vec<OpacityGroup>,
    /// Hydra patch: Chromium's LCD text rule (`Window::set_chromium_lcd_text`).
    /// The composited layers being painted, innermost last (the window's root
    /// layer first), each with the window-space boxes painted opaque in it so far.
    lcd_layers: Vec<LcdLayer>,
    /// Hydra patch: `opacity_stack` without the composited opacities (the
    /// LCD text rule's view).
    lcd_opacity_stack: Vec<f32>,
    movable: Option<MovableSprite>,
}

static NEXT_MOVABLE_ID: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy, Debug)]
pub(crate) struct MovableSprite {
    id: usize,
    clip: Bounds<ScaledPixels>,
}

impl MovableSprite {
    pub(crate) fn new(clip: Bounds<ScaledPixels>) -> Self {
        Self {
            id: NEXT_MOVABLE_ID.fetch_add(1, Relaxed),
            clip,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct MovablePlace {
    id: usize,
    sprite: usize,
    operation: usize,
}

/// Hydra patch: a composited layer of the LCD text rule.
#[derive(Default)]
struct LcdLayer {
    /// The window-space boxes painted opaque in it so far.
    opaque: Vec<Bounds<ScaledPixels>>,
    /// Text in it stays grayscale whatever is under it.
    grayscale: bool,
}

/// Hydra patch: an opacity group being painted.
struct OpacityGroup {
    /// Its start marker's index in `filter_boundaries`.
    boundary: usize,
    /// Its start marker's index in `paint_operations`.
    operation: usize,
    /// What it painted so far, in window space.
    painted: Option<Bounds<ScaledPixels>>,
    /// A mask group's mask (window space), kept on its markers.
    mask: Option<ContentMask<ScaledPixels>>,
    /// A transform group's total transform (its children paint untransformed)
    /// and the window-space clip in effect around it.
    transform: Option<(TransformationMatrix, Bounds<ScaledPixels>)>,
}

impl OpacityGroup {
    fn add(&mut self, bounds: Bounds<ScaledPixels>) {
        if bounds.is_empty() {
            return;
        }
        self.painted = Some(match self.painted {
            Some(painted) => painted.union(&bounds),
            None => bounds,
        });
    }
}

impl Scene {
    /// Hydra patch: copies what a renderer reads of this finished scene into `copy`, reusing its
    /// buffers.
    pub fn copy_drawn_into(&self, copy: &mut Scene) {
        copy.shadows.clone_from(&self.shadows);
        copy.quads.clone_from(&self.quads);
        copy.paths.clone_from(&self.paths);
        copy.underlines.clone_from(&self.underlines);
        copy.monochrome_sprites.clone_from(&self.monochrome_sprites);
        copy.subpixel_sprites.clone_from(&self.subpixel_sprites);
        copy.polychrome_sprites.clone_from(&self.polychrome_sprites);
        copy.surfaces.clone_from(&self.surfaces);
        copy.backdrop_filters.clone_from(&self.backdrop_filters);
        copy.filter_boundaries.clone_from(&self.filter_boundaries);
        copy.render_plan.clone_from(&self.render_plan);
        copy.is_finished = self.is_finished;
    }

    /// Hydra patch: paint what follows into an offscreen group that is
    /// composited once at `opacity` (times any per-primitive opacity around
    /// it), as a browser composites an element with `opacity`: overlapping
    /// children don't show through each other while it fades. The children
    /// draw opaque into the group; text inside is grayscale (an offscreen
    /// target has no backdrop to resolve subpixel coverage against). The group
    /// covers what its children painted (shadows and overflow included), set
    /// when it ends; `viewport` (window space) orders its start marker.
    pub(crate) fn push_opacity_group(&mut self, opacity: f32, viewport: Bounds<ScaledPixels>) {
        let outer = self.opacity_stack.last().copied().unwrap_or(1.0);
        let group = OpacityGroup {
            boundary: self.filter_boundaries.len(),
            operation: self.paint_operations.len(),
            painted: None,
            mask: None,
            transform: None,
        };
        self.insert_prepared(Primitive::FilterBoundary(FilterBoundary {
            order: 0,
            bounds: viewport,
            content_mask: ContentMask {
                bounds: viewport,
                ..Default::default()
            },
            corner_radii: Corners::default(),
            corner_smoothing: 0.0,
            filters: SmallVec::new(),
            opacity: (opacity * outer).clamp(0.0, 1.0),
            is_start: true,
            transform: None,
        }));
        self.opacity_groups.push(group);
        self.opacity_stack.push(1.0);
    }

    /// Hydra patch: paint what follows into an offscreen group composited
    /// once through `mask` (window space, its fades included), as a browser
    /// applies `mask-image` to an element's whole picture: stacked children
    /// don't show through each other inside the fade. Ended by
    /// [`Scene::pop_opacity_group`]; the group composites at the opacity
    /// around it.
    pub(crate) fn push_mask_group(
        &mut self,
        mask: ContentMask<ScaledPixels>,
        viewport: Bounds<ScaledPixels>,
    ) {
        self.push_opacity_group(1.0, viewport);
        if let Some(group) = self.opacity_groups.last_mut() {
            group.mask = Some(mask);
        }
    }

    /// Hydra patch: paint what follows untransformed into an offscreen group
    /// that is composited once through `transform` (the total element
    /// transform, scaled pixels), as Chromium rasters a layer in its own space
    /// and draws it through its transform: the group's pixels are sampled a
    /// second time on the way. `clip` is the window-space clip around it. The
    /// caller paints the children with the unit transform; ended by
    /// [`Scene::pop_opacity_group`].
    pub(crate) fn push_transform_group(
        &mut self,
        transform: TransformationMatrix,
        clip: Bounds<ScaledPixels>,
        viewport: Bounds<ScaledPixels>,
    ) {
        self.push_opacity_group(1.0, viewport);
        if let Some(group) = self.opacity_groups.last_mut() {
            group.transform = Some((transform, clip));
        }
    }

    /// Hydra patch: ends the innermost [`Scene::push_opacity_group`]: its
    /// markers take the device-pixel box of what it painted.
    pub(crate) fn pop_opacity_group(&mut self) {
        self.opacity_stack.pop();
        let Some(group) = self.opacity_groups.pop() else {
            return;
        };
        let painted = group.painted.map(round_out).unwrap_or_default();
        // a transform group composites its (untransformed) picture through
        // the transform, over the box that picture covers on screen
        let (bounds, group_transform) = match group.transform {
            Some((matrix, clip)) => {
                let corners = [
                    painted.origin,
                    painted.top_right(),
                    painted.bottom_left(),
                    painted.bottom_right(),
                ]
                .map(|p| matrix.apply_scaled(p));
                let (mut lo, mut hi) = (corners[0], corners[0]);
                for p in &corners[1..] {
                    lo = point(lo.x.min(p.x), lo.y.min(p.y));
                    hi = point(hi.x.max(p.x), hi.y.max(p.y));
                }
                let screen = round_out(Bounds::from_corners(lo, hi)).intersect(&clip);
                (
                    screen,
                    Some(GroupTransform {
                        matrix,
                        source: painted,
                    }),
                )
            }
            None => (painted, None),
        };
        // a mask group composites through its mask (the renderer fades it)
        let content_mask = group.mask.clone().unwrap_or(ContentMask {
            bounds,
            ..Default::default()
        });
        let mut end = None;
        if let Some(start) = self.filter_boundaries.get_mut(group.boundary) {
            start.bounds = bounds;
            start.content_mask = content_mask.clone();
            start.transform = group_transform;
            end = Some(FilterBoundary {
                is_start: false,
                ..start.clone()
            });
        }
        if let Some(PaintOperation::Primitive(Primitive::FilterBoundary(start))) =
            self.paint_operations.get_mut(group.operation)
        {
            start.bounds = bounds;
            start.content_mask = content_mask;
            start.transform = group_transform;
        }
        if let Some(parent) = self.opacity_groups.last_mut() {
            parent.add(bounds);
        }
        if let Some(end) = end {
            self.insert_prepared(Primitive::FilterBoundary(end));
        }
    }

    /// Hydra patch: the per-primitive opacity what is painted now receives.
    pub(crate) fn element_opacity(&self) -> f32 {
        self.opacity_stack.last().copied().unwrap_or(1.0)
    }

    /// Hydra patch: an open opacity group covers `primitive`, whose clipped
    /// window-space box is `screen`.
    fn track_opacity_group(&mut self, primitive: &Primitive, screen: Bounds<ScaledPixels>) {
        let Some(group) = self.opacity_groups.last_mut() else {
            return;
        };
        match primitive {
            // A nested opacity group adds its box when it ends.
            Primitive::FilterBoundary(boundary) if boundary.filters.is_empty() => {}
            Primitive::FilterBoundary(boundary) if !boundary.is_start => {}
            // A drop shadow's blur reaches three deviations past its box.
            Primitive::Shadow(shadow) if !shadow.inset.is_enabled() => {
                let margin = ScaledPixels(3.0 * shadow.blur_radius.0.max(0.0));
                let blurred = shadow
                    .bounds
                    .dilate(margin)
                    .intersect(&shadow.content_mask.bounds);
                group.add(primitive.to_screen(blurred));
            }
            _ => group.add(screen),
        }
    }

    /// Hydra patch: paint what follows through `transform`, a total
    /// Hydra patch: paint what follows through `transform`, a total
    /// (element space to window space, scaled pixels) that already includes
    /// any enclosing transform.
    pub(crate) fn push_transform(&mut self, transform: TransformationMatrix) {
        self.transform_stack.push(transform);
    }

    /// Hydra patch: ends the innermost `push_transform`.
    pub(crate) fn pop_transform(&mut self) {
        self.transform_stack.pop();
    }

    /// Hydra patch: the element transform primitives inserted now receive.
    pub(crate) fn current_transform(&self) -> Option<TransformationMatrix> {
        self.transform_stack
            .last()
            .copied()
            .filter(|transform| !transform.is_unit())
    }

    /// Hydra patch: paint what follows at `opacity` (times any enclosing one).
    pub(crate) fn push_opacity(&mut self, opacity: f32) {
        let current = self.opacity_stack.last().copied().unwrap_or(1.0);
        self.opacity_stack.push(current * opacity.clamp(0.0, 1.0));
        let lcd = self.lcd_opacity();
        self.lcd_opacity_stack.push(lcd * opacity.clamp(0.0, 1.0));
    }

    /// Hydra patch: [`Scene::push_opacity`] for an opacity Chromium applies in
    /// the compositor, after rastering the content opaque: the LCD text rule
    /// doesn't see it.
    pub(crate) fn push_composited_opacity(&mut self, opacity: f32) {
        let current = self.opacity_stack.last().copied().unwrap_or(1.0);
        self.opacity_stack.push(current * opacity.clamp(0.0, 1.0));
        let lcd = self.lcd_opacity();
        self.lcd_opacity_stack.push(lcd);
    }

    /// Hydra patch: ends the innermost `push_opacity` or `push_composited_opacity`.
    pub(crate) fn pop_opacity(&mut self) {
        self.opacity_stack.pop();
        self.lcd_opacity_stack.pop();
    }

    /// Hydra patch: the opacity the LCD text rule sees (composited opacities
    /// left out).
    pub(crate) fn lcd_opacity(&self) -> f32 {
        self.lcd_opacity_stack.last().copied().unwrap_or(1.0)
    }

    /// Hydra patch: what follows is painted into a new composited layer (LCD
    /// text rule): nothing in it is opaque yet. A `grayscale` layer keeps all
    /// its text grayscale.
    pub(crate) fn push_lcd_layer(&mut self, grayscale: bool) {
        if self.lcd_layers.is_empty() {
            self.lcd_layers.push(LcdLayer::default());
        }
        self.lcd_layers.push(LcdLayer {
            opaque: Vec::new(),
            grayscale,
        });
    }

    /// Hydra patch: ends the innermost `push_lcd_layer`.
    pub(crate) fn pop_lcd_layer(&mut self) {
        if self.lcd_layers.len() > 1 {
            self.lcd_layers.pop();
        }
    }

    /// Hydra patch: `bounds` (window space) was painted opaque in the current
    /// layer.
    pub(crate) fn note_lcd_opaque(&mut self, bounds: Bounds<ScaledPixels>) {
        if bounds.is_empty() {
            return;
        }
        if self.lcd_layers.is_empty() {
            self.lcd_layers.push(LcdLayer::default());
        }
        if let Some(layer) = self.lcd_layers.last_mut()
            && !layer.grayscale
        {
            layer.opaque.push(bounds);
        }
    }

    /// Hydra patch: whether `bounds` (window space) lies inside a box painted
    /// opaque earlier in the current layer.
    pub(crate) fn is_on_lcd_opaque(&self, bounds: Bounds<ScaledPixels>) -> bool {
        self.lcd_layers.last().is_some_and(|layer| {
            layer.opaque.iter().rev().any(|opaque| {
                opaque.origin.x <= bounds.origin.x
                    && opaque.origin.y <= bounds.origin.y
                    && opaque.origin.x + opaque.size.width >= bounds.origin.x + bounds.size.width
                    && opaque.origin.y + opaque.size.height
                        >= bounds.origin.y + bounds.size.height
            })
        })
    }

    /// Removes every primitive and resets the scene so that it can be painted again.
    ///
    /// The vectors keep their capacity, so a scene that is cleared and refilled each frame
    /// reuses its allocations.
    pub fn clear(&mut self) {
        self.opacity_stack.clear();
        self.opacity_groups.clear();
        self.lcd_layers.clear();
        self.lcd_opacity_stack.clear();
        self.movable = None;
        self.transform_stack.clear();
        self.paint_operations.clear();
        self.primitive_bounds.clear();
        self.layer_stack.clear();
        self.filter_depth = 0;
        self.paths.clear();
        self.shadows.clear();
        self.quads.clear();
        self.underlines.clear();
        self.monochrome_sprites.clear();
        self.subpixel_sprites.clear();
        self.polychrome_sprites.clear();
        self.surfaces.clear();
        self.surface_opacities.clear();
        self.backdrop_filters.clear();
        self.filter_boundaries.clear();
        self.render_plan.clear();
        self.is_finished = false;
    }

    /// Returns the number of paint operations in this scene, including layer boundaries.
    pub fn len(&self) -> usize {
        self.paint_operations.len()
    }

    pub(crate) fn set_movable(&mut self, movable: Option<MovableSprite>) {
        self.movable = movable;
    }

    pub(crate) fn movable_painted_at(
        &self,
        operation: usize,
    ) -> Option<(PolychromeSprite, MovablePlace)> {
        match self.paint_operations.get(operation..)? {
            [
                PaintOperation::Movable(movable),
                PaintOperation::Primitive(Primitive::PolychromeSprite(sprite)),
                ..,
            ] => Some((
                *sprite,
                MovablePlace {
                    id: movable.id,
                    sprite: self.polychrome_sprites.len().saturating_sub(1),
                    operation,
                },
            )),
            _ => None,
        }
    }

    pub(crate) fn replace_movable(
        &mut self,
        new: PolychromeSprite,
        place: &mut MovablePlace,
    ) -> bool {
        let id = place.id;
        let is_painted = |operation: &PaintOperation| matches!(operation, PaintOperation::Movable(movable) if movable.id == id);
        let operations = &mut self.paint_operations;
        if !operations.get(place.operation).is_some_and(is_painted) {
            let Some(found) = operations.iter().position(is_painted) else {
                return false;
            };
            place.operation = found;
        }
        let Some(PaintOperation::Primitive(Primitive::PolychromeSprite(painted))) =
            operations.get_mut(place.operation + 1)
        else {
            return false;
        };
        let old = *painted;
        let is_old = |sprite: &PolychromeSprite| {
            sprite.order == old.order
                && sprite.tile.texture_id == old.tile.texture_id
                && sprite.tile.tile_id == old.tile.tile_id
                && sprite.bounds == old.bounds
                && sprite.element_transform == old.element_transform
                && sprite.content_mask == old.content_mask
                && sprite.opacity == old.opacity
        };
        let sprites = &mut self.polychrome_sprites;
        if !sprites.get(place.sprite).is_some_and(is_old) {
            let Some(found) = sprites.iter().position(is_old) else {
                return false;
            };
            place.sprite = found;
        }
        let new = PolychromeSprite {
            order: old.order,
            ..new
        };
        *painted = new;
        sprites[place.sprite] = new;
        true
    }

    /// Starts a layer. Every primitive inserted until the matching [`Scene::pop_layer`] receives
    /// the layer's draw order, so the layer's contents are not interleaved with surrounding
    /// primitives. Within a layer, the renderer still groups work by primitive type.
    ///
    /// [`crate::Window::paint_layer`] calls this for you.
    pub fn push_layer(&mut self, bounds: Bounds<ScaledPixels>) {
        self.is_finished = false;
        // Hydra patch: the layer orders against what it covers on screen.
        let bounds = match self.current_transform() {
            Some(transform) => transformed_bounds(bounds, transform),
            None => bounds,
        };
        self.push_prepared_layer(bounds);
    }

    /// Hydra patch: [`Scene::push_layer`] with window-space `bounds`.
    fn push_prepared_layer(&mut self, bounds: Bounds<ScaledPixels>) {
        self.is_finished = false;
        let order = self.primitive_bounds.insert(bounds);
        self.layer_stack.push(Some(order));
        self.paint_operations
            .push(PaintOperation::StartLayer(bounds));
    }

    /// Ends the layer started by the most recent [`Scene::push_layer`]. The scene does not check
    /// that the calls are balanced, so callers must keep the nesting correct.
    pub fn pop_layer(&mut self) {
        self.is_finished = false;
        self.layer_stack.pop();
        self.paint_operations.push(PaintOperation::EndLayer);
    }

    /// Makes every primitive inserted after this call draw above every primitive inserted before it.
    ///
    /// Use this to put overlays, such as tooltips and drag images, above the rest of the scene. The
    /// renderer draws primitives in ascending draw order.
    pub fn raise_order_floor(&mut self) {
        self.is_finished = false;
        let floor = self.primitive_bounds.max_order() + 1;
        self.primitive_bounds.set_order_floor(floor);
    }

    pub(crate) fn is_in_filter_group(&self) -> bool {
        self.filter_depth > 0
    }

    /// Adds a primitive in paint order and assigns it a draw order.
    ///
    /// A primitive whose bounds are empty after clipping to its content mask is dropped. A
    /// transformed sprite is clipped by its transformed bounds. Filter boundaries are never
    /// dropped. Inside a layer started with [`Scene::push_layer`], the primitive takes the layer's
    /// draw order. Otherwise it takes one more than the highest draw order of any primitive that
    /// it overlaps, so it draws above them. In either case the order is at least the floor set by
    /// [`Scene::raise_order_floor`].
    ///
    /// # Examples
    ///
    /// ```
    /// # use gpui::{Bounds, Quad, Scene, ScaledPixels, point, size};
    /// let mut scene = Scene::default();
    /// let bounds = Bounds {
    ///     origin: point(ScaledPixels(0.), ScaledPixels(0.)),
    ///     size: size(ScaledPixels(100.), ScaledPixels(40.)),
    /// };
    /// // The default content mask is empty, so this quad is clipped away.
    /// scene.insert_primitive(Quad { bounds, ..Default::default() });
    /// scene.finish();
    /// assert!(scene.quads.is_empty());
    /// ```
    pub fn insert_primitive(&mut self, primitive: impl Into<Primitive>) {
        let mut primitive = primitive.into();
        if let Some(&fade) = self.opacity_stack.last()
            && fade < 1.0
        {
            primitive.fade(fade);
        }
        // Hydra patch: an element transform rides in the primitive (applied in
        // the vertex shader) or, for the kinds drawn from window-space data
        // (paths, surfaces, filters), is applied to their bounds here.
        if let Some(transform) = self.current_transform() {
            primitive.apply_element_transform(transform);
        }
        if let Primitive::BackdropFilter(filter) = &mut primitive {
            soften_small_backdrop_blur(filter);
        }
        self.insert_prepared(primitive);
    }

    /// Hydra patch: [`Scene::insert_primitive`] for a primitive whose opacity
    /// and element transform are already applied (replayed output).
    fn insert_prepared(&mut self, mut primitive: Primitive) {
        self.is_finished = false;

        // Cached glyph batches may have been recorded outside isolation. The monochrome
        // pipeline also accepts RGB atlas masks and provides a scalar-alpha fallback.
        // Hydra patch: so does rotated text (subpixel coverage only lines up with
        // an unrotated pixel grid).
        if let Primitive::SubpixelSprite(sprite) = primitive
            && (self.is_in_filter_group() || sprite.element_transform.rotates())
        {
            primitive = Primitive::MonochromeSprite(MonochromeSprite {
                order: sprite.order,
                padding: sprite.padding,
                bounds: sprite.bounds,
                content_mask: sprite.content_mask,
                color: sprite.color,
                tile: sprite.tile,
                transformation: sprite.transformation,
                element_transform: sprite.element_transform,
            });
        }

        let movable = self.movable.take();
        let clipped_bounds = match movable {
            Some(movable) => movable.clip,
            None => primitive
                .paint_bounds()
                .intersect(&primitive.content_mask().bounds),
        };

        // Isolation boundaries stay paired even when their clipped region is empty.
        // Each marker sorts above prior content, and its order floor keeps following
        // content inside the intended group or after its closing marker.
        let is_filter_boundary = matches!(primitive, Primitive::FilterBoundary(_));

        if clipped_bounds.is_empty() && !is_filter_boundary {
            return;
        }
        // Hydra patch: draw order follows what the primitive covers on screen.
        let clipped_bounds = match movable {
            Some(movable) => movable.clip,
            None => primitive.to_screen(clipped_bounds),
        };
        if !self.opacity_groups.is_empty() {
            self.track_opacity_group(&primitive, clipped_bounds);
        }

        let order = if is_filter_boundary {
            let order_bounds = if clipped_bounds.is_empty() {
                *primitive.bounds()
            } else {
                clipped_bounds
            };
            self.primitive_bounds.insert_above_all(order_bounds)
        } else {
            self.layer_stack
                .last()
                .copied()
                .flatten()
                .unwrap_or_else(|| self.primitive_bounds.insert(clipped_bounds))
        };
        self.paint_operations
            .extend(movable.map(PaintOperation::Movable));
        self.push_ordered(primitive, order);
    }

    /// Stores `primitive` at `order`, updating the filter-group bookkeeping a marker carries.
    fn push_ordered(&mut self, mut primitive: Primitive, order: u32) {
        match &mut primitive {
            Primitive::Shadow(shadow) => {
                shadow.order = order;
                self.shadows.push(*shadow);
            }
            Primitive::Quad(quad) => {
                quad.order = order;
                self.quads.push(*quad);
            }
            Primitive::Path(path) => {
                path.order = order;
                path.id = PathId(self.paths.len());
                self.paths.push(path.clone());
            }
            Primitive::Underline(underline) => {
                underline.order = order;
                self.underlines.push(*underline);
            }
            Primitive::MonochromeSprite(sprite) => {
                sprite.order = order;
                self.monochrome_sprites.push(*sprite);
            }
            Primitive::SubpixelSprite(sprite) => {
                sprite.order = order;
                self.subpixel_sprites.push(*sprite);
            }
            Primitive::PolychromeSprite(sprite) => {
                sprite.order = order;
                self.polychrome_sprites.push(*sprite);
            }
            Primitive::Surface(surface) => {
                surface.order = order;
                self.surfaces.push(surface.clone());
                self.surface_opacities.push(1.0);
            }
            Primitive::BackdropFilter(filter) => {
                filter.order = order;
                self.backdrop_filters.push(filter.clone());
            }
            Primitive::FilterBoundary(boundary) => {
                boundary.order = order;
                // Every boundary breaks active layer batching and starts a new order segment.
                self.layer_stack.fill(None);
                self.primitive_bounds.set_order_floor(order + 1);

                if boundary.is_start {
                    self.filter_depth += 1;
                } else {
                    self.filter_depth = self.filter_depth.saturating_sub(1);
                }

                self.filter_boundaries.push(boundary.clone());
            }
        }

        self.paint_operations
            .push(PaintOperation::Primitive(primitive));
    }

    /// Inserts the paint operations in `range` from `prev_scene` into this scene, as if they had been
    /// painted again.
    ///
    /// Use this to reuse the output of an earlier frame for a view that hasn't changed. Draw orders
    /// are assigned again in this scene.
    ///
    /// # Panics
    ///
    /// Panics if `range` extends past the end of `prev_scene`'s paint operations.
    pub fn replay(&mut self, range: Range<usize>, prev_scene: &Scene) {
        self.replay_with(range, prev_scene, &mut None);
    }

    /// [`Scene::replay`], with the range's summary kept in `summary` for the next replay.
    pub(crate) fn replay_with(
        &mut self,
        range: Range<usize>,
        prev_scene: &Scene,
        summary: &mut Option<ReplaySummary>,
    ) {
        let operations = &prev_scene.paint_operations[range];
        if self.layer_stack.iter().any(Option::is_some) {
            // Primitives in an open layer take its order, which a shift can't express.
            for operation in operations {
                match operation {
                    // Hydra patch: recorded output already has its opacity and
                    // transform; applying the current ones again doubled them.
                    PaintOperation::Primitive(primitive) => self.insert_prepared(primitive.clone()),
                    PaintOperation::Movable(movable) => self.movable = Some(*movable),
                    PaintOperation::StartLayer(bounds) => self.push_prepared_layer(*bounds),
                    PaintOperation::EndLayer => self.pop_layer(),
                }
            }
            return;
        }

        // The range keeps the relative orders it was painted with, shifted as one block so it
        // draws above whatever it overlaps here, and stands in the bounds tree as one leaf.
        let Some(first_order) = operations.iter().find_map(|operation| match operation {
            PaintOperation::Primitive(primitive) => Some(primitive.order()),
            _ => None,
        }) else {
            self.paint_operations.extend(operations.iter().cloned());
            return;
        };
        let ReplaySummary {
            union,
            span,
            first_offset,
            has_boundaries,
        } = *summary.get_or_insert_with(|| ReplaySummary::new(operations));
        let orders = first_order - first_offset..first_order - first_offset + span;
        self.is_finished = false;
        let below = if has_boundaries {
            // Isolation markers must sort above everything painted so far.
            self.primitive_bounds.max_order()
        } else {
            self.primitive_bounds.max_intersecting(&union)
        };
        let first = (below + 1).max(self.primitive_bounds.order_floor());
        let shift = |order: u32| order - orders.start + first;
        self.primitive_bounds
            .insert_with_order(union, shift(orders.end));

        self.paint_operations.reserve(operations.len());
        let mut movable = None;
        for operation in operations {
            if let PaintOperation::Movable(moving) = operation {
                movable = Some(*moving);
            }
            let PaintOperation::Primitive(primitive) = operation else {
                self.paint_operations.push(operation.clone());
                continue;
            };
            let movable = movable.take();
            let mut primitive = primitive.clone();
            if self.is_in_filter_group()
                && let Primitive::SubpixelSprite(sprite) = primitive
            {
                primitive = Primitive::MonochromeSprite(MonochromeSprite {
                    order: sprite.order,
                    padding: sprite.padding,
                    bounds: sprite.bounds,
                    content_mask: sprite.content_mask,
                    color: sprite.color,
                    tile: sprite.tile,
                    transformation: sprite.transformation,
                    element_transform: sprite.element_transform,
                });
            }
            if !self.opacity_groups.is_empty() {
                let clipped = primitive
                    .paint_bounds()
                    .intersect(&primitive.content_mask().bounds);
                let screen =
                    movable.map_or_else(|| primitive.to_screen(clipped), |movable| movable.clip);
                self.track_opacity_group(&primitive, screen);
            }
            let order = shift(primitive.order());
            self.push_ordered(primitive, order);
        }
    }

    /// Sorts the primitives by draw order and compiles the renderer's plan.
    ///
    /// Call this after painting and before rendering. Adding a primitive after `finish` marks the
    /// scene unfinished again; call `finish` again before reading [`Scene::batches`] or
    /// [`Scene::render_commands`].
    pub fn finish(&mut self) {
        self.shadows.sort_by_key(|shadow| shadow.order);
        self.quads.sort_by_key(|quad| quad.order);
        self.paths.sort_by_key(|path| path.order);
        self.underlines.sort_by_key(|underline| underline.order);
        self.monochrome_sprites
            .sort_by_key(|sprite| (sprite.order, sprite.tile.tile_id));
        self.subpixel_sprites
            .sort_by_key(|sprite| (sprite.order, sprite.tile.tile_id));
        self.polychrome_sprites
            .sort_by_key(|sprite| (sprite.order, sprite.tile.tile_id));
        self.surfaces.sort_by_key(|surface| surface.order);
        self.surface_opacities.resize(self.surfaces.len(), 1.0);
        self.backdrop_filters.sort_by_key(|filter| filter.order);
        // Markers normally get distinct, monotonically-increasing orders (children overlap
        // their group bounds and so sort strictly between the start and end). The `!is_start`
        // tiebreak only matters for a degenerate empty group whose start and end tie: it keeps
        // the start (false = 0) ahead of the end (true = 1) so the pair stays well-formed.
        self.filter_boundaries
            .sort_by_key(|boundary| (boundary.order, !boundary.is_start));
        let commands = std::mem::take(&mut self.render_plan.commands);
        self.render_plan = ScenePlan::build(self, commands);
        self.is_finished = true;
    }

    /// Returns the draw batches of a finished scene, in drawing order.
    ///
    /// Each batch is a run of one primitive type that the renderer draws in one call.
    /// [`PrimitiveBatch::FilterBoundary`] entries mark the start and end of content-filter groups.
    /// Use [`Scene::render_commands`] when you also need the offscreen target for each group.
    ///
    /// # Panics
    ///
    /// In debug builds, panics if the scene hasn't been finished.
    ///
    /// # Examples
    ///
    /// ```
    /// # use gpui::{Bounds, ContentMask, PrimitiveBatch, Quad, Scene, ScaledPixels, point, size};
    /// let bounds = Bounds {
    ///     origin: point(ScaledPixels(0.), ScaledPixels(0.)),
    ///     size: size(ScaledPixels(100.), ScaledPixels(40.)),
    /// };
    /// let mut scene = Scene::default();
    /// scene.insert_primitive(Quad {
    ///     bounds,
    ///     content_mask: ContentMask { bounds, ..Default::default() },
    ///     ..Default::default()
    /// });
    /// scene.finish();
    /// assert_eq!(
    ///     scene.batches().collect::<Vec<_>>(),
    ///     vec![PrimitiveBatch::Quads { range: 0..1, smoothed: false }],
    /// );
    /// ```
    #[cfg_attr(
        all(
            any(target_os = "linux", target_os = "freebsd"),
            not(any(feature = "x11", feature = "wayland"))
        ),
        allow(dead_code)
    )]
    pub fn batches(&self) -> impl Iterator<Item = PrimitiveBatch> + '_ {
        self.render_commands().iter().map(|command| match command {
            RenderCommand::Batch(batch) => batch.clone(),
            RenderCommand::BeginFilter { boundary_index, .. } => {
                PrimitiveBatch::FilterBoundary(*boundary_index)
            }
            RenderCommand::EndFilter {
                closing_boundary_index,
                ..
            } => PrimitiveBatch::FilterBoundary(*closing_boundary_index),
        })
    }

    /// Returns the render commands of a finished scene, in drawing order.
    ///
    /// Commands are primitive batches, plus begin and end markers for content-filter groups that say
    /// whether each group draws into an isolated target. Renderers use these instead of
    /// [`Scene::batches`] when they manage offscreen targets.
    ///
    /// # Panics
    ///
    /// In debug builds, panics if the scene hasn't been finished.
    pub fn render_commands(&self) -> &[RenderCommand] {
        self.render_plan().commands()
    }

    /// Returns the compiled [`ScenePlan`] of a finished scene.
    ///
    /// # Panics
    ///
    /// In debug builds, panics if the scene hasn't been finished, or if its primitive storage changed
    /// after [`Scene::finish`].
    pub fn render_plan(&self) -> &ScenePlan {
        debug_assert!(
            self.is_finished,
            "Scene::finish must be called before rendering"
        );
        self.render_plan.assert_matches(self);
        &self.render_plan
    }

    /// Returns the opacity of each entry in [`Scene::surfaces`], in the same order.
    ///
    /// Surfaces are fully opaque here; group opacity is applied when compositing.
    pub fn surface_opacities(&self) -> &[f32] {
        &self.surface_opacities
    }

    /// Returns `true` if rendering this scene needs an offscreen target. That is the case when it has
    /// backdrop filters, content filters, or grouped opacity.
    ///
    /// # Panics
    ///
    /// In debug builds, panics if the scene hasn't been finished.
    pub fn requires_offscreen_rendering(&self) -> bool {
        self.render_plan().requirements().uses_offscreen_target
    }
}

/// Internal representation of [`palette::Hsla`] with the layout provided to the renderer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[repr(C)]
pub struct SceneHsla {
    /// Hue, in a range from 0 to 1
    pub(crate) h: f32,
    /// Saturation, in a range from 0 to 1
    pub(crate) s: f32,
    /// Lightness, in a range from 0 to 1
    pub(crate) l: f32,
    /// Alpha, in a range from 0 to 1
    pub(crate) a: f32,
}
impl Into<palette::Hsla> for SceneHsla {
    fn into(self) -> palette::Hsla {
        palette::Hsla::new(self.h * 360.0, self.s, self.l, self.a)
    }
}
impl From<palette::Hsla> for SceneHsla {
    fn from(hsla: palette::Hsla) -> Self {
        Self {
            h: hsla.hue.into_positive_degrees() / 360.0,
            s: hsla.saturation,
            l: hsla.lightness,
            a: hsla.alpha,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Default)]
#[cfg_attr(
    all(
        any(target_os = "linux", target_os = "freebsd"),
        not(any(feature = "x11", feature = "wayland"))
    ),
    allow(dead_code)
)]
pub(crate) enum PrimitiveKind {
    // Lowest discriminant: at an equal order, a content-filter group-start is emitted before
    // the group's own content so the renderer redirects rendering before any child draws.
    FilterBoundaryStart,
    Shadow,
    #[default]
    Quad,
    Path,
    Underline,
    MonochromeSprite,
    SubpixelSprite,
    PolychromeSprite,
    Surface,
    BackdropFilter,
    // Highest discriminant: at an equal order, a group-end is emitted after the group's content
    // so the renderer composites the filtered group only once every child has been drawn.
    FilterBoundaryEnd,
}

/// What [`Scene::replay`] needs to know about a range of paint operations. It doesn't change
/// when the range is shifted as one block, so a view keeps it from one replay to the next.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ReplaySummary {
    union: Bounds<ScaledPixels>,
    /// The highest draw order in the range minus the lowest.
    span: u32,
    /// The first primitive's draw order minus the lowest.
    first_offset: u32,
    has_boundaries: bool,
}

impl ReplaySummary {
    /// Summarizes `operations`, which must contain a primitive.
    fn new(operations: &[PaintOperation]) -> Self {
        let mut union: Option<Bounds<ScaledPixels>> = None;
        let (mut min_order, mut max_order) = (u32::MAX, 0);
        let mut first = None;
        let mut has_boundaries = false;
        let mut movable = None;
        for operation in operations {
            if let PaintOperation::Movable(moving) = operation {
                movable = Some(*moving);
            }
            let PaintOperation::Primitive(primitive) = operation else {
                continue;
            };
            let clipped = primitive
                .paint_bounds()
                .intersect(&primitive.content_mask().bounds);
            // Hydra patch: in window space, as `insert_prepared` orders it.
            let mut bounds = movable
                .take()
                .map_or_else(|| primitive.to_screen(clipped), |movable| movable.clip);
            if let Primitive::FilterBoundary(_) = primitive {
                has_boundaries = true;
                if bounds.is_empty() {
                    bounds = *primitive.bounds();
                }
            }
            union = Some(union.map_or(bounds, |union| union.union(&bounds)));
            first.get_or_insert(primitive.order());
            min_order = min_order.min(primitive.order());
            max_order = max_order.max(primitive.order());
        }
        Self {
            union: union.expect("a replayed range with a primitive"),
            span: max_order - min_order,
            first_offset: first.unwrap_or_default() - min_order,
            has_boundaries,
        }
    }
}

#[derive(Clone)]
pub(crate) enum PaintOperation {
    Primitive(Primitive),
    Movable(MovableSprite),
    StartLayer(Bounds<ScaledPixels>),
    EndLayer,
}

/// Any primitive that [`Scene::insert_primitive`] accepts.
#[derive(Clone)]
pub enum Primitive {
    /// A [`Shadow`].
    Shadow(Shadow),
    /// A [`Quad`].
    Quad(Quad),
    /// A [`Path`].
    Path(Path<ScaledPixels>),
    /// An [`Underline`].
    Underline(Underline),
    /// A [`MonochromeSprite`].
    MonochromeSprite(MonochromeSprite),
    /// A [`SubpixelSprite`].
    SubpixelSprite(SubpixelSprite),
    /// A [`PolychromeSprite`].
    PolychromeSprite(PolychromeSprite),
    /// A [`crate::PaintSurface`].
    Surface(PaintSurface),
    /// A [`crate::BackdropFilter`].
    BackdropFilter(BackdropFilter),
    /// A [`FilterBoundary`] marker.
    FilterBoundary(FilterBoundary),
}

impl Primitive {
    /// Hydra patch: multiplies the primitive's alpha by `factor` (element
    /// opacity without an offscreen pass, which dropped subpixel text and
    /// cost a full-window blit).
    fn fade(&mut self, factor: f32) {
        match self {
            Primitive::Shadow(p) => p.color = p.color.opacity(factor),
            Primitive::Quad(p) => {
                p.background = p.background.opacity(factor);
                p.border_color = p.border_color.opacity(factor);
            }
            Primitive::Path(p) => p.color = p.color.opacity(factor),
            Primitive::Underline(p) => p.color.a *= factor,
            Primitive::MonochromeSprite(p) => p.color.a *= factor,
            Primitive::SubpixelSprite(p) => p.color.a *= factor,
            Primitive::PolychromeSprite(p) => p.opacity *= factor,
            // Hydra patch: a video frame fades like an image.
            Primitive::Surface(p) => p.opacity *= factor,
            // Hydra patch: a fading element's backdrop blur fades with it, as
            // CSS composites the filtered backdrop inside the element's group.
            Primitive::BackdropFilter(p) => p.opacity *= factor,
            _ => {}
        }
    }

    /// Hydra patch: paints the primitive through the element transform
    /// `transform` (element space to window space, scaled pixels).
    ///
    /// Quads, shadows, underlines and sprites keep their element-space bounds
    /// and content mask and carry the matrix to the vertex shader, so they
    /// rotate and scale exactly. Paths are moved vertex by vertex. Surfaces and
    /// filters are drawn from window-space rectangles: they get the transformed
    /// bounding box (exact for scales and translations, not rotated), and blur
    /// radii scale with the transform.
    fn apply_element_transform(&mut self, transform: TransformationMatrix) {
        match self {
            Primitive::Shadow(p) => p.element_transform = transform.compose(p.element_transform),
            Primitive::Quad(p) => p.element_transform = transform.compose(p.element_transform),
            Primitive::Underline(p) => p.element_transform = transform.compose(p.element_transform),
            Primitive::MonochromeSprite(p) => {
                p.element_transform = transform.compose(p.element_transform)
            }
            Primitive::SubpixelSprite(p) => {
                p.element_transform = transform.compose(p.element_transform)
            }
            Primitive::PolychromeSprite(p) => {
                p.element_transform = transform.compose(p.element_transform)
            }
            Primitive::Path(path) => {
                for vertex in &mut path.vertices {
                    vertex.xy_position = transform.apply_scaled(vertex.xy_position);
                }
                path.bounds = transformed_bounds(path.bounds, transform);
                path.content_mask = transform.apply_to_mask(path.content_mask);
            }
            Primitive::Surface(surface) => {
                let scale = transform.scale_magnitude();
                surface.bounds = transformed_bounds(surface.bounds, transform);
                surface.content_mask = transform.apply_to_mask(surface.content_mask);
                // Hydra patch: the corners scale with the box, as a filter's do.
                surface.corner_radii = surface.corner_radii.map(|radius| *radius * scale);
            }
            Primitive::BackdropFilter(filter) => {
                let scale = transform.scale_magnitude();
                filter.bounds = transformed_bounds(filter.bounds, transform);
                filter.content_mask = transform.apply_to_mask(filter.content_mask);
                filter.corner_radii = filter.corner_radii.map(|radius| *radius * scale);
                for item in &mut filter.filters {
                    item.scale_by(scale);
                }
            }
            Primitive::FilterBoundary(boundary) => {
                let scale = transform.scale_magnitude();
                boundary.bounds = transformed_bounds(boundary.bounds, transform);
                boundary.content_mask = transform.apply_to_mask(boundary.content_mask);
                boundary.corner_radii = boundary.corner_radii.map(|radius| *radius * scale);
                for item in &mut boundary.filters {
                    item.scale_by(scale);
                }
            }
        }
    }

    /// Hydra patch: the window-space box of `bounds` (in this primitive's
    /// element space), padded by the edge antialiasing a scaled or rotated
    /// quad or image draws past its bounds.
    fn to_screen(&self, bounds: Bounds<ScaledPixels>) -> Bounds<ScaledPixels> {
        let transform = match self {
            Primitive::Shadow(p) => p.element_transform,
            Primitive::Quad(p) => p.element_transform,
            Primitive::Underline(p) => p.element_transform,
            Primitive::MonochromeSprite(p) => p.element_transform,
            Primitive::SubpixelSprite(p) => p.element_transform,
            Primitive::PolychromeSprite(p) => p.element_transform,
            _ => return bounds,
        };
        if transform.is_unit() {
            return bounds;
        }
        let screen = transformed_bounds(bounds, transform);
        if transform.is_translation() {
            screen
        } else {
            screen.dilate(ScaledPixels(1.0))
        }
    }
}

impl Primitive {
    /// The screen-space bounds of the primitive, which for transformed sprites differ from
    /// their stored bounds.
    fn paint_bounds(&self) -> Bounds<ScaledPixels> {
        match self {
            Primitive::MonochromeSprite(sprite) => {
                transformed_bounds(sprite.bounds, sprite.transformation)
            }
            Primitive::SubpixelSprite(sprite) => {
                transformed_bounds(sprite.bounds, sprite.transformation)
            }
            _ => *self.bounds(),
        }
    }

    /// Returns the bounds of this primitive, in scaled pixels.
    pub fn bounds(&self) -> &Bounds<ScaledPixels> {
        match self {
            Primitive::Shadow(shadow) => &shadow.bounds,
            Primitive::Quad(quad) => &quad.bounds,
            Primitive::Path(path) => &path.bounds,
            Primitive::Underline(underline) => &underline.bounds,
            Primitive::MonochromeSprite(sprite) => &sprite.bounds,
            Primitive::SubpixelSprite(sprite) => &sprite.bounds,
            Primitive::PolychromeSprite(sprite) => &sprite.bounds,
            Primitive::Surface(surface) => &surface.bounds,
            Primitive::BackdropFilter(filter) => &filter.bounds,
            Primitive::FilterBoundary(boundary) => &boundary.bounds,
        }
    }

    /// The draw order the scene assigned when the primitive was inserted.
    fn order(&self) -> DrawOrder {
        match self {
            Primitive::Shadow(shadow) => shadow.order,
            Primitive::Quad(quad) => quad.order,
            Primitive::Path(path) => path.order,
            Primitive::Underline(underline) => underline.order,
            Primitive::MonochromeSprite(sprite) => sprite.order,
            Primitive::SubpixelSprite(sprite) => sprite.order,
            Primitive::PolychromeSprite(sprite) => sprite.order,
            Primitive::Surface(surface) => surface.order,
            Primitive::BackdropFilter(filter) => filter.order,
            Primitive::FilterBoundary(boundary) => boundary.order,
        }
    }

    /// Returns the content mask that clips this primitive.
    pub fn content_mask(&self) -> &ContentMask<ScaledPixels> {
        match self {
            Primitive::Shadow(shadow) => &shadow.content_mask,
            Primitive::Quad(quad) => &quad.content_mask,
            Primitive::Path(path) => &path.content_mask,
            Primitive::Underline(underline) => &underline.content_mask,
            Primitive::MonochromeSprite(sprite) => &sprite.content_mask,
            Primitive::SubpixelSprite(sprite) => &sprite.content_mask,
            Primitive::PolychromeSprite(sprite) => &sprite.content_mask,
            Primitive::Surface(surface) => &surface.content_mask,
            Primitive::BackdropFilter(filter) => &filter.content_mask,
            Primitive::FilterBoundary(boundary) => &boundary.content_mask,
        }
    }
}

/// Hydra patch: the smallest whole-device-pixel box around `bounds`.
fn round_out(bounds: Bounds<ScaledPixels>) -> Bounds<ScaledPixels> {
    let origin = point(
        ScaledPixels(bounds.origin.x.0.floor()),
        ScaledPixels(bounds.origin.y.0.floor()),
    );
    let corner = bounds.bottom_right();
    let corner = point(
        ScaledPixels(corner.x.0.ceil()),
        ScaledPixels(corner.y.0.ceil()),
    );
    Bounds::from_corners(origin, corner)
}

fn transformed_bounds(
    bounds: Bounds<ScaledPixels>,
    transformation: TransformationMatrix,
) -> Bounds<ScaledPixels> {
    if transformation == TransformationMatrix::unit() {
        return bounds;
    }

    let corners = [
        bounds.origin,
        bounds.top_right(),
        bounds.bottom_left(),
        bounds.bottom_right(),
    ]
    .map(|corner| {
        transformation
            .apply(corner.map(|value| Pixels(value.0)))
            .map(|value| ScaledPixels(value.0))
    });
    let top_left = corners
        .iter()
        .fold(corners[0], |min, corner| min.min(corner));
    let bottom_right = corners
        .iter()
        .fold(corners[0], |max, corner| max.max(corner));
    Bounds::from_corners(top_left, bottom_right)
}

#[cfg_attr(
    all(
        any(target_os = "linux", target_os = "freebsd"),
        not(any(feature = "x11", feature = "wayland"))
    ),
    allow(dead_code)
)]
struct BatchIterator<'a> {
    shadows_start: usize,
    shadows_iter: Peekable<slice::Iter<'a, Shadow>>,
    quads_start: usize,
    quads_iter: Peekable<slice::Iter<'a, Quad>>,
    paths_start: usize,
    paths: &'a [Path<ScaledPixels>],
    paths_iter: Peekable<slice::Iter<'a, Path<ScaledPixels>>>,
    underlines_start: usize,
    underlines_iter: Peekable<slice::Iter<'a, Underline>>,
    monochrome_sprites_start: usize,
    monochrome_sprites_iter: Peekable<slice::Iter<'a, MonochromeSprite>>,
    subpixel_sprites_start: usize,
    subpixel_sprites_iter: Peekable<slice::Iter<'a, SubpixelSprite>>,
    polychrome_sprites_start: usize,
    polychrome_sprites_iter: Peekable<slice::Iter<'a, PolychromeSprite>>,
    surfaces_start: usize,
    surfaces_iter: Peekable<slice::Iter<'a, PaintSurface>>,
    backdrop_filters_start: usize,
    backdrop_filters_iter: Peekable<slice::Iter<'a, BackdropFilter>>,
    filter_boundaries_start: usize,
    filter_boundaries_iter: Peekable<slice::Iter<'a, FilterBoundary>>,
}

impl<'a> BatchIterator<'a> {
    fn new(scene: &'a Scene) -> Self {
        Self {
            shadows_start: 0,
            shadows_iter: scene.shadows.iter().peekable(),
            quads_start: 0,
            quads_iter: scene.quads.iter().peekable(),
            paths_start: 0,
            paths: &scene.paths,
            paths_iter: scene.paths.iter().peekable(),
            underlines_start: 0,
            underlines_iter: scene.underlines.iter().peekable(),
            monochrome_sprites_start: 0,
            monochrome_sprites_iter: scene.monochrome_sprites.iter().peekable(),
            subpixel_sprites_start: 0,
            subpixel_sprites_iter: scene.subpixel_sprites.iter().peekable(),
            polychrome_sprites_start: 0,
            polychrome_sprites_iter: scene.polychrome_sprites.iter().peekable(),
            surfaces_start: 0,
            surfaces_iter: scene.surfaces.iter().peekable(),
            backdrop_filters_start: 0,
            backdrop_filters_iter: scene.backdrop_filters.iter().peekable(),
            filter_boundaries_start: 0,
            filter_boundaries_iter: scene.filter_boundaries.iter().peekable(),
        }
    }
}

fn precedes_limit(
    order: DrawOrder,
    kind: PrimitiveKind,
    limit: Option<(DrawOrder, PrimitiveKind)>,
) -> bool {
    limit.is_none_or(|limit| (order, kind) < limit)
}

fn has_corner_smoothing(corner_smoothing: f32) -> bool {
    corner_smoothing > 0.0
}

impl<'a> Iterator for BatchIterator<'a> {
    type Item = PrimitiveBatch;

    fn next(&mut self) -> Option<Self::Item> {
        let orders_and_kinds = [
            (
                self.shadows_iter.peek().map(|s| s.order),
                PrimitiveKind::Shadow,
            ),
            (self.quads_iter.peek().map(|q| q.order), PrimitiveKind::Quad),
            (self.paths_iter.peek().map(|q| q.order), PrimitiveKind::Path),
            (
                self.underlines_iter.peek().map(|u| u.order),
                PrimitiveKind::Underline,
            ),
            (
                self.monochrome_sprites_iter.peek().map(|s| s.order),
                PrimitiveKind::MonochromeSprite,
            ),
            (
                self.subpixel_sprites_iter.peek().map(|s| s.order),
                PrimitiveKind::SubpixelSprite,
            ),
            (
                self.polychrome_sprites_iter.peek().map(|s| s.order),
                PrimitiveKind::PolychromeSprite,
            ),
            (
                self.surfaces_iter.peek().map(|s| s.order),
                PrimitiveKind::Surface,
            ),
            (
                self.backdrop_filters_iter.peek().map(|f| f.order),
                PrimitiveKind::BackdropFilter,
            ),
            (
                self.filter_boundaries_iter.peek().map(|b| b.order),
                // The same vec yields both start and end markers; the discriminant decides
                // where the next marker sorts relative to draw batches at an equal order
                // (start before content, end after).
                match self.filter_boundaries_iter.peek() {
                    Some(boundary) if boundary.is_start => PrimitiveKind::FilterBoundaryStart,
                    _ => PrimitiveKind::FilterBoundaryEnd,
                },
            ),
        ];
        // Find the two lowest live cursors in one fixed-size scan.
        let mut first = None;
        let mut second = None;
        for (order, kind) in orders_and_kinds {
            let Some(order) = order else {
                continue;
            };
            let candidate = (order, kind);
            if first.is_none_or(|current| candidate < current) {
                second = first;
                first = Some(candidate);
            } else if second.is_none_or(|current| candidate < current) {
                second = Some(candidate);
            }
        }
        let (_, batch_kind) = first?;
        let max_order_and_kind = second;

        match batch_kind {
            PrimitiveKind::Shadow => {
                let smoothed =
                    has_corner_smoothing(self.shadows_iter.peek().unwrap().corner_smoothing);
                let shadows_start = self.shadows_start;
                let mut shadows_end = shadows_start + 1;
                self.shadows_iter.next();
                while self
                    .shadows_iter
                    .next_if(|shadow| {
                        precedes_limit(shadow.order, batch_kind, max_order_and_kind)
                            && has_corner_smoothing(shadow.corner_smoothing) == smoothed
                    })
                    .is_some()
                {
                    shadows_end += 1;
                }
                self.shadows_start = shadows_end;
                Some(PrimitiveBatch::Shadows {
                    range: shadows_start..shadows_end,
                    smoothed,
                })
            }
            PrimitiveKind::Quad => {
                let smoothed =
                    has_corner_smoothing(self.quads_iter.peek().unwrap().corner_smoothing);
                let quads_start = self.quads_start;
                let mut quads_end = quads_start + 1;
                self.quads_iter.next();
                while self
                    .quads_iter
                    .next_if(|quad| {
                        precedes_limit(quad.order, batch_kind, max_order_and_kind)
                            && has_corner_smoothing(quad.corner_smoothing) == smoothed
                    })
                    .is_some()
                {
                    quads_end += 1;
                }
                self.quads_start = quads_end;
                Some(PrimitiveBatch::Quads {
                    range: quads_start..quads_end,
                    smoothed,
                })
            }
            PrimitiveKind::Path => {
                let paths_start = self.paths_start;
                let mut paths_end = paths_start + 1;
                self.paths_iter.next();
                while self
                    .paths_iter
                    .next_if(|path| precedes_limit(path.order, batch_kind, max_order_and_kind))
                    .is_some()
                {
                    paths_end += 1;
                }
                self.paths_start = paths_end;
                let range = paths_start..paths_end;
                let paths = &self.paths[range.clone()];
                let rasterization_vertex_count = paths.iter().map(|path| path.vertices.len()).sum();
                let sprite_count = if paths
                    .last()
                    .is_some_and(|path| path.order == paths[0].order)
                {
                    paths.len()
                } else {
                    1
                };
                Some(PrimitiveBatch::Paths {
                    range,
                    rasterization_vertex_count,
                    sprite_count,
                })
            }
            PrimitiveKind::Underline => {
                let underlines_start = self.underlines_start;
                let mut underlines_end = underlines_start + 1;
                self.underlines_iter.next();
                while self
                    .underlines_iter
                    .next_if(|underline| {
                        precedes_limit(underline.order, batch_kind, max_order_and_kind)
                    })
                    .is_some()
                {
                    underlines_end += 1;
                }
                self.underlines_start = underlines_end;
                Some(PrimitiveBatch::Underlines(underlines_start..underlines_end))
            }
            PrimitiveKind::MonochromeSprite => {
                let texture_id = self.monochrome_sprites_iter.peek().unwrap().tile.texture_id;
                let sprites_start = self.monochrome_sprites_start;
                let mut sprites_end = sprites_start + 1;
                self.monochrome_sprites_iter.next();
                while self
                    .monochrome_sprites_iter
                    .next_if(|sprite| {
                        precedes_limit(sprite.order, batch_kind, max_order_and_kind)
                            && sprite.tile.texture_id == texture_id
                    })
                    .is_some()
                {
                    sprites_end += 1;
                }
                self.monochrome_sprites_start = sprites_end;
                Some(PrimitiveBatch::MonochromeSprites {
                    texture_id,
                    range: sprites_start..sprites_end,
                })
            }
            PrimitiveKind::SubpixelSprite => {
                let texture_id = self.subpixel_sprites_iter.peek().unwrap().tile.texture_id;
                let sprites_start = self.subpixel_sprites_start;
                let mut sprites_end = sprites_start + 1;
                self.subpixel_sprites_iter.next();
                while self
                    .subpixel_sprites_iter
                    .next_if(|sprite| {
                        precedes_limit(sprite.order, batch_kind, max_order_and_kind)
                            && sprite.tile.texture_id == texture_id
                    })
                    .is_some()
                {
                    sprites_end += 1;
                }
                self.subpixel_sprites_start = sprites_end;
                Some(PrimitiveBatch::SubpixelSprites {
                    texture_id,
                    range: sprites_start..sprites_end,
                })
            }
            PrimitiveKind::PolychromeSprite => {
                let first_sprite = self.polychrome_sprites_iter.peek().unwrap();
                let texture_id = first_sprite.tile.texture_id;
                let smoothed = has_corner_smoothing(first_sprite.corner_smoothing);
                let sprites_start = self.polychrome_sprites_start;
                let mut sprites_end = sprites_start + 1;
                self.polychrome_sprites_iter.next();
                while self
                    .polychrome_sprites_iter
                    .next_if(|sprite| {
                        precedes_limit(sprite.order, batch_kind, max_order_and_kind)
                            && sprite.tile.texture_id == texture_id
                            && has_corner_smoothing(sprite.corner_smoothing) == smoothed
                    })
                    .is_some()
                {
                    sprites_end += 1;
                }
                self.polychrome_sprites_start = sprites_end;
                Some(PrimitiveBatch::PolychromeSprites {
                    texture_id,
                    range: sprites_start..sprites_end,
                    smoothed,
                })
            }
            PrimitiveKind::Surface => {
                let surfaces_start = self.surfaces_start;
                let mut surfaces_end = surfaces_start + 1;
                self.surfaces_iter.next();
                while self
                    .surfaces_iter
                    .next_if(|surface| {
                        precedes_limit(surface.order, batch_kind, max_order_and_kind)
                    })
                    .is_some()
                {
                    surfaces_end += 1;
                }
                self.surfaces_start = surfaces_end;
                Some(PrimitiveBatch::Surfaces(surfaces_start..surfaces_end))
            }
            PrimitiveKind::BackdropFilter => {
                let backdrop_filters_start = self.backdrop_filters_start;
                let mut backdrop_filters_end = backdrop_filters_start + 1;
                self.backdrop_filters_iter.next();
                while self
                    .backdrop_filters_iter
                    .next_if(|filter| precedes_limit(filter.order, batch_kind, max_order_and_kind))
                    .is_some()
                {
                    backdrop_filters_end += 1;
                }
                self.backdrop_filters_start = backdrop_filters_end;
                Some(PrimitiveBatch::BackdropFilters(
                    backdrop_filters_start..backdrop_filters_end,
                ))
            }
            // Boundaries are emitted one at a time (never merged) so the renderer can switch
            // render targets at exactly the right point in the batch stream.
            PrimitiveKind::FilterBoundaryStart | PrimitiveKind::FilterBoundaryEnd => {
                let index = self.filter_boundaries_start;
                self.filter_boundaries_iter.next();
                self.filter_boundaries_start = index + 1;
                Some(PrimitiveBatch::FilterBoundary(index))
            }
        }
    }
}

/// A filled rectangle with an optional border and rounded corners, in scaled pixels.
///
/// This is the scene form of a [`crate::PaintQuad`]. [`crate::Window::paint_quad`] creates it for you, so build a
/// [`crate::PaintQuad`] with [`crate::fill`], [`crate::outline`] or [`crate::quad`] instead.
#[derive(Debug, Copy, Clone)]
#[repr(C)]
pub struct Quad {
    /// The draw order. [`Scene::insert_primitive`] assigns it. Set it to `0` when you build a quad.
    pub order: DrawOrder,
    /// Whether the border is [`BorderStyle::Solid`] or [`BorderStyle::Dashed`].
    pub border_style: BorderStyle,
    /// The length of each dash of a dashed border, as a multiple of the border width.
    pub border_dashed_length: f32,
    /// The gap between dashes of a dashed border, as a multiple of the border width.
    pub border_dashed_gap: f32,
    /// The rectangle to fill, in scaled pixels.
    pub bounds: Bounds<ScaledPixels>,
    /// The region that clips this quad.
    pub content_mask: ContentMask<ScaledPixels>,
    /// The fill. Use a transparent background to draw only the border.
    pub background: Background,
    /// The color of the border.
    pub border_color: Background,
    /// The radius of each corner, in scaled pixels. A radius larger than half the quad's size
    /// produces sharp corners where the arcs meet.
    pub corner_radii: Corners<ScaledPixels>,
    /// The width of each border edge, in scaled pixels.
    pub border_widths: Edges<ScaledPixels>,
    /// How smooth the corners are, from `0.0` for circular arcs to `1.0`. Set by
    /// [`crate::PaintQuad::corner_smoothing`] when passed to [`crate::Window::paint_quad`].
    pub corner_smoothing: f32,
    /// Padding for the GPU struct layout. Hydra patch: `1` marks a composited overlay
    /// ([`crate::Window::paint_composited_overlay`]); otherwise `0`.
    pub padding: u32,
    /// Hydra patch: the element transform (element space to window space),
    /// applied in the vertex shader. [`Scene::insert_primitive`] sets it.
    pub element_transform: TransformationMatrix,
}

impl Default for Quad {
    fn default() -> Self {
        Self {
            order: Default::default(),
            border_style: Default::default(),
            border_dashed_length: DEFAULT_BORDER_DASHED_LENGTH,
            border_dashed_gap: DEFAULT_BORDER_DASHED_GAP,
            bounds: Default::default(),
            content_mask: Default::default(),
            background: Default::default(),
            border_color: Default::default(),
            corner_radii: Default::default(),
            border_widths: Default::default(),
            corner_smoothing: Default::default(),
            padding: Default::default(),
            element_transform: TransformationMatrix::unit(),
        }
    }
}

impl From<Quad> for Primitive {
    fn from(quad: Quad) -> Self {
        Primitive::Quad(quad)
    }
}

/// A horizontal line under or through text, which can be wavy.
///
/// Produced by [`crate::Window::paint_underline`] and [`crate::Window::paint_strikethrough`].
#[derive(Debug, Copy, Clone)]
#[repr(C)]
pub struct Underline {
    /// The draw order. [`Scene::insert_primitive`] assigns it.
    pub order: DrawOrder,
    /// Padding for the GPU struct layout. [`crate::Window`] always sets it to `0`.
    pub padding: u32,
    /// The line's full rectangle, in scaled pixels. This remains the phase origin for wavy lines.
    pub bounds: Bounds<ScaledPixels>,
    /// The rectangle the line is clipped to, within `content_mask.bounds`. Narrowing it splits a
    /// line around exclusions without moving a wavy line's phase or the content mask's fade.
    pub clip_bounds: Bounds<ScaledPixels>,
    /// The region that clips this line and supplies its edge fade.
    pub content_mask: ContentMask<ScaledPixels>,
    /// The color of the line.
    pub color: SceneHsla,
    /// The thickness of the line, in scaled pixels.
    pub thickness: ScaledPixels,
    /// Draws a wavy line when [`ShaderBool::Enabled`].
    pub wavy: ShaderBool,
    /// Hydra patch: the element transform (element space to window space).
    pub element_transform: TransformationMatrix,
}

impl From<Underline> for Primitive {
    fn from(underline: Underline) -> Self {
        Primitive::Underline(underline)
    }
}

/// A blurred shadow of a rounded rectangle. It is drawn outside the element, or inside it when
/// [`Shadow::inset`] is set.
///
/// Produced by [`crate::Window::paint_drop_shadows`] and [`crate::Window::paint_inset_shadows`].
#[derive(Debug, Copy, Clone)]
#[repr(C)]
pub struct Shadow {
    /// The draw order. [`Scene::insert_primitive`] assigns it.
    pub order: DrawOrder,
    /// The blur radius, in scaled pixels.
    pub blur_radius: ScaledPixels,
    /// The rectangle that the shadow is drawn for, in scaled pixels.
    pub bounds: Bounds<ScaledPixels>,
    /// The corner radii of the shadow, in scaled pixels.
    pub corner_radii: Corners<ScaledPixels>,
    /// The region that clips this shadow.
    pub content_mask: ContentMask<ScaledPixels>,
    /// The color of the shadow.
    pub color: Background,
    /// The bounds of the element that casts the shadow, in scaled pixels.
    pub element_bounds: Bounds<ScaledPixels>,
    /// The corner radii of [`Shadow::element_bounds`], in scaled pixels.
    pub element_corner_radii: Corners<ScaledPixels>,
    /// Whether this shadow is rendered inside the element instead of outside it.
    pub inset: ShaderBool,
    /// How smooth the corners are, from `0.0` for circular arcs to `1.0`.
    pub corner_smoothing: f32,
    /// Hydra patch: the element transform (element space to window space).
    pub element_transform: TransformationMatrix,
}

impl From<Shadow> for Primitive {
    fn from(shadow: Shadow) -> Self {
        Primitive::Shadow(shadow)
    }
}

/// A filter applied to the content already painted behind `bounds`, composited into a rounded
/// rectangle. A blur gives the frosted-glass effect.
///
/// Produced by [`crate::Window::paint_backdrop_filter`]. It is only emitted when its filter chain is not
/// empty, since identity filters are dropped at paint time.
#[derive(Default, Debug, Clone)]
pub struct BackdropFilter {
    /// The draw order. [`Scene::insert_primitive`] assigns it.
    pub order: DrawOrder,
    /// The rectangle that receives the filtered backdrop, in scaled pixels.
    pub bounds: Bounds<ScaledPixels>,
    /// The region that clips this filter.
    pub content_mask: ContentMask<ScaledPixels>,
    /// The corner radii of [`BackdropFilter::bounds`], in scaled pixels.
    pub corner_radii: Corners<ScaledPixels>,
    /// How smooth the corners are, from `0.0` for circular arcs to `1.0`.
    pub corner_smoothing: f32,
    /// The filter chain applied to the backdrop, in scene (device-pixel) space. Identity filters
    /// are dropped at paint time, so a `BackdropFilter` is only emitted when this is non-empty.
    ///
    /// Inline capacity is 4: a `SmallVec<[ScaledFilter; 4]>` is the same size as capacity 1 here
    /// (the heap repr already occupies that space), so chains up to 4 filters avoid allocating
    /// at no extra struct size.
    pub filters: SmallVec<[ScaledFilter; 4]>,
    /// The element opacity, multiplied into the composited result.
    pub opacity: f32,
}

impl BackdropFilter {
    /// Returns the largest Gaussian blur radius in this filter chain, in device pixels.
    pub fn max_blur_radius(&self) -> f32 {
        max_blur_radius(&self.filters)
    }
}

impl From<BackdropFilter> for Primitive {
    fn from(filter: BackdropFilter) -> Self {
        Primitive::BackdropFilter(filter)
    }
}

/// The start or end marker of a content-filter or opacity isolation group.
///
/// The primitives between a matched pair are drawn into an offscreen target, filtered as one layer,
/// and composited back into `bounds`. Deeper groups allocate additional isolation targets.
///
/// Produced by [`crate::Window::with_filter_layer`], which inserts a start marker, paints its contents, and
/// inserts the end marker.
#[derive(Debug, Clone)]
pub struct FilterBoundary {
    /// The draw order. [`Scene::insert_primitive`] assigns it.
    pub order: DrawOrder,
    /// The rectangle that the filtered group is composited into, in scaled pixels.
    pub bounds: Bounds<ScaledPixels>,
    /// The region that clips this group.
    pub content_mask: ContentMask<ScaledPixels>,
    /// The corner radii of [`FilterBoundary::bounds`], in scaled pixels.
    pub corner_radii: Corners<ScaledPixels>,
    /// How smooth the corners are, from `0.0` for circular arcs to `1.0`.
    pub corner_smoothing: f32,
    /// The filter chain applied to the isolated group, in scene (device-pixel) space. Identity
    /// filters are dropped at paint time. An empty chain represents an opacity-only group.
    /// Inline capacity 4 (same struct size as 1 here — see [`BackdropFilter::filters`]).
    pub filters: SmallVec<[ScaledFilter; 4]>,
    /// Opacity applied once when compositing the completed group into its parent.
    pub opacity: f32,
    /// `true` for the start marker, which opens the group. `false` for the end marker, which closes it.
    pub is_start: bool,
    /// Hydra patch: a transform group ([`crate::Window::with_element_transform_group`]): the
    /// group was painted untransformed and composites through this transform. `None` for every
    /// other group.
    pub transform: Option<GroupTransform>,
}

/// Hydra patch: how a transform group composites: `source` (scaled pixels, the untransformed
/// box its children painted) drawn through `matrix` (the total element transform, scaled
/// pixels), sampled bilinearly; [`FilterBoundary::bounds`] is the screen box that covers.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GroupTransform {
    /// Untransformed (layout) space to window space.
    pub matrix: TransformationMatrix,
    /// The group's painted box in layout space.
    pub source: Bounds<ScaledPixels>,
}

impl FilterBoundary {
    /// Returns the largest Gaussian blur radius in this filter chain, in device pixels.
    pub fn max_blur_radius(&self) -> f32 {
        max_blur_radius(&self.filters)
    }
}

/// Hydra patch: the smallest backdrop blur radius the renderers draw as a
/// blur, in device pixels.
const MIN_BACKDROP_BLUR: f32 = 2.0;

/// Hydra patch: every renderer blurs a backdrop at half resolution, so even a
/// blur of a tenth of a pixel showed the backdrop downsampled and scaled back
/// up: visibly soft until the radius reached exactly zero. A backdrop-filter
/// animating to `blur(0px)` (the modal backdrop's 0.4s fade out) kept the page
/// behind soft for its whole run, where Chromium's blur fades away. Below
/// [`MIN_BACKDROP_BLUR`] the filter blurs at that radius and composites at
/// `radius / MIN_BACKDROP_BLUR` of its opacity over the sharp backdrop, so it
/// eases into the unblurred page.
fn soften_small_backdrop_blur(filter: &mut BackdropFilter) {
    let radius = filter.max_blur_radius();
    if radius <= 0.0 || radius >= MIN_BACKDROP_BLUR {
        return;
    }
    for item in &mut filter.filters {
        match item {
            ScaledFilter::Blur(r) => *r = ScaledPixels(MIN_BACKDROP_BLUR),
        }
    }
    filter.opacity *= radius / MIN_BACKDROP_BLUR;
}

/// Returns the largest blur radius in a scene-space filter chain.
///
/// This match is deliberately exhaustive so adding a filter requires one shared scheduling
/// decision instead of three backend-specific implementations that can drift.
fn max_blur_radius(filters: &[ScaledFilter]) -> f32 {
    filters.iter().fold(0.0, |radius, filter| match filter {
        ScaledFilter::Blur(filter_radius) => radius.max(filter_radius.0),
    })
}

impl From<FilterBoundary> for Primitive {
    fn from(boundary: FilterBoundary) -> Self {
        Primitive::FilterBoundary(boundary)
    }
}

/// The style of a [`Quad`] border.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[repr(u32)]
pub enum BorderStyle {
    /// A solid border.
    #[default]
    Solid = 0,
    /// A dashed border.
    Dashed = 1,
}

/// A 2D affine transform in scaled pixels: a 2x2 linear part and a translation.
///
/// Sprites carry one in [`MonochromeSprite::transformation`] and [`SubpixelSprite::transformation`].
/// Start from [`TransformationMatrix::unit`] and chain calls to build a transform. When you chain
/// calls, the transform from the last call is applied to a point first.
///
/// # Examples
///
/// ```
/// # use gpui::{ScaledPixels, TransformationMatrix, point, px, size};
/// let moved = TransformationMatrix::unit().translate(point(ScaledPixels(10.), ScaledPixels(5.)));
/// assert_eq!(moved.apply(point(px(1.), px(2.))), point(px(11.), px(7.)));
///
/// let scaled = TransformationMatrix::unit().scale(size(2., 3.));
/// assert_eq!(scaled.apply(point(px(1.), px(1.))), point(px(2.), px(3.)));
///
/// // The translation is applied first, then the scale.
/// let chained = TransformationMatrix::unit()
///     .scale(size(2., 3.))
///     .translate(point(ScaledPixels(10.), ScaledPixels(5.)));
/// assert_eq!(chained.apply(point(px(1.), px(1.))), point(px(22.), px(18.)));
/// ```
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(C)]
pub struct TransformationMatrix {
    /// 2x2 matrix containing rotation and scale,
    /// stored row-major
    pub rotation_scale: [[f32; 2]; 2],
    /// translation vector
    pub translation: [f32; 2],
}

impl Eq for TransformationMatrix {}

impl TransformationMatrix {
    /// Returns the identity transform, which leaves points unchanged.
    pub fn unit() -> Self {
        Self {
            rotation_scale: [[1.0, 0.0], [0.0, 1.0]],
            translation: [0.0, 0.0],
        }
    }

    /// Returns this transform combined with a translation by `point`. The translation is applied to
    /// points before this transform.
    pub fn translate(mut self, point: Point<ScaledPixels>) -> Self {
        self.compose(Self {
            rotation_scale: [[1.0, 0.0], [0.0, 1.0]],
            translation: [point.x.0, point.y.0],
        })
    }

    /// Returns this transform combined with a clockwise rotation by `angle` around the origin. Clockwise
    /// is on screen, where the y axis points down.
    pub fn rotate(self, angle: Radians) -> Self {
        self.compose(Self {
            rotation_scale: [
                [angle.0.cos(), -angle.0.sin()],
                [angle.0.sin(), angle.0.cos()],
            ],
            translation: [0.0, 0.0],
        })
    }

    /// Returns this transform combined with a scale by `size` around the origin.
    pub fn scale(self, size: Size<f32>) -> Self {
        self.compose(Self {
            rotation_scale: [[size.width, 0.0], [0.0, size.height]],
            translation: [0.0, 0.0],
        })
    }

    /// Returns `self` combined with `other`, so that `other` is applied to points first. This is the
    /// matrix product `self * other`.
    #[inline]
    pub fn compose(self, other: TransformationMatrix) -> TransformationMatrix {
        if other == Self::unit() {
            return self;
        }
        // Perform matrix multiplication
        TransformationMatrix {
            rotation_scale: [
                [
                    self.rotation_scale[0][0] * other.rotation_scale[0][0]
                        + self.rotation_scale[0][1] * other.rotation_scale[1][0],
                    self.rotation_scale[0][0] * other.rotation_scale[0][1]
                        + self.rotation_scale[0][1] * other.rotation_scale[1][1],
                ],
                [
                    self.rotation_scale[1][0] * other.rotation_scale[0][0]
                        + self.rotation_scale[1][1] * other.rotation_scale[1][0],
                    self.rotation_scale[1][0] * other.rotation_scale[0][1]
                        + self.rotation_scale[1][1] * other.rotation_scale[1][1],
                ],
            ],
            translation: [
                self.translation[0]
                    + self.rotation_scale[0][0] * other.translation[0]
                    + self.rotation_scale[0][1] * other.translation[1],
                self.translation[1]
                    + self.rotation_scale[1][0] * other.translation[0]
                    + self.rotation_scale[1][1] * other.translation[1],
            ],
        }
    }

    /// Returns `point` transformed by this matrix.
    pub fn apply(&self, point: Point<Pixels>) -> Point<Pixels> {
        let input = [point.x.0, point.y.0];
        let mut output = self.translation;
        for (i, output_cell) in output.iter_mut().enumerate() {
            for (k, input_cell) in input.iter().enumerate() {
                *output_cell += self.rotation_scale[i][k] * *input_cell;
            }
        }
        Point::new(output[0].into(), output[1].into())
    }

    /// Hydra patch: [`TransformationMatrix::apply`] for scaled pixels.
    pub fn apply_scaled(&self, point: Point<ScaledPixels>) -> Point<ScaledPixels> {
        self.apply(point.map(|value| Pixels(value.0)))
            .map(|value| ScaledPixels(value.0))
    }

    /// Hydra patch: whether this is the identity.
    pub fn is_unit(&self) -> bool {
        *self == Self::unit()
    }

    /// Hydra patch: whether this only translates (its linear part is the identity).
    pub fn is_translation(&self) -> bool {
        self.rotation_scale == [[1.0, 0.0], [0.0, 1.0]]
    }

    /// Hydra patch: whether this rotates or shears, so a rectangle doesn't stay
    /// axis-aligned.
    pub fn rotates(&self) -> bool {
        self.rotation_scale[0][1] != 0.0 || self.rotation_scale[1][0] != 0.0
    }

    /// Hydra patch: how much the transform scales areas, as a length factor
    /// (`sqrt(|det|)`; exact for uniform scales and rotations).
    pub fn scale_magnitude(&self) -> f32 {
        let [[a, b], [c, d]] = self.rotation_scale;
        (a * d - b * c).abs().sqrt()
    }

    /// Hydra patch: the inverse transform, or `None` when this one collapses
    /// an axis (a zero scale).
    pub fn inverse(&self) -> Option<Self> {
        let [[a, b], [c, d]] = self.rotation_scale;
        let det = a * d - b * c;
        if det.abs() < 1e-12 || !det.is_finite() {
            return None;
        }
        let inv = [[d / det, -b / det], [-c / det, a / det]];
        let [tx, ty] = self.translation;
        Some(Self {
            rotation_scale: inv,
            translation: [
                -(inv[0][0] * tx + inv[0][1] * ty),
                -(inv[1][0] * tx + inv[1][1] * ty),
            ],
        })
    }

    /// Hydra patch: the same transform in scaled pixels, from one in logical
    /// pixels (`scale_factor` device pixels each).
    pub fn to_scaled(&self, scale_factor: f32) -> Self {
        Self {
            rotation_scale: self.rotation_scale,
            translation: [
                self.translation[0] * scale_factor,
                self.translation[1] * scale_factor,
            ],
        }
    }

    /// Hydra patch: `mask` mapped through this transform: its bounding box,
    /// with each edge's fade scaled along its axis. Exact for scales and
    /// translations; a rotation gets the box around the rotated rectangle.
    pub fn apply_to_mask(&self, mask: ContentMask<ScaledPixels>) -> ContentMask<ScaledPixels> {
        let bounds = transformed_bounds(mask.bounds, *self);
        let (x, y) = self.axis_scales();
        let fade = |edges: Edges<ScaledPixels>| Edges {
            top: edges.top * y,
            right: edges.right * x,
            bottom: edges.bottom * y,
            left: edges.left * x,
        };
        ContentMask {
            bounds,
            fade_out: fade(mask.fade_out),
            fade_start: fade(mask.fade_start),
        }
    }

    /// Hydra patch: [`TransformationMatrix::apply_to_mask`] in logical pixels.
    pub fn apply_to_logical_mask(&self, mask: ContentMask<Pixels>) -> ContentMask<Pixels> {
        let scaled = self.apply_to_mask(mask.scale(1.0));
        ContentMask {
            bounds: scaled.bounds.map(|value| Pixels(value.0)),
            fade_out: scaled.fade_out.map(|value| Pixels(value.0)),
            fade_start: scaled.fade_start.map(|value| Pixels(value.0)),
        }
    }

    /// Hydra patch: `bounds` (logical pixels) mapped through this transform,
    /// as their bounding box.
    pub fn apply_to_bounds(&self, bounds: Bounds<Pixels>) -> Bounds<Pixels> {
        transformed_bounds(bounds.scale(1.0), *self).map(|value| Pixels(value.0))
    }

    /// The length scale along x and y (exact without rotation).
    fn axis_scales(&self) -> (f32, f32) {
        if self.rotates() {
            let scale = self.scale_magnitude();
            (scale, scale)
        } else {
            (
                self.rotation_scale[0][0].abs(),
                self.rotation_scale[1][1].abs(),
            )
        }
    }
}

impl Default for TransformationMatrix {
    fn default() -> Self {
        Self::unit()
    }
}

/// A single-color sprite: an alpha mask from the sprite atlas, tinted with `color`.
///
/// Produced by [`crate::Window::paint_svg`] for icons, and by [`crate::Window::paint_glyph`] for glyphs that are
/// drawn as alpha masks.
#[derive(Copy, Clone, Debug)]
#[repr(C)]
pub struct MonochromeSprite {
    /// The draw order. [`Scene::insert_primitive`] assigns it.
    pub order: DrawOrder,
    /// Padding for the GPU struct layout. [`crate::Window`] always sets it to `0`.
    pub padding: u32,
    /// The rectangle to draw into, in scaled pixels.
    pub bounds: Bounds<ScaledPixels>,
    /// The region that clips this sprite.
    pub content_mask: ContentMask<ScaledPixels>,
    /// The tint color.
    pub color: SceneHsla,
    /// The atlas tile that holds the mask.
    pub tile: AtlasTile,
    /// The transform applied to the sprite, around its origin.
    pub transformation: TransformationMatrix,
    /// Hydra patch: the element transform (element space to window space),
    /// applied after `transformation`.
    pub element_transform: TransformationMatrix,
}

impl From<MonochromeSprite> for Primitive {
    fn from(sprite: MonochromeSprite) -> Self {
        Primitive::MonochromeSprite(sprite)
    }
}

/// A glyph drawn with subpixel anti-aliasing, tinted with `color`.
///
/// Produced by [`crate::Window::paint_glyph`] for glyphs that use subpixel rendering.
#[derive(Copy, Clone, Debug)]
#[repr(C)]
pub struct SubpixelSprite {
    /// The draw order. [`Scene::insert_primitive`] assigns it.
    pub order: DrawOrder,
    /// Padding for the GPU struct layout. [`crate::Window`] always sets it to `0`.
    pub padding: u32,
    /// The rectangle to draw into, in scaled pixels.
    pub bounds: Bounds<ScaledPixels>,
    /// The region that clips this sprite.
    pub content_mask: ContentMask<ScaledPixels>,
    /// The tint color.
    pub color: SceneHsla,
    /// The atlas tile that holds the glyph.
    pub tile: AtlasTile,
    /// The transform applied to the sprite, around its origin.
    pub transformation: TransformationMatrix,
    /// Hydra patch: the element transform (element space to window space),
    /// applied after `transformation`.
    pub element_transform: TransformationMatrix,
}

impl From<SubpixelSprite> for Primitive {
    fn from(sprite: SubpixelSprite) -> Self {
        Primitive::SubpixelSprite(sprite)
    }
}

/// A sprite whose colors come from the atlas as they are, such as an image or a color emoji.
///
/// Produced by [`crate::Window::paint_image`] and [`crate::Window::paint_emoji`], and by [`crate::Window::paint_glyph`]
/// for color glyphs.
#[derive(Copy, Clone, Debug)]
#[repr(C)]
pub struct PolychromeSprite {
    /// The draw order. [`Scene::insert_primitive`] assigns it.
    pub order: DrawOrder,
    /// Draws the sprite in grayscale when [`ShaderBool::Enabled`].
    pub grayscale: ShaderBool,
    /// The opacity, multiplied into the sprite's alpha.
    pub opacity: f32,
    /// How smooth the corners are, from `0.0` for circular arcs to `1.0`.
    pub corner_smoothing: f32,
    /// The rectangle to draw into, in scaled pixels.
    pub bounds: Bounds<ScaledPixels>,
    /// The region that clips this sprite.
    pub content_mask: ContentMask<ScaledPixels>,
    /// The corner radii of [`PolychromeSprite::bounds`], in scaled pixels.
    pub corner_radii: Corners<ScaledPixels>,
    /// The atlas tile that holds the pixels.
    pub tile: AtlasTile,
    /// Hydra patch: the element transform (element space to window space).
    pub element_transform: TransformationMatrix,
}

impl From<PolychromeSprite> for Primitive {
    fn from(sprite: PolychromeSprite) -> Self {
        Primitive::PolychromeSprite(sprite)
    }
}

/// A surface produced outside GPUI, such as a video frame, drawn as a rectangle.
///
/// Produced by [`crate::Window::paint_surface`].
#[derive(Clone, Debug)]
pub struct PaintSurface {
    /// The draw order. [`Scene::insert_primitive`] assigns it.
    pub order: DrawOrder,
    /// The rectangle to draw into, in scaled pixels.
    pub bounds: Bounds<ScaledPixels>,
    /// The region that clips this surface.
    pub content_mask: ContentMask<ScaledPixels>,
    /// Hydra patch: rounds the corners of `bounds`, in scaled pixels.
    pub corner_radii: Corners<ScaledPixels>,
    /// Hydra patch: the element opacity, multiplied in as for a sprite.
    pub opacity: f32,
    /// Where the pixels come from.
    pub source: crate::SurfaceSource,
}

impl From<PaintSurface> for Primitive {
    fn from(surface: PaintSurface) -> Self {
        Primitive::Surface(surface)
    }
}

/// Identifies a [`Path`] by the index it had in [`Scene::paths`] when the path was inserted. The
/// scene assigns it at that point, and [`Scene::finish`] may sort the paths afterwards.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct PathId(pub usize);

/// A filled shape, stored as a triangle mesh.
///
/// Use [`crate::PathBuilder`] to build a path from lines and curves, and [`crate::Window::paint_path`] to paint
/// it. The methods on this type add triangles one at a time, which is lower level than
/// [`crate::PathBuilder`].
///
/// # Examples
///
/// ```
/// # use gpui::{Path, point, px};
/// let mut path = Path::new(point(px(0.), px(0.)));
/// path.line_to(point(px(10.), px(0.)));
/// path.line_to(point(px(10.), px(10.)));
/// assert_eq!(path.vertices.len(), 3);
/// ```
#[derive(Clone, Debug)]
pub struct Path<P: Clone + Debug + Default + PartialEq> {
    /// The index this path had in [`Scene::paths`] when it was inserted.
    pub id: PathId,
    /// The draw order. [`Scene::insert_primitive`] assigns it.
    pub order: DrawOrder,
    /// The bounding box of all vertices.
    pub bounds: Bounds<P>,
    /// The region that clips this path.
    pub content_mask: ContentMask<P>,
    /// The triangle vertices, three per triangle.
    pub vertices: Vec<PathVertex<P>>,
    /// The fill color or gradient.
    pub color: Background,
    start: Point<P>,
    current: Point<P>,
    contour_count: usize,
}

impl Path<Pixels> {
    /// Creates an empty path whose current point is `start`. The path has no area until it has a
    /// second segment.
    pub fn new(start: Point<Pixels>) -> Self {
        Self {
            id: PathId(0),
            order: DrawOrder::default(),
            vertices: Vec::new(),
            start,
            current: start,
            bounds: Bounds {
                origin: start,
                size: Default::default(),
            },
            content_mask: Default::default(),
            color: Default::default(),
            contour_count: 0,
        }
    }

    /// Returns a copy of this path with every coordinate multiplied by `factor`. Use it to convert
    /// logical pixels to scaled pixels.
    pub fn scale(&self, factor: f32) -> Path<ScaledPixels> {
        Path {
            id: self.id,
            order: self.order,
            bounds: self.bounds.scale(factor),
            content_mask: self.content_mask.scale(factor),
            vertices: self
                .vertices
                .iter()
                .map(|vertex| vertex.scale(factor))
                .collect(),
            start: self.start.map(|start| start.scale(factor)),
            current: self.current.scale(factor),
            contour_count: self.contour_count,
            color: self.color,
        }
    }

    /// Moves the current point to `to` and starts a new contour there. Nothing is drawn.
    pub fn move_to(&mut self, to: Point<Pixels>) {
        self.contour_count += 1;
        self.start = to;
        self.current = to;
    }

    /// Draws a straight line from the current point to `to`.
    ///
    /// The first call after [`Path::new`] only moves the current point. Each later call adds a triangle
    /// made from the contour's start point, the current point and `to`.
    pub fn line_to(&mut self, to: Point<Pixels>) {
        self.contour_count += 1;
        if self.contour_count > 1 {
            self.push_triangle(
                (self.start, self.current, to),
                (point(0., 1.), point(0., 1.), point(0., 1.)),
            );
        }
        self.current = to;
    }

    /// Draws a quadratic curve from the current point to `to`, bent toward the control point `ctrl`.
    pub fn curve_to(&mut self, to: Point<Pixels>, ctrl: Point<Pixels>) {
        self.contour_count += 1;
        if self.contour_count > 1 {
            self.push_triangle(
                (self.start, self.current, to),
                (point(0., 1.), point(0., 1.), point(0., 1.)),
            );
        }

        self.push_triangle(
            (self.current, ctrl, to),
            (point(0., 0.), point(0.5, 0.), point(1., 1.)),
        );
        self.current = to;
    }

    /// Appends one triangle, with positions and shader coordinates for each corner, and grows
    /// [`Path::bounds`] to include it.
    pub fn push_triangle(
        &mut self,
        xy: (Point<Pixels>, Point<Pixels>, Point<Pixels>),
        st: (Point<f32>, Point<f32>, Point<f32>),
    ) {
        self.bounds = self
            .bounds
            .union(&Bounds {
                origin: xy.0,
                size: Default::default(),
            })
            .union(&Bounds {
                origin: xy.1,
                size: Default::default(),
            })
            .union(&Bounds {
                origin: xy.2,
                size: Default::default(),
            });

        self.vertices.push(PathVertex {
            xy_position: xy.0,
            st_position: st.0,
            content_mask: Default::default(),
        });
        self.vertices.push(PathVertex {
            xy_position: xy.1,
            st_position: st.1,
            content_mask: Default::default(),
        });
        self.vertices.push(PathVertex {
            xy_position: xy.2,
            st_position: st.2,
            content_mask: Default::default(),
        });
    }
}

impl<T> Path<T>
where
    T: Clone + Debug + Default + PartialEq + PartialOrd + Add<T, Output = T> + Sub<Output = T>,
{
    /// Returns [`Path::bounds`] intersected with the content mask.
    #[allow(unused)]
    pub fn clipped_bounds(&self) -> Bounds<T> {
        self.bounds.intersect(&self.content_mask.bounds)
    }
}

impl From<Path<ScaledPixels>> for Primitive {
    fn from(path: Path<ScaledPixels>) -> Self {
        Primitive::Path(path)
    }
}

/// A vertex of a [`Path`] triangle.
#[derive(Clone, Debug)]
#[repr(C)]
pub struct PathVertex<P: Clone + Debug + Default + PartialEq> {
    /// The position of the vertex.
    pub xy_position: Point<P>,
    /// Shader coordinates that tell the renderer where the vertex sits on a curve. Straight edges
    /// use `(0, 1)`. A curve from [`Path::curve_to`] uses `(0, 0)`, `(0.5, 0)` and `(1, 1)`.
    pub st_position: Point<f32>,
    /// The content mask of this vertex. [`crate::Window::paint_path`] leaves it at its default.
    pub content_mask: ContentMask<P>,
}

impl PathVertex<Pixels> {
    /// Returns this vertex with its position and content mask multiplied by `factor`.
    pub fn scale(&self, factor: f32) -> PathVertex<ScaledPixels> {
        PathVertex {
            xy_position: self.xy_position.scale(factor),
            st_position: self.st_position,
            content_mask: self.content_mask.scale(factor),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AtlasTextureKind, DevicePixels, Point, ShaderBool, Size, SurfaceSource, TileId};

    fn scaled(value: f32) -> ScaledPixels {
        ScaledPixels(value)
    }

    /// Default primitives overlap so their draw orders follow insertion order.
    fn full_bounds() -> Bounds<ScaledPixels> {
        Bounds::new(Point::default(), Size::new(scaled(100.0), scaled(100.0)))
    }

    fn mask() -> ContentMask<ScaledPixels> {
        ContentMask {
            bounds: full_bounds(),
            ..Default::default()
        }
    }

    fn quad() -> Quad {
        Quad {
            bounds: full_bounds(),
            content_mask: mask(),
            ..Default::default()
        }
    }

    fn shadow() -> Shadow {
        Shadow {
            order: 0,
            blur_radius: scaled(0.0),
            bounds: full_bounds(),
            corner_radii: Corners::default(),
            content_mask: mask(),
            color: Default::default(),
            element_bounds: full_bounds(),
            element_corner_radii: Corners::default(),
            inset: ShaderBool::Disabled,
            corner_smoothing: 0.0,
            element_transform: TransformationMatrix::unit(),
        }
    }

    fn polychrome_sprite(texture_index: u32) -> PolychromeSprite {
        PolychromeSprite {
            order: 0,
            grayscale: ShaderBool::Disabled,
            opacity: 1.0,
            corner_smoothing: 0.0,
            bounds: full_bounds(),
            content_mask: mask(),
            corner_radii: Corners::default(),
            tile: AtlasTile {
                texture_id: AtlasTextureId {
                    index: texture_index,
                    kind: AtlasTextureKind::Polychrome,
                },
                tile_id: TileId(0),
                padding: 0,
                bounds: Bounds::<DevicePixels>::default(),
            },
            element_transform: TransformationMatrix::unit(),
        }
    }

    fn monochrome_sprite(
        content_mask: ContentMask<ScaledPixels>,
        transformation: TransformationMatrix,
    ) -> MonochromeSprite {
        MonochromeSprite {
            order: 0,
            padding: 0,
            // Three wide and two tall, before the transformation.
            bounds: Bounds {
                origin: Point {
                    x: scaled(0.0),
                    y: scaled(0.0),
                },
                size: Size {
                    width: scaled(3.0),
                    height: scaled(2.0),
                },
            },
            content_mask,
            color: Default::default(),
            tile: AtlasTile {
                texture_id: AtlasTextureId {
                    index: 0,
                    kind: AtlasTextureKind::Monochrome,
                },
                tile_id: TileId(0),
                padding: 0,
                bounds: Bounds::<DevicePixels>::default(),
            },
            transformation,
            element_transform: TransformationMatrix::unit(),
        }
    }

    /// Rotates a quarter turn, so the sprite covers x in 3..5 and y in 1..4.
    fn rotated_sprite_transform() -> TransformationMatrix {
        TransformationMatrix {
            rotation_scale: [[0.0, -1.0], [1.0, 0.0]],
            translation: [5.0, 1.0],
        }
    }

    fn mask_at(x: f32, y: f32, width: f32, height: f32) -> ContentMask<ScaledPixels> {
        ContentMask {
            bounds: Bounds {
                origin: Point {
                    x: scaled(x),
                    y: scaled(y),
                },
                size: Size {
                    width: scaled(width),
                    height: scaled(height),
                },
            },
            ..Default::default()
        }
    }

    #[test]
    fn transformed_sprite_is_clipped_by_its_transformed_bounds() {
        // The mask only overlaps the rotated sprite.
        let mut scene = Scene::default();
        scene.insert_primitive(monochrome_sprite(
            mask_at(3.0, 1.0, 1.0, 3.0),
            rotated_sprite_transform(),
        ));
        assert_eq!(scene.monochrome_sprites.len(), 1);

        // The mask only overlaps the sprite before it is rotated.
        let mut scene = Scene::default();
        scene.insert_primitive(monochrome_sprite(
            mask_at(0.0, 0.0, 1.0, 1.0),
            rotated_sprite_transform(),
        ));
        assert!(scene.monochrome_sprites.is_empty());
    }

    #[test]
    fn transformed_sprite_overlap_preserves_order_against_quads() {
        let mut scene = Scene::default();
        let mut background = quad();
        background.bounds = Bounds {
            origin: Point {
                x: scaled(3.5),
                y: scaled(1.5),
            },
            size: Size {
                width: scaled(1.0),
                height: scaled(1.0),
            },
        };
        scene.insert_primitive(background);
        scene.insert_primitive(monochrome_sprite(mask(), rotated_sprite_transform()));

        assert!(
            scene.monochrome_sprites[0].order > scene.quads[0].order,
            "the later transformed sprite must sort above the overlapping quad"
        );
    }

    fn batches(scene: &mut Scene) -> Vec<PrimitiveBatch> {
        scene.finish();
        scene.batches().collect()
    }

    #[test]
    fn smoothing_and_texture_changes_define_batches() {
        let mut scene = Scene::default();
        for smoothing in [0.0, 0.0, 0.5, 1.0, 0.0] {
            let mut quad = quad();
            quad.corner_smoothing = smoothing;
            scene.insert_primitive(quad);
        }

        for smoothing in [0.0, 0.0, 0.5, 1.0, 0.0] {
            let mut shadow = shadow();
            shadow.corner_smoothing = smoothing;
            scene.insert_primitive(shadow);
        }

        for (texture, smoothing) in [
            (0, 0.0),
            (0, 0.0),
            (0, 0.5),
            (0, 1.0),
            (1, 1.0),
            (1, 0.5),
            (1, 0.0),
        ] {
            let mut sprite = polychrome_sprite(texture);
            sprite.corner_smoothing = smoothing;
            scene.insert_primitive(sprite);
        }

        let batch_signatures = batches(&mut scene)
            .into_iter()
            .map(|batch| match batch {
                PrimitiveBatch::Quads { range, smoothed } => ("quad", None, range, smoothed),
                PrimitiveBatch::Shadows { range, smoothed } => ("shadow", None, range, smoothed),
                PrimitiveBatch::PolychromeSprites {
                    texture_id,
                    range,
                    smoothed,
                } => ("polychrome", Some(texture_id.index), range, smoothed),
                other => panic!("unexpected batch: {other:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            batch_signatures,
            vec![
                ("quad", None, 0..2, false),
                ("quad", None, 2..4, true),
                ("quad", None, 4..5, false),
                ("shadow", None, 0..2, false),
                ("shadow", None, 2..4, true),
                ("shadow", None, 4..5, false),
                ("polychrome", Some(0), 0..2, false),
                ("polychrome", Some(0), 2..4, true),
                ("polychrome", Some(1), 4..6, true),
                ("polychrome", Some(1), 6..7, false),
            ]
        );
    }

    /// A 100x100 quad whose bounds don't overlap `full_bounds()` (used to exercise the
    /// order-reuse path: non-overlapping content reuses low draw-orders).
    fn detached_quad() -> Quad {
        let bounds = Bounds::new(point(scaled(200.0), scaled(200.0)), full_bounds().size);

        Quad {
            bounds,
            content_mask: ContentMask {
                bounds,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn boundary(is_start: bool) -> FilterBoundary {
        FilterBoundary {
            order: 0,
            bounds: full_bounds(),
            content_mask: mask(),
            corner_radii: Corners::default(),
            corner_smoothing: 0.0,
            filters: smallvec::smallvec![ScaledFilter::Blur(scaled(8.0))],
            opacity: 1.0,
            is_start,
            transform: None,
        }
    }

    fn backdrop() -> BackdropFilter {
        BackdropFilter {
            bounds: full_bounds(),
            content_mask: mask(),
            corner_radii: Corners::default(),
            filters: smallvec::smallvec![ScaledFilter::Blur(scaled(20.0))],
            opacity: 1.0,
            ..Default::default()
        }
    }

    fn surface() -> PaintSurface {
        PaintSurface {
            order: 0,
            bounds: full_bounds(),
            content_mask: mask(),
            corner_radii: Corners::default(),
            opacity: 1.0,
            source: SurfaceSource::Unsupported(Size::default()),
        }
    }

    #[test]
    fn backdrop_filter_sorts_before_a_later_overlapping_quad() {
        let mut scene = Scene::default();
        scene.insert_primitive(quad());
        scene.insert_primitive(backdrop());
        scene.insert_primitive(quad());

        assert!(matches!(
            batches(&mut scene).as_slice(),
            [
                PrimitiveBatch::Quads { .. },
                PrimitiveBatch::BackdropFilters(_),
                PrimitiveBatch::Quads { .. }
            ]
        ));
    }

    #[test]
    fn isolation_commands_preserve_order_pairing_and_replay() {
        for active_layer in [false, true] {
            let mut scene = Scene::default();

            if active_layer {
                scene.push_layer(full_bounds());
            }

            scene.insert_primitive(quad());
            scene.insert_primitive(boundary(true));
            scene.insert_primitive(detached_quad());
            scene.insert_primitive(boundary(true));
            scene.insert_primitive(quad());
            scene.insert_primitive(boundary(true));
            scene.insert_primitive(surface());
            scene.insert_primitive(boundary(false));
            scene.insert_primitive(boundary(false));
            scene.insert_primitive(detached_quad());
            scene.insert_primitive(boundary(false));
            scene.insert_primitive(detached_quad());

            if active_layer {
                scene.pop_layer();
            }

            scene.finish();
            assert_eq!(scene.render_plan().requirements().isolated_target_count, 3);

            let commands: Vec<_> = scene
                .render_commands()
                .iter()
                .map(|command| match command {
                    RenderCommand::BeginFilter {
                        boundary_index,
                        target: FilterRenderTarget::Isolated(target),
                    } => ("start", Some((*boundary_index, target.as_usize()))),
                    RenderCommand::EndFilter {
                        boundary_index,
                        target: FilterRenderTarget::Isolated(target),
                        ..
                    } => ("end", Some((*boundary_index, target.as_usize()))),
                    RenderCommand::Batch(PrimitiveBatch::Quads { .. }) => ("quad", None),
                    RenderCommand::Batch(PrimitiveBatch::Surfaces(_)) => ("surface", None),
                    other => panic!("unexpected command: {other:?}"),
                })
                .collect();
            assert_eq!(
                commands,
                [
                    ("quad", None),
                    ("start", Some((0, 0))),
                    ("quad", None),
                    ("start", Some((1, 1))),
                    ("quad", None),
                    ("start", Some((2, 2))),
                    ("surface", None),
                    ("end", Some((2, 2))),
                    ("end", Some((1, 1))),
                    ("quad", None),
                    ("end", Some((0, 0))),
                    ("quad", None),
                ]
            );

            let mut replay = Scene::default();
            replay.replay(0..scene.len(), &scene);
            replay.finish();
            assert_eq!(replay.render_commands(), scene.render_commands());
            assert_eq!(replay.surface_opacities(), &[1.0]);
            assert!(replay.layer_stack.is_empty());
            assert!(!replay.is_in_filter_group());
        }
    }

    #[test]
    fn unmatched_filter_start_renders_inline() {
        let mut scene = Scene::default();
        scene.insert_primitive(boundary(true));
        scene.insert_primitive(quad());
        scene.finish();

        let mut commands = scene.render_commands().iter();
        assert!(matches!(
            commands.next(),
            Some(RenderCommand::BeginFilter {
                target: FilterRenderTarget::Inline,
                ..
            })
        ));
        assert!(matches!(
            commands.next(),
            Some(RenderCommand::Batch(PrimitiveBatch::Quads { .. }))
        ));
        assert!(commands.next().is_none());
        assert!(!scene.requires_offscreen_rendering());
    }

    fn boxed(x: f32, width: f32) -> Bounds<ScaledPixels> {
        Bounds::new(
            Point::new(scaled(x), scaled(0.0)),
            Size::new(scaled(width), scaled(100.0)),
        )
    }

    fn paint_moving(scene: &mut Scene) -> (PolychromeSprite, MovablePlace) {
        let first = scene.len();
        scene.set_movable(Some(MovableSprite::new(full_bounds())));
        scene.insert_primitive(PolychromeSprite {
            bounds: boxed(0.0, 20.0),
            ..polychrome_sprite(0)
        });
        scene.set_movable(None);
        scene.movable_painted_at(first).unwrap()
    }

    #[test]
    fn a_replayed_moving_image_stays_below_what_it_can_reach() {
        for is_layered in [false, true] {
            let mut painted = Scene::default();
            let (sprite, mut place) = paint_moving(&mut painted);
            painted.finish();
            for _ in 0..2 {
                let mut scene = Scene::default();
                if is_layered {
                    scene.push_layer(boxed(0.0, 10.0));
                }
                scene.replay(0..painted.len(), &painted);
                if is_layered {
                    scene.pop_layer();
                    painted = scene;
                    break;
                }
                scene.insert_primitive(Quad {
                    bounds: boxed(60.0, 20.0),
                    ..quad()
                });
                scene.finish();
                assert!(scene.quads[0].order > scene.polychrome_sprites[0].order);
                painted = Scene::default();
                painted.replay(0..scene.len() - 1, &scene);
                painted.finish();
            }
            let moved = PolychromeSprite {
                bounds: boxed(60.0, 20.0),
                ..sprite
            };
            assert!(painted.replace_movable(moved, &mut place));
            assert_eq!(painted.polychrome_sprites[0].bounds, moved.bounds);
        }
    }

    #[test]
    fn a_moving_image_is_not_mistaken_for_another_copy() {
        let mut scene = Scene::default();
        let (sprite, mut place) = paint_moving(&mut scene);
        let mut later = Scene::default();
        later.insert_primitive(sprite);
        let (_, mut other) = paint_moving(&mut later);
        later.finish();
        assert!(!later.replace_movable(sprite, &mut place));
        let moved = PolychromeSprite {
            bounds: boxed(60.0, 20.0),
            ..sprite
        };
        assert!(later.replace_movable(moved, &mut other));
        assert_eq!(later.polychrome_sprites[0].bounds, sprite.bounds);
        assert_eq!(later.polychrome_sprites[1].bounds, moved.bounds);
    }

    #[test]
    fn finish_rebuilds_the_plan_after_direct_primitive_mutation() {
        let mut scene = Scene::default();
        scene.insert_primitive(quad());
        scene.finish();
        let commands = scene.render_commands().to_vec();

        // Primitive storage is public, so direct mutation must change the compiled plan.
        scene.quads.push(quad());
        scene.finish();
        assert_ne!(scene.render_commands(), commands);
        assert_eq!(scene.render_plan().requirements().instance_batch_count, 1);
    }

    #[test]
    fn render_plan_reuses_its_command_allocation_across_frames() {
        let mut scene = Scene::default();
        for _ in 0..32 {
            scene.insert_primitive(quad());
        }
        scene.finish();
        let capacity = scene.render_plan.commands.capacity();
        assert!(capacity >= 32);

        scene.clear();
        assert_eq!(scene.render_plan.commands.capacity(), capacity);
        scene.insert_primitive(quad());
        scene.finish();
        assert_eq!(scene.render_plan.commands.capacity(), capacity);
    }

    #[test]
    fn maximum_draw_order_is_not_treated_as_an_empty_batch_cursor() {
        let mut scene = Scene::default();
        let mut quad = quad();
        quad.order = DrawOrder::MAX;
        scene.quads.push(quad);
        scene.finish();

        assert!(matches!(
            scene.render_commands(),
            [RenderCommand::Batch(PrimitiveBatch::Quads { range, smoothed: false })]
                if range == &(0..1)
        ));
    }

    #[test]
    fn filter_requirements_distinguish_opacity_from_blur() {
        for (name, group, content_blur, backdrop_blur) in [
            ("ordinary quad", false, false, false),
            ("opacity", true, false, false),
            ("content blur", true, true, false),
            ("backdrop blur", false, false, true),
            ("backdrop inside opacity", true, false, true),
        ] {
            let mut scene = Scene::default();
            let mut start = boundary(true);

            if !content_blur {
                start.filters.clear();
                start.opacity = 0.5;
            }

            if group {
                scene.insert_primitive(start.clone());
            }

            if backdrop_blur {
                scene.insert_primitive(backdrop());
            }

            scene.insert_primitive(quad());

            if group {
                scene.insert_primitive(FilterBoundary {
                    is_start: false,
                    ..start
                });
            }

            scene.finish();

            let requirements = scene.render_plan().requirements();
            assert_eq!(
                (
                    requirements.uses_offscreen_target,
                    requirements.uses_blur_target
                ),
                (group || backdrop_blur, content_blur || backdrop_blur),
                "{name}"
            );
        }
    }
}
