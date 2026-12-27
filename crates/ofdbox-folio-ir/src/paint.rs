//! Colors, paint, and stroke styles.
//!
//! All colors carry an 8-bit sRGB preview before entering Fixed IR; color
//! spaces such as CMYK, ICC and spot colors are converted by the format adapter
//! and may retain an optional source for writeback. Stroke widths are expressed
//! in millimeters.

use std::hash::{Hash, Hasher};
use std::sync::Arc;

use crate::geometry::{Matrix, Point};

/// An outer drop shadow cast beneath an element.
///
/// The offset and blur are in the element's parent space, in millimetres; the
/// colour's alpha is the shadow's opacity.
#[derive(Clone, Debug, PartialEq)]
pub struct Shadow {
    /// Shadow colour, alpha included.
    pub color: Rgba,
    /// Offset from the drawn element, x to the right and y down.
    pub offset: (f64, f64),
    /// Blur radius.
    pub blur: f64,
}

impl Shadow {
    /// The shadow seen through a parent transform: the offset moves with the
    /// transform's linear part and the blur scales with it.
    pub fn in_space(&self, transform: Matrix) -> Self {
        let (dx, dy) = self.offset;
        let scale = (transform.a * transform.d - transform.b * transform.c)
            .abs()
            .sqrt();
        Self {
            offset: (
                transform.a * dx + transform.c * dy,
                transform.b * dx + transform.d * dy,
            ),
            blur: self.blur * scale,
            color: self.color.clone(),
        }
    }
}

/// A sampled tint transform for a Separation or DeviceN colour space.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SampledTint {
    /// Sample counts for each input dimension.
    pub grid: Vec<u16>,
    /// Number of alternate-space output components.
    pub outputs: u16,
    /// Row-major samples normalized to the `0..=65535` range.
    pub samples: Vec<u16>,
}

/// A non-device colour space definition retained for PDF writeback.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ColorSourceSpace {
    /// DeviceGray.
    Gray,
    /// DeviceRGB.
    Rgb,
    /// DeviceCMYK.
    Cmyk,
    /// ICCBased colour space with its embedded profile.
    Icc {
        /// ICC profile bytes.
        profile: Vec<u8>,
        /// Number of colour components declared by the profile.
        components: u8,
    },
    /// Separation (spot) colour space.
    Separation {
        /// Spot colourant name.
        name: String,
        /// Alternate colour space receiving the tint transform output.
        alternate: Box<ColorSourceSpace>,
        /// Sampled tint transform from one input to alternate components.
        tint: SampledTint,
    },
    /// Multi-component DeviceN colour space.
    DeviceN {
        /// Colorant names in component order.
        names: Vec<String>,
        /// Alternate colour space receiving the tint transform output.
        alternate: Box<ColorSourceSpace>,
        /// Sampled tint transform from the colorant components to alternate components.
        tint: SampledTint,
    },
}

impl ColorSourceSpace {
    /// Number of input components expected by this colour space.
    pub fn components(&self) -> usize {
        match self {
            Self::Gray => 1,
            Self::Rgb => 3,
            Self::Cmyk => 4,
            Self::Icc { components, .. } => usize::from(*components),
            Self::Separation { .. } => 1,
            Self::DeviceN { names, .. } => names.len(),
        }
    }
}

