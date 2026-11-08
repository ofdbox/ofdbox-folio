//! Bridge from hayro-interpret's `Device` into the folio Fixed IR scene.
//!
//! This is a PoC: text is emitted as glyph outlines (not text elements yet),
//! patterns/soft masks are approximated or skipped, and Type3 glyphs are skipped.

use std::sync::Arc;

use hayro_interpret::font::{Glyph, GlyphRun};
use hayro_interpret::util::TransformExt;
use hayro_interpret::{
    BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, FillRule as HayroFillRule, Image,
    ImageData, ImageDrawProps, InterpreterCache, InterpreterSettings, LumaData,
    Paint as HayroPaint, SoftMask, StrokeProps,
};
use hayro_syntax::page::Page;
use kurbo::{Affine, BezPath, PathEl, Rect as KurboRect};
use ofdbox_folio_ir::{
    Clip, Element, FillRule, Group, ImageAsset, ImageElement, ImageFormat, LineCap, LineJoin,
    Matrix, Paint, Path, PathElement, Point, Rect, Rgba, Scene, Size, StrokePaint, StrokeStyle,
};

const PT_TO_MM: f64 = 25.4 / 72.0;

fn affine_matrix(affine: Affine) -> Matrix {
    let c = affine.as_coeffs();
    Matrix::new(c[0], c[1], c[2], c[3], c[4], c[5])
}

fn transform_point(matrix: Matrix, x: f64, y: f64) -> Point {
    matrix.apply(Point::new(x, y))
}

fn bez_to_folio(path: &BezPath, matrix: Matrix) -> Path {
    let mut out = Path::new();
    for element in path.elements() {
        match *element {
            PathEl::MoveTo(p) => out.move_to(transform_point(matrix, p.x, p.y)),
            PathEl::LineTo(p) => out.line_to(transform_point(matrix, p.x, p.y)),
            PathEl::QuadTo(c, p) => out.quadratic_to(
                transform_point(matrix, c.x, c.y),
                transform_point(matrix, p.x, p.y),
            ),
            PathEl::CurveTo(c1, c2, p) => out.cubic_to(
                transform_point(matrix, c1.x, c1.y),
                transform_point(matrix, c2.x, c2.y),
                transform_point(matrix, p.x, p.y),
            ),
            PathEl::ClosePath => out.close(),
        }
    }
    out
}

fn rect_path(rect: KurboRect, matrix: Matrix) -> Path {
    let mut path = Path::new();
    path.move_to(transform_point(matrix, rect.x0, rect.y0));
    path.line_to(transform_point(matrix, rect.x1, rect.y0));
    path.line_to(transform_point(matrix, rect.x1, rect.y1));
    path.line_to(transform_point(matrix, rect.x0, rect.y1));
    path.close();
    path
}

fn hayro_fill_rule(rule: HayroFillRule) -> FillRule {
    match rule {
        HayroFillRule::NonZero => FillRule::NonZero,
        HayroFillRule::EvenOdd => FillRule::EvenOdd,
    }
}

fn hayro_color(color: hayro_interpret::color::Color) -> Rgba {
    let [r, g, b, a] = color.to_rgba().to_rgba8();
    Rgba::new(r, g, b, a)
}

fn paint(paint: &HayroPaint<'_>, stats: &mut BridgeStats) -> Paint {
    match paint {
        HayroPaint::Color(color) => Paint::Color(hayro_color(color.clone())),
        HayroPaint::Pattern(_) => {
            stats.unsupported_patterns += 1;
            // Approximate unsupported patterns with opaque black so the shape is
            // still visible in the comparison (instead of dropping it entirely).
            Paint::Color(Rgba::BLACK)
        }
    }
}

fn stroke(
    stroke: &StrokeProps,
    paint_value: &HayroPaint<'_>,
    stats: &mut BridgeStats,
) -> StrokePaint {
    StrokePaint {
        paint: paint(paint_value, stats),
        style: StrokeStyle {
            width: stroke.line_width as f64 * PT_TO_MM,
            cap: match stroke.line_cap {
                kurbo::Cap::Butt => LineCap::Butt,
                kurbo::Cap::Round => LineCap::Round,
                kurbo::Cap::Square => LineCap::Square,
            },
            join: match stroke.line_join {
                kurbo::Join::Miter => LineJoin::Miter,
                kurbo::Join::Round => LineJoin::Round,
                kurbo::Join::Bevel => LineJoin::Bevel,
            },
            dash: stroke
                .dash_array
                .iter()
                .map(|value| f64::from(*value) * PT_TO_MM)
                .collect(),
            dash_offset: f64::from(stroke.dash_offset) * PT_TO_MM,
            miter_limit: f64::from(stroke.miter_limit),
        },
    }
}

