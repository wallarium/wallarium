// Contract of the native image path: the straight texture color is tinted by
// the object. Materials that set VERSION receive the tint as one color, older
// ones as a brightness and an opacity.
uniform sampler2D g_Texture0;
#ifdef VERSION
uniform vec4 g_Color4;
#else
uniform float g_Brightness; // {"material":"Brightness","default":1}
uniform float g_UserAlpha; // {"material":"Alpha","default":1}
#endif

varying vec2 v_TexCoord;

void main() {
    vec4 texel = texSample2D(g_Texture0, v_TexCoord);
#ifdef VERSION
    gl_FragColor = texel * g_Color4;
#else
    gl_FragColor = vec4(texel.rgb * g_Brightness, texel.a * g_UserAlpha);
#endif
}
