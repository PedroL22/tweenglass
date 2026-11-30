#version 450
layout(push_constant) uniform Rect { vec2 origin; vec2 size; vec2 target; };
layout(location = 0) out vec2 v_texcoord;
void main() {
    vec2 uv = vec2(gl_VertexIndex & 1, (gl_VertexIndex >> 1) & 1);  // triangle strip: 4 vertices
    v_texcoord = uv;
    vec2 px = origin + uv * size;
    gl_Position = vec4(px / target * 2.0 - 1.0, 0.0, 1.0);
}