/// A PDF image colour space retained for raw image writeback.
///
/// Unlike [`ColorSourceSpace`], this preserves image-specific colour spaces such as
/// Indexed palettes, CIE Lab and calibrated spaces. The sample bytes written by the
/// PDF writer remain in this space, so no colour conversion is implied.
#[derive(Clone, Debug, PartialEq)]
pub enum ImageColorSpace {
    /// DeviceGray.
    Gray,
    /// DeviceRGB.
    Rgb,
    /// DeviceCMYK.
    Cmyk,
    /// ICCBased colour space with its embedded profile.
    Icc {
        /// ICC profile bytes.
        profile: Vec<u8>,
        /// Number of colour components declared by the profile.
        components: u8,
    },
    /// Indexed colour space into a base space.
    Indexed {
        /// Base colour space receiving palette entries.
        base: Box<ImageColorSpace>,
        /// Highest valid palette index.
        hival: u32,
        /// Palette bytes in the base space, three or more bytes per entry.
        lookup: Arc<[u8]>,
    },
    /// Separation (spot) colour space with a sampled tint transform.
    Separation {
        /// Spot colourant name.
        name: String,
        /// Alternate colour space receiving the tint transform output.
        alternate: Box<ImageColorSpace>,
        /// Sampled tint transform from one input to alternate components.
        tint: SampledTint,
    },
    /// Multi-component DeviceN colour space with a sampled tint transform.
    DeviceN {
        /// Colorant names in component order.
        names: Vec<String>,
        /// Alternate colour space receiving the tint transform output.
        alternate: Box<ImageColorSpace>,
        /// Sampled tint transform from colorant components to alternate components.
        tint: SampledTint,
    },
    /// CIE L*a*b* colour space.
    Lab {
        /// XYZ white point.
        white_point: [f64; 3],
        /// Component ranges: a minimum/maximum, then b minimum/maximum.
        range: [f64; 4],
    },
    /// Calibrated grayscale colour space.
    CalGray {
        /// XYZ white point.
        white_point: [f64; 3],
        /// Optional XYZ black point.
        black_point: Option<[f64; 3]>,
        /// Decoding gamma.
        gamma: f64,
    },
    /// Calibrated RGB colour space.
    CalRgb {
        /// XYZ white point.
        white_point: [f64; 3],
        /// Optional XYZ black point.
        black_point: Option<[f64; 3]>,
        /// Per-component decoding gamma values.
        gamma: [f64; 3],
        /// RGB-to-XYZ matrix.
        matrix: [f64; 9],
    },
}

impl ImageColorSpace {
    /// Number of sample components expected by this colour space.
    pub fn components(&self) -> usize {
        match self {
            Self::Gray | Self::Indexed { .. } | Self::Separation { .. } | Self::CalGray { .. } => 1,
            Self::Rgb | Self::Lab { .. } | Self::CalRgb { .. } => 3,
            Self::Cmyk => 4,
            Self::Icc { components, .. } => usize::from(*components),
            Self::DeviceN { names, .. } => names.len(),
        }
    }
}

impl From<ColorSourceSpace> for ImageColorSpace {
    fn from(space: ColorSourceSpace) -> Self {
        match space {
            ColorSourceSpace::Gray => Self::Gray,
            ColorSourceSpace::Rgb => Self::Rgb,
            ColorSourceSpace::Cmyk => Self::Cmyk,
            ColorSourceSpace::Icc {
                profile,
                components,
            } => Self::Icc {
                profile,
                components,
            },
            ColorSourceSpace::Separation {
                name,
                alternate,
                tint,
            } => Self::Separation {
                name,
                alternate: Box::new((*alternate).into()),
                tint,
            },
            ColorSourceSpace::DeviceN {
                names,
                alternate,
                tint,
            } => Self::DeviceN {
                names,
                alternate: Box::new((*alternate).into()),
                tint,
            },
        }
    }
}

/// A solid paint's original colour source, retained for writeback.
#[derive(Clone, Debug, PartialEq)]
pub enum ColorSource {
    /// Device gray component.
    Gray(f32),
    /// Device RGB components.
    Rgb([f32; 3]),
    /// Device CMYK components.
    Cmyk([f32; 4]),
    /// Original ICC, Separation or DeviceN colour space and its component values.
    ColorSpace {
        /// Component values in the colour space.
        values: Vec<f32>,
        /// Colour space definition.
        space: ColorSourceSpace,
    },
}

/// An 8-bit sRGB color with an optional original colour source.
#[derive(Clone, Debug)]
pub struct Rgba {
    /// Red component.
    pub r: u8,
    /// Green component.
    pub g: u8,
    /// Blue component.
    pub b: u8,
    /// Alpha component.
    pub a: u8,
    /// Original colour source retained for format writeback, if known.
    pub source: Option<Box<ColorSource>>,
}

impl PartialEq for Rgba {
    fn eq(&self, other: &Self) -> bool {
        self.r == other.r && self.g == other.g && self.b == other.b && self.a == other.a
    }
}

impl Eq for Rgba {}

impl Hash for Rgba {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.r.hash(state);
        self.g.hash(state);
        self.b.hash(state);
        self.a.hash(state);
    }
}

impl Rgba {
    /// Black.
    pub const BLACK: Self = Self::new(0, 0, 0, 255);
    /// White.
    pub const WHITE: Self = Self::new(255, 255, 255, 255);
    /// Fully transparent.
    pub const TRANSPARENT: Self = Self::new(0, 0, 0, 0);

