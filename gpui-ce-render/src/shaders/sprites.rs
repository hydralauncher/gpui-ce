#[wgsl_rs::wgsl]
pub mod underline {
    use super::super::common::*;
    use wgsl_rs::std::*;

    #[derive(Clone, Copy, Wgsl)]
    pub struct Underline {
        pub order: u32,
        pub padding: u32,
        pub bounds: Bounds,
        pub clip_bounds: Bounds,
        pub content_mask: ContentMask,
        pub color: Hsla,
        pub thickness: f32,
        pub wavy: ShaderBool,
        pub element_transform: TransformationMatrix,
    }
    storage!(group(1), binding(0), UNDERLINES: RuntimeArray<Underline>);

    pub fn wavy_underline_coverage(underline: Underline, position: Vec2f) -> f32 {
        let normalized_position =
            (position - underline.bounds.origin) / underline.bounds.size.y - vec2f(0.0, 0.5);
        let angular_frequency =
            PI * UNDERLINE_WAVE_FREQUENCY * underline.thickness / underline.bounds.size.y;
        let amplitude = underline.thickness * UNDERLINE_WAVE_HEIGHT_RATIO / underline.bounds.size.y;
        let wave_height = sin(normalized_position.x * angular_frequency) * amplitude;
        let wave_slope =
            cos(normalized_position.x * angular_frequency) * amplitude * angular_frequency;
        let signed_distance = (normalized_position.y - wave_height)
            / sqrt(1.0 + wave_slope * wave_slope)
            * underline.bounds.size.y;
        let stroke_distance = abs(signed_distance) - underline.thickness * 0.5;
        antialiased_coverage(stroke_distance)
    }

    #[derive(Wgsl)]
    pub struct UnderlineVarying {
        #[builtin(position)]
        pub position: Vec4f,
        #[location(0)]
        #[interpolate(flat)]
        pub color: Vec4f,
        #[location(1)]
        #[interpolate(flat)]
        pub underline_id: u32,
        #[location(3)]
        pub clip_distances: Vec4f,
        #[location(4)]
        pub local_position: Vec2f,
    }

    #[vertex]
    pub fn vertex_underline(
        #[builtin(vertex_index)] vertex_id: u32,
        #[builtin(instance_index)] instance_id: u32,
    ) -> UnderlineVarying {
        let underline = get!(UNDERLINES)[instance_id as usize];
        let vertex = element_vertex(vertex_id, underline.bounds, underline.element_transform);
        UnderlineVarying {
            position: vertex.clip_position,
            color: hsla_to_rgba(underline.color),
            underline_id: instance_id,
            clip_distances: clip_distances(vertex.local_position, underline.clip_bounds),
            local_position: vertex.local_position,
        }
    }

    #[fragment]
    pub fn fragment_underline(input: UnderlineVarying) -> Vec4f {
        if is_clipped(input.clip_distances) {
            return transparent();
        }
        let underline = get!(UNDERLINES)[input.underline_id as usize];
        if !is_enabled(underline.wavy) {
            return blend_color(
                input.color,
                ContentMask::alpha(underline.content_mask, input.local_position),
            );
        }
        blend_color(
            input.color,
            wavy_underline_coverage(underline, input.local_position)
                * ContentMask::alpha(underline.content_mask, input.local_position),
        )
    }
}

#[wgsl_rs::wgsl]
pub mod monochrome_sprite {
    use super::super::common::*;
    use wgsl_rs::std::*;

    #[derive(Clone, Copy, Wgsl)]
    pub struct MonochromeSprite {
        pub order: u32,
        pub padding: u32,
        pub bounds: Bounds,
        pub content_mask: ContentMask,
        pub color: Hsla,
        pub tile: AtlasTile,
        pub transformation: TransformationMatrix,
        pub element_transform: TransformationMatrix,
    }
    storage!(group(1), binding(0), MONOCHROME_SPRITES: RuntimeArray<MonochromeSprite>);
    texture!(group(1), binding(1), MONOCHROME_TEXTURE: Texture2D<f32>);
    sampler!(group(1), binding(2), MONOCHROME_SAMPLER: Sampler);

