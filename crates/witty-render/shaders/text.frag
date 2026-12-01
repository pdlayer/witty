#version 450

layout(binding = 0) uniform sampler2D atlas_texture;

layout(push_constant) uniform PushConstants {
    uint srgb;
} pc;

layout(location = 0) in vec2 v_uv;
layout(location = 1) in vec4 v_color;

layout(location = 0) out vec4 out_color;

vec3 srgb_to_linear(vec3 c) {
    vec3 low = c / 12.92;
    vec3 high = pow((c + 0.055) / 1.055, vec3(2.4));
    return mix(low, high, step(vec3(0.04045), c));
}

void main() {
    vec4 texel = texture(atlas_texture, v_uv);
    vec4 color = vec4(v_color.rgb * texel.rgb, v_color.a * texel.a);
    if (pc.srgb != 0u) {
        // The swapchain image applies the linear -> sRGB conversion on write,
        // so feed it linear values.
        color.rgb = srgb_to_linear(color.rgb);
    }
    out_color = color;
}
