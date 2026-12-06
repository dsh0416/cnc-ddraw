// Catmull-Rom uses the five-fetch version in cnc-ddraw's inc/d3d9shader.h,
// derived from MJP's MIT-licensed shader. Copyright (c) 2019 MJP.
// https://gist.github.com/TheRealMJP/c83b8c0f46b63f3a88a5986f4fa982b1
// https://gist.github.com/TheRealMJP/bc503b0b87b643d3505d41eab8b332ae

struct Vertex {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs(@builtin(vertex_index) index: u32) -> Vertex {
    let uv = vec2<f32>(f32((index << 1u) & 2u), f32(index & 2u));
    return Vertex(vec4<f32>(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0), uv);
}

@group(0) @binding(0) var frame: texture_2d<f32>;
@group(0) @binding(1) var linear_sampler: sampler;
override SRGB_TARGET: bool = false;

fn target_color(encoded: vec3<f32>) -> vec4<f32> {
    let rgb = clamp(encoded, vec3(0.0), vec3(1.0));
    if SRGB_TARGET {
        // The attachment reapplies the sRGB encoding after the fragment stage.
        let linear = select(pow((rgb + 0.055) / 1.055, vec3(2.4)),
                            rgb / 12.92, rgb <= vec3(0.04045));
        return vec4(linear, 1.0);
    }
    return vec4(rgb, 1.0);
}

fn sample_rgb(uv: vec2<f32>) -> vec3<f32> {
    return textureSampleLevel(frame, linear_sampler, uv, 0.0).rgb;
}

@fragment
fn bilinear(input: Vertex) -> @location(0) vec4<f32> {
    return target_color(sample_rgb(input.uv));
}

@fragment
fn catmull_rom(input: Vertex) -> @location(0) vec4<f32> {
    let size = vec2<f32>(textureDimensions(frame));
    let pos = input.uv * size;
    let center = floor(pos - 0.5) + 0.5;
    let f = pos - center;
    let w0 = f * (-0.5 + f * (1.0 - 0.5 * f));
    let w1 = 1.0 + f * f * (-2.5 + 1.5 * f);
    let w2 = f * (0.5 + f * (2.0 - 1.5 * f));
    let w3 = f * f * (-0.5 + 0.5 * f);
    let w12 = w1 + w2;

    // Combine the center taps using the bilinear sampler. The classic shader
    // omits the four outer corners and renormalizes the remaining weights.
    let before = (center - 1.0) / size;
    let middle = (center + w2 / w12) / size;
    let after = (center + 2.0) / size;
    let top = w12.x * w0.y;
    let left = w0.x * w12.y;
    let mid = w12.x * w12.y;
    let right = w3.x * w12.y;
    let bottom = w12.x * w3.y;
    let rgb = top * sample_rgb(vec2(middle.x, before.y))
            + left * sample_rgb(vec2(before.x, middle.y))
            + mid * sample_rgb(middle)
            + right * sample_rgb(vec2(after.x, middle.y))
            + bottom * sample_rgb(vec2(middle.x, after.y));
    return target_color(rgb / (top + left + mid + right + bottom));
}
