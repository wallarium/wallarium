// Explicit BT.709 limited NV12 -> encoded sRGB. No automatic sRGB texture transfer.
@group(0) @binding(0) var luma: texture_2d<f32>;
@group(0) @binding(1) var chroma: texture_2d<f32>;
@vertex fn vertex(@builtin(vertex_index) id:u32) -> @builtin(position) vec4<f32> {
    let points=array<vec2<f32>,3>(vec2(-1.,-1.),vec2(3.,-1.),vec2(-1.,3.));
    return vec4(points[id],0.,1.);
}
fn linear709(v:f32) -> f32 {
    if v <= -0.081 { return -pow((-0.099-v)/1.099,1./0.45); }
    if v < 0.081 { return v/4.5; }
    return pow((v+0.099)/1.099,1./0.45);
}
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
@fragment fn fragment(@builtin(position) p:vec4<f32>) -> @location(0) vec4<f32> {
    let at=vec2<i32>(p.xy);
    let y=i32(round(textureLoad(luma,at,0).r*255.))-16;
    // Pinned colorspacedsp 420 input shares each U/V across its 2x2 luma block.
    let uv=vec2<i32>(round(textureLoad(chroma,at/2,0).rg*255.))-vec2(128);
    // Pinned 8-bit integer input matrix: vf_colorspace coefficients use lrint.
    let rgb_i=clamp(vec3((y*16758+uv.y*25802+64)>>7u,
        (y*16758-uv.x*3069-uv.y*7670+64)>>7u,
        (y*16758+uv.x*30402+64)>>7u),vec3(-32768),vec3(32767));
    // Keep native LUT index clipping and quantization, including negative/OOG.
    // This is NOT a [0,1] RGB clamp. Native LUT domain has a signed linear toe.
    let encoded=vec3<f32>(clamp(rgb_i+vec3(2048),vec3(0),vec3(32767))-vec3(2048))/28672.;
    let lin=clamp(vec3(roundEven(linear709(encoded.r)*28672.),
        roundEven(linear709(encoded.g)*28672.),roundEven(linear709(encoded.b)*28672.)),vec3(-32768.),vec3(32767.));
    let bounded=(clamp(lin+vec3(2048.),vec3(0.),vec3(32767.))-vec3(2048.))/28672.;
    let rgb=vec3<i32>(clamp(vec3(roundEven(srgb(bounded.r)*28672.),
        roundEven(srgb(bounded.g)*28672.),roundEven(srgb(bounded.b)*28672.)),vec3(-32768.),vec3(32767.)));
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