    #[derive(Wgsl)]
    pub struct MonochromeSpriteVarying {
        #[builtin(position)]
        pub position: Vec4f,
        #[location(0)]
        pub tile_position: Vec2f,
        #[location(1)]
        #[interpolate(flat)]
        pub color: Vec4f,
        #[location(2)]
        #[interpolate(flat)]
        pub sprite_id: u32,
        #[location(3)]
        pub clip_distances: Vec4f,
        #[location(4)]
        pub local_position: Vec2f,
    }

    #[vertex]
    pub fn vertex_monochrome_sprite(
        #[builtin(vertex_index)] vertex_id: u32,
        #[builtin(instance_index)] instance_id: u32,
    ) -> MonochromeSpriteVarying {
        let sprite = get!(MONOCHROME_SPRITES)[instance_id as usize];
        // Hydra patch: through the element transform, grown for edge antialiasing.
        let vertex = sprite_element_vertex(
            vertex_id,
            sprite.bounds,
            edge_antialias_margin(sprite.element_transform),
            sprite.transformation,
            sprite.element_transform,
        );
        MonochromeSpriteVarying {
            position: vertex.clip_position,
            tile_position: atlas_texture_coordinates(
                vertex.unit_position,
                sprite.tile,
                texture_dimensions(MONOCHROME_TEXTURE),
            ),
            color: hsla_to_rgba(sprite.color),
            sprite_id: instance_id,
            clip_distances: clip_distances(vertex.local_position, sprite.content_mask.bounds),
            local_position: vertex.local_position,
        }
    }

    #[fragment]
    pub fn fragment_monochrome_sprite(input: MonochromeSpriteVarying) -> Vec4f {
        if is_clipped(input.clip_distances) {
            return transparent();
        }
        let sprite = get!(MONOCHROME_SPRITES)[input.sprite_id as usize];
        // Hydra patch: sample inside the tile (half a texel in). A sprite
        // turned by its own transformation (a rotating chevron or spinner
        // icon) samples between texels up to its tile's edge, and the
        // bilinear filter mixed in the neighbouring tile's texels there:
        // stray dots that followed the icon around. An upright sprite samples
        // texel centres, which the clamp leaves alone. A scaled or rotated
        // element also runs a pixel past its tile; fade across that edge.
        let atlas_size = texture_dimensions(MONOCHROME_TEXTURE);
        let tile_position = clamp_to_tile(input.tile_position, sprite.tile, atlas_size);
        let mut edge_coverage = 1.0;
        if !is_linear_identity(sprite.element_transform) {
            edge_coverage = tile_edge_coverage(
                input.tile_position,
                sprite.tile,
                atlas_size,
                sprite_texel_to_pixels(sprite.bounds, sprite.tile, sprite.element_transform),
            );
        }
        let sample =
            texture_sample_level(MONOCHROME_TEXTURE, MONOCHROME_SAMPLER, tile_position, 0.0).x;
        let corrected = apply_contrast_and_gamma_correction(
            sample,
            input.color.rgb(),
            get!(FONT_RASTERIZATION).grayscale_enhanced_contrast,
            get!(FONT_RASTERIZATION).gamma_ratios,
        );
        blend_color(
            input.color,
            corrected
                * edge_coverage
                * ContentMask::alpha(sprite.content_mask, input.local_position),
        )
    }
}

#[wgsl_rs::wgsl]
pub mod polychrome_sprite {
    use super::super::common::*;
    use super::super::corner_smoothing::*;
    use wgsl_rs::std::*;

    #[derive(Clone, Copy, Wgsl)]
    pub struct PolychromeSprite {
        pub order: u32,
        pub grayscale: ShaderBool,
        pub opacity: f32,
        pub corner_smoothing: f32,
        pub bounds: Bounds,
        pub content_mask: ContentMask,
        pub corner_radii: Corners,
        pub tile: AtlasTile,
        pub element_transform: TransformationMatrix,
    }
    storage!(group(1), binding(0), POLYCHROME_SPRITES: RuntimeArray<PolychromeSprite>);

