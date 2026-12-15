// Contract of a solid layer: the quad is transformed by the object matrix.
uniform mat4 g_ModelViewProjectionMatrix;

attribute vec3 a_Position;

void main() {
    gl_Position = mul(vec4(a_Position, 1.0), g_ModelViewProjectionMatrix);
}
