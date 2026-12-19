// NV12 -> RGB from one slice of the Direct3D 11 video decoder's texture array (--decoder d3d11).
// The decoder writes coded-size surfaces; the crop window selects the displayed picture.
// Same footprint filter as psMain in present.hlsl. build.rs compiles it with:
//   fxc /O3 /T ps_5_0 /E psArray /Fo present_array_ps.cso present_array.hlsl

Texture2DArray<float> texY : register(t0);
Texture2DArray<float2> texUV : register(t1);
SamplerState smp : register(s0);

cbuffer Color : register(b0) {
    float4 rowR;
    float4 rowG;
    float4 rowB;
};

cbuffer Crop : register(b2) {
    float2 uvScale;   // display size / coded size
    float2 uvOffset;  // display origin / coded size
    float2 cropMin;   // uv of the display window's top left
    float2 cropMax;   // uv of its bottom right
};

struct VsOut {
    float4 pos : SV_Position;
    float2 uv : TEXCOORD0;
};

float4 psArray(VsOut i) : SV_Target {
    uint w, h, n;
    texY.GetDimensions(w, h, n);
    const float2 uv0 = i.uv * uvScale + uvOffset;
    const float2 span = float2(abs(ddx(uv0.x)), abs(ddy(uv0.y)));
    const uint2 k = clamp((uint2)ceil(span * float2(w, h) - 0.01), 1, 8);
    // Never let the bilinear taps reach the coded padding outside the display window.
    const float2 hy = 0.5 / float2(w, h);
    const float2 hc = 1.0 / float2(w, h);
    float y = 0;
    float2 c = 0;
    [loop] for (uint ty = 0; ty < k.y; ++ty) {
        [loop] for (uint tx = 0; tx < k.x; ++tx) {
            const float2 uv = uv0 + ((float2(tx, ty) + 0.5) / k - 0.5) * span;
            y += texY.SampleLevel(smp, float3(clamp(uv, cropMin + hy, cropMax - hy), 0), 0);
            c += texUV.SampleLevel(smp, float3(clamp(uv, cropMin + hc, cropMax - hc), 0), 0);
        }
    }
    const float s = 1.0 / (k.x * k.y);
    const float4 v = float4(y * s, c.x * s, c.y * s, 1);
    return float4(saturate(float3(dot(rowR, v), dot(rowG, v), dot(rowB, v))), 1);
}
