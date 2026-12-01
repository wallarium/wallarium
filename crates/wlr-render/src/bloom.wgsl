// First-party native implementation of the pinned LDR bloom equations.
// UVs are top-left, all inputs have one mip and use linear edge-clamp sampling.
struct Params { value: vec4<f32> }
@group(0) @binding(0) var<uniform> params: Params;
@group(0) @binding(1) var source: texture_2d<f32>;
@group(0) @binding(2) var bloom_image: texture_2d<f32>;
@group(0) @binding(3) var linear_clamp: sampler;
struct Vertex { @builtin(position) position: vec4<f32>, @location(0) uv: vec2<f32> }
@vertex fn vertex(@builtin(vertex_index) index: u32) -> Vertex {
    let points = array<vec2<f32>, 6>(
        vec2(0.0, 0.0), vec2(1.0, 0.0), vec2(0.0, 1.0),
        vec2(0.0, 1.0), vec2(1.0, 0.0), vec2(1.0, 1.0));
    let uv = points[index];
    return Vertex(vec4(uv.x * 2.0 - 1.0, 1.0 - uv.y * 2.0, 0.0, 1.0), uv);
}
fn sample_rgb(uv: vec2<f32>) -> vec3<f32> {
    return textureSampleLevel(source, linear_clamp, uv, 0.0).rgb;
}
@fragment fn extract(input: Vertex) -> @location(0) vec4<f32> {
    let step = params.value.xy; // Reciprocal COMPLETED SCENE extent.
    var color = sample_rgb(input.uv - step) + sample_rgb(input.uv + step)
        + sample_rgb(input.uv + vec2(-step.x, step.y))
        + sample_rgb(input.uv + vec2(step.x, -step.y));
    color *= 0.25;
    color *= clamp(max(max(color.r, color.g), color.b) - params.value.w, 0.0, 1.0);
    let gray = dot(vec3(0.2989, 0.5870, 0.1140), color);
    color = color * 2.0 - vec3(gray);
    return vec4(max(vec3(0.0), color * params.value.z), 1.0);
}
fn blur_rgb(uv: vec2<f32>, step: vec2<f32>) -> vec3<f32> {
    // Discrete Gaussian, sigma = 7/3 texels, taps at integer offsets -6..=6:
    //   w(i) = exp(-i^2 / (2 sigma^2)) / sum_{j=-6..6} exp(-j^2 / (2 sigma^2)),
    // each rounded to six decimals. The rounded taps sum to 0.999998 and are
    // deliberately not renormalized. `bloom::blur_taps` computes the same values
    // and a unit test checks this literal against it.
    let weights = array<f32, 13>(0.006299, 0.017298, 0.039533, 0.075189,
        0.119007, 0.156756, 0.171834, 0.156756, 0.119007, 0.075189,
        0.039533, 0.017298, 0.006299);
    var color = vec3(0.0);
    for (var tap = 0u; tap < 13u; tap += 1u) {
        color += sample_rgb(uv + step * (f32(tap) - 6.0)) * weights[tap];
    }
    return color;
}
// The actual upstream file named downsample_eighth_blur_v offsets X.
@fragment fn blur_x(input: Vertex) -> @location(0) vec4<f32> {
    return vec4(blur_rgb(input.uv, vec2(params.value.x * 8.0, 0.0)), 1.0);
}
// The actual upstream file named blur_h_bloom offsets Y.
@fragment fn blur_y(input: Vertex) -> @location(0) vec4<f32> {
    return vec4(blur_rgb(input.uv, vec2(0.0, params.value.y * 8.0)), 1.0);
}
@fragment fn combine(input: Vertex) -> @location(0) vec4<f32> {
    let glow = textureSampleLevel(bloom_image, linear_clamp, input.uv, 0.0).rgb;
    return vec4(sample_rgb(input.uv) + glow, 1.0);
}
@fragment fn present(input: Vertex) -> @location(0) vec4<f32> {
    // Combine has ALREADY quantized at scene resolution. Apply the placement
    // once: xy scale, zw UV shift of the scene center; outside is a black margin.
    let uv = vec2(0.5) + (input.uv - vec2(0.5) - params.value.zw) / params.value.xy;
    let color = textureSampleLevel(source, linear_clamp, uv, 0.0);
    let inside = all(uv >= vec2(0.0)) && all(uv <= vec2(1.0));
    return select(vec4(0.0, 0.0, 0.0, 1.0), color, inside);
}
