// Explicit 4:2:0 Y'CbCr -> encoded sRGB. No automatic sRGB texture transfer.
// Repeats the integer pipeline of FFmpeg n9.1 vf_colorspace for the CPU graph
// `colorspace=...:all=bt709:trc=srgb:range=pc:format=yuv444p,scale=...,format=rgba`;
// the source-dependent constants come from `yuv420.rs`.
struct Params {
    // yuv2rgb_coeffs (libavfilter/colorspacedsp_template.c:54-128).
    cy: i32, crv: i32, cgu: i32, cgv: i32, cbu: i32,
    y_offset: i32, uv_offset: i32, shift: u32,
    // Stored code = round(unorm * code_max); sample code = stored >> code_shift.
    code_max: f32, code_shift: u32,
    // 0: rgb2rgb_passthrough, both lookup tables skipped (vf_colorspace.c:555-556, 366-372).
    linearize: u32,
    // Source linearisation (vf_colorspace.c:234-243).
    alpha: f32, toe: f32, inv_gamma: f32, inv_delta: f32,
    // lrgb2lrgb_coeffs rows, 14-bit; scalars keep the uniform layout of `[i32; 9]`.
    m00: i32, m01: i32, m02: i32,
    m10: i32, m11: i32, m12: i32,
    m20: i32, m21: i32, m22: i32,
}
@group(0) @binding(0) var luma: texture_2d<f32>;
@group(0) @binding(1) var chroma: texture_2d<f32>;
@group(0) @binding(2) var<uniform> params: Params;
@vertex fn vertex(@builtin(vertex_index) id:u32) -> @builtin(position) vec4<f32> {
    let points=array<vec2<f32>,3>(vec2(-1.,-1.),vec2(3.,-1.),vec2(-1.,3.));
    return vec4(points[id],0.,1.);
}
fn to_linear(v:f32) -> f32 {
    if v <= -params.toe { return -pow((1.-params.alpha-v)/params.alpha,params.inv_gamma); }
    if v < params.toe { return v*params.inv_delta; }
    return pow((v+params.alpha-1.)/params.alpha,params.inv_gamma);
}
// Output delinearisation, always trc=srgb (vf_colorspace.c:222-231).
fn srgb(v:f32) -> f32 {
    if v <= -0.0031308 { return -1.055*pow(-v,1./2.4)+0.055; }
    if v < 0.0031308 { return v*12.92; }
    return 1.055*pow(v,1./2.4)-0.055;
}
fn roundEven(v:f32) -> f32 {
    let lo=floor(v); let frac=v-lo;
    if frac < 0.5 { return lo; }
    if frac > 0.5 { return lo+1.; }
    if i32(lo)%2 == 0 { return lo; }
    return lo+1.;
}
// One lookup table entry: native index clipping and quantization, including
// negative/OOG. This is NOT a [0,1] RGB clamp; the LUT domain has a signed toe.
fn lut_input(v:vec3<i32>) -> vec3<f32> {
    return vec3<f32>(clamp(v+vec3(2048),vec3(0),vec3(32767))-vec3(2048))/28672.;
}
fn quantize(v:vec3<f32>) -> vec3<i32> {
    return vec3<i32>(clamp(vec3(roundEven(v.r*28672.),roundEven(v.g*28672.),roundEven(v.b*28672.)),
        vec3(-32768.),vec3(32767.)));
}
@fragment fn fragment(@builtin(position) p:vec4<f32>) -> @location(0) vec4<f32> {
    let at=vec2<i32>(p.xy);
    let y=(i32(round(textureLoad(luma,at,0).r*params.code_max))>>params.code_shift)-params.y_offset;
    // Pinned colorspacedsp 420 input shares each U/V across its 2x2 luma block.
    let uv=(vec2<i32>(round(textureLoad(chroma,at/2,0).rg*params.code_max))>>vec2(params.code_shift))
        -vec2(params.uv_offset);
    let rnd=1<<(params.shift-1u);
    var rgb=clamp(vec3((y*params.cy+uv.y*params.crv+rnd)>>params.shift,
        (y*params.cy+uv.x*params.cgu+uv.y*params.cgv+rnd)>>params.shift,
        (y*params.cy+uv.x*params.cbu+rnd)>>params.shift),vec3(-32768),vec3(32767));
    if params.linearize != 0u {
        let encoded=lut_input(rgb);
        let lin=quantize(vec3(to_linear(encoded.r),to_linear(encoded.g),to_linear(encoded.b)));
        // multiply3x3 (libavfilter/colorspacedsp.c:78-100).
        let mixed=clamp(vec3(
            (params.m00*lin.r+params.m01*lin.g+params.m02*lin.b+8192)>>14u,
            (params.m10*lin.r+params.m11*lin.g+params.m12*lin.b+8192)>>14u,
            (params.m20*lin.r+params.m21*lin.g+params.m22*lin.b+8192)>>14u),vec3(-32768),vec3(32767));
        let bounded=lut_input(mixed);
        rgb=quantize(vec3(srgb(bounded.r),srgb(bounded.g),srgb(bounded.b)));
    }
    // Exact quantized full-range YUV4448 intermediary, then native RGB8 order.
    let yuv=vec3<f32>(clamp(vec3(
        (rgb.r*3965+rgb.g*13340+rgb.b*1347+1048576)>>21u,
        128+((rgb.r*(-2137)+rgb.g*(-7189)+rgb.b*9326+1048576)>>21u),
        128+((rgb.r*9326+rgb.g*(-8471)+rgb.b*(-855)+1048576)>>21u)),vec3(0),vec3(255)));
    let q=yuv/255.;
    let cb=(yuv.y-128.)/255.; let cr=(yuv.z-128.)/255.;
    let out=vec3(q.x+1.5748*cr,q.x-0.1873242729306488*cb-0.4681242729306488*cr,q.x+1.8556*cb);
    return vec4(clamp(out,vec3(0.),vec3(1.)),1.);
}