    /// Create a color.
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self {
            r,
            g,
            b,
            a,
            source: None,
        }
    }

    /// Create an opaque color.
    pub const fn from_rgb(r: u8, g: u8, b: u8) -> Self {
        Self::new(r, g, b, 255)
    }

    /// Create a color from 8-bit components.
    pub const fn from_rgba8(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self::new(r, g, b, a)
    }

    /// Attach the original colour source used for writeback.
    pub fn with_source(mut self, source: ColorSource) -> Self {
        self.source = Some(Box::new(source));
        self
    }

    /// Remove the original colour source.
    pub fn without_source(mut self) -> Self {
        self.source = None;
        self
    }

    /// Return the original colour source, if known.
    pub fn color_source(&self) -> Option<ColorSource> {
        self.source.as_deref().cloned()
    }

    /// Borrow the original colour source, if known.
    pub fn color_source_ref(&self) -> Option<&ColorSource> {
        self.source.as_deref()
    }

    /// Return `[r, g, b, a]`.
    pub const fn to_array(&self) -> [u8; 4] {
        [self.r, self.g, self.b, self.a]
    }

    /// Return the 8-bit non-premultiplied components.
    pub const fn to_rgba8(&self) -> [u8; 4] {
        self.to_array()
    }
}

impl Default for Rgba {
    fn default() -> Self {
        Self::BLACK
    }
}

/// Line cap style.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LineCap {
    /// Butt cap.
    #[default]
    Butt,
    /// Round cap.
    Round,
    /// Square cap.
    Square,
}

/// Line segment join style.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum LineJoin {
    /// Miter join.
    #[default]
    Miter,
    /// Round join.
    Round,
    /// Bevel join.
    Bevel,
}

/// Fill rule.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum FillRule {
    /// Non-zero winding rule.
    #[default]
    NonZero,
    /// Even-odd rule.
    EvenOdd,
}

/// Stroke style.
#[derive(Clone, Debug, PartialEq)]
pub struct StrokeStyle {
    /// Line width, in millimeters.
    pub width: f64,
    /// Line cap.
    pub cap: LineCap,
    /// Join.
    pub join: LineJoin,
    /// Dash pattern, in millimeters; an empty array means a solid line.
    pub dash: Vec<f64>,
    /// Dash starting offset, in millimeters.
    pub dash_offset: f64,
    /// Miter limit.
    pub miter_limit: f64,
}

impl Default for StrokeStyle {
    fn default() -> Self {
        Self {
            width: 1.0,
            cap: LineCap::Butt,
            join: LineJoin::Miter,
            dash: Vec::new(),
            dash_offset: 0.0,
            miter_limit: 4.0,
        }
    }
}

/// A stroke with its paint.
#[derive(Clone, Debug, PartialEq)]
pub struct StrokePaint {
    /// Stroke paint.
    pub paint: Paint,
    /// Stroke style.
    pub style: StrokeStyle,
}

/// A color gradient stop.
#[derive(Clone, Debug, PartialEq)]
pub struct GradientStop {
    /// Position, ranging from 0.0 to 1.0.
    pub offset: f64,
    /// Color.
    pub color: Rgba,
}

/// How a gradient fills beyond its end stops.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum GradientExtend {
    /// Keep the end stop colors.
    #[default]
    Pad,
    /// Repeat the gradient.
    Repeat,
    /// Reflect the gradient.
    Reflect,
}

/// A linear gradient.
#[derive(Clone, Debug, PartialEq)]
pub struct LinearGradient {
    /// Start point.
    pub start: Point,
    /// End point.
    pub end: Point,
    /// Color stops.
    pub stops: Vec<GradientStop>,
    /// Fill behavior for repeated or reflected color cycles.
    pub extend: GradientExtend,
    /// Whether the gradient paints beyond the start point.
    pub extend_start: bool,
    /// Whether the gradient paints beyond the end point.
    pub extend_end: bool,
}

/// Explicit parameterization of a two-point radial shading.
///
/// A point can lie on two members of the interpolated circle family. The
/// parameter interval selects which members are painted; the highest valid
/// parameter wins, matching the order in which a sweep of hollow circles is
/// drawn. `color_frequency` is the number of color cycles per unit parameter
/// for Repeat/Reflect mappings.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RadialShading {
    /// Lowest allowed circle-family parameter.
    pub parameter_start: f64,
    /// Highest allowed circle-family parameter.
    pub parameter_end: f64,
    /// Number of base color cycles per unit parameter for Repeat/Reflect.
    pub color_frequency: f64,
}