    /// Hydra patch: pixels `plain_picture_rect` stays clear of a picture's rounded corners,
    /// past their antialiased edge.
    pub const PLAIN_PICTURE_EDGE_MARGIN: f32 = 1.0;
    texture!(group(1), binding(1), POLYCHROME_TEXTURE: Texture2D<f32>);
    sampler!(group(1), binding(2), POLYCHROME_SAMPLER: Sampler);

    #[derive(Clone, Copy, Wgsl)]
    pub struct PolychromeVertexData {
        pub position: Vec4f,
        pub tile_position: Vec2f,
        pub sprite_id: u32,
        pub clip_distances: Vec4f,
        pub local_position: Vec2f,
    }

    pub fn prepare_polychrome_vertex(
        vertex_id: u32,
        instance_id: u32,
        sprite: PolychromeSprite,
    ) -> PolychromeVertexData {
        // Hydra patch: through the element transform, grown for edge
        // antialiasing (the texture position runs past the tile there and is
        // clamped back in the fragment shader).
        let margin = edge_antialias_margin(sprite.element_transform);
        let mut drawn = dilate_bounds(sprite.bounds, margin);
        // Hydra patch: upright, only the part inside its clip and the pass's redrawn
        // rectangle (`visible_quad_bounds`); the texture position follows the vertices.
        if margin == 0.0 {
            drawn = visible_quad_bounds(
                sprite.bounds,
                sprite.content_mask.bounds,
                sprite.element_transform,
            );
        }
        let vertex = element_vertex(vertex_id, drawn, sprite.element_transform);
        let unit_position = (vertex.local_position - sprite.bounds.origin) / sprite.bounds.size;
        PolychromeVertexData {
            position: vertex.clip_position,
            tile_position: atlas_texture_coordinates(
                unit_position,
                sprite.tile,
                texture_dimensions(POLYCHROME_TEXTURE),
            ),
            sprite_id: instance_id,
            clip_distances: clip_distances(vertex.local_position, sprite.content_mask.bounds),
            local_position: vertex.local_position,
        }
    }

    pub fn polychrome_color(sprite: PolychromeSprite, tile_position: Vec2f) -> Vec4f {
        // Hydra patch: always inside the tile (half a texel in). A picture
        // drawn larger than its pixels samples between texels up to its
        // edge, where the bilinear filter mixed in the neighbouring tile.
        let position = clamp_to_tile(
            tile_position,
            sprite.tile,
            texture_dimensions(POLYCHROME_TEXTURE),
        );
        let sample = texture_sample_level(POLYCHROME_TEXTURE, POLYCHROME_SAMPLER, position, 0.0);
        let grayscale = dot(sample.rgb(), LINEAR_RGB_LUMA_WEIGHTS);
        select(
            sample,
            vec4f(grayscale, grayscale, grayscale, sample.w),
            is_enabled(sprite.grayscale),
        )
    }

    /// Hydra patch: where a picture's coverage is whole (no fade, no transform, past its
    /// rounded corners), as (min x, min y, max x, max y) in element space; an empty
    /// rectangle when nowhere. The fragment shader samples there without reading the
    /// sprite (see `quad::plain_fill_rect`).
    pub fn plain_picture_rect(sprite: PolychromeSprite) -> Vec4f {
        if !Edges::is_zero(sprite.content_mask.fade_out)
            || !is_linear_identity(sprite.element_transform)
        {
            return vec4f(1.0, 1.0, 0.0, 0.0);
        }
        let radii = sprite.corner_radii;
        // half a pixel in, the edge's antialiased coverage is whole
        let mut inset: f32 = PIXEL_ANTIALIAS_RADIUS;
        if !Corners::is_zero(radii) {
            inset = max(
                max(radii.top_left, radii.top_right),
                max(radii.bottom_right, radii.bottom_left),
            ) + PIXEL_ANTIALIAS_RADIUS
                + PLAIN_PICTURE_EDGE_MARGIN;
        }
        let start = sprite.bounds.origin + vec2f(inset, inset);
        let end = sprite.bounds.origin + sprite.bounds.size - vec2f(inset, inset);
        vec4f(start.x, start.y, end.x, end.y)
    }

