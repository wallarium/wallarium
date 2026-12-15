// Contract of a solid layer: the object color with the object opacity as alpha.
uniform float g_Alpha;
uniform vec3 g_Color;

void main() {
    gl_FragColor = vec4(g_Color, g_Alpha);
}
