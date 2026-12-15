// Contract of the native particle path (wlr-render, particles.wgsl): one
// camera-facing, object-oriented or velocity-stretched quad per particle.
//
// The host selects TRAILRENDERER for stretched quads, SPRITESHEET for atlas
// frames and REFRACT with NORMALMAP for a displaced background.
uniform mat4 g_ModelViewProjectionMatrix;
uniform mat4 g_ModelMatrixInverse;
uniform vec3 g_OrientationRight;
uniform vec3 g_OrientationUp;
uniform vec3 g_OrientationForward;
uniform vec3 g_ViewRight;
uniform vec3 g_ViewUp;
uniform vec3 g_EyePosition;
uniform vec4 g_RenderVar0; // stretch per unit of speed, its maximum and minimum
uniform vec4 g_RenderVar1; // frame width, frame height, frame count, frame aspect
uniform vec4 g_Texture0Resolution;
#if REFRACT
uniform float g_RefractAmount; // {"material":"ui_editor_properties_refract_amount","default":0.05}
#endif

attribute vec3 a_Position;
attribute vec4 a_TexCoordVec4; // corner, roll, size
attribute vec4 a_TexCoordVec4C1; // velocity, frame phase
attribute vec2 a_TexCoordC2; // pitch, yaw
attribute vec4 a_Color;

varying vec4 v_Color;
#if SPRITESHEET
varying vec4 v_TexCoord;
varying float v_TexCoordBlend;
#else
varying vec2 v_TexCoord;
#endif
#if REFRACT
varying vec4 v_ScreenCoord;
#if NORMALMAP
varying vec4 v_ScreenTangents;
#endif
#endif

void main() {
    vec2 corner = a_TexCoordVec4.xy;
    vec3 right;
    vec3 up;
#if TRAILRENDERER
    vec3 eye = mul(vec4(g_EyePosition, 1.0), g_ModelMatrixInverse).xyz;
    float speed = length(a_TexCoordVec4C1.xyz);
    right = normalize(cross(a_Position - eye, a_TexCoordVec4C1.xyz));
    up = a_TexCoordVec4C1.xyz / speed
        * max(g_RenderVar0.z, min(speed * g_RenderVar0.x, g_RenderVar0.y));
#else
    vec3 c = cos(vec3(a_TexCoordC2, a_TexCoordVec4.z));
    vec3 s = sin(vec3(a_TexCoordC2, a_TexCoordVec4.z));
    mat3 roll = mat3(c.z, -s.z, 0.0, s.z, c.z, 0.0, 0.0, 0.0, 1.0);
    mat3 pitch = mat3(1.0, 0.0, 0.0, 0.0, c.x, -s.x, 0.0, s.x, c.x);
    mat3 yaw = mat3(c.y, 0.0, s.y, 0.0, 1.0, 0.0, -s.y, 0.0, c.y);
    mat3 object = mat3(g_OrientationRight, g_OrientationUp, g_OrientationForward);
    mat3 basis = mul(mul(mul(roll, pitch), yaw), object);
    right = basis[0];
    up = basis[1];
#endif

#if SPRITESHEET
    float aspect = g_RenderVar1.w;
#else
    float aspect = g_Texture0Resolution.y / g_Texture0Resolution.x;
#endif
    vec3 world = a_Position
        + a_TexCoordVec4.w * right * (corner.x - 0.5)
        - a_TexCoordVec4.w * up * (corner.y - 0.5) * aspect;
    gl_Position = mul(vec4(world, 1.0), g_ModelViewProjectionMatrix);

#if SPRITESHEET
    // Row-major cells; the last frame blends with itself.
    float phase = frac(a_TexCoordVec4C1.w);
    float count = g_RenderVar1.z;
    float current = floor(phase * count);
    float next = min(count - 1.0, current + 1.0);
    vec2 inside = g_RenderVar1.xy * step(0.001, corner);
    v_TexCoord.xy = inside
        + vec2(frac(current * g_RenderVar1.x), floor(current * g_RenderVar1.x) * g_RenderVar1.y);
    v_TexCoord.zw = inside
        + vec2(frac(next * g_RenderVar1.x), floor(next * g_RenderVar1.x) * g_RenderVar1.y);
    v_TexCoordBlend = frac(phase * count);
#else
    v_TexCoord = corner;
#endif

    v_Color = a_Color;

#if REFRACT
    v_ScreenCoord = gl_Position;
#if NORMALMAP
    vec3 across = normalize(right);
    vec3 along = normalize(up);
    v_ScreenTangents = g_RefractAmount * vec4(
        dot(across, g_ViewRight), dot(along, g_ViewRight),
        dot(across, g_ViewUp), dot(along, g_ViewUp));
#endif
#endif
}
