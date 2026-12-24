struct Uniform {
    model: mat4x4<f32>,
    projection: vec4<f32>,
    texture_ratio: vec4<f32>,
    atlas_format: vec4<u32>,
    trail: vec4<f32>,
    eye_local: vec4<f32>,
    refraction: vec4<f32>,
    worldspace_camera: vec4<f32>,
    raster_shift: vec4<f32>,
    orientation_right: vec4<f32>,
    orientation_up: vec4<f32>,
    orientation_forward: vec4<f32>,
}
@group(0) @binding(0) var<uniform> params: Uniform;
@group(0) @binding(1) var sprite: texture_2d<f32>;
@group(0) @binding(2) var sprite_sampler: sampler;
@group(0) @binding(3) var normal_map: texture_2d<f32>;
@group(0) @binding(4) var normal_sampler: sampler;
@group(0) @binding(5) var scene_before_system: texture_2d<f32>;
@group(0) @binding(6) var scene_sampler: sampler;
// Where every frame of the atlas lies on its page.
struct Frame {
    origin: vec2<f32>,
    basis_x: vec2<f32>,
    basis_y: vec2<f32>,
}
@group(0) @binding(7) var<storage, read> frames: array<Frame>;

fn frame_uv(index: u32, uv: vec2<f32>) -> vec2<f32> {
    let frame = frames[index];
    return frame.origin + uv.x * frame.basis_x + uv.y * frame.basis_y;
}

struct Output {
    @builtin(position) position: vec4<f32>,
    @location(0) uv: vec2<f32>,
    @location(1) color: vec4<f32>,
    @location(2) tangent: vec4<f32>,
    @location(3) uv_next: vec2<f32>,
    @location(4) @interpolate(flat) frame_blend: f32,
}

// Exact zero vectors use a declared finite basis; nonzero normalization scales
// first, avoiding a tiny-vector squared-length underflow. Zero stretch stays zero.
fn finite_unit(value: vec3<f32>, fallback: vec3<f32>) -> vec3<f32> {
    let largest=max(abs(value.x),max(abs(value.y),abs(value.z)));
    if largest==0.0 { return fallback; }
    let scaled=value/largest;
    return scaled/length(scaled);
}

fn rotated(value: vec3<f32>, rotation: vec3<f32>) -> vec3<f32> {
    let cx=cos(-rotation.x);let sx=sin(-rotation.x);
    let cy=cos(-rotation.y);let sy=sin(-rotation.y);
    let cz=cos(-rotation.z);let sz=sin(-rotation.z);
    var result=vec3<f32>(cz*value.x-sz*value.y,sz*value.x+cz*value.y,value.z);
    result=vec3<f32>(result.x,cx*result.y-sx*result.z,sx*result.y+cx*result.z);
    return vec3<f32>(cy*result.x+sy*result.z,result.y,-sy*result.x+cy*result.z);
}

// A sprite direction in the Y-up scene. Sprite quads are authored Y-up; a
// trail is built from the velocity, which already lives in the mirrored
// simulation space the model maps.
fn scene_direction(model: mat4x4<f32>, direction: vec3<f32>) -> vec3<f32> {
    let mirror = vec3<f32>(1.0, -1.0, 1.0);
    let local = select(direction * mirror, direction, params.trail.w > 0.0);
    return (model * vec4<f32>(local, 0.0)).xyz * mirror;
}

