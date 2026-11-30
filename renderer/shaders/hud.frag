#version 450
layout(location = 0) in vec2 v_texcoord;
layout(location = 0) out vec4 o_color;
layout(set = 0, binding = 0) uniform sampler2D tex;  // premultiplied RGBA
void main() { o_color = texture(tex, v_texcoord); }
