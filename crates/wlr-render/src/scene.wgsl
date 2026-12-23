// Native WGSL implementations of the supported image and named effect equations.
// Coordinates: uploaded images and UV are top-left; scene positions are bottom-left.
struct Params { v: array<vec4<f32>,16> }
@group(0) @binding(0) var<uniform> p: Params;
@group(0) @binding(1) var image: texture_2d<f32>;
@group(0) @binding(2) var base: texture_2d<f32>;
@group(0) @binding(3) var noise: texture_2d<f32>;
@group(0) @binding(4) var linear: sampler;
@group(0) @binding(5) var repeating: sampler;
// Source/current-image sampling is independent of auxiliary mask/base sampling.
@group(0) @binding(6) var source_sampling: sampler;
const COLOR_BLEND_COMPOSITE = 10u;
const OVER_SCENE = 11u;
struct Varying { @builtin(position) position:vec4<f32>, @location(0) uv:vec2<f32> }
@vertex fn vertex(@builtin(vertex_index) id:u32)->Varying {
    let points=array<vec2<f32>,6>(vec2(0.,0.),vec2(1.,0.),vec2(0.,1.),vec2(0.,1.),vec2(1.,0.),vec2(1.,1.));
    let uv=points[id];var position=vec2(uv.x*2.-1.,1.-uv.y*2.);
    if p.v[0].x == 0. || p.v[0].x == f32(COLOR_BLEND_COMPOSITE) {
        let local=vec2((uv.x-.5)*p.v[7].z,(.5-uv.y)*p.v[7].w);
        let a=p.v[8].x;let rotated=vec2(cos(a)*local.x-sin(a)*local.y,sin(a)*local.x+cos(a)*local.y);
        position=((p.v[7].xy+rotated)/p.v[8].yz*2.-1.)*p.v[10].xy+p.v[10].zw;
    }
    return Varying(vec4(position,0.,1.),uv);
}
// Final composite of a skinned puppet: the same placement as the quad above, but
// per-vertex local XY (skinned pixels divided by the authored size, Y up) and UV.
struct PuppetVertex { @location(0) local:vec2<f32>, @location(1) uv:vec2<f32> }
@vertex fn puppet_vertex(v:PuppetVertex)->Varying {
    let local=v.local*p.v[7].zw;
    let a=p.v[8].x;let rotated=vec2(cos(a)*local.x-sin(a)*local.y,sin(a)*local.x+cos(a)*local.y);
    let position=((p.v[7].xy+rotated)/p.v[8].yz*2.-1.)*p.v[10].xy+p.v[10].zw;
    return Varying(vec4(position,0.,1.),v.uv);
}
fn sample_at(uv:vec2<f32>)->vec4<f32>{return textureSampleLevel(image,source_sampling,uv,0.);}
// RGB <-> HSL (hexcone model) of normalized RGB: L = (max + min) / 2,
// S = (max - min) / (1 - |2L - 1|), H from the sector of the largest channel.
fn rgb_to_hsl(color: vec3<f32>) -> vec3<f32> {
    let low = min(min(color.r, color.g), color.b);
    let high = max(max(color.r, color.g), color.b);
    let delta = high - low;
    let lightness = (high + low) / 2.;
    if delta == 0. {
        return vec3(0., 0., lightness);
    }
    var saturation: f32;
    if lightness < .5 {
        saturation = delta / (high + low);
    } else {
        saturation = delta / (2. - high - low);
    }
    let d = (((vec3(high) - color) / 6.) + vec3(delta / 2.)) / delta;
    var hue: f32;
    if color.r == high {
        hue = d.b - d.g;
    } else if color.g == high {
        hue = (1. / 3.) + d.r - d.b;
    } else {
        hue = (2. / 3.) + d.g - d.r;
    }
    if hue < 0. {
        hue += 1.;
    } else if hue > 1. {
        hue -= 1.;
    }
    return vec3(hue, saturation, lightness);
}

fn hue_to_rgb(f1: f32, f2: f32, hue: f32) -> f32 {
    var h = hue;
    if h < 0. {
        h += 1.;
    } else if h > 1. {
        h -= 1.;
    }
    if 6. * h < 1. {
        return f1 + (f2 - f1) * 6. * h;
    }
    if 2. * h < 1. {
        return f2;
    }
    if 3. * h < 2. {
        return f1 + (f2 - f1) * ((2. / 3.) - h) * 6.;
    }
    return f1;
}

