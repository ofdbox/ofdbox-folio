//! GPU compositing pipelines used by the wgpu scene renderer.
//!
//! These pipelines provide the layer operations that the path compute pass and
//! the text/image render pipelines cannot express by themselves: premultiplied
//! layer blending (including all PDF blend modes), clipping, soft-mask
//! application and conversion, separable Gaussian blur for drop shadows,
//! knockout accumulation and the final unpremultiplied blit to a caller target.

#![allow(dead_code)]

#[cfg(feature = "wgpu30")]
use wgpu as wgpu_lib;
#[cfg(feature = "wgpu27")]
use wgpu27 as wgpu_lib;

fn storage_entry(
    binding: u32,
    visibility: wgpu_lib::ShaderStages,
) -> wgpu_lib::BindGroupLayoutEntry {
    wgpu_lib::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu_lib::BindingType::Buffer {
            ty: wgpu_lib::BufferBindingType::Storage { read_only: true },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn texture_entry(
    binding: u32,
    visibility: wgpu_lib::ShaderStages,
    filterable: bool,
) -> wgpu_lib::BindGroupLayoutEntry {
    wgpu_lib::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu_lib::BindingType::Texture {
            sample_type: wgpu_lib::TextureSampleType::Float { filterable },
            view_dimension: wgpu_lib::TextureViewDimension::D2,
            multisampled: false,
        },
        count: None,
    }
}

fn uniform_entry(
    binding: u32,
    visibility: wgpu_lib::ShaderStages,
) -> wgpu_lib::BindGroupLayoutEntry {
    wgpu_lib::BindGroupLayoutEntry {
        binding,
        visibility,
        ty: wgpu_lib::BindingType::Buffer {
            ty: wgpu_lib::BufferBindingType::Uniform,
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn fullscreen_render_pipeline(
    device: &wgpu_lib::Device,
    label: &str,
    module: &wgpu_lib::ShaderModule,
    entry: &str,
    layout: &wgpu_lib::PipelineLayout,
    blend: Option<wgpu_lib::BlendState>,
) -> wgpu_lib::RenderPipeline {
    device.create_render_pipeline(&wgpu_lib::RenderPipelineDescriptor {
        label: Some(label),
        layout: Some(layout),
        vertex: wgpu_lib::VertexState {
            module,
            entry_point: Some("vs"),
            buffers: &[],
            compilation_options: Default::default(),
        },
        fragment: Some(wgpu_lib::FragmentState {
            module,
            entry_point: Some(entry),
            targets: &[Some(wgpu_lib::ColorTargetState {
                format: wgpu_lib::TextureFormat::Rgba8Unorm,
                blend,
                write_mask: wgpu_lib::ColorWrites::ALL,
            })],
            compilation_options: Default::default(),
        }),
        primitive: wgpu_lib::PrimitiveState::default(),
        depth_stencil: None,
        multisample: wgpu_lib::MultisampleState::default(),
        #[cfg(feature = "wgpu30")]
        multiview_mask: None,
        #[cfg(feature = "wgpu27")]
        multiview: None,
        cache: None,
    })
}

/// GPU pipelines for layer compositing and effects.
pub(crate) struct Compositor {
    /// Clip range buffer layout shared by every texture pipeline.
    pub(crate) composite_layout: wgpu_lib::BindGroupLayout,
    pub(crate) normal_pipeline: wgpu_lib::RenderPipeline,
    pub(crate) blend_pipeline: wgpu_lib::RenderPipeline,
    pub(crate) mask_layout: wgpu_lib::BindGroupLayout,
    pub(crate) mask_pipeline: wgpu_lib::RenderPipeline,
    pub(crate) blur_layout: wgpu_lib::BindGroupLayout,
    pub(crate) blur_pipeline: wgpu_lib::RenderPipeline,
    pub(crate) knockout_layout: wgpu_lib::BindGroupLayout,
    pub(crate) knockout_pipeline: wgpu_lib::ComputePipeline,
    pub(crate) blit_layout: wgpu_lib::BindGroupLayout,
    pub(crate) blit_pipeline: wgpu_lib::RenderPipeline,
}

impl Compositor {
    /// Create the compositing pipelines.
    pub(crate) fn new(device: &wgpu_lib::Device) -> Self {
        let composite_module = device.create_shader_module(wgpu_lib::ShaderModuleDescriptor {
            label: Some("ofdbox-composite-shader"),
            source: wgpu_lib::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(COMPOSITE_SHADER)),
        });
        let composite_layout =
            device.create_bind_group_layout(&wgpu_lib::BindGroupLayoutDescriptor {
                label: Some("ofdbox-composite-layout"),
                entries: &[
                    uniform_entry(0, wgpu_lib::ShaderStages::FRAGMENT),
                    texture_entry(1, wgpu_lib::ShaderStages::FRAGMENT, true),
                    texture_entry(2, wgpu_lib::ShaderStages::FRAGMENT, true),
                    texture_entry(3, wgpu_lib::ShaderStages::FRAGMENT, true),
                    storage_entry(4, wgpu_lib::ShaderStages::FRAGMENT),
                    storage_entry(5, wgpu_lib::ShaderStages::FRAGMENT),
                ],
            });
        #[cfg(feature = "wgpu30")]
        let composite_pipeline_layout =
            device.create_pipeline_layout(&wgpu_lib::PipelineLayoutDescriptor {
                label: Some("ofdbox-composite-pipeline-layout"),
                bind_group_layouts: &[Some(&composite_layout)],
                immediate_size: 0,
            });
        #[cfg(feature = "wgpu27")]
        let composite_pipeline_layout =
            device.create_pipeline_layout(&wgpu_lib::PipelineLayoutDescriptor {
                label: Some("ofdbox-composite-pipeline-layout"),
                bind_group_layouts: &[&composite_layout],
                push_constant_ranges: &[],
            });
        let normal_pipeline = fullscreen_render_pipeline(
            device,
            "ofdbox-composite-normal",
            &composite_module,
            "fs_normal",
            &composite_pipeline_layout,
            Some(wgpu_lib::BlendState::PREMULTIPLIED_ALPHA_BLENDING),
        );
        let blend_pipeline = fullscreen_render_pipeline(
            device,
            "ofdbox-composite-blend",
            &composite_module,
            "fs_blend",
            &composite_pipeline_layout,
            None,
        );

        let mask_module = device.create_shader_module(wgpu_lib::ShaderModuleDescriptor {
            label: Some("ofdbox-mask-shader"),
            source: wgpu_lib::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(MASK_SHADER)),
        });
        let mask_layout = device.create_bind_group_layout(&wgpu_lib::BindGroupLayoutDescriptor {
            label: Some("ofdbox-mask-layout"),
            entries: &[
                uniform_entry(0, wgpu_lib::ShaderStages::FRAGMENT),
                texture_entry(1, wgpu_lib::ShaderStages::FRAGMENT, false),
                storage_entry(2, wgpu_lib::ShaderStages::FRAGMENT),
            ],
        });
        #[cfg(feature = "wgpu30")]
        let mask_pipeline_layout =
            device.create_pipeline_layout(&wgpu_lib::PipelineLayoutDescriptor {
                label: Some("ofdbox-mask-pipeline-layout"),
                bind_group_layouts: &[Some(&mask_layout)],
                immediate_size: 0,
            });
        #[cfg(feature = "wgpu27")]
        let mask_pipeline_layout =
            device.create_pipeline_layout(&wgpu_lib::PipelineLayoutDescriptor {
                label: Some("ofdbox-mask-pipeline-layout"),
                bind_group_layouts: &[&mask_layout],
                push_constant_ranges: &[],
            });
        let mask_pipeline = fullscreen_render_pipeline(
            device,
            "ofdbox-mask-convert",
            &mask_module,
            "fs",
            &mask_pipeline_layout,
            None,
        );

        let blur_module = device.create_shader_module(wgpu_lib::ShaderModuleDescriptor {
            label: Some("ofdbox-blur-shader"),
            source: wgpu_lib::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(BLUR_SHADER)),
        });
        let blur_layout = device.create_bind_group_layout(&wgpu_lib::BindGroupLayoutDescriptor {
            label: Some("ofdbox-blur-layout"),
            entries: &[
                uniform_entry(0, wgpu_lib::ShaderStages::FRAGMENT),
                texture_entry(1, wgpu_lib::ShaderStages::FRAGMENT, false),
            ],
        });
        #[cfg(feature = "wgpu30")]
        let blur_pipeline_layout =
            device.create_pipeline_layout(&wgpu_lib::PipelineLayoutDescriptor {
                label: Some("ofdbox-blur-pipeline-layout"),
                bind_group_layouts: &[Some(&blur_layout)],
                immediate_size: 0,
            });
        #[cfg(feature = "wgpu27")]
        let blur_pipeline_layout =
            device.create_pipeline_layout(&wgpu_lib::PipelineLayoutDescriptor {
                label: Some("ofdbox-blur-pipeline-layout"),
                bind_group_layouts: &[&blur_layout],
                push_constant_ranges: &[],
            });
        let blur_pipeline = fullscreen_render_pipeline(
            device,
            "ofdbox-blur",
            &blur_module,
            "fs",
            &blur_pipeline_layout,
            None,
        );

        let knockout_module = device.create_shader_module(wgpu_lib::ShaderModuleDescriptor {
            label: Some("ofdbox-knockout-shader"),
            source: wgpu_lib::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(KNOCKOUT_SHADER)),
        });
        let knockout_layout =
            device.create_bind_group_layout(&wgpu_lib::BindGroupLayoutDescriptor {
                label: Some("ofdbox-knockout-layout"),
                entries: &[
                    texture_entry(0, wgpu_lib::ShaderStages::COMPUTE, false),
                    texture_entry(1, wgpu_lib::ShaderStages::COMPUTE, false),
                    texture_entry(2, wgpu_lib::ShaderStages::COMPUTE, false),
                    wgpu_lib::BindGroupLayoutEntry {
                        binding: 3,
                        visibility: wgpu_lib::ShaderStages::COMPUTE,
                        ty: wgpu_lib::BindingType::StorageTexture {
                            access: wgpu_lib::StorageTextureAccess::WriteOnly,
                            format: wgpu_lib::TextureFormat::Rgba8Unorm,
                            view_dimension: wgpu_lib::TextureViewDimension::D2,
                        },
                        count: None,
                    },
                ],
            });
        #[cfg(feature = "wgpu30")]
        let knockout_pipeline_layout =
            device.create_pipeline_layout(&wgpu_lib::PipelineLayoutDescriptor {
                label: Some("ofdbox-knockout-pipeline-layout"),
                bind_group_layouts: &[Some(&knockout_layout)],
                immediate_size: 0,
            });
        #[cfg(feature = "wgpu27")]
        let knockout_pipeline_layout =
            device.create_pipeline_layout(&wgpu_lib::PipelineLayoutDescriptor {
                label: Some("ofdbox-knockout-pipeline-layout"),
                bind_group_layouts: &[&knockout_layout],
                push_constant_ranges: &[],
            });
        let knockout_pipeline =
            device.create_compute_pipeline(&wgpu_lib::ComputePipelineDescriptor {
                label: Some("ofdbox-knockout"),
                layout: Some(&knockout_pipeline_layout),
                module: &knockout_module,
                entry_point: Some("main"),
                compilation_options: Default::default(),
                cache: None,
            });

        let blit_module = device.create_shader_module(wgpu_lib::ShaderModuleDescriptor {
            label: Some("ofdbox-blit-shader"),
            source: wgpu_lib::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(BLIT_SHADER)),
        });
        let blit_layout = device.create_bind_group_layout(&wgpu_lib::BindGroupLayoutDescriptor {
            label: Some("ofdbox-blit-layout"),
            entries: &[texture_entry(0, wgpu_lib::ShaderStages::FRAGMENT, false)],
        });
        #[cfg(feature = "wgpu30")]
        let blit_pipeline_layout =
            device.create_pipeline_layout(&wgpu_lib::PipelineLayoutDescriptor {
                label: Some("ofdbox-blit-pipeline-layout"),
                bind_group_layouts: &[Some(&blit_layout)],
                immediate_size: 0,
            });
        #[cfg(feature = "wgpu27")]
        let blit_pipeline_layout =
            device.create_pipeline_layout(&wgpu_lib::PipelineLayoutDescriptor {
                label: Some("ofdbox-blit-pipeline-layout"),
                bind_group_layouts: &[&blit_layout],
                push_constant_ranges: &[],
            });
        let blit_pipeline = fullscreen_render_pipeline(
            device,
            "ofdbox-blit",
            &blit_module,
            "fs",
            &blit_pipeline_layout,
            None,
        );

        Self {
            composite_layout,
            normal_pipeline,
            blend_pipeline,
            mask_layout,
            mask_pipeline,
            blur_layout,
            blur_pipeline,
            knockout_layout,
            knockout_pipeline,
            blit_layout,
            blit_pipeline,
        }
    }
}