#[derive(Default, Debug)]
pub struct BridgeStats {
    pub paths: usize,
    pub glyphs: usize,
    pub images: usize,
    pub clips: usize,
    pub groups: usize,
    pub unsupported_type3: usize,
    pub unsupported_patterns: usize,
    pub unsupported_masks: usize,
    pub unsupported_blends: usize,
}

pub struct SceneDevice {
    stack: Vec<Group>,
    base: Matrix,
    stats: BridgeStats,
    png_cache: Vec<(u64, Arc<ImageAsset>)>,
}

impl SceneDevice {
    fn new(base: Matrix) -> Self {
        Self {
            stack: vec![Group::new(Matrix::IDENTITY)],
            base,
            stats: BridgeStats::default(),
            png_cache: Vec::new(),
        }
    }

    pub fn finish(mut self) -> (Group, BridgeStats) {
        while self.stack.len() > 1 {
            self.close_group();
        }
        (self.stack.pop().unwrap(), self.stats)
    }

    fn current(&mut self) -> &mut Group {
        self.stack
            .last_mut()
            .expect("scene group stack is never empty")
    }

    fn push_group(&mut self, group: Group) {
        self.stack.push(group);
    }

    fn close_group(&mut self) {
        if self.stack.len() <= 1 {
            return;
        }
        let group = self.stack.pop().unwrap();
        self.current().children.push(Element::Group(group));
    }

    fn push_element(&mut self, element: Element) {
        self.current().children.push(element);
    }

    fn paint_shape(&mut self, path: Path, props: &DrawProps<'_>, mode: &DrawMode) {
        if matches!(mode, DrawMode::Invisible) || path.is_empty() {
            return;
        }
        let mut rule = FillRule::NonZero;
        let (fill, stroke) = match mode {
            DrawMode::Fill(fill_rule) => {
                rule = hayro_fill_rule(*fill_rule);
                (Some(paint(&props.paint, &mut self.stats)), None)
            }
            DrawMode::Stroke(s) => (None, Some(stroke(s, &props.paint, &mut self.stats))),
            DrawMode::FillAndStroke(fill_rule, s) => {
                rule = hayro_fill_rule(*fill_rule);
                (
                    Some(paint(&props.paint, &mut self.stats)),
                    Some(stroke(s, &props.paint, &mut self.stats)),
                )
            }
            DrawMode::Invisible => (None, None),
        };
        self.stats.paths += 1;
        self.push_element(Element::Path(PathElement {
            path: Arc::new(path),
            transform: Matrix::IDENTITY,
            fill,
            stroke,
            rule,
        }));
    }

    fn image_eq(&mut self, width: u32, height: u32, rgba: Vec<u8>, transform: Affine, rect: Rect) {
        if width == 0 || height == 0 || rgba.len() != width as usize * height as usize * 4 {
            return;
        }
        let transform = affine_matrix(transform).then(self.base);
        let encoded = encode_png(width, height, &rgba);
        let key = hash_bytes(&encoded);
        let asset = if let Some((_, asset)) = self.png_cache.iter().find(|(k, _)| *k == key) {
            Arc::clone(asset)
        } else {
            let asset = Arc::new(ImageAsset::new(
                ImageFormat::Png,
                Arc::from(encoded),
                width,
                height,
            ));
            self.png_cache.push((key, Arc::clone(&asset)));
            asset
        };
        self.stats.images += 1;
        self.push_element(Element::Image(ImageElement {
            image: asset,
            rect,
            transform,
            alpha: 1.0,
        }));
    }
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hash = 1469598103934665603_u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(1099511628211);
    }
    hash
}

fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("png header");
        writer.write_image_data(rgba).expect("png data");
    }
    out
}

fn image_rgba(data: ImageData, alpha: Option<LumaData>) -> (u32, u32, Vec<u8>) {
    let (rgb, width, height) = match data {
        ImageData::Rgb(rgb) => (rgb.data, rgb.width, rgb.height),
        ImageData::Luma(luma) => {
            let rgb = luma
                .data
                .iter()
                .flat_map(|value| [*value, *value, *value])
                .collect::<Vec<u8>>();
            (rgb, luma.width, luma.height)
        }
    };
    let rgba = if let Some(alpha) = alpha
        && alpha.width == width
        && alpha.height == height
        && alpha.data.len() == rgb.len() / 3
    {
        rgb.chunks(3)
            .zip(alpha.data.iter())
            .flat_map(|(rgb, a)| [rgb[0], rgb[1], rgb[2], *a])
            .collect()
    } else {
        rgb.chunks(3)
            .flat_map(|rgb| [rgb[0], rgb[1], rgb[2], 255])
            .collect()
    };
    (width, height, rgba)
}

impl<'a> Device<'a> for SceneDevice {
    fn draw_path(&mut self, path: &BezPath, props: DrawProps<'a>, draw_mode: &DrawMode) {
        let matrix = affine_matrix(props.transform).then(self.base);
        let folio = bez_to_folio(path, matrix);
        self.paint_shape(folio, &props, draw_mode);
    }

