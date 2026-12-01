struct Params { crop: vec2<f32>, shift: vec2<f32> }
@group(0) @binding(0) var<uniform> p: Params;
@group(0) @binding(1) var image: texture_2d<f32>;
@group(0) @binding(2) var linear: sampler;
struct Varying { @builtin(position) position: vec4<f32>, @location(0) uv: vec2<f32> }
@vertex fn vertex(@builtin(vertex_index) id: u32) -> Varying {
    let points = array<vec2<f32>, 3>(vec2(-1., -1.), vec2(3., -1.), vec2(-1., 3.));
    let position = points[id];
    let uv = vec2(position.x * .5 + .5, .5 - position.y * .5);
    return Varying(vec4(position, 0., 1.), (uv - .5) * p.crop + .5 + p.shift);
}
@fragment fn fragment(i: Varying) -> @location(0) vec4<f32> {
    let sample = textureSample(image, linear, i.uv);
    // Wallpaper presentation composites encoded SDR RGB onto opaque black;
    // UV outside the frame is a contain margin, black as well.
    let inside = all(i.uv >= vec2(0.)) && all(i.uv <= vec2(1.));
    return vec4(select(vec3(0.), sample.rgb, inside), 1.);
}
