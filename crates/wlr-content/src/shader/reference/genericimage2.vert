// Contract of the native image path: the quad is transformed by the object
// matrix and the texture is addressed by the authored coordinates. The frame
// transform of a sprite sheet selects the frame the host cut out beforehand.
uniform mat4 g_ModelViewProjectionMatrix;
#if SPRITESHEET
uniform vec4 g_Texture0Rotation;
uniform vec2 g_Texture0Translation;
#endif

attribute vec3 a_Position;
attribute vec2 a_TexCoord;

varying vec2 v_TexCoord;

void main() {
    gl_Position = mul(vec4(a_Position, 1.0), g_ModelViewProjectionMatrix);
#if SPRITESHEET
    v_TexCoord = a_TexCoord.x * g_Texture0Rotation.xy + a_TexCoord.y * g_Texture0Rotation.zw
        + g_Texture0Translation;
#else
    v_TexCoord = a_TexCoord;
#endif
}