fn hsl_to_rgb(hsl: vec3<f32>) -> vec3<f32> {
    if hsl.y == 0. {
        return vec3(hsl.z);
    }
    let f2 = select((hsl.z + hsl.y) - (hsl.y * hsl.z), hsl.z * (1. + hsl.y), hsl.z < .5);
    let f1 = 2. * hsl.z - f2;
    return vec3(
        hue_to_rgb(f1, f2, hsl.x + (1. / 3.)),
        hue_to_rgb(f1, f2, hsl.x),
        hue_to_rgb(f1, f2, hsl.x - (1. / 3.)),
    );
}

// Separable blend modes, a = backdrop, b = source, per channel in [0, 1]:
// burn 1 - (1 - a) / b, dodge a / (1 - b) (degenerate divisors return b),
// overlay a < 1/2 ? 2ab : 1 - 2(1 - a)(1 - b), vivid light = burn(a, 2b) for
// b < 1/2 else dodge(a, 2b - 1), reflect a^2 / (1 - b).
fn color_burn(a: vec3<f32>, b: vec3<f32>) -> vec3<f32> {
    let zero = vec3(0.);
    let one = vec3(1.);
    let at_zero = b == zero;
    return select(max(one - (one - a) / select(b, one, at_zero), zero), b, at_zero);
}

fn color_dodge(a: vec3<f32>, b: vec3<f32>) -> vec3<f32> {
    let one = vec3(1.);
    let at_one = b == one;
    return select(min(a / select(one - b, one, at_one), one), b, at_one);
}

fn overlay(a: vec3<f32>, b: vec3<f32>) -> vec3<f32> {
    let one = vec3(1.);
    return select(one - 2. * (one - a) * (one - b), 2. * a * b, a < vec3(.5));
}

fn vivid_light(a: vec3<f32>, b: vec3<f32>) -> vec3<f32> {
    let half = vec3(.5);
    return select(color_dodge(a, 2. * (b - half)), color_burn(a, 2. * b), b < half);
}

fn reflect_blend(a: vec3<f32>, b: vec3<f32>) -> vec3<f32> {
    let one = vec3(1.);
    let at_one = b == one;
    return select(min(a * a / select(one - b, one, at_one), one), b, at_one);
}

