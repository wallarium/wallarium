// Contract of the native particle path (wlr-render, particles.wgsl): the
// sprite is tinted by the particle color and may multiply the displaced
// background behind it.
//
// TEX0FORMAT is the pixel format of the sprite: 8 is RG88 (luminance and
// alpha), 9 is R8 (alpha only). TEX1FORMAT is the pixel format of the normal
// map: 4, 6 and 7 are BC3, BC2 and BC1.
uniform sampler2D g_Texture0;
uniform float g_Overbright; // {"material":"ui_editor_properties_overbright","default":1.0}
#if REFRACT
#if NORMALMAP
uniform sampler2D g_Texture1;
#endif
uniform sampler2D g_Texture3; // {"default":"_rt_FullFrameBuffer"}
#endif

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

vec4 sprite(vec2 uv) {
    vec4 texel = texSample2D(g_Texture0, uv);
#if TEX0FORMAT == 8
    return texel.rrrg;
#elif TEX0FORMAT == 9
    return vec4(1.0, 1.0, 1.0, texel.r);
#else
    return texel;
#endif
}

void main() {
#if SPRITESHEETBLEND
    vec4 color = v_Color * mix(sprite(v_TexCoord.xy), sprite(v_TexCoord.zw), v_TexCoordBlend);
#else
    vec4 color = v_Color * sprite(v_TexCoord.xy);
#endif

#if REFRACT
    vec2 background = v_ScreenCoord.xy / v_ScreenCoord.w * 0.5 + 0.5;
#if NORMALMAP
    // X is stored in alpha, Y in green and the mask in red; RG88 has X in
    // green, Y in red and no mask.
    vec4 stored = texSample2D(g_Texture1, v_TexCoord.xy);
#if TEX1FORMAT == 8
    stored = stored.arbg;
#endif
#if TEX1FORMAT == 4 || TEX1FORMAT == 6 || TEX1FORMAT == 7
    vec2 normal = stored.ag * 2.0 - vec2(0.965, 1.0);
#else
    vec2 normal = stored.ag * 2.0 - 1.0;
#endif
    vec2 offset = v_ScreenTangents.xy * normal.x + v_ScreenTangents.zw * normal.y;
    background += vec2(offset.x, -offset.y) * (stored.r * v_Color.a);
#endif
    color.rgb *= texSample2D(g_Texture3, background).rgb;
#endif

    gl_FragColor = vec4(color.rgb * g_Overbright, color.a);
}
