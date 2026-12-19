// Fullscreen triangle + NV12 -> RGB. Compiled with fxc by build.rs and embedded.

Texture2D<float> texY : register(t0);
Texture2D<float2> texUV : register(t1);
SamplerState smp : register(s0);

cbuffer Color : register(b0) {
    float4 rowR;  // rgb = dot(row, float4(y, u, v, 1)); range and matrix folded in
    float4 rowG;
    float4 rowB;
    float4 filter;  // x: sharpen strength 0..1, y: 1 = average in linear light
};

cbuffer Probe : register(b1) {
    uint probeValue;  // milliseconds, shown as 6 digits
    uint3 probePad;
};

struct VsOut {
    float4 pos : SV_Position;
    float2 uv : TEXCOORD0;
};

VsOut vsMain(uint id : SV_VertexID) {
    VsOut o;
    o.uv = float2((id << 1) & 2, id & 2);
    o.pos = float4(o.uv * float2(2, -2) + float2(-1, 1), 0, 1);
    return o;
}

float3 toLinear(float3 c) { return c <= 0.04045 ? c / 12.92 : pow((c + 0.055) / 1.055, 2.4); }
float3 toGamma(float3 c) { return c <= 0.0031308 ? c * 12.92 : 1.055 * pow(max(c, 0), 1.0 / 2.4) - 0.055; }

float3 rgbAt(float2 uv) {
    const float4 v = float4(texY.SampleLevel(smp, uv, 0), texUV.SampleLevel(smp, uv, 0), 1);
    const float3 rgb = saturate(float3(dot(rowR, v), dot(rowG, v), dot(rowB, v)));
    return filter.y > 0.5 ? toLinear(rgb) : rgb;
}

// Shown smaller than the stream, one bilinear tap per pixel aliases (1-pixel iOS hairlines
// change weight); average the whole source footprint instead. n = 1 at 1:1 or enlarging.
float3 footprint(float2 uv, float2 span, uint2 n) {
    float3 acc = 0;
    [loop] for (uint ty = 0; ty < n.y; ++ty) {
        [loop] for (uint tx = 0; tx < n.x; ++tx) {
            acc += rgbAt(uv + ((float2(tx, ty) + 0.5) / n - 0.5) * span);
        }
    }
    return acc / (n.x * n.y);
}

// Footprint average, then contrast-adaptive sharpening (after AMD FidelityFX CAS) against the
// four neighbouring output pixels: strong edges are left alone, soft detail gets crisper.
float4 psMain(VsOut i) : SV_Target {
    uint w, h;
    texY.GetDimensions(w, h);
    const float2 span = float2(abs(ddx(i.uv.x)), abs(ddy(i.uv.y)));  // uv per pixel
    const uint2 n = clamp((uint2)ceil(span * float2(w, h) - 0.01), 1, 8);
    float3 c = footprint(i.uv, span, n);
    [branch] if (filter.x > 0) {
        const float3 a = footprint(i.uv - float2(0, span.y), span, n);
        const float3 b = footprint(i.uv - float2(span.x, 0), span, n);
        const float3 d = footprint(i.uv + float2(span.x, 0), span, n);
        const float3 e = footprint(i.uv + float2(0, span.y), span, n);
        const float3 mn = min(c, min(min(a, b), min(d, e)));
        const float3 mx = max(c, max(max(a, b), max(d, e)));
        const float3 amp = sqrt(saturate(min(mn, 1 - mx) / max(mx, 1e-5)));
        const float3 wt = amp * (-1.0 / lerp(8.0, 5.0, saturate(filter.x)));
        c = saturate((c + wt * (a + b + d + e)) / (1 + 4 * wt));
    }
    return float4(filter.y > 0.5 ? toGamma(c) : c, 1);
}

// Seven-segment digits. Segment bits: a=1 b=2 c=4 d=8 e=16 f=32 g=64.
static const uint kSeg[10] = {63, 6, 91, 79, 102, 109, 125, 7, 127, 111};

bool segOn(uint mask, float2 p) {
    // p in [0,1]x[0,1] inside one digit cell (y down). Thickness 0.12.
    const float t = 0.12;
    const bool hx = p.x > 0.15 && p.x < 0.85;
    const bool vtop = p.y > 0.08 && p.y < 0.5;
    const bool vbot = p.y > 0.5 && p.y < 0.92;
    bool on = false;
    on = on || ((mask & 1) && hx && abs(p.y - 0.05) < t / 2);
    on = on || ((mask & 2) && vtop && abs(p.x - 0.85) < t / 2);
    on = on || ((mask & 4) && vbot && abs(p.x - 0.85) < t / 2);
    on = on || ((mask & 8) && hx && abs(p.y - 0.95) < t / 2);
    on = on || ((mask & 16) && vbot && abs(p.x - 0.15) < t / 2);
    on = on || ((mask & 32) && vtop && abs(p.x - 0.15) < t / 2);
    on = on || ((mask & 64) && hx && abs(p.y - 0.5) < t / 2);
    return on;
}

float4 psProbe(VsOut i) : SV_Target {
    const uint digits = 6;
    const float fx = i.uv.x * digits;
    const uint d = min((uint)fx, digits - 1);
    uint v = probeValue;
    for (uint k = 0; k < digits - 1 - d; ++k) v /= 10;
    const float2 p = float2(frac(fx) * 1.25 - 0.125, i.uv.y);
    return segOn(kSeg[v % 10], p) ? float4(1, 1, 1, 1) : float4(0, 0, 0, 1);
}