// Blend-mode table shared by native Tint and the layer composite: result =
// mix(a, f(a, b), o) for the mode's f (min/max, multiply, screen 1 - (1-a)(1-b),
// linear burn/dodge, soft/hard/linear/pin light, difference, exclusion
// a + b - 2ab, HSL hue/saturation/color/luminosity, ...).
fn apply_blending(mode: u32, a: vec3<f32>, b: vec3<f32>, o: f32) -> vec3<f32> {
    let zero = vec3(0.);
    let half = vec3(.5);
    let one = vec3(1.);
    var blended = b;
    switch mode {
        case 1u { blended = min(b, a); }
        case 2u { blended = a * b; }
        case 3u { blended = color_burn(a, b); }
        case 4u, 20u { blended = max(a + b - one, zero); }
        case 5u { return min(a, b); }
        case 6u { blended = max(b, a); }
        case 7u { blended = one - (one - a) * (one - b); }
        case 8u { blended = color_dodge(a, b); }
        case 9u { blended = min(a + b, one); }
        case 10u { return max(a, b); }
        case 11u { blended = overlay(a, b); }
        case 12u {
            blended = select(sqrt(a) * (2. * b - one) + 2. * a * (one - b),
                2. * a * b + a * a * (one - 2. * b), b < half);
        }
        case 13u { blended = overlay(b, a); }
        case 14u { blended = vivid_light(a, b); }
        case 15u { blended = select(a + 2. * (b - half), max(a + 2. * b - one, zero), b < half); }
        case 16u { blended = select(max(2. * (b - half), a), min(2. * b, a), b < half); }
        case 17u { blended = select(one, zero, vivid_light(a, b) < half); }
        case 18u { blended = abs(a - b); }
        case 19u { blended = a + b - 2. * a * b; }
        case 21u { blended = reflect_blend(a, b); }
        case 22u { blended = reflect_blend(b, a); }
        case 23u { blended = min(a, b) - max(a, b) + one; }
        case 24u { blended = (a + b) / 2.; }
        case 25u { blended = one - abs(one - a - b); }
        case 26u, 27u, 28u, 29u {
            let ah = rgb_to_hsl(clamp(a, zero, one));
            let bh = rgb_to_hsl(clamp(b, zero, one));
            switch mode {
                case 26u { blended = hsl_to_rgb(vec3(bh.x, ah.yz)); }
                case 27u { blended = hsl_to_rgb(vec3(ah.x, bh.y, ah.z)); }
                case 28u { blended = hsl_to_rgb(vec3(bh.xy, ah.z)); }
                default { blended = hsl_to_rgb(vec3(ah.xy, bh.z)); }
            }
        }
        case 30u { blended = max(a.r, max(a.g, a.b)) * b; }
        case 31u { return a + b * o; }
        case 32u { blended = a + a * b; }
        default {}
    }
    return mix(a, blended, o);
}
fn direct_source_uv(uv: vec2<f32>, extents: vec4<f32>) -> vec2<f32> {
    // Stop at the centers of the outermost logical texels before sampling storage.
    let half_texel = vec2(0.5);
    return clamp(uv * extents.xy, half_texel, extents.xy - half_texel) / extents.zw;
}
@fragment fn fragment(i:Varying)->@location(0) vec4<f32> {
    let mode=u32(p.v[0].x);let uv=i.uv;
    if mode==0u || mode==COLOR_BLEND_COMPOSITE {
        var source_uv=uv;
        if p.v[0].w!=0. {
            source_uv=direct_source_uv(uv,p.v[13]);
        }
        let sample = sample_at(source_uv);
        if mode == COLOR_BLEND_COMPOSITE {
            // Saturate the layer as an RGBA8 intermediate would.
            let layer = clamp(sample * p.v[9], vec4(0.), vec4(1.));
            if p.v[0].y != 0. {
                // Hardware Multiply uses this factor for destination RGB and preserves alpha.
                return vec4(mix(vec3(1.), layer.rgb, layer.a), 0.);
            }
            let screen = textureLoad(base, vec2<i32>(i.position.xy), 0);
            return vec4(apply_blending(u32(p.v[0].z), screen.rgb, layer.rgb, layer.a), screen.a);
        }
        return sample * p.v[9];
    }
    let albedo=sample_at(uv);
    if mode==1u {
        let t=p.v[0].y*p.v[1].w;
        let n1=(uv+vec2(t))*p.v[1].y;
        // Second noise lookup: z=-u*.633+t*.5, w=v*.633-t*.5.
        let n2=(vec2(-uv.x,uv.y)*.633+vec2(t,-t)*.5)*p.v[1].y;
        let n=textureSampleLevel(noise,repeating,n1,0.).r*textureSampleLevel(noise,repeating,n2,0.).r;
        let mask=smoothstep(.5-p.v[1].z,.5+p.v[1].z,mix(albedo.a,albedo.a*n,p.v[1].x));
        let rgb=albedo.rgb*albedo.a;let bright=step(p.v[2].x,dot(vec3(.11,.59,.3),rgb));
        let source_mask=select(1.,textureSampleLevel(base,linear,uv,0.).r,p.v[11].x>0.);
        return vec4(rgb*bright,mask*bright)*source_mask;
    }
    if mode==2u {
        // Light shafts: a radial blur toward the light center. count samples on
        // uv + delta (1 - f), f = k / (count - 1), weighted by f (the pixel end
        // weighs most), then scaled by 3 strength / count.
        let count=u32(p.v[4].x);let delta=select(p.v[2].yz-uv,p.v[11].zw,p.v[11].y>0.)*p.v[2].w;var color=vec4(0.);
        for(var k=0u;k<count;k++){let f=f32(k)/f32(count-1u);color+=sample_at(uv+delta*(1.-f))*f;}
        let strength=p.v[3].w*3./f32(count);
        return vec4(color.rgb*p.v[3].rgb*strength,clamp(color.a*strength,0.,1.));
    }
    if mode==3u || mode==4u {
        let d=select(vec2(p.v[4].z,0.),vec2(0.,p.v[4].w),mode==4u);
        // Separable Gaussian blur along d, symmetric halves of the kernels in
        // bloom.wgsl: kernel 0 is exp(-i^2 / (2 sigma^2)) with sigma = 7/3 over
        // -6..=6; kernel 1 averages a sigma = 2 Gaussian over each texel of
        // -3..=3; both normalized and rounded to six decimals; kernel 2 is the
        // binomial [1, 2, 1] / 4.
        if p.v[4].y==0. {
            let weights=array<f32,7>(.171834,.156756,.119007,.075189,.039533,.017298,.006299);
            var result=sample_at(uv)*weights[0];
            for(var k=1u;k<=6u;k++){result+=(sample_at(uv+d*f32(k))+sample_at(uv-d*f32(k)))*weights[k];}
            return result;
        }
        if p.v[4].y==1. {
            let weights=array<f32,4>(.214607,.189879,.131514,.071303);
            var result=sample_at(uv)*weights[0];
            for(var k=1u;k<=3u;k++){result+=(sample_at(uv+d*f32(k))+sample_at(uv-d*f32(k)))*weights[k];}
            return result;
        }
        return sample_at(uv)*.5+(sample_at(uv+d)+sample_at(uv-d))*.25;
    }
    if mode==5u {
        let b=textureSampleLevel(base,linear,uv,0.);let screen=vec3(1.)-(vec3(1.)-b.rgb)*(vec3(1.)-albedo.rgb);
        let blended=select(screen,min(b.rgb+albedo.rgb,vec3(1.)),p.v[12].x==9.);
        return vec4(mix(b.rgb,blended,albedo.a),min(1.,b.a+albedo.a));
    }
    if mode==6u {
        let color=p.v[5].rgb;
        var amount=p.v[5].a;
        if p.v[6].z>0. {
            // Preserve implicit mask derivatives/mip selection and exact TEX UV.
            let mask=textureSample(base,linear,uv*p.v[6].xy).r;
            amount=select(mask,amount*mask,p.v[6].z==2.);
        }
        let blend=u32(p.v[0].z);
        if blend==0u {return vec4(mix(albedo.rgb,color,amount),1.);}
        return vec4(apply_blending(blend,albedo.rgb,color,amount),albedo.a);
    }
    if mode==OVER_SCENE {
        // Text over the scene behind its quad: the engine clears the alpha of
        // that copy and blends the coloured glyphs into it, so transparent
        // texels carry the background and alpha is the glyph coverage.
        let s=vec2(dot(p.v[1].xyz,vec3(uv,1.)),dot(p.v[2].xyz,vec3(uv,1.)));
        let glyph=albedo*p.v[5];
        return vec4(mix(textureSampleLevel(base,linear,s,0.).rgb,glyph.rgb,glyph.a),glyph.a);
    }
    if mode==9u {
        // Lit reflection read: the scene prefix under the layer's quad,
        // rows bottom-up (affine map of the output UV into prefix UV).
        let s=vec2(dot(p.v[1].xyz,vec3(uv,1.)),dot(p.v[2].xyz,vec3(uv,1.)));
        return textureSampleLevel(image,linear,s,0.);
    }
    if mode==8u {
        // Water ripple: two scrolling noise normal maps (remapped to [-1, 1])
        // are summed and normalized; their xy displaces the UV by strength^2
        // times the mask, i.e. refraction through a moving surface.
        let time=p.v[0].y;let speed=p.v[1].x*p.v[1].x*time;
        let scroll=vec2(-sin(p.v[1].w),cos(p.v[1].w))*p.v[1].z*p.v[1].z*time;
        let ratio=vec2(p.v[2].z,p.v[2].x)*p.v[1].y;
        let n1=textureSampleLevel(noise,repeating,(uv+vec2(speed)+scroll)*ratio,0.).rgb*2.-1.;
        let n2=textureSampleLevel(noise,repeating,(uv*1.333-vec2(speed)+scroll)*ratio,0.).rgb*2.-1.;
        let n=normalize(vec3(n1.xy+n2.xy,n1.z));
        let mask=textureSampleLevel(base,linear,uv,0.).r;
        return sample_at(uv+n.xy*p.v[2].y*p.v[2].y*mask);
    }
    if mode==7u {
        let pulse=p.v[5].y;
        var color=albedo.rgb;
        if p.v[3].a>0. {
            let a=albedo.rgb*p.v[3].rgb;let b=albedo.rgb*p.v[4].rgb;
            if p.v[2].w==7. {color=mix(a,vec3(1.)-(vec3(1.)-a)*(vec3(1.)-b),pulse);}
            else if p.v[2].w==31. {color=a+b*pulse;}
            else if p.v[2].w==9. {color=mix(a,min(a+b,vec3(1.)),pulse);}
            else {color=mix(a,b,pulse);}
        }
        var alpha=albedo.a;
        if p.v[4].a>0. {alpha*=pulse;}
        var result=vec4(color,alpha);
        if p.v[5].x>0. {result=mix(albedo,result,textureSampleLevel(base,linear,uv*p.v[5].zw,0.).r);}
        if p.v[2].w==7. {return clamp(result,vec4(0.),vec4(1.));}
        return vec4(max(vec3(0.),result.rgb),result.a);
    }
    return albedo;
}