    /// Hydra patch: the atlas rectangle `clamp_to_tile` keeps a sampling position in, as
    /// (low x, low y, high x, high y).
    pub fn tile_sampling_rect(tile: AtlasTile) -> Vec4f {
        let atlas_size = texture_dimensions(POLYCHROME_TEXTURE);
        let texture_size = vec2f(atlas_size.x as f32, atlas_size.y as f32);
        let tile_origin = vec2f(tile.bounds.origin.x as f32, tile.bounds.origin.y as f32);
        let tile_size = vec2f(tile.bounds.size.x as f32, tile.bounds.size.y as f32);
        let low = (tile_origin + vec2f(0.5, 0.5)) / texture_size;
        let high = (tile_origin + tile_size - vec2f(0.5, 0.5)) / texture_size;
        vec4f(low.x, low.y, high.x, high.y)
    }

    #[derive(Wgsl)]
    pub struct PolychromeSpriteVarying {
        #[builtin(position)]
        pub position: Vec4f,
        #[location(0)]
        pub tile_position: Vec2f,
        #[location(1)]
        #[interpolate(flat)]
        pub sprite_id: u32,
        #[location(3)]
        pub clip_distances: Vec4f,
        #[location(4)]
        pub local_position: Vec2f,
        #[location(5)]
        #[interpolate(flat)]
        pub plain: Vec4f,
        #[location(6)]
        #[interpolate(flat)]
        pub tile_rect: Vec4f,
        /// x: opacity, y: 1 for grayscale
        #[location(7)]
        #[interpolate(flat)]
        pub opacity_grayscale: Vec2f,
    }

    #[vertex]
    pub fn vertex_polychrome_sprite(
        #[builtin(vertex_index)] vertex_id: u32,
        #[builtin(instance_index)] instance_id: u32,
    ) -> PolychromeSpriteVarying {
        let sprite = get!(POLYCHROME_SPRITES)[instance_id as usize];
        let vertex = prepare_polychrome_vertex(vertex_id, instance_id, sprite);
        PolychromeSpriteVarying {
            position: vertex.position,
            tile_position: vertex.tile_position,
            sprite_id: vertex.sprite_id,
            clip_distances: vertex.clip_distances,
            local_position: vertex.local_position,
            plain: plain_picture_rect(sprite),
            tile_rect: tile_sampling_rect(sprite.tile),
            opacity_grayscale: vec2f(
                sprite.opacity,
                select(0.0, 1.0, is_enabled(sprite.grayscale)),
            ),
        }
    }

    #[fragment]
    pub fn fragment_polychrome_sprite(input: PolychromeSpriteVarying) -> Vec4f {
        if is_clipped(input.clip_distances) {
            return transparent();
        }
        // Hydra patch: whole coverage, without reading the sprite (see `plain_picture_rect`).
        let position = input.local_position;
        let plain = input.plain;
        if position.x >= plain.x
            && position.y >= plain.y
            && position.x <= plain.z
            && position.y <= plain.w
        {
            let rect = input.tile_rect;
            let sampled_at = clamp(
                input.tile_position,
                vec2f(rect.x, rect.y),
                vec2f(rect.z, rect.w),
            );
            let sample =
                texture_sample_level(POLYCHROME_TEXTURE, POLYCHROME_SAMPLER, sampled_at, 0.0);
            let luma = dot(sample.rgb(), LINEAR_RGB_LUMA_WEIGHTS);
            let color = select(
                sample,
                vec4f(luma, luma, luma, sample.w),
                input.opacity_grayscale.y > 0.5,
            );
            return blend_color(color, input.opacity_grayscale.x);
        }
        let sprite = get!(POLYCHROME_SPRITES)[input.sprite_id as usize];
        let color = polychrome_color(sprite, input.tile_position);
        blend_color(
            color,
            sprite.opacity
                * antialiased_coverage(rounded_rectangle_signed_distance(
                    input.local_position,
                    sprite.bounds,
                    sprite.corner_radii,
                ))
                * ContentMask::alpha(sprite.content_mask, input.local_position),
        )
    }

