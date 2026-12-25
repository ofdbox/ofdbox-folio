//! Instanced glyph rendering pipeline for the wgpu backend.

#![allow(dead_code)]

#[cfg(feature = "wgpu30")]
use wgpu as wgpu_lib;
#[cfg(feature = "wgpu27")]
use wgpu27 as wgpu_lib;

/// Text pipeline and its bind group layout.
pub(crate) struct TextPipeline {
    pipeline: wgpu_lib::RenderPipeline,
    layout: wgpu_lib::BindGroupLayout,
}

impl TextPipeline {
    /// Create the instanced text pipeline.
    pub(crate) fn new(device: &wgpu_lib::Device) -> Self {
        let module = device.create_shader_module(wgpu_lib::ShaderModuleDescriptor {
            label: Some("ofdbox-text-shader"),
            source: wgpu_lib::ShaderSource::Wgsl(std::borrow::Cow::Borrowed(TEXT_SHADER)),
        });
        let layout = device.create_bind_group_layout(&wgpu_lib::BindGroupLayoutDescriptor {
            label: Some("ofdbox-text-bind-layout"),
            entries: &[
                wgpu_lib::BindGroupLayoutEntry {
                    binding: 0,
                    visibility: wgpu_lib::ShaderStages::VERTEX,
                    ty: wgpu_lib::BindingType::Buffer {
                        ty: wgpu_lib::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu_lib::BindGroupLayoutEntry {
                    binding: 1,
                    visibility: wgpu_lib::ShaderStages::FRAGMENT,
                    ty: wgpu_lib::BindingType::Texture {
                        sample_type: wgpu_lib::TextureSampleType::Float { filterable: true },
                        view_dimension: wgpu_lib::TextureViewDimension::D2Array,
                        multisampled: false,
                    },
                    count: None,
                },
                wgpu_lib::BindGroupLayoutEntry {
                    binding: 2,
                    visibility: wgpu_lib::ShaderStages::FRAGMENT,
                    ty: wgpu_lib::BindingType::Sampler(wgpu_lib::SamplerBindingType::Filtering),
                    count: None,
                },
                wgpu_lib::BindGroupLayoutEntry {
                    binding: 3,
                    visibility: wgpu_lib::ShaderStages::VERTEX,
                    ty: wgpu_lib::BindingType::Buffer {
                        ty: wgpu_lib::BufferBindingType::Uniform,
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu_lib::BindGroupLayoutEntry {
                    binding: 4,
                    visibility: wgpu_lib::ShaderStages::FRAGMENT,
                    ty: wgpu_lib::BindingType::Buffer {
                        ty: wgpu_lib::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu_lib::BindGroupLayoutEntry {
                    binding: 5,
                    visibility: wgpu_lib::ShaderStages::FRAGMENT,
                    ty: wgpu_lib::BindingType::Buffer {
                        ty: wgpu_lib::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
                wgpu_lib::BindGroupLayoutEntry {
                    binding: 6,
                    visibility: wgpu_lib::ShaderStages::FRAGMENT,
                    ty: wgpu_lib::BindingType::Buffer {
                        ty: wgpu_lib::BufferBindingType::Storage { read_only: true },
                        has_dynamic_offset: false,
                        min_binding_size: None,
                    },
                    count: None,
                },
            ],
        });
        #[cfg(feature = "wgpu30")]
        let pipeline_layout = device.create_pipeline_layout(&wgpu_lib::PipelineLayoutDescriptor {
            label: Some("ofdbox-text-pipeline-layout"),
            bind_group_layouts: &[Some(&layout)],
            immediate_size: 0,
        });
        #[cfg(feature = "wgpu27")]
        let pipeline_layout = device.create_pipeline_layout(&wgpu_lib::PipelineLayoutDescriptor {
            label: Some("ofdbox-text-pipeline-layout"),
            bind_group_layouts: &[&layout],
            push_constant_ranges: &[],
        });
        let pipeline = device.create_render_pipeline(&wgpu_lib::RenderPipelineDescriptor {
            label: Some("ofdbox-text-pipeline"),
            layout: Some(&pipeline_layout),
            vertex: wgpu_lib::VertexState {
                module: &module,
                entry_point: Some("vs"),
                buffers: &[],
                compilation_options: Default::default(),
            },
            fragment: Some(wgpu_lib::FragmentState {
                module: &module,
                entry_point: Some("fs"),
                targets: &[Some(wgpu_lib::ColorTargetState {
                    format: wgpu_lib::TextureFormat::Rgba8Unorm,
                    blend: Some(wgpu_lib::BlendState::ALPHA_BLENDING),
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
        });
        Self { pipeline, layout }
    }

    /// The render pipeline.
    pub(crate) fn pipeline(&self) -> &wgpu_lib::RenderPipeline {
        &self.pipeline
    }

    /// The bind group layout.
    pub(crate) fn layout(&self) -> &wgpu_lib::BindGroupLayout {
        &self.layout
    }
}

/// Vertex/fragment shader for instanced glyph quads.
pub(crate) const TEXT_SHADER: &str = r#"
struct Instance {
    origin: vec2f,
    x_axis: vec2f,
    y_axis: vec2f,
    uv0: vec2f,
    uv1: vec2f,
    color: vec4f,
    gradient: vec4f,
    end_color: vec4f,
    mode: f32,
    _pad_a: f32,
    _pad_b: f32,
    _pad_c: f32,
    clip_range_start: u32,
    clip_range_count: u32,
    _clip_pad: u32,
    _clip_pad2: u32,
    ellipse: vec4f,
    radial_end: vec4f,
    atlas_layer: u32,
    _atlas_pad0: u32,
    _atlas_pad1: u32,
    _atlas_pad2: u32,
    shading: vec4f,
    stop_start: u32,
    stop_count: u32,
    _gradient_pad0: u32,
    _gradient_pad1: u32,
};
struct Params { size: vec2f, _pad: vec2f };
struct VOut {
    @builtin(position) position: vec4f,
    @location(0) uv: vec2f,
    @location(1) color: vec4f,
    @location(2) page: vec2f,
    @location(3) end_color: vec4f,
    @location(4) gradient: vec4f,
    @location(5) mode: f32,
    @location(6) @interpolate(flat) clip_range_start: u32,
    @location(7) @interpolate(flat) clip_range_count: u32,
    @location(8) ellipse: vec4f,
    @location(9) radial_end: vec4f,
    @location(10) @interpolate(flat) atlas_layer: u32,
    @location(11) shading: vec4f,
    @location(12) @interpolate(flat) stop_start: u32,
    @location(13) @interpolate(flat) stop_count: u32,
};

@group(0) @binding(0) var<storage, read> instances: array<Instance>;
@group(0) @binding(1) var atlas: texture_2d_array<f32>;
@group(0) @binding(2) var atlas_sampler: sampler;
@group(0) @binding(3) var<uniform> params: Params;
@group(0) @binding(4) var<storage, read> clip_edges: array<vec4f>;
@group(0) @binding(5) var<storage, read> gradient_stops: array<vec4f>;
@group(0) @binding(6) var<storage, read> clip_ranges: array<vec4u>;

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

fn inside_clips(p: vec2f, start: u32, count: u32) -> bool {
    for (var i = 0u; i < count; i = i + 1u) {
        let range = clip_ranges[start + i];
        if (!inside_range(p, range.x, range.y, range.z)) {
            return false;
        }
    }
    return true;
}

fn clip_coverage(p: vec2f, start: u32, count: u32) -> f32 {
    if (count == 0u) {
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
        if (inside_clips(base + offsets[i], start, count)) {
            coverage = coverage + 0.25;
        }
    }
    return coverage;
}

fn gradient_stop_offset(start: u32, index: u32) -> f32 {
    return gradient_stops[start + index * 2u].x;
}

fn gradient_stop_color(start: u32, index: u32) -> vec4f {
    let color = gradient_stops[start + index * 2u];
    let alpha = gradient_stops[start + index * 2u + 1u];
    return vec4f(color.y, color.z, color.w, alpha.x);
}

fn gradient_color(start: u32, count: u32, phase: f32) -> vec4f {
    if (count == 0u) {
        return vec4f(0.0);
    }
    var previous_offset = gradient_stop_offset(start, 0u);
    var previous_color = gradient_stop_color(start, 0u);
    if (phase <= previous_offset) {
        return previous_color;
    }
    for (var i = 1u; i < count; i = i + 1u) {
        let offset = gradient_stop_offset(start, i);
        let color = gradient_stop_color(start, i);
        if (phase <= offset) {
            let span = offset - previous_offset;
            if (span > 0.0000001) {
                let t = clamp((phase - previous_offset) / span, 0.0, 1.0);
                return mix(previous_color, color, t);
            }
            return previous_color;
        }
        previous_offset = offset;
        previous_color = color;
    }
    return previous_color;
}

fn gradient_phase(parameter: f32, frequency: f32, extend: f32) -> f32 {
    if (extend < 0.5) {
        return clamp(parameter, 0.0, 1.0);
    }
    let value = parameter * frequency;
    if (extend < 1.5) {
        return value - floor(value);
    }
    let wrapped = value - 2.0 * floor(value * 0.5);
    if (wrapped > 1.0) {
        return 2.0 - wrapped;
    }
    return wrapped;
}

fn radial_parameter(start: vec4f, end: vec4f, matrix: vec4f, shading: vec4f, p: vec2f) -> vec2f {
    let point = p - start.xy;
    let delta = vec2f(
        matrix.x * point.x + matrix.z * point.y,
        matrix.y * point.x + matrix.w * point.y,
    );
    let center = end.xy - start.xy;
    let center_delta = vec2f(
        matrix.x * center.x + matrix.z * center.y,
        matrix.y * center.x + matrix.w * center.y,
    );
    let r0 = start.z;
    let r1 = end.z;
    let dr = r1 - r0;
    let a = dot(center_delta, center_delta) - dr * dr;
    let b = -2.0 * (dot(delta, center_delta) + r0 * dr);
    let c = dot(delta, delta) - r0 * r0;
    var roots = array<f32, 2>(0.0, 0.0);
    var root_count = 0u;
    if (abs(a) <= 0.0000001) {
        if (abs(b) > 0.0000001) {
            roots[0] = -c / b;
            root_count = 1u;
        }
    } else {
        let discriminant = b * b - 4.0 * a * c;
        if (discriminant >= 0.0) {
            let square_root = sqrt(discriminant);
            let q = -0.5 * (b + sign(b) * square_root);
            if (abs(q) > 0.0000001) {
                roots[0] = q / a;
                roots[1] = c / q;
                root_count = 2u;
            } else {
                roots[0] = -b / (2.0 * a);
                root_count = 1u;
            }
        }
    }
    var best = 0.0;
    var found = false;
    for (var i = 0u; i < root_count; i = i + 1u) {
        let root = roots[i];
        if (root >= shading.x - 0.000001 && root <= shading.y + 0.000001 && r0 + dr * root >= -0.000001) {
            if (!found || root > best) {
                best = root;
                found = true;
            }
        }
    }
    if (!found) {
        return vec2f(0.0, 0.0);
    }
    return vec2f(best, 1.0);
}

@vertex
fn vs(@builtin(vertex_index) vi: u32, @builtin(instance_index) ii: u32) -> VOut {
    var corners = array<vec2f, 6>(
        vec2f(0.0, 0.0), vec2f(1.0, 0.0), vec2f(0.0, 1.0),
        vec2f(0.0, 1.0), vec2f(1.0, 0.0), vec2f(1.0, 1.0),
    );
    let corner = corners[vi];
    let instance = instances[ii];
    let page = instance.origin + instance.x_axis * corner.x + instance.y_axis * corner.y;
    let ndc = vec2f(page.x / params.size.x * 2.0 - 1.0, 1.0 - page.y / params.size.y * 2.0);
    var out: VOut;
    out.position = vec4f(ndc, 0.0, 1.0);
    out.uv = mix(instance.uv0, instance.uv1, corner);
    out.color = instance.color;
    out.page = page;
    out.end_color = instance.end_color;
    out.gradient = instance.gradient;
    out.mode = instance.mode;
    out.clip_range_start = instance.clip_range_start;
    out.clip_range_count = instance.clip_range_count;
    out.ellipse = instance.ellipse;
    out.radial_end = instance.radial_end;
    out.atlas_layer = instance.atlas_layer;
    out.shading = instance.shading;
    out.stop_start = instance.stop_start;
    out.stop_count = instance.stop_count;
    return out;
}

@fragment
fn fs(in: VOut) -> @location(0) vec4f {
    let coverage = textureSample(atlas, atlas_sampler, in.uv, in.atlas_layer).r;
    if (coverage <= 0.0) {
        discard;
    }
    let clip = clip_coverage(in.page, in.clip_range_start, in.clip_range_count);
    if (clip <= 0.0) {
        discard;
    }
    var color = in.color;
    if (in.mode > 1.5) {
        let solved = radial_parameter(in.gradient, in.radial_end, in.ellipse, in.shading, in.page);
        if (solved.y < 0.5) {
            return vec4f(0.0);
        }
        color = gradient_color(in.stop_start, in.stop_count, gradient_phase(solved.x, in.shading.z, in.shading.w));
    } else if (in.mode > 0.5) {
        let axis = in.gradient.zw - in.gradient.xy;
        let parameter = dot(in.page - in.gradient.xy, axis) / max(dot(axis, axis), 0.0001);
        color = gradient_color(in.stop_start, in.stop_count, gradient_phase(parameter, in.shading.z, in.shading.w));
    }
    let alpha = coverage * color.a * clip;
    return vec4f(color.rgb, alpha);
}
"#;
