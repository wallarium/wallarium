// Explicit 4:2:0 Y'CbCr -> encoded sRGB. No automatic sRGB texture transfer.
// SDR repeats the integer pipeline of FFmpeg n9.1 vf_colorspace for the CPU graph
// `colorspace=...:all=bt709:trc=srgb:range=pc:format=yuv444p,scale=...,format=rgba`;
// HDR (BT.2100 PQ, HLG) is tone mapped in float by ITU-R BT.2390 (`hdr` below).
// The source-dependent constants come from `yuv420.rs`.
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
    // 0: SDR above; 1: PQ; 2: HLG.
    hdr: u32,
    // Codes per unit of luma and chroma after y_offset / uv_offset.
    y_range: f32, uv_range: f32,
    // BT.2020 NCL Y'CbCr -> R'G'B'.
    ycc_crv: f32, ycc_cgu: f32, ycc_cgv: f32, ycc_cbu: f32,
    // Peak display light of the source, 1 = 10000 cd/m2.
    source_peak: f32,
    // Linear BT.2020 -> BT.709 rows.
    g00: f32, g01: f32, g02: f32,
    g10: f32, g11: f32, g12: f32,
    g20: f32, g21: f32, g22: f32,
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
// SMPTE ST 2084:2014 (ITU-R BT.2100-2 Table 4) constants.
const PQ_M1: f32 = 2610. / 16384.;
const PQ_M2: f32 = 2523. / 4096. * 128.;
const PQ_C1: f32 = 3424. / 4096.;
const PQ_C2: f32 = 2413. / 4096. * 32.;
const PQ_C3: f32 = 2392. / 4096. * 32.;
// PQ EOTF: non-linear signal -> display light, 1 = 10000 cd/m2.
fn pq_eotf(e:f32) -> f32 {
    let p=pow(e,1./PQ_M2);
    return pow(max(p-PQ_C1,0.)/(PQ_C2-PQ_C3*p),1./PQ_M1);
}
// Inverse PQ EOTF: display light (1 = 10000 cd/m2) -> non-linear signal.
fn pq_inverse(y:f32) -> f32 {
    let p=pow(y,PQ_M1);
    return pow((PQ_C1+PQ_C2*p)/(1.+PQ_C3*p),PQ_M2);
}
// HLG inverse OETF, ITU-R BT.2100-2 Table 5: non-linear signal -> scene light in [0, 1].
const HLG_A: f32 = 0.17883277;
const HLG_B: f32 = 0.28466892;
const HLG_C: f32 = 0.55991073;
fn hlg_inverse_oetf(e:f32) -> f32 {
    if e <= 0.5 { return e*e/3.; }
    return (exp((e-HLG_C)/HLG_A)+HLG_B)/12.;
}
// HLG OOTF at the nominal peak L_W = source_peak = 1000 cd/m2 (BT.2100-2 Table 5,
// L_B = 0): F_D = L_W * Y_S^(gamma - 1) * E with its gamma 1.2 and BT.2020 luminance Y_S.
const HLG_GAMMA: f32 = 1.2;
fn hlg_ootf(scene:vec3<f32>) -> vec3<f32> {
    let ys=dot(vec3(0.2627,0.6780,0.0593),scene);
    if ys <= 0. { return vec3(0.); }
    return params.source_peak*pow(ys,HLG_GAMMA-1.)*scene;
}
// BT.2408 reference white, the SDR 1.0: 203 cd/m2.
const SDR_WHITE: f32 = 0.0203;
// ITU-R BT.2390-11 section 5.4 EETF from [0, source_peak] to [0, SDR_WHITE] on
// display light, evaluated in the PQ domain. Black is the zero signal on both
// sides (no black lift); light above the source peak is clipped to it. A source
// peak at or below SDR_WHITE puts the knee at or past the peak (ks >= 1): the
// curve is then the identity, and the spline (0/0 at ks = 1) is never evaluated.
fn eetf(y:f32) -> f32 {
    let source=pq_inverse(params.source_peak);
    let e1=min(pq_inverse(y)/source,1.);
    let max_lum=pq_inverse(SDR_WHITE)/source;
    let ks=1.5*max_lum-0.5;
    if ks >= 1. || e1 < ks { return pq_eotf(e1*source); }
    let t=(e1-ks)/(1.-ks); let t2=t*t; let t3=t2*t;
    let e2=(2.*t3-3.*t2+1.)*ks+(t3-2.*t2+t)*(1.-ks)+(-2.*t3+3.*t2)*max_lum;
    return pq_eotf(e2*source);
}
// BT.2100 Y'CbCr (offsets removed) -> encoded sRGB in [0, 1]: EOTF (PQ) or
// inverse OETF and OOTF (HLG), the EETF on max(R, G, B) scaling all three
// channels, SDR white to 1, BT.2020 -> BT.709 with a [0, 1] clip, sRGB.
fn hdr(y:f32, cb:f32, cr:f32) -> vec3<f32> {
    let encoded=clamp(vec3(y+params.ycc_crv*cr, y+params.ycc_cgu*cb+params.ycc_cgv*cr,
        y+params.ycc_cbu*cb),vec3(0.),vec3(1.));
    var light: vec3<f32>;
    if params.hdr == 1u {
        light=vec3(pq_eotf(encoded.r),pq_eotf(encoded.g),pq_eotf(encoded.b));
    } else {
        light=hlg_ootf(vec3(hlg_inverse_oetf(encoded.r),hlg_inverse_oetf(encoded.g),
            hlg_inverse_oetf(encoded.b)));
    }
    let peak=max(light.r,max(light.g,light.b));
    if peak <= 0. { return vec3(0.); }
    let sdr=light*(eetf(peak)/(peak*SDR_WHITE));
    let bt709=clamp(vec3(
        params.g00*sdr.r+params.g01*sdr.g+params.g02*sdr.b,
        params.g10*sdr.r+params.g11*sdr.g+params.g12*sdr.b,
        params.g20*sdr.r+params.g21*sdr.g+params.g22*sdr.b),vec3(0.),vec3(1.));
    return vec3(srgb(bt709.r),srgb(bt709.g),srgb(bt709.b));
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
    if params.hdr != 0u {
        let c=vec2<f32>(uv)/params.uv_range;
        return vec4(hdr(f32(y)/params.y_range,c.x,c.y),1.);
    }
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