    #[derive(Wgsl)]
    pub struct SmoothedPolychromeSpriteVarying {
        #[builtin(position)]
        pub position: Vec4f,
        #[location(0)]
        pub tile_position: Vec2f,
        #[location(1)]
        #[interpolate(flat)]
        pub sprite_id: u32,
        #[location(2)]
        #[interpolate(flat)]
        pub horizontal_corner_reaches: Vec4f,
        #[location(3)]
        pub clip_distances: Vec4f,
        #[location(4)]
        #[interpolate(flat)]
        pub vertical_corner_reaches: Vec4f,
        #[location(5)]
        #[interpolate(flat)]
        pub smoothing_factors: Vec4f,
        #[location(6)]
        #[interpolate(flat)]
        pub superellipse_power: f32,
        #[location(7)]
        pub local_position: Vec2f,
    }

    #[vertex]
    pub fn vertex_smoothed_polychrome_sprite(
        #[builtin(vertex_index)] vertex_id: u32,
        #[builtin(instance_index)] instance_id: u32,
    ) -> SmoothedPolychromeSpriteVarying {
        let sprite = get!(POLYCHROME_SPRITES)[instance_id as usize];
        let vertex = prepare_polychrome_vertex(vertex_id, instance_id, sprite);
        let prepared = prepare_corners(
            sprite.bounds.size,
            sprite.corner_radii,
            sprite.corner_smoothing,
            true,
        );

        SmoothedPolychromeSpriteVarying {
            position: vertex.position,
            tile_position: vertex.tile_position,
            sprite_id: vertex.sprite_id,
            horizontal_corner_reaches: prepared.horizontal_reaches,
            clip_distances: vertex.clip_distances,
            vertical_corner_reaches: prepared.vertical_reaches,
            smoothing_factors: prepared.smoothing_factors,
            superellipse_power: prepared.superellipse_power,
            local_position: vertex.local_position,
        }
    }

    #[fragment]
    pub fn fragment_smoothed_polychrome_sprite(input: SmoothedPolychromeSpriteVarying) -> Vec4f {
        if is_clipped(input.clip_distances) {
            return transparent();
        }
        let sprite = get!(POLYCHROME_SPRITES)[input.sprite_id as usize];
        let color = polychrome_color(sprite, input.tile_position);
        blend_color(
            color,
            sprite.opacity
                * antialiased_coverage(prepared_corner_signed_distance(
                    input.local_position,
                    sprite.bounds,
                    sprite.corner_radii,
                    sprite.corner_smoothing,
                    PreparedCorners {
                        horizontal_reaches: input.horizontal_corner_reaches,
                        vertical_reaches: input.vertical_corner_reaches,
                        smoothing_factors: input.smoothing_factors,
                        superellipse_power: input.superellipse_power,
                    },
                ))
                * ContentMask::alpha(sprite.content_mask, input.local_position),
        )
    }
}

/// Dual-source LCD glyph pipeline; a separate module keeps the shared instance slot legal.
#[wgsl_rs::wgsl(skip_validation)]
pub mod subpixel_sprite {
    use super::super::common::*;
    use wgsl_rs::std::*;

    #[derive(Clone, Copy, Wgsl)]
    pub struct SubpixelSprite {
        pub order: u32,
        pub padding: u32,
        pub bounds: Bounds,
        pub content_mask: ContentMask,
        pub color: Hsla,
        pub tile: AtlasTile,
        pub transformation: TransformationMatrix,
        pub element_transform: TransformationMatrix,
    }
    storage!(group(1), binding(0), SUBPIXEL_SPRITES: RuntimeArray<SubpixelSprite>);
    texture!(group(1), binding(1), SPRITE_TEXTURE: Texture2D<f32>);
    sampler!(group(1), binding(2), SPRITE_SAMPLER: Sampler);

