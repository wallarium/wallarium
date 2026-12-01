// First-party sprite fixture: CPU-prepared positions, UVs, and per-particle RGBA.
attribute vec3 a_Position;
attribute vec2 a_TexCoord;
attribute vec4 a_Color;
uniform mat4 g_ModelViewProjectionMatrix;
varying vec2 v_TexCoord;
varying vec4 v_Color;
void main() {
    gl_Position = g_ModelViewProjectionMatrix * vec4(a_Position, 1.0);
    v_TexCoord = a_TexCoord;
    v_Color = a_Color;
}