    fn push_clip_path(&mut self, clip_path: &ClipPath) {
        let path = bez_to_folio(&clip_path.path, self.base);
        let group = Group {
            transform: Matrix::IDENTITY,
            clip: Some(Arc::new(Clip {
                path: Arc::new(path),
                rule: hayro_fill_rule(clip_path.fill),
            })),
            opacity: 1.0,
            children: Vec::new(),
        };
        self.stats.clips += 1;
        self.push_group(group);
    }

    fn push_clip_rect(&mut self, rect: &KurboRect) {
        let path = rect_path(*rect, self.base);
        let group = Group {
            transform: Matrix::IDENTITY,
            clip: Some(Arc::new(Clip {
                path: Arc::new(path),
                rule: FillRule::NonZero,
            })),
            opacity: 1.0,
            children: Vec::new(),
        };
        self.stats.clips += 1;
        self.push_group(group);
    }

    fn push_transparency_group(
        &mut self,
        opacity: f32,
        mask: Option<SoftMask<'a>>,
        blend_mode: BlendMode,
    ) {
        if mask.is_some() {
            self.stats.unsupported_masks += 1;
        }
        if blend_mode != BlendMode::Normal {
            self.stats.unsupported_blends += 1;
        }
        self.stats.groups += 1;
        self.push_group(Group {
            transform: Matrix::IDENTITY,
            clip: None,
            opacity,
            children: Vec::new(),
        });
    }

    fn draw_glyph_run(
        &mut self,
        glyph_run: &GlyphRun<'_, 'a>,
        props: DrawProps<'a>,
        draw_mode: &DrawMode,
    ) {
        if matches!(draw_mode, DrawMode::Invisible) {
            return;
        }
        for glyph in glyph_run.glyphs() {
            let transform = props.transform * glyph.transform();
            match &**glyph {
                Glyph::Outline(outline) => {
                    let path = outline.outline();
                    let matrix = affine_matrix(transform).then(self.base);
                    let folio = bez_to_folio(&path, matrix);
                    self.stats.glyphs += 1;
                    self.paint_shape(folio, &props, draw_mode);
                }
                Glyph::Type3(_) => {
                    self.stats.unsupported_type3 += 1;
                }
            }
        }
    }

    fn draw_image(&mut self, image: Image<'a, '_>, props: ImageDrawProps<'a>) {
        match image {
            Image::Raster(raster) => {
                raster.with_rgba(
                    |data, alpha| {
                        let (sx, sy) = data.scale_factors();
                        let (width, height, rgba) = image_rgba(data, alpha);
                        let transform =
                            props.transform * Affine::scale_non_uniform(sx as f64, sy as f64);
                        let rect = Rect::new(0.0, 0.0, f64::from(width), f64::from(height));
                        self.image_eq(width, height, rgba, transform, rect);
                    },
                    None,
                );
            }
            Image::Stencil(stencil) => {
                stencil.with_stencil(
                    |data, paint| {
                        let (sx, sy) = data.scale_factors;
                        let transform =
                            props.transform * Affine::scale_non_uniform(sx as f64, sy as f64);
                        let color = match paint {
                            HayroPaint::Color(color) => hayro_color(color.clone()).to_array(),
                            HayroPaint::Pattern(_) => {
                                self.stats.unsupported_patterns += 1;
                                [0, 0, 0, 0]
                            }
                        };
                        let rgba = data
                            .data
                            .iter()
                            .flat_map(|value| if *value == 255 { color } else { [0, 0, 0, 0] })
                            .collect::<Vec<u8>>();
                        let rect =
                            Rect::new(0.0, 0.0, f64::from(data.width), f64::from(data.height));
                        self.image_eq(data.width, data.height, rgba, transform, rect);
                    },
                    None,
                );
            }
        }
    }

    fn pop_clip(&mut self) {
        self.close_group();
    }

    fn pop_transparency_group(&mut self) {
        self.close_group();
    }
}

pub fn build_scene<'a>(
    page: &'a Page<'a>,
    cache: &'a InterpreterCache<'a>,
) -> (Scene, BridgeStats) {
    let (width, height) = page.render_dimensions();
    let scene_size = Size::new(f64::from(width) * PT_TO_MM, f64::from(height) * PT_TO_MM);
    let base = Matrix::scale(PT_TO_MM, PT_TO_MM);
    let mut device = SceneDevice::new(base);
    let bbox = KurboRect::new(0.0, 0.0, f64::from(width), f64::from(height));
    let mut context = Context::new(
        page.initial_transform(true).to_kurbo(),
        bbox,
        cache,
        page.xref(),
        InterpreterSettings::default(),
    );
    hayro_interpret::interpret_page(page, &mut context, &mut device);
    let (root, stats) = device.finish();
    (
        Scene {
            size: scene_size,
            root,
            diagnostics: Vec::new(),
        },
        stats,
    )
}