/// Shared WGSL fullscreen vertex entry point.
const FULLSCREEN_VS: &str = r#"
@vertex
fn vs(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4f {
    var positions = array<vec2f, 6>(
        vec2f(-1.0, -1.0), vec2f(1.0, -1.0), vec2f(-1.0, 1.0),
        vec2f(-1.0, 1.0), vec2f(1.0, -1.0), vec2f(1.0, 1.0),
    );
    return vec4f(positions[vi], 0.0, 1.0);
}
"#;

const COMPOSITE_SHADER: &str = r#"
struct CompositeParams {
    opacity: f32,
    mask_enabled: u32,
    clip_range_start: u32,
    clip_range_count: u32,
    blend_mode: u32,
    _pad0: u32,
    _pad1: u32,
    _pad2: u32,
};
@group(0) @binding(0) var<uniform> params: CompositeParams;
@group(0) @binding(1) var src_tex: texture_2d<f32>;
@group(0) @binding(2) var mask_tex: texture_2d<f32>;
@group(0) @binding(3) var backdrop_tex: texture_2d<f32>;
@group(0) @binding(4) var<storage, read> clip_edges: array<vec4f>;
@group(0) @binding(5) var<storage, read> clip_ranges: array<vec4u>;

@vertex
fn vs(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4f {
    var positions = array<vec2f, 6>(
        vec2f(-1.0, -1.0), vec2f(1.0, -1.0), vec2f(-1.0, 1.0),
        vec2f(-1.0, 1.0), vec2f(1.0, -1.0), vec2f(1.0, 1.0),
    );
    return vec4f(positions[vi], 0.0, 1.0);
}

fn inside_range(p: vec2f, start: u32, count: u32, rule: u32) -> bool {
    var winding: i32 = 0;
    for (var ei = 0u; ei < count; ei = ei + 1u) {
        let e = clip_edges[start + ei];
        let ay = e.y;
        let by = e.w;
        if ((ay <= p.y && by > p.y) || (by <= p.y && ay > p.y)) {
            let t = (p.y - ay) / (by - ay);
            let x = e.x + t * (e.z - e.x);
            if (x > p.x) {
                if (by > ay) { winding = winding + 1; } else { winding = winding - 1; }
            }
        }
    }
    if (rule != 0u) { return (winding & 1) != 0; }
    return winding != 0;
}

fn inside_clips(p: vec2f) -> bool {
    for (var i = 0u; i < params.clip_range_count; i = i + 1u) {
        let range = clip_ranges[params.clip_range_start + i];
        if (!inside_range(p, range.x, range.y, range.z)) {
            return false;
        }
    }
    return true;
}

fn clip_coverage(p: vec2f) -> f32 {
    if (params.clip_range_count == 0u) {
        return 1.0;
    }
    let offsets = array<vec2f, 4>(
        vec2f(0.25, 0.25),
        vec2f(0.75, 0.25),
        vec2f(0.25, 0.75),
        vec2f(0.75, 0.75),
    );
    let base = floor(p);
    var coverage = 0.0;
    for (var i = 0u; i < 4u; i = i + 1u) {
        if (inside_clips(base + offsets[i])) {
            coverage = coverage + 0.25;
        }
    }
    return coverage;
}

fn luminance(c: vec3f) -> f32 {
    return dot(c, vec3f(0.3, 0.59, 0.11));
}

fn clip_color(c_in: vec3f) -> vec3f {
    var c = c_in;
    let l = luminance(c);
    let n = min(min(c.r, c.g), c.b);
    let x = max(max(c.r, c.g), c.b);
    if (n < 0.0) {
        c = vec3f(l) + (c - vec3f(l)) * l / max(l - n, 0.000001);
    }
    if (x > 1.0) {
        c = vec3f(l) + (c - vec3f(l)) * (1.0 - l) / max(x - l, 0.000001);
    }
    return c;
}

fn set_luminance(c: vec3f, l: f32) -> vec3f {
    return clip_color(c + vec3f(l - luminance(c)));
}

fn saturation(c: vec3f) -> f32 {
    return max(max(c.r, c.g), c.b) - min(min(c.r, c.g), c.b);
}

fn set_saturation(c: vec3f, s: f32) -> vec3f {
    let lo = min(min(c.r, c.g), c.b);
    let hi = max(max(c.r, c.g), c.b);
    if (hi <= lo) {
        return vec3f(0.0);
    }
    let scale = s / (hi - lo);
    return (c - vec3f(lo)) * scale;
}

fn hard_light(cb: f32, cs: f32) -> f32 {
    if (cs <= 0.5) {
        return 2.0 * cb * cs;
    }
    return 1.0 - 2.0 * (1.0 - cb) * (1.0 - cs);
}

fn soft_light(cb: f32, cs: f32) -> f32 {
    if (cs <= 0.5) {
        return cb - (1.0 - 2.0 * cs) * cb * (1.0 - cb);
    }
    var curve = cb;
    if (cb <= 0.25) {
        curve = ((16.0 * cb - 12.0) * cb + 4.0) * cb;
    } else {
        curve = sqrt(cb);
    }
    return cb + (2.0 * cs - 1.0) * (curve - cb);
}

fn blend_channel(mode: u32, cb: f32, cs: f32) -> f32 {
    switch mode {
        case 1u: { return cb * cs; }
        case 2u: { return cb + cs - cb * cs; }
        case 3u: {
            if (cb <= 0.5) { return 2.0 * cb * cs; }
            return 1.0 - 2.0 * (1.0 - cb) * (1.0 - cs);
        }
        case 4u: { return min(cb, cs); }
        case 5u: { return max(cb, cs); }
        case 6u: {
            if (cs >= 1.0) { return 1.0; }
            if (cb <= 0.0) { return 0.0; }
            return min(1.0, cb / (1.0 - cs));
        }
        case 7u: {
            if (cs <= 0.0) { return 0.0; }
            if (cb >= 1.0) { return 1.0; }
            return 1.0 - min(1.0, (1.0 - cb) / cs);
        }
        case 8u: { return hard_light(cb, cs); }
        case 9u: { return soft_light(cb, cs); }
        case 10u: { return abs(cb - cs); }
        case 11u: { return cb + cs - 2.0 * cb * cs; }
        default: { return cs; }
    }
}

fn blend_color(mode: u32, cb: vec3f, cs: vec3f) -> vec3f {
    if (mode >= 12u) {
        if (mode == 12u) {
            return set_luminance(set_saturation(cs, saturation(cb)), luminance(cb));
        }
        if (mode == 13u) {
            return set_luminance(set_saturation(cb, saturation(cs)), luminance(cb));
        }
        if (mode == 14u) {
            return set_luminance(cs, luminance(cb));
        }
        if (mode == 15u) {
            return set_luminance(cb, luminance(cs));
        }
    }
    return vec3f(
        blend_channel(mode, cb.r, cs.r),
        blend_channel(mode, cb.g, cs.g),
        blend_channel(mode, cb.b, cs.b),
    );
}

@fragment
fn fs_normal(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    let pixel = vec2i(i32(pos.x), i32(pos.y));
    var factor = params.opacity;
    if (params.mask_enabled != 0u) {
        factor = factor * textureLoad(mask_tex, pixel, 0).r;
    }
    if (params.clip_range_count != 0u) {
        factor = factor * clip_coverage(pos.xy);
    }
    return textureLoad(src_tex, pixel, 0) * factor;
}

@fragment
fn fs_blend(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    let pixel = vec2i(i32(pos.x), i32(pos.y));
    var factor = params.opacity;
    if (params.mask_enabled != 0u) {
        factor = factor * textureLoad(mask_tex, pixel, 0).r;
    }
    if (params.clip_range_count != 0u) {
        factor = factor * clip_coverage(pos.xy);
    }
    let source = textureLoad(src_tex, pixel, 0) * factor;
    let backdrop = textureLoad(backdrop_tex, pixel, 0);
    let sa = source.a;
    let da = backdrop.a;
    let cs = select(vec3f(0.0), source.rgb / max(sa, 0.000001), sa > 0.0);
    let cb = select(vec3f(0.0), backdrop.rgb / max(da, 0.000001), da > 0.0);
    let blended = blend_color(params.blend_mode, cb, cs);
    let color = sa * ((1.0 - da) * cs + da * blended) + (1.0 - sa) * backdrop.rgb;
    let alpha = sa + da * (1.0 - sa);
    return vec4f(color, alpha);
}
"#;

const MASK_SHADER: &str = r#"
struct MaskParams {
    mode: u32,
    has_backdrop: u32,
    _pad0: u32,
    _pad1: u32,
};
@group(0) @binding(0) var<uniform> params: MaskParams;
@group(0) @binding(1) var src_tex: texture_2d<f32>;
@group(0) @binding(2) var<storage, read> transfer: array<u32>;

@vertex
fn vs(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4f {
    var positions = array<vec2f, 6>(
        vec2f(-1.0, -1.0), vec2f(1.0, -1.0), vec2f(-1.0, 1.0),
        vec2f(-1.0, 1.0), vec2f(1.0, -1.0), vec2f(1.0, 1.0),
    );
    return vec4f(positions[vi], 0.0, 1.0);
}

@fragment
fn fs(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    let pixel = vec2i(i32(pos.x), i32(pos.y));
    let color = textureLoad(src_tex, pixel, 0);
    let alpha = color.a;
    let straight = select(vec3f(0.0), color.rgb / max(alpha, 0.000001), alpha > 0.0);
    var coverage = alpha;
    if (params.mode != 0u) {
        let backdrop_alpha = select(alpha, 1.0, params.has_backdrop != 0u);
        coverage = dot(straight, vec3f(0.3, 0.59, 0.11)) * backdrop_alpha;
    }
    let index = u32(clamp(round(coverage * 255.0), 0.0, 255.0));
    let mapped = f32(transfer[index]) / 255.0;
    return vec4f(mapped, mapped, mapped, 1.0);
}
"#;

const BLUR_SHADER: &str = r#"
struct BlurParams {
    info: vec4f,
    dir_size: vec4f,
    color: vec4f,
};
@group(0) @binding(0) var<uniform> params: BlurParams;
@group(0) @binding(1) var src_tex: texture_2d<f32>;

@vertex
fn vs(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4f {
    var positions = array<vec2f, 6>(
        vec2f(-1.0, -1.0), vec2f(1.0, -1.0), vec2f(-1.0, 1.0),
        vec2f(-1.0, 1.0), vec2f(1.0, -1.0), vec2f(1.0, 1.0),
    );
    return vec4f(positions[vi], 0.0, 1.0);
}

@fragment
fn fs(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    let sigma = max(params.info.x, 0.0001);
    let radius = i32(params.info.y);
    let step = max(i32(params.info.z), 1);
    let center = vec2i(i32(pos.x), i32(pos.y));
    let dimensions = vec2i(i32(params.dir_size.z), i32(params.dir_size.w));
    var sum = vec4f(0.0);
    var total = 0.0;
    for (var i = -radius; i <= radius; i = i + step) {
        let sample_offset = f32(i);
        let offset = vec2i(
            i32(params.dir_size.x * sample_offset),
            i32(params.dir_size.y * sample_offset),
        );
        let sample_pixel = center + offset;
        let weight = exp(-0.5 * sample_offset * sample_offset / (sigma * sigma));
        total = total + weight;
        if (sample_pixel.x >= 0 && sample_pixel.y >= 0 &&
            sample_pixel.x < dimensions.x && sample_pixel.y < dimensions.y) {
            var sample = textureLoad(src_tex, sample_pixel, 0);
            if (params.info.w > 0.5) {
                let alpha = sample.a * params.color.a;
                sample = vec4f(params.color.rgb * alpha, alpha);
            }
            sum = sum + sample * weight;
        }
    }
    return sum / max(total, 0.000001);
}
"#;

const KNOCKOUT_SHADER: &str = r#"
@group(0) @binding(0) var child_tex: texture_2d<f32>;
@group(0) @binding(1) var coverage_tex: texture_2d<f32>;
@group(0) @binding(2) var accum_tex: texture_2d<f32>;
@group(0) @binding(3) var out_tex: texture_storage_2d<rgba8unorm, write>;

@compute @workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) id: vec3u) {
    let dimensions = textureDimensions(accum_tex);
    if (id.x >= dimensions.x || id.y >= dimensions.y) {
        return;
    }
    let pixel = vec2i(i32(id.x), i32(id.y));
    let child = textureLoad(child_tex, pixel, 0);
    let coverage = textureLoad(coverage_tex, pixel, 0);
    let accum = textureLoad(accum_tex, pixel, 0);
    let keep = 1.0 - coverage.a;
    let result = child + accum * keep;
    textureStore(out_tex, pixel, clamp(result, vec4f(0.0), vec4f(1.0)));
}
"#;

const BLIT_SHADER: &str = r#"
@group(0) @binding(0) var src_tex: texture_2d<f32>;

@vertex
fn vs(@builtin(vertex_index) vi: u32) -> @builtin(position) vec4f {
    var positions = array<vec2f, 6>(
        vec2f(-1.0, -1.0), vec2f(1.0, -1.0), vec2f(-1.0, 1.0),
        vec2f(-1.0, 1.0), vec2f(1.0, -1.0), vec2f(1.0, 1.0),
    );
    return vec4f(positions[vi], 0.0, 1.0);
}

@fragment
fn fs(@builtin(position) pos: vec4f) -> @location(0) vec4f {
    let pixel = vec2i(i32(pos.x), i32(pos.y));
    let color = textureLoad(src_tex, pixel, 0);
    let alpha = color.a;
    let rgb = select(vec3f(0.0), color.rgb / max(alpha, 0.000001), alpha > 0.0);
    return vec4f(rgb, alpha);
}
"#;
