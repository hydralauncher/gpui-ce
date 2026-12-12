/// Shader-declared data that can be uploaded without serialization.
///
/// # Safety
/// Implementors need a stable C-compatible layout, no padding, matching the WGSL declaration.
pub unsafe trait BufferData: Sized {
    const WGSL_TYPE: &'static str;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StorageAbi {
    pub wgsl_type: &'static str,
    pub rust_stride: usize,
}

pub const fn storage_abi<T: BufferData>() -> StorageAbi {
    StorageAbi {
        wgsl_type: T::WGSL_TYPE,
        rust_stride: std::mem::size_of::<T>(),
    }
}

pub fn bytes_of<T: BufferData>(value: &T) -> &[u8] {
    unsafe {
        std::slice::from_raw_parts(
            std::ptr::from_ref(value).cast::<u8>(),
            std::mem::size_of::<T>(),
        )
    }
}

pub fn slice_as_bytes<T: BufferData>(values: &[T]) -> &[u8] {
    unsafe {
        std::slice::from_raw_parts(values.as_ptr().cast::<u8>(), std::mem::size_of_val(values))
    }
}

pub use super::pipelines::*;

macro_rules! buffer_data {
        ($($rust:ty => $wgsl:literal),* $(,)?) => {
            $(
                unsafe impl BufferData for $rust {
                    const WGSL_TYPE: &'static str = $wgsl;
                }
            )*
        };
    }

buffer_data! {
    super::common::GlobalUniforms => "GlobalUniforms",
    super::common::FontRasterizationUniforms => "FontRasterizationUniforms",
    super::surface::SurfaceUniforms => "SurfaceUniforms",
    super::blur::BlurUniforms => "BlurUniforms",
    gpui::Quad => "Quad",
    gpui::Shadow => "Shadow",
    gpui::Underline => "Underline",
    gpui::MonochromeSprite => "MonochromeSprite",
    gpui::SubpixelSprite => "SubpixelSprite",
    gpui::PolychromeSprite => "PolychromeSprite",
}

pub const SCENE_STORAGE_ABI: &[StorageAbi] = &[
    storage_abi::<gpui::Quad>(),
    storage_abi::<gpui::Shadow>(),
    storage_abi::<gpui::Underline>(),
    storage_abi::<gpui::MonochromeSprite>(),
    storage_abi::<gpui::SubpixelSprite>(),
    storage_abi::<gpui::PolychromeSprite>(),
];

macro_rules! render_layout {
    ($ty:ty, $name:literal, $($field:ident),+ $(,)?) => {
        gpui::SceneBufferLayout {
            name: $name,
            size: std::mem::size_of::<$ty>(),
            fields: &[$((stringify!($field), std::mem::offset_of!($ty, $field))),+],
        }
    };
}

#[doc(hidden)]
pub const RENDER_BUFFER_LAYOUTS: &[gpui::SceneBufferLayout] = &[
    render_layout!(
        super::common::GlobalUniforms,
        "GlobalUniforms",
        viewport_size,
        premultiplied_alpha,
        padding
    ),
    render_layout!(
        super::common::FontRasterizationUniforms,
        "FontRasterizationUniforms",
        gamma_ratios,
        grayscale_enhanced_contrast,
        subpixel_enhanced_contrast,
        uses_blue_green_red_subpixel_order,
        padding
    ),
    render_layout!(
        super::surface::SurfaceUniforms,
        "SurfaceUniforms",
        bounds,
        content_mask,
        color_format,
        opacity,
        padding0,
        padding1,
        corner_radii
    ),
    render_layout!(
        super::blur::BlurUniforms,
        "BlurUniforms",
        bounds,
        content_mask,
        corner_radii,
        direction,
        standard_deviation,
        opacity,
        sample_count,
        sample_step,
        composite_clip,
        downsample_mode,
        source_size,
        target_size,
        corner_smoothing,
        padding0,
        padding1,
        padding2
    ),
    render_layout!(crate::path_types::PathSprite, "PathSprite", bounds),
    render_layout!(
        crate::path_types::PathRasterizationVertex,
        "PathRasterizationVertex",
        xy_position,
        curve_position,
        color,
        bounds
    ),
];