    #[derive(Wgsl)]
    pub struct SubpixelSpriteOutput {
        #[builtin(position)]
        pub position: Vec4f,
        #[location(0)]
        pub tile_position: Vec2f,
        #[location(1)]
        #[interpolate(flat)]
        pub color: Vec4f,
        #[location(2)]
        #[interpolate(flat)]
        pub sprite_id: u32,
        #[location(3)]
        pub clip_distances: Vec4f,
        #[location(4)]
        pub local_position: Vec2f,
    }
    #[derive(Wgsl)]
    pub struct SubpixelSpriteFragmentOutput {
        #[location(0)]
        #[blend_src(0)]
        pub foreground: Vec4f,
        #[location(0)]
        #[blend_src(1)]
        pub alpha: Vec4f,
    }

    #[vertex]
    pub fn vertex_subpixel_sprite(
        #[builtin(vertex_index)] vertex_id: u32,
        #[builtin(instance_index)] instance_id: u32,
    ) -> SubpixelSpriteOutput {
        let sprite = get!(SUBPIXEL_SPRITES)[instance_id as usize];
        // Hydra patch: through the element transform, grown for edge antialiasing.
        let vertex = sprite_element_vertex(
            vertex_id,
            sprite.bounds,
            edge_antialias_margin(sprite.element_transform),
            sprite.transformation,
            sprite.element_transform,
        );
        SubpixelSpriteOutput {
            position: vertex.clip_position,
            tile_position: atlas_texture_coordinates(
                vertex.unit_position,
                sprite.tile,
                texture_dimensions(SPRITE_TEXTURE),
            ),
            color: hsla_to_rgba(sprite.color),
            sprite_id: instance_id,
            clip_distances: clip_distances(vertex.local_position, sprite.content_mask.bounds),
            local_position: vertex.local_position,
        }
    }

    #[fragment]
    pub fn fragment_subpixel_sprite(input: SubpixelSpriteOutput) -> SubpixelSpriteFragmentOutput {
        if is_clipped(input.clip_distances) {
            return SubpixelSpriteFragmentOutput {
                foreground: transparent(),
                alpha: transparent(),
            };
        }
        let sprite = get!(SUBPIXEL_SPRITES)[input.sprite_id as usize];
        // Hydra patch: a scaled sprite runs a pixel past its tile; sample
        // inside the tile and fade across its edge.
        let mut tile_position = input.tile_position;
        let mut edge_coverage = 1.0;
        if !is_linear_identity(sprite.element_transform) {
            let atlas_size = texture_dimensions(SPRITE_TEXTURE);
            tile_position = clamp_to_tile(input.tile_position, sprite.tile, atlas_size);
            edge_coverage = tile_edge_coverage(
                input.tile_position,
                sprite.tile,
                atlas_size,
                sprite_texel_to_pixels(sprite.bounds, sprite.tile, sprite.element_transform),
            );
        }
        let sampled =
            texture_sample_level(SPRITE_TEXTURE, SPRITE_SAMPLER, tile_position, 0.0).rgb();
        let sample = select(
            sampled,
            sampled.bgr(),
            is_enabled(get!(FONT_RASTERIZATION).uses_blue_green_red_subpixel_order),
        );
        let alpha_corrected = apply_contrast_and_gamma_correction3(
            sample,
            input.color.rgb(),
            get!(FONT_RASTERIZATION).subpixel_enhanced_contrast,
            get!(FONT_RASTERIZATION).gamma_ratios,
        );
        let mask_alpha =
            ContentMask::alpha(sprite.content_mask, input.local_position) * edge_coverage;
        SubpixelSpriteFragmentOutput {
            foreground: vec4f(input.color.x, input.color.y, input.color.z, 1.0),
            alpha: vec4f(
                input.color.w * alpha_corrected.x * mask_alpha,
                input.color.w * alpha_corrected.y * mask_alpha,
                input.color.w * alpha_corrected.z * mask_alpha,
                1.0,
            ),
        }
    }
}