@vertex
fn vertex(@builtin(vertex_index) vertex_id: u32,
          @location(0) position_size: vec4<f32>,
          @location(1) color: vec4<f32>,
          @location(2) rotation: vec3<f32>,
          @location(3) shown: vec2<u32>,
          @location(4) velocity: vec3<f32>,
          @location(5) blend: f32) -> Output {
    var visible_model=params.model;
    var eye=params.eye_local.xyz;
    if params.atlas_format.w != 0u {
        // Their particles already are in scene axes.
        visible_model=mat4x4<f32>(vec4<f32>(1.0,0.0,0.0,0.0),vec4<f32>(0.0,1.0,0.0,0.0),
            vec4<f32>(0.0,0.0,1.0,0.0),vec4<f32>(params.worldspace_camera.xyz,1.0));
        eye=vec3<f32>(0.0,0.0,1000.0)-params.worldspace_camera.xyz;
    }
    // The corners of a strip: left and right, bottom first.
    let uv = vec2<f32>(f32(vertex_id & 1u), 1.0 - f32(vertex_id >> 1u));
    var offset = vec3<f32>(
        (uv.x - 0.5) * position_size.w,
        (0.5 - uv.y) * position_size.w * params.texture_ratio.x, 0.0);
    // common_particles.h uses column-major matrices and mul(a,b)=b*a:
    // tangent rotation is Ry(-y) * Rx(-x) * Rz(-z), before object orientation.
    let cx=cos(-rotation.x);let sx=sin(-rotation.x);
    let cy=cos(-rotation.y);let sy=sin(-rotation.y);
    let cz=cos(-rotation.z);let sz=sin(-rotation.z);
    offset=vec3(cz*offset.x-sz*offset.y,sz*offset.x+cz*offset.y,offset.z);
    offset=vec3(offset.x,cx*offset.y-sx*offset.z,sx*offset.y+cx*offset.z);
    offset=vec3(cy*offset.x+sy*offset.z,offset.y,-sy*offset.x+cy*offset.z);
    var tangent_right=rotated(vec3<f32>(1.0,0.0,0.0),rotation);
    var tangent_up=rotated(vec3<f32>(0.0,1.0,0.0),rotation);
    // Upright/fixed sprites: the rotated quad maps onto the orientation basis
    // (common_particles.h `mul(mRotation, mat3(right, up, forward))`).
    if params.orientation_right.w != 0.0 {
        let basis=mat3x3<f32>(params.orientation_right.xyz,params.orientation_up.xyz,params.orientation_forward.xyz);
        offset=basis*offset;
        tangent_right=basis*tangent_right;
        tangent_up=basis*tangent_up;
    }
    if params.trail.w > 0.0 {
        let up = finite_unit(velocity, vec3<f32>(0.0,1.0,0.0));
        let stretch = clamp(length(velocity) * params.trail.x, params.trail.y, params.trail.z);
        let ray = finite_unit(position_size.xyz-eye, vec3<f32>(0.0,0.0,-1.0));
        var fallback = vec3<f32>(1.0,0.0,0.0);
        if abs(up.x) > 0.9 { fallback=vec3<f32>(0.0,0.0,1.0); }
        let right = finite_unit(cross(ray,up), finite_unit(cross(fallback,up),vec3<f32>(1.0,0.0,0.0)));
        tangent_right=right;
        tangent_up=up;
        offset=position_size.w*(right*(uv.x-0.5)-up*(uv.y-0.5)*stretch*params.texture_ratio.x);
    }
    // Simulation space follows CParticle: scene origins, emitter origins and
    // velocities are Y-flipped (upstream reads origins as top-down). That is
    // the vertical mirror of Wallpaper Engine's Y-up scene (snow with velocity
    // -Y rose), so the particle centre is mirrored once here, for both cameras
    // (decision `particles/center-mirror-both-cameras`). The layer's rotation
    // and scale turn the sprite extent in the same mirrored space, so the
    // Y-up quad enters and leaves it through the mirror.
    let mirror = vec3<f32>(1.0, -1.0, 1.0);
    let centre = visible_model * vec4<f32>(position_size.xyz, 1.0);
    let world = vec4<f32>(centre.xyz * mirror + scene_direction(visible_model, offset), centre.w);
    // Right-handed perspective with the same fixed z=1000 camera as CParticle.
    let distance = 1000.0 - world.z;
    let near = params.projection.z;
    let far = params.projection.w;
    var out: Output;
    out.position = vec4<f32>(world.x * params.projection.y / params.projection.x * params.texture_ratio.z,
        world.y * params.projection.y * params.texture_ratio.w,
        far / (far - near) * (distance - near), distance);
    if params.texture_ratio.y>0. {
        out.position=vec4(world.x*2./(params.texture_ratio.y*params.projection.x)*params.texture_ratio.z,
            world.y*2./params.texture_ratio.y*params.texture_ratio.w,0.,1.);
    }
    // A scene-pixel camera pose acts after all model/projection/parallax math.
    // Homogeneous w keeps raster displacement independent of particle depth.
    if any(params.raster_shift.xy != vec2<f32>(0.0)) {
        out.position.x += params.raster_shift.x * out.position.w;
        out.position.y += params.raster_shift.y * out.position.w;
    }
    out.uv = frame_uv(shown.x, uv);
    out.uv_next = frame_uv(shown.y, uv);
    out.frame_blend = blend;
    if params.trail.w > 1.0 {
        // A segment of a ribbon shows its own part of the length.
        out.uv = vec2<f32>(uv.x, mix(rotation.x, rotation.y, uv.y));
    }
    // Vertex alpha is a normalized attribute (decision `scene/particle-vertex-alpha-saturate`): an instance alpha
    // above one saturates before it scales the sprite's own alpha. RGB keeps
    // brightness/overbright above one.
    out.color = vec4<f32>(color.rgb, clamp(color.a, 0.0, 1.0));
    let right_world=finite_unit(scene_direction(visible_model,tangent_right),vec3<f32>(1.0,0.0,0.0));
    let up_world=finite_unit(scene_direction(visible_model,tangent_up),vec3<f32>(0.0,1.0,0.0));
    // Raster UV has downward Y: exactly one conversion from world/view up.
    out.tangent=vec4<f32>(right_world.x,-right_world.y,up_world.x,-up_world.y)*params.refraction.x;
    return out;
}

fn convert_atlas_sample(sampled: vec4<f32>) -> vec4<f32> {
    if params.atlas_format.x == 1u {
        return vec4<f32>(1.0, 1.0, 1.0, sampled.r);
    }
    if params.atlas_format.x == 2u {
        return vec4<f32>(sampled.rrr, sampled.g);
    }
    return sampled;
}

fn sample_albedo(input: Output) -> vec4<f32> {
    let current = convert_atlas_sample(textureSample(sprite, sprite_sampler, input.uv));
    // The next frame can have a different basis. Evaluate its gradients in
    // uniform control flow for the conditional lookup.
    let next_dx = dpdx(input.uv_next);
    let next_dy = dpdy(input.uv_next);
    if input.frame_blend > 0.0 {
        let next = convert_atlas_sample(textureSampleGrad(sprite, sprite_sampler, input.uv_next, next_dx, next_dy));
        return mix(current, next, input.frame_blend);
    }
    return current;
}

@fragment
fn fragment(input: Output) -> @location(0) vec4<f32> {
    return sample_albedo(input) * input.color;
}

@fragment
fn fragment_refract(input: Output) -> @location(0) vec4<f32> {
    let albedo=sample_albedo(input)*input.color;
    let raw=textureSample(normal_map,normal_sampler,input.uv);
    // common_fragment swaps X/W before XY decode; the X bias follows the map's format.
    let normal=raw.ag*2.0-vec2<f32>(params.refraction.w,1.0);
    let displacement=(input.tangent.xy*normal.x+input.tangent.zw*normal.y)*raw.r*input.color.a;
    let uv=input.position.xy/params.refraction.yz+displacement;
    let background=textureSample(scene_before_system,scene_sampler,uv);
    return vec4<f32>(albedo.rgb*background.rgb,albedo.a);
}
