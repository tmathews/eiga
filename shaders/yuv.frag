// A material: a video picture's brightness and colour planes turned into
// the colour a screen shows. `tex` is the brightness (Y) plane, `tex2` the
// colour (U and V) plane at whatever size the file keeps it.
//
// Parameters, set by the player from what the file says of its colours:
//   params[0..2].xyz  rows of the matrix from Y, U, V to R, G, B
//   params[0].w       Y's scale and params[1].w its offset, to 0..1
//   params[2].w       U and V's scale and params[3].x their offset, to -0.5..0.5
//   params[3].y       transfer: 0 standard, 1 PQ, 2 HLG
//   params[3].z       1 when the primaries are BT.2020's
//   params[3].w       the picture's brightest, in nits
//   params[4].x       the nits standard white sits at
//
// Rebuild: glslc shaders/yuv.frag -o shaders/yuv.frag.spv
#version 450

layout(location = 0) in vec2 v_uv;
layout(location = 1) in vec4 v_color;
layout(location = 2) flat in uint v_mode;
layout(location = 3) in vec4 v_extra;
layout(location = 4) flat in vec4 v_mask;

layout(set = 0, binding = 0) uniform sampler2D tex;
layout(set = 1, binding = 0) uniform sampler2D tex2;

layout(push_constant) uniform PC {
    vec2 viewport;
    vec2 pad;
    vec4 params[7];
} pc;

layout(location = 0) out vec4 out_color;

const float PQ_M1 = 0.1593017578125;
const float PQ_M2 = 78.84375;
const float PQ_C1 = 0.8359375;
const float PQ_C2 = 18.8515625;
const float PQ_C3 = 18.6875;

// PQ's signal to light, as a share of 10000 nits.
vec3 pq_to_light(vec3 e) {
    vec3 p = pow(max(e, 0.0), vec3(1.0 / PQ_M2));
    return pow(max(p - PQ_C1, 0.0) / (PQ_C2 - PQ_C3 * p), vec3(1.0 / PQ_M1));
}

float light_to_pq(float y) {
    float p = pow(max(y, 0.0), PQ_M1);
    return pow((PQ_C1 + PQ_C2 * p) / (1.0 + PQ_C3 * p), PQ_M2);
}

// HLG's signal to the scene's light, 0 to 1.
vec3 hlg_to_light(vec3 e) {
    const float a = 0.17883277, b = 0.28466892, c = 0.55991073;
    vec3 low = e * e / 3.0;
    vec3 high = (exp((e - c) / a) + b) / 12.0;
    return mix(low, high, step(0.5, e));
}

// BT.2390's roll-off: light up to near the target passes as it is, and
// what is brighter bends down to meet the target at the picture's peak.
// Worked in PQ, which spaces brightness as the eye does.
float roll_off(float nits, float peak, float target) {
    if (peak <= target) {
        return nits;
    }
    float top = light_to_pq(peak / 10000.0);
    float e = light_to_pq(nits / 10000.0) / top;
    float most = light_to_pq(target / 10000.0) / top;
    float knee = 1.5 * most - 0.5;
    if (e > knee) {
        float t = (e - knee) / (1.0 - knee);
        float t2 = t * t, t3 = t2 * t;
        e = (2.0 * t3 - 3.0 * t2 + 1.0) * knee + (t3 - 2.0 * t2 + t) * (1.0 - knee) +
            (-2.0 * t3 + 3.0 * t2) * most;
    }
    return pq_to_light(vec3(e * top)).x * 10000.0;
}

// The sRGB curve the window's colours are stored in.
vec3 encode(vec3 c) {
    c = clamp(c, 0.0, 1.0);
    return mix(c * 12.92, 1.055 * pow(c, vec3(1.0 / 2.4)) - 0.055, step(0.0031308, c));
}

const mat3 BT2020_TO_709 = mat3(
    1.6605, -0.1246, -0.0182,
    -0.5876, 1.1329, -0.1006,
    -0.0728, -0.0083, 1.1187);

void main() {
    vec4 p0 = pc.params[0], p1 = pc.params[1], p2 = pc.params[2], p3 = pc.params[3];
    float y = texture(tex, v_uv).r * p0.w + p1.w;
    vec2 uv = texture(tex2, v_uv).rg * p2.w + p3.x;
    vec3 yuv = vec3(y, uv);
    vec3 rgb = vec3(dot(p0.xyz, yuv), dot(p1.xyz, yuv), dot(p2.xyz, yuv));

    int transfer = int(p3.y + 0.5);
    bool wide = p3.z > 0.5;
    if (transfer != 0 || wide) {
        float white = pc.params[4].x;
        vec3 nits;
        if (transfer == 1) {
            nits = pq_to_light(rgb) * 10000.0;
        } else if (transfer == 2) {
            // The display side of HLG, for a 1000-nit screen: its system
            // gamma of 1.2 lifts by the scene's brightness.
            vec3 scene = hlg_to_light(clamp(rgb, 0.0, 1.0));
            float lum = dot(scene, vec3(0.2627, 0.6780, 0.0593));
            nits = 1000.0 * pow(max(lum, 1e-6), 0.2) * scene;
        } else {
            nits = pow(max(rgb, 0.0), vec3(2.4)) * white;
        }
        if (wide) {
            nits = max(BT2020_TO_709 * nits, 0.0);
        }
        // Bent by the brightest of the three, so a colour keeps its hue
        // as it rolls off.
        float m = max(max(nits.r, nits.g), nits.b);
        if (m > 0.0) {
            nits *= roll_off(m, max(p3.w, white), white) / m;
        }
        rgb = encode(nits / white);
    }
    rgb = clamp(rgb, 0.0, 1.0);
    out_color = vec4(rgb * v_color.rgb * v_color.a, v_color.a);
}