/// A radial gradient, supporting the two-point conical form and elliptical squash.
#[derive(Clone, Debug, PartialEq)]
pub struct RadialGradient {
    /// Start center.
    pub start_center: Point,
    /// Start radius, in millimeters.
    pub start_radius: f64,
    /// End center.
    pub end_center: Point,
    /// End radius, in millimeters.
    pub end_radius: f64,
    /// Color stops.
    pub stops: Vec<GradientStop>,
    /// Fill behavior for repeated or reflected color cycles.
    pub extend: GradientExtend,
    /// Whether the gradient paints beyond the start circle.
    pub extend_start: bool,
    /// Whether the gradient paints beyond the end circle.
    pub extend_end: bool,
    /// Ellipse eccentricity; 0 means a circle.
    pub eccentricity: f64,
    /// Angle between the ellipse major axis and the positive X axis, in degrees.
    pub angle: f64,
    /// Optional explicit radial parameterization for renderers that can select
    /// the correct root of the circle-family equation.
    pub shading: Option<RadialShading>,
}

/// Blend mode used when compositing a group or painted element onto its backdrop.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum BlendMode {
    /// Source-over compositing.
    #[default]
    Normal,
    /// Multiply source and backdrop.
    Multiply,
    /// Screen source and backdrop.
    Screen,
    /// Overlay source and backdrop.
    Overlay,
    /// Keep the darker component.
    Darken,
    /// Keep the lighter component.
    Lighten,
    /// Color dodge.
    ColorDodge,
    /// Color burn.
    ColorBurn,
    /// Hard light.
    HardLight,
    /// Soft light.
    SoftLight,
    /// Difference.
    Difference,
    /// Exclusion.
    Exclusion,
    /// Hue component.
    Hue,
    /// Saturation component.
    Saturation,
    /// Color component.
    Color,
    /// Luminosity component.
    Luminosity,
}

/// The paint used for filling or stroking.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Paint {
    /// A solid color.
    Color(Rgba),
    /// A linear gradient.
    LinearGradient(LinearGradient),
    /// A radial gradient.
    RadialGradient(RadialGradient),
}

impl Default for Paint {
    fn default() -> Self {
        Self::Color(Rgba::BLACK)
    }
}

#[cfg(test)]
mod tests {
    use super::{ColorSource, GradientExtend, LineCap, Paint, Rgba, Shadow, StrokeStyle};
    use crate::geometry::Matrix;

    #[test]
    fn rgba_source_is_ignored_for_preview_equality() {
        let color = Rgba::from_rgb(10, 20, 30).with_source(ColorSource::Cmyk([0.1, 0.2, 0.3, 0.4]));
        assert_eq!(color, Rgba::from_rgb(10, 20, 30));
        assert_eq!(
            color.color_source(),
            Some(ColorSource::Cmyk([0.1, 0.2, 0.3, 0.4]))
        );
        assert_eq!(color.without_source().color_source(), None);
    }

    #[test]
    fn defaults_use_black_solid_stroke() {
        assert_eq!(Paint::default(), Paint::Color(Rgba::BLACK));
        let stroke = StrokeStyle::default();
        assert_eq!(stroke.cap, LineCap::Butt);
        assert!(stroke.dash.is_empty());
    }

    #[test]
    fn gradient_extend_defaults_to_pad() {
        assert_eq!(GradientExtend::default(), GradientExtend::Pad);
    }

    #[test]
    fn a_shadow_follows_a_parent_space() {
        let shadow = Shadow {
            color: Rgba::new(0, 0, 0, 110),
            offset: (1.0, 2.0),
            blur: 3.0,
        };
        // Translate only: the offset is unchanged and so is the blur.
        let moved = shadow.in_space(Matrix::translate(10.0, 20.0));
        assert_eq!(moved.offset, (1.0, 2.0));
        assert_eq!(moved.blur, 3.0);
        // A quarter turn turns the offset and keeps its length.
        let turned = shadow.in_space(Matrix::rotate(std::f64::consts::FRAC_PI_2));
        assert!((turned.offset.0 + 2.0).abs() < 1e-9);
        assert!((turned.offset.1 - 1.0).abs() < 1e-9);
        // Scaling scales both the offset and the blur.
        let scaled = shadow.in_space(Matrix::scale(2.0, 2.0));
        assert_eq!(scaled.offset, (2.0, 4.0));
        assert_eq!(scaled.blur, 6.0);
        assert_eq!(scaled.color, shadow.color);
    }
}
