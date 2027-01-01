// ab5455fc6abb804f, compute -- 16x16 tiled deferred sun shadow (CSM PCSS + volumetric cloud +
// 3x3 micro-shadow + 12-step contact-shadow raymarch) for Wave32 GPUs.
//
// Key improvements over pack shader (14,529-line Wave64-emulated DXIL, 63 BAR.SYNC barriers):
// 1. Native [WaveSize(32)] with 8x4 Morton wave tiling inside each 16x16 tile; removes all 62
//    Wave64-emulation LDS barriers and uses 1 race-free groupshared fallback flag barrier at end.
// 2. Single hoisted ResourceDescriptorHeap handle for cb133[33].z (replaces 46 redundant calls).
// 3. Deduplicates mutually exclusive Layer 0 (opaque) and Layer 1 (SSS/foliage/hair/coat) into
//    one unified evalShadowLayer() pass (halves work on mixed tiles and cuts code size ~6x).
// 4. Replaces unrolled 23-tap Mode A/B contact-shadow blocks with a single 12-step [loop].

cbuffer CB0   : register(b0,   space0) { uint4 cb0[3]; };
cbuffer CB128 : register(b128, space1) { uint4 cb128[4096]; };
cbuffer CB129 : register(b129, space1) { uint4 cb129[4096]; };
cbuffer CB130 : register(b130, space1) { uint4 cb130[4096]; };
cbuffer CB131 : register(b131, space1) { uint4 cb131[4096]; };
cbuffer CB132 : register(b132, space1) { uint4 cb132[4096]; };
cbuffer CB133 : register(b133, space1) { uint4 cb133[4096]; };
cbuffer CB134 : register(b134, space1) { uint4 cb134[4096]; };
cbuffer CB135 : register(b135, space1) { uint4 cb135[4096]; };

SamplerState           s0 : register(s0, space0);
SamplerState           s1 : register(s1, space0);
SamplerState           s2 : register(s2, space0);
SamplerComparisonState s3 : register(s3, space0);
SamplerState           s4 : register(s4, space0);

ByteAddressBuffer t128 : register(t128, space1);
ByteAddressBuffer t129 : register(t129, space1);
ByteAddressBuffer t130 : register(t130, space1);
ByteAddressBuffer t131 : register(t131, space1);

ByteAddressBuffer       t0  : register(t0,  space2);
ByteAddressBuffer       t1  : register(t1,  space2);
ByteAddressBuffer       t2  : register(t2,  space2);
ByteAddressBuffer       t3  : register(t3,  space2);
ByteAddressBuffer       t4  : register(t4,  space2);
Texture2D<float4>       t5  : register(t5,  space2);
Texture2D<float4>       t6  : register(t6,  space2);
Texture2D<float4>       t7  : register(t7,  space2);
Texture2D<uint4>        t8  : register(t8,  space2);
Texture2D<float4>       t9  : register(t9,  space2);
Texture2D<float4>       t10 : register(t10, space2);
Texture2D<float4>       t11 : register(t11, space2);
Texture2D<float4>       t12 : register(t12, space2);
Texture2D<float4>       t13 : register(t13, space2);
Texture2D<float4>       t14 : register(t14, space2);
Texture2D<float4>       t15 : register(t15, space2);
Texture2D<float4>       t16 : register(t16, space2);
Texture2DArray<float4>  t17 : register(t17, space2);
Texture2D<float4>       t18 : register(t18, space2);
Texture2D<float4>       t19 : register(t19, space2);
Buffer<float4>          t20 : register(t20, space2);
Texture2D<float4>       t21 : register(t21, space2);
Texture2D<uint4>        t22 : register(t22, space2);
Texture2D<float4>       t23 : register(t23, space2);
Texture2D<float4>       t24 : register(t24, space2);
Texture2D<float4>       t25 : register(t25, space2);
Texture2D<float4>       t26 : register(t26, space2);
Texture2D<float4>       t27 : register(t27, space2);
Texture2D<float4>       t28 : register(t28, space2);

RWBuffer<float4>    u0 : register(u0, space2);
RWTexture2D<float4> u1 : register(u1, space2);
RWTexture2D<float4> u2 : register(u2, space2);

groupshared uint s_needFallback[8];

static const uint kMatFlags[32] = {
    0x00000u, 0x00001u, 0x00004u, 0x00002u, 0x00040u, 0x00010u, 0x00080u, 0x00008u,
    0x01000u, 0x00200u, 0x04000u, 0x08000u, 0x18000u, 0x00005u, 0x08001u, 0x18001u,
    0x00003u, 0x01001u, 0x0000Cu, 0x0002Cu, 0x0000Au, 0x00422u, 0x00622u, 0x00240u,
    0x08040u, 0x08200u, 0x21000u, 0x21010u, 0x40000u, 0x02020u, 0x00000u, 0x00000u
};

static const float kPcssR[12] = {
    asfloat(0x3D3504F3u), asfloat(0x3DC2BEEDu), asfloat(0x3E214C66u), asfloat(0x3E6B26A9u),
    asfloat(0x3E9EDEBEu), asfloat(0x3ECC1CA0u), asfloat(0x3EFCFB72u), asfloat(0x3F189D5Fu),
    asfloat(0x3F3452F1u), asfloat(0x3F518867u), asfloat(0x3F702AF7u), asfloat(0x3F88152Fu)
};

static const float2 kPcssDir[12] = {
    float2(asfloat(0x3E8483EFu), asfloat(0x3F7746EAu)),
    float2(asfloat(0xBF3504F1u), asfloat(0xBF3504F5u)),
    float2(asfloat(0x3F7746EAu), asfloat(0x3E8483F2u)),
    float2(asfloat(0xBF7746E8u), asfloat(0x3E8483FBu)),
    float2(asfloat(0x3F3504F4u), asfloat(0xBF3504F3u)),
    float2(asfloat(0xBE8483FDu), asfloat(0x3F7746E8u)),
    float2(asfloat(0xBE8483B2u), asfloat(0xBF7746F2u)),
    float2(asfloat(0x3F3504EFu), asfloat(0x3F3504F8u)),
    float2(asfloat(0xBF7746E7u), asfloat(0xBE848408u)),
    float2(asfloat(0x3F7746F8u), asfloat(0xBE848388u)),
    float2(asfloat(0xBF350507u), asfloat(0x3F3504E0u)),
    float2(asfloat(0x3E8483F4u), asfloat(0xBF7746E9u))
};

static const float kPcssBW[12] = {
    asfloat(0x3F74AFB1u), asfloat(0x3F67A822u), asfloat(0x3F57ACE6u), asfloat(0x3F453656u),
    asfloat(0x3F3090A1u), asfloat(0x3F19F1B0u), asfloat(0x3F018247u), asfloat(0x3ECEC542u),
    asfloat(0x3E975A1Eu), asfloat(0x3E39DE64u), asfloat(0x3D7D5090u), asfloat(0xBD8152F0u)
};

static const float kPcssT[13] = {
    0.0009765625f,
    asfloat(0x3AFFFFFFu), asfloat(0x3C1425EEu), asfloat(0x3CCB425Eu), asfloat(0x3D580000u),
    asfloat(0x3DC52F69u), asfloat(0x3E22BDA2u), asfloat(0x3E79FFFFu), asfloat(0x3EB5F683u),
    asfloat(0x3EFE097Cu), asfloat(0x3F2B8001u), asfloat(0x3F615096u), asfloat(0x3F90AD07u)
};

static const float kTransR[6] = {
    0.125f, asfloat(0x3E89B4C0u), asfloat(0x3EE41C45u),
    asfloat(0x3F2646E1u), asfloat(0x3F60AD1Eu), asfloat(0x3F905430u)
};

static const float2 kTransDir[6] = {
    float2(asfloat(0xBF000001u), asfloat(0xBF5DB3D7u)),
    float2(-1.0f,                asfloat(0xB4B5563Du)),
    float2(-0.5f,                asfloat(0x3F5DB3D5u)),
    float2( 0.5f,                asfloat(0x3F5DB3D1u)),
    float2( 1.0f,                asfloat(0x33800ADDu)),
    float2( 0.5f,                asfloat(0xBF5DB3D0u))
};

static const float kTransS[7] = {
    0.0009765625f, 0.015625f, asfloat(0x3D9425EAu), asfloat(0x3E4B425Eu),
    asfloat(0x3ED7FFFFu), asfloat(0x3F452F6Au), asfloat(0x3FA2BDA3u)
};

static const float kMicroAngle[9] = { 0.9f, 0.2f, 0.5f, 0.3f, 0.6f, 0.7f, 0.4f, 0.8f, 0.1f };

float3 decodeOct24(float3 rgb, bool clampLen) {
    uint r = (uint)(255.0f * rgb.x);
    uint g = (uint)(255.0f * rgb.y);
    uint b = (uint)(255.0f * rgb.z);
    uint oct24 = (b << 16) | (g << 8) | r;
    float ox = mad(asfloat(0x3A000801u), (float)(oct24 & 4095u), -1.0f);
    float oy = mad(asfloat(0x3A000801u), (float)((oct24 >> 12) & 4095u), -1.0f);
    float nz = (1.0f - abs(ox)) - abs(oy);
    float fold = saturate(-nz);
    float nx = ox + (ox >= 0.0f ? -fold : fold);
    float ny = oy + (oy >= 0.0f ? -fold : fold);
    float l2 = mad(nz, nz, mad(nx, nx, ny * ny));
    float invL = rsqrt(clampLen ? max(l2, asfloat(0x00800000u)) : l2);
    return float3(nx, ny, nz) * invL;
}

float safeMul(float a, float b) {
    return (a == 0.0f) ? 0.0f : (a * b);
}

float evalVolumetricCloud(float3 worldPos, float baseVal, bool active) {
    float3 refPos = asfloat(cb130[12].xyz);
    uint cloudFlags = cb131[115].w;
    float4 c116 = asfloat(cb131[116]);
    float relZ = worldPos.z - refPos.z;
    bool runCloud = active && ((cloudFlags & 3u) != 0u) && (relZ < c116.w);
    if (!WaveActiveAnyTrue(runCloud)) return baseVal;
    if (!runCloud) return baseVal;

    float3 c115 = asfloat(cb131[115].xyz);
    float3 d0 = c115;
    float3 d1 = c116.xyz;

    if ((cloudFlags & 8u) != 0u) {
        float4 p0 = asfloat(cb134[0]);
        float4 p1 = asfloat(cb134[1]);
        float dx = worldPos.x - refPos.x;
        float dy = worldPos.y - refPos.y;
        float fx = saturate(safeMul(abs(mad(-0.5f, p1.z, dx) - p1.x), 1.0f / (0.5f * p1.z)));
        float fy = saturate(safeMul(abs(mad(-0.5f, p1.w, dy) - p1.y), 1.0f / (0.5f * p1.w)));
        float t = saturate(asfloat(0x40A00001u) * (max(fx, fy) + asfloat(0xBF4CCCCDu)));
        float w = t * t * mad(-2.0f, t, 3.0f);

        float2 uvA = float2(safeMul(dx - p1.x, 1.0f / p1.z), mad(-(dy - p1.y), 1.0f / p1.w, 1.0f));
        float2 uvB = float2(safeMul(dx - p0.x, 1.0f / p0.z), mad(-(dy - p0.y), 1.0f / p0.w, 1.0f));

        float4 s14 = t14.SampleLevel(s1, uvA, 0.0f);
        float4 s12 = t12.SampleLevel(s1, uvB, 0.0f);
        float4 m0 = lerp(s14, s12, w);

        float4 s18 = t18.SampleLevel(s1, uvA, 0.0f);
        float4 s11 = t11.SampleLevel(s1, uvB, 0.0f);
        float4 m1 = lerp(s18, s11, w);

        d0 = (m0.w == 0.0f) ? float3(0.0f, 0.0f, 0.0f) : (m0.xyz * m0.w);
        d1 = m1.xyz * m1.w;
    }

    if ((cloudFlags & 40u) == 40u) {
        d0 *= c115;
        d1 *= c116.xyz;
    }
    if ((cloudFlags & 16u) != 0u) {
        float4 c112 = asfloat(cb131[112]);
        float3 c113 = asfloat(cb131[113].xyz);
        d0 = lerp(d0, c112.xyz, c112.w);
        d1 = lerp(d1, c113, c112.w);
    }

    float denom = max(asfloat(0x38D1B717u), -asfloat(cb129[2].z));
    float3 m = max(d0, d1);
    float optical = (m.x + m.y + m.z) * max(0.0f, (c116.w - relZ) / denom);
    float cloudT = 1.0f - exp2(asfloat(0xBFB8AA3Bu) * optical * asfloat(cb129[4].w));
    return max(baseVal, cloudT);
}

struct ShadowRes {
    float  scalar;
    float3 rgb;
    bool   fallback;
};

ShadowRes evalShadowLayer(
    bool active,
    uint2 pCoord,
    float2 uvStart,
    float4 scr,
    uint cb0_2x,
    uint tileFlags,
    uint gbufY,
    uint layerFlags,
    uint gb7Packed,
    uint matId,
    float linearZ,
    float coatWeight,
    float surfRough,
    float rawBias405,
    float t1_308,
    float3 viewRay,
    float3 worldDir,
    float3 P_camRel,
    float3 N,
    float3 N_geo,
    float3 L_fwd,
    Texture2D<float4> h_contact)
{
    ShadowRes res;
    res.scalar = 0.0f;
    res.rgb = float3(0.0f, 0.0f, 0.0f);
    res.fallback = false;
    if (!WaveActiveAnyTrue(active)) return res;

    const uint off0 = (cb0_2x & 3u) << 2;
    const uint off1 = cb0_2x & 12u;
    const uint off3 = (cb0_2x >> 4) & 12u;

    // Layer depth override (t13) when bit 6 of layerFlags is set and surfRough == 0
    float t13Depth = active ? t13.Load(int3(pCoord, 0)).x : 0.0f;
    float2 t0_8 = asfloat(t128.Load2(8u + off0));
    float4 cb128_3 = asfloat(cb128[3]);
    uint cb128_17z = cb128[17].z;
    float zBase = t0_8.y + 1.0f;
    float linZ13 = (t0_8.x == 0.0f) ? 0.0f : (t0_8.x / (zBase - t13Depth));
    bool useT13 = (((layerFlags >> 6) & 1u) != 0u) && (surfRough == 0.0f);
    float viewDist = useT13 ? linZ13 : linearZ;
    float3 worldPos = viewDist * viewRay + cb128_3.xyz;

    // Optional planar/cloud-map shadow pre-pass (t15, tileFlags bit 3; tileFlags is tile-uniform)
    float cloudShadow = 1.0f;
    if ((tileFlags & 8u) != 0u) {
        float2 t131_580 = asfloat(t131.Load2(580u + off3));
        float4 r33 = asfloat(cb129[33]);
        float4 r34 = asfloat(cb129[34]);
        float4 r35 = asfloat(cb129[35]);
        float3 p3 = float3(
            dot(r33.xyz, worldPos) + r33.w,
            dot(r34.xyz, worldPos) + r34.w,
            dot(r35.xyz, worldPos) + r35.w);
        float2 cNdc = p3.xy * 2.0f - 1.0f;
        bool inRect = active && (abs(cNdc.x) <= 1.0f) && (abs(cNdc.y) <= 1.0f);
        float3 s15 = float3(1.0f, 0.0f, 0.0f);
        if (WaveActiveAnyTrue(inRect)) {
            if (inRect) s15 = t15.SampleLevel(s1, p3.xy, 1.0f).xyz;
        }
        if (active) {
            float edge = inRect ? saturate(10.0f * (max(abs(cNdc.x), abs(cNdc.y)) + asfloat(0xBF666666u))) : 1.0f;
            float opt = min(s15.z, max(0.0f, mad(s15.y, p3.z, -s15.x)));
            float att = saturate(exp2(asfloat(0xBFB8AA3Bu) * opt) + t131_580.y);
            cloudShadow = mad(t131_580.x - att, edge, att);
        }
    }

    // Blue-noise dither & per-pixel rotation
    uint frameIdx = t129.Load(1520u + off1);
    float bn = active ? t17.Load(int4(pCoord.x & 63u, pCoord.y & 63u, 0, 0)).x : 0.0f;
    float dither01 = frac(mad(asfloat(0x3F1E377Au), (float)(frameIdx & 63u), bn));
    if (dither01 >= 1.0f) dither01 = asfloat(0x3F7FFFFFu);
    float turns = dither01 - trunc(dither01);
    float ang = (turns - round(turns)) * asfloat(0x40C90FDBu);
    float sinA, cosA;
    sincos(ang, sinA, cosA);

    // Optional material/instance shadow flags (t3 -> t0)
    bool hasInstMat = active && (coatWeight > 0.0f) && ((gbufY & 7u) == 0u);
    bool instFlag0 = false;
    bool instFlag1 = false;
    if (WaveActiveAnyTrue(hasInstMat)) {
        if (hasInstMat) {
            uint offT3 = (cb0_2x >> 22) & 12u;
            uint w3 = t3.Load(min(gb7Packed * 48u + 12u, 2147483584u - offT3) + offT3);
            uint offT0 = (cb0_2x >> 28) & 12u;
            uint w0 = t0.Load(min(((w3 >> 16) << 5) + 24u, 2147483584u - offT0) + offT0);
            instFlag0 = (((w0 >> 20) & 1u) != 0u);
            instFlag1 = ((w0 & 0x300000u) == 0x200000u);
        }
    }

    bool mainEnable = (cb129[3].w != 0u);
    float pcssScalar = 0.0f;
    float3 pcssRGB = float3(1.0f, 1.0f, 1.0f);
    float pcssSmooth = 0.0f;
    bool fallbackMiss = false;

    if (mainEnable) {
        float3 posLight = viewDist * worldDir;
        float NdotRay = -dot(N, viewRay);
        float halfMax = 0.5f * t1_308;
        float slopeClamped = abs(clamp(NdotRay * rawBias405, -halfMax, halfMax));
        float biasScale = 1.5f * slopeClamped + ((matId != 6u) ? (0.5f * min(abs(rawBias405), halfMax)) : 0.0f);

        float3 c6 = asfloat(cb129[6].xyz);
        float4 c21 = asfloat(cb129[21]);
        float ditherThresh = mad(-asfloat(cb129[2].w), dither01, 0.5f);
        bool zBoundsCheck = (cb129[28].y != 0u);

        float3 pc0 = posLight * asfloat(cb129[9].xyz)  + asfloat(cb129[13].xyz);
        float3 pc1 = posLight * asfloat(cb129[10].xyz) + asfloat(cb129[14].xyz);
        float3 pc2 = posLight * asfloat(cb129[11].xyz) + asfloat(cb129[15].xyz);
        float3 pc3 = posLight * asfloat(cb129[12].xyz) + asfloat(cb129[16].xyz);

        float b0 = max(abs(pc0.x), abs(pc0.y));
        float b1 = max(abs(pc1.x), abs(pc1.y));
        float b2 = max(abs(pc2.x), abs(pc2.y));
        float b3 = max(abs(pc3.x), abs(pc3.y));
        if (zBoundsCheck) {
            b0 = max(b0, max(0.0f, abs(pc0.z - 0.5f) - 0.4f) * asfloat(0x40A00001u));
            b1 = max(b1, max(0.0f, abs(pc1.z - 0.5f) - 0.4f) * asfloat(0x40A00001u));
            b2 = max(b2, max(0.0f, abs(pc2.z - 0.5f) - 0.4f) * asfloat(0x40A00001u));
            b3 = max(b3, max(0.0f, abs(pc3.z - 0.5f) - 0.4f) * asfloat(0x40A00001u));
        }

        bool inC0 = (b0 < mad(c6.x, -c21.z, ditherThresh));
        bool inC1 = (b1 < mad(c6.y, -c21.z, ditherThresh));
        bool inC2 = (b2 < mad(c6.z, -c21.z, ditherThresh));

        if (inC0 && active && (asfloat(t129.Load(1324u + off1)) != 1.0f)) {
            uint bitIdx = (uint)scr.x * pCoord.y + pCoord.x;
            uint offT2 = (cb0_2x >> 24) & 12u;
            uint word = t2.Load(min((bitIdx >> 5) << 2, 2147483584u - offT2) + offT2);
            if (((word >> (bitIdx & 31u)) & 1u) == 0u) inC0 = false;
        }

        uint cMask = 8u | (inC0 ? 1u : 0u) | (inC1 ? 2u : 0u) | (inC2 ? 4u : 0u);
        uint cascadeIdx = firstbitlow(cMask);

        float3 p = (cascadeIdx == 0u) ? pc0 : ((cascadeIdx == 1u) ? pc1 : ((cascadeIdx == 2u) ? pc2 : pc3));
        float3 cScale = asfloat(cb129[9u + cascadeIdx].xyz);
        float4 c17 = asfloat(cb129[17]);
        float4 c18 = asfloat(cb129[18]);
        float4 c19 = asfloat(cb129[19]);
        float c17i = c17[cascadeIdx];
        float c18i = c18[cascadeIdx];
        float c19i = c19[cascadeIdx];

        float2 atlasUV = float2(p.x + 0.5f, (p.y + (float)cascadeIdx + 0.5f) * 0.25f);
        float2 texelXY = float2(c21.z, 0.25f * c21.w);

        float distAtten = 1.0f + 2.0f * (float)cascadeIdx * saturate(asfloat(0xBD4CCCCDu) * (viewDist - 35.0f));
        float worldBias = (biasScale == 0.0f) ? 0.0f : (biasScale / distAtten);
        float z_base = p.z - worldBias * cScale.z;

        float NdotL = dot(N, L_fwd);
        float nTerm = saturate(NdotL + 1.0f);
        nTerm = (nTerm == 0.0f) ? 0.0f : (nTerm / c21.x);
        float slopeRecv = min(mad(nTerm, c18i, c17i), c19i);

        float recvDither = dither01;
        float constRecv = c17i;
        if (active && (cascadeIdx == 0u) && (NdotL > 0.0f) && instFlag1) {
            float f = mad(7.0f, 1.0f - abs(NdotL), 2.0f);
            recvDither = f + dither01;
            constRecv = f * c17.x;
        }
        float z_cmp = (z_base - constRecv) - slopeRecv * recvDither;

        // Translucent shadow check (t7)
        float3 t7_center = active ? t7.SampleLevel(s1, atlasUV, 0.0f).rgb : float3(1.0f, 1.0f, 1.0f);
        bool hasTranslucent = active && !(t7_center.x == 1.0f && t7_center.y == 1.0f && t7_center.z == 1.0f);
        bool wavePathB = WaveActiveAnyTrue(hasTranslucent);

        // Volumetric cloud penumbra factor
        float baseCloud = saturate(asfloat(0x3FAAAAABu) * (1.0f - cloudShadow));
        float volCloud = evalVolumetricCloud(worldPos, baseCloud, active);

        float4 c6all = asfloat(cb129[6]);
        float3 c5 = asfloat(cb129[5].xyz);
        float4 c7 = asfloat(cb129[7]);
        float penumbraInit = c6all[cascadeIdx];
        float penumbraScale = c7[cascadeIdx] * mad(c5.y, saturate(volCloud), c5.x);

        float t19_val = ((gbufY & 8u) == 0u && active) ? t19.Load(int3(pCoord, 0)).x : 1.0f;
        float penumbraBase = (t19_val > 0.0f) ? (penumbraInit * mad(c5.z - 1.0f, t19_val, 1.0f)) : penumbraInit;
        float t19_active = (t19_val > 0.0f) ? t19_val : 0.0f;

        // Coarse 3-tap SampleCmpLevelZero
        float2 coarseScale = float2(c21.z, c21.w);
        float2 uv0 = atlasUV + coarseScale * float2(-cosA,        0.25f * sinA);
        float2 uv1 = atlasUV + coarseScale * float2( 2.0f * sinA, 0.5f  * cosA);
        float2 uv2 = atlasUV + coarseScale * float2( 0.5f * sinA, -0.125f * cosA);
        float coarseSum = 0.0f;
        if (active) {
            coarseSum = t5.SampleCmpLevelZero(s3, uv0, z_cmp)
                      + t5.SampleCmpLevelZero(s3, uv1, z_cmp)
                      + t5.SampleCmpLevelZero(s3, uv2, z_cmp);
        }
        float coarseAvg = coarseSum * asfloat(0x3EAAAAABu);

        float2 pScale = penumbraBase * texelXY;
        float zStepBase = penumbraBase * (1.0f + t19_active) * c17i;

        if (!wavePathB) {
            // Path A: opaque t5 only
            bool skipFine = (penumbraBase < 2.0f) || (cascadeIdx == 3u);
            if ((cb128[18].y != 0u) && !skipFine && active) {
                float2 s16 = t16.SampleLevel(s2, atlasUV, 0.0f).xy;
                bool condA = !(((z_cmp - s16.x) * penumbraScale) > 2.0f);
                bool condB = z_cmp > mad(0.5f, cScale.z, s16.y);
                skipFine = condA ? true : condB;
            }
            fallbackMiss = active && !skipFine;
            bool doFine = active && !skipFine && ((coarseAvg >= asfloat(0x38D1B717u)) || (NdotL <= 0.0f));
            if (WaveActiveAnyTrue(doFine)) {
                if (doFine) {
                    float bW = 0.0f, bZ = 0.0f;
                    uint blockedMask = 0u;
                    [unroll] for (uint i = 0; i < 12u; ++i) {
                        float2 rotDir = float2(kPcssDir[i].x * cosA - kPcssDir[i].y * sinA,
                                               kPcssDir[i].x * sinA + kPcssDir[i].y * cosA);
                        float2 tapUV = atlasUV + (kPcssR[i] * pScale) * rotDir;
                        float tapZ = z_cmp - kPcssR[i] * zStepBase;
                        float d = t5.SampleLevel(s2, tapUV, 0.0f).x;
                        if (tapZ > d) {
                            blockedMask |= (1u << i);
                            bW += kPcssBW[i];
                            bZ += kPcssBW[i] * d;
                        }
                    }
                    float penDist = (bW != 0.0f) ? ((z_cmp - bZ / max(1e-5f, bW)) * penumbraScale) : 0.0f;
                    float penNorm = saturate(penDist / penumbraBase);
                    float R = max(0.03125f, penNorm);
                    float R2 = R * R;
                    float pcfSum = (NdotL > 0.0f) ? kPcssT[0] : (coarseSum * asfloat(0x39AAAAABu));
                    [unroll] for (uint i = 0; i < 12u; ++i) {
                        float wi = saturate(min(kPcssT[i + 1u], R2) - kPcssT[i]);
                        if ((blockedMask & (1u << i)) == 0u) pcfSum += wi;
                    }
                    float pcf = pcfSum / R2;
                    if (NdotL > 0.0f) pcf *= coarseAvg;
                    float pcf2 = pcf * pcf;
                    float ss = pcf2 * mad(-2.0f, pcf, 3.0f);
                    pcssScalar = mad(saturate(3.0f * R) * t19_active, ss - pcf2, pcf2);
                } else {
                    pcssScalar = skipFine ? coarseAvg : 0.0f;
                }
            } else {
                pcssScalar = skipFine ? coarseAvg : 0.0f;
            }
            pcssRGB = float3(1.0f, 1.0f, 1.0f);
        } else {
            // Path B: opaque t5 + translucent depth t6 + transmittance t7
            fallbackMiss = active;
            bool doFine = active && ((coarseAvg >= asfloat(0x38D1B717u)) || (NdotL <= 0.0f));
            if (WaveActiveAnyTrue(doFine)) {
                if (doFine) {
                    float bW = 0.0f, bZ = 0.0f;
                    float bW6 = 0.0f, bZ6 = 0.0f;
                    uint blockedMask = 0u;
                    uint blocked6Mask = 0u;
                    [unroll] for (uint i = 0; i < 12u; ++i) {
                        float2 rotDir = float2(kPcssDir[i].x * cosA - kPcssDir[i].y * sinA,
                                               kPcssDir[i].x * sinA + kPcssDir[i].y * cosA);
                        float2 tapUV = atlasUV + (kPcssR[i] * pScale) * rotDir;
                        float tapZ = z_cmp - kPcssR[i] * zStepBase;
                        float d5 = t5.SampleLevel(s2, tapUV, 0.0f).x;
                        float d6 = t6.SampleLevel(s2, tapUV, 0.0f).x;
                        if (tapZ > d5) {
                            blockedMask |= (1u << i);
                            bW += kPcssBW[i];
                            bZ += kPcssBW[i] * d5;
                        }
                        if (tapZ > d6) {
                            blocked6Mask |= (1u << i);
                            bW6 += kPcssBW[i];
                            bZ6 += kPcssBW[i] * d6;
                        }
                    }
                    float d6Center = t6.SampleLevel(s2, atlasUV, 0.0f).x;

                    float penDist = (bW != 0.0f) ? ((z_cmp - bZ / max(1e-5f, bW)) * penumbraScale) : 0.0f;
                    float R = max(0.03125f, saturate(penDist / penumbraBase));
                    float R2 = R * R;
                    float pcfSum = (NdotL > 0.0f) ? kPcssT[0] : (coarseSum * asfloat(0x39AAAAABu));
                    [unroll] for (uint i = 0; i < 12u; ++i) {
                        float wi = saturate(min(kPcssT[i + 1u], R2) - kPcssT[i]);
                        if ((blockedMask & (1u << i)) == 0u) pcfSum += wi;
                    }
                    float pcf = pcfSum / R2;
                    if (NdotL > 0.0f) pcf *= coarseAvg;
                    float pcf2 = pcf * pcf;
                    float ss = pcf2 * mad(-2.0f, pcf, 3.0f);
                    pcssScalar = mad(saturate(3.0f * R) * t19_active, ss - pcf2, pcf2);

                    float penDist6 = (bW6 != 0.0f) ? ((z_cmp - bZ6 / max(1e-5f, bW6)) * penumbraScale) : 0.0f;
                    float R6 = max(0.03125f, saturate(penDist6 / penumbraBase));
                    float R2_6 = R6 * R6;

                    // Pack parity: t7 coarse taps pass z_cmp in the LOD slot (t7 is 1-mip in the title),
                    // and the 6 translucent taps below reuse blocked6Mask bits 0..5 from the t6 PCSS loop.
                    float3 t7Coarse = float3(1.0f, 1.0f, 1.0f);
                    if (z_cmp > d6Center) {
                        float3 s7_0 = t7.SampleLevel(s1, uv0, z_cmp).rgb;
                        float3 s7_1 = t7.SampleLevel(s1, uv1, z_cmp).rgb;
                        float3 s7_2 = t7.SampleLevel(s1, uv2, z_cmp).rgb;
                        float3 avg7 = (s7_0 + s7_1 + s7_2) * asfloat(0x3EAAAAABu);
                        t7Coarse = mad(avg7 - 1.0f, coarseAvg, 1.0f);
                    }

                    float3 rgbSum = kTransS[0] * t7Coarse;
                    [unroll] for (uint k = 0; k < 6u; ++k) {
                        float2 rDir = float2(kTransDir[k].x * sinA + kTransDir[k].y * cosA,
                                            -kTransDir[k].x * cosA + kTransDir[k].y * sinA);
                        float2 tUV = atlasUV + (kTransR[k] * pScale) * rDir;
                        float3 tap7 = t7.SampleLevel(s2, tUV, 0.0f).rgb;
                        float wk = saturate(min(kTransS[k + 1u], R2_6) - kTransS[k]);
                        rgbSum += wk * (((blocked6Mask & (1u << k)) != 0u) ? tap7 : float3(1.0f, 1.0f, 1.0f));
                    }
                    pcssRGB = rgbSum / R2_6;
                }
            }
        }

        // Far-cascade edge fade / hair-SSS modulation (%4575..%4633)
        float fadeOut = 0.0f;
        pcssSmooth = 1.0f;
        if (active && (cb129[8].z != 0u)) {
            int maxCascade = (int)asfloat(cb129[8].w);
            float minB = min(1.0f, min(min(b0, b1), b2));
            if (maxCascade != 3) minB = min(minB, b3);
            float f7 = saturate(mad(minB, asfloat(0x41855556u), -7.0f));
            pcssSmooth = saturate(mad(minB, asfloat(0x41855556u), -6.0f));
            fadeOut = f7 * f7;
        }
        pcssScalar = saturate(fadeOut + pcssScalar);
        pcssRGB = saturate(fadeOut + pcssRGB);
    }

    // Grazing NdotL smoothstep attenuation when instFlag0 is set (%4703..%4738)
    float shadowIn = pcssScalar;
    if (instFlag0) {
        float g = saturate(5.0f * dot(L_fwd, N));
        float att = saturate(mad(-(g * g), mad(-2.0f, g, 3.0f), 1.0f));
        shadowIn *= att;
    }
    if (shadowIn > asfloat(0x38D1B717u)) {
        shadowIn *= cloudShadow;
    }

    // 3x3 micro-shadow (%4761..%5075)
    float shadowAfterMicro = shadowIn;
    bool runMicro = active && (shadowIn > asfloat(0x38D1B717u)) && ((tileFlags & 0x2004u) != 0u);
    if (WaveActiveAnyTrue(runMicro)) {
        if (runMicro) {
            float biasOff = ((cb128_17z & 2u) != 0u) ? 0.0f : (1.0f - pcssSmooth);
            float microShadow;
            if ((cb128_17z & 2u) != 0u) {
                float ao = (float)(t8.Load(int3(pCoord, 0)).x & 255u) * asfloat(0x3B808081u);
                microShadow = saturate(ao * ao + biasOff);
            } else {
                uint2 jit = t129.Load2(1532u + off1);
                float fx = frac((float)(pCoord.x + jit.x) * asfloat(0x3EAAAAABu));
                if (fx >= 1.0f) fx = asfloat(0x3F7FFFFFu);
                float fy = frac((float)(pCoord.y + jit.y) * asfloat(0x3EAAAAABu));
                if (fy >= 1.0f) fy = asfloat(0x3F7FFFFFu);
                uint slot = (frameIdx + (uint)(int)(9.0f * fy + 3.0f * fx)) % 9u;
                float halfAng = 0.5f * kMicroAngle[slot];
                float mAng = asfloat(0x40C90FDBu) * (halfAng - round(halfAng));
                float mSin, mCos;
                sincos(mAng, mSin, mCos);

                // Pack parity: the 4th tap intentionally uses (-mCos, -mSin) matching the pack shader.
                const float kOff = asfloat(0x3F866666u); // 1.05f
                uint2 c[4];
                c[0] = uint2((uint)max(0.0f, (float)pCoord.x + kOff * mSin), (uint)max(0.0f, (float)pCoord.y + kOff * mCos)) >> 1;
                c[1] = uint2((uint)max(0.0f, (float)pCoord.x - kOff * mCos), (uint)max(0.0f, (float)pCoord.y + kOff * mSin)) >> 1;
                c[2] = uint2((uint)max(0.0f, (float)pCoord.x + kOff * mCos), (uint)max(0.0f, (float)pCoord.y - kOff * mSin)) >> 1;
                c[3] = uint2((uint)max(0.0f, (float)pCoord.x - kOff * mCos), (uint)max(0.0f, (float)pCoord.y - kOff * mSin)) >> 1;
                uint2 cc = pCoord >> 1;

                uint uc = t8.Load(int3(cc, 0)).x;
                float wSum = 0.0f, aoSum = 0.0f;
                uint flagSum = (uc >> 13) & 1u;
                [unroll] for (uint k = 0; k < 4u; ++k) {
                    float dk = t9.Load(int3(c[k], 0)).x;
                    uint uk = t8.Load(int3(c[k], 0)).x;
                    float relErr = abs(1.0f - abs(viewDist) / abs(dk));
                    float wk = (relErr < asfloat(0x3D99999Au)) ? 1.0f : 0.0f;
                    float aok = (float)(uk & 255u) * asfloat(0x3B808081u);
                    wSum += wk;
                    aoSum += wk * (aok * aok);
                    flagSum += (uk >> 13) & 1u;
                }
                float aoC = (float)(uc & 255u) * asfloat(0x3B808081u);
                float aoC2 = aoC * aoC;
                bool anyBit13 = (flagSum > 0u);
                if (wSum == 0.0f) {
                    microShadow = anyBit13 ? 0.0f : saturate(aoC2 + biasOff);
                } else {
                    float avg = aoSum / wSum;
                    microShadow = anyBit13 ? avg : saturate(avg + biasOff);
                }
            }
            shadowAfterMicro = shadowIn * microShadow;
        }
    }

    // 12-step screen-space contact shadow raymarch (%5092..%7388)
    float combinedScalar = shadowAfterMicro;
    bool runContact = active && (shadowAfterMicro > asfloat(0x38D1B717u));
    if (WaveActiveAnyTrue(runContact)) {
        float blend = saturate(1.0f - 2.0f * (1.0f - pcssSmooth));
        uint bits01 = gbufY & 3u;
        uint bit3   = (gbufY >> 3) & 1u;
        uint bit6   = (gbufY >> 6) & 1u;
        uint gbuf7  = gbufY & 7u;
        bool useShort = (blend == 0.0f) && (bit3 == 1u || bits01 == 1u);

        float thickPos, thickScalePos, thickScaleNeg, opacity;
        if (useShort) {
            thickPos      = asfloat(cb128[11].y);
            thickScalePos = asfloat(cb128[11].z);
            opacity       = asfloat(cb128[9].z);
            thickScaleNeg = asfloat(cb128[15].z);
        } else {
            float4 c6 = asfloat(cb128[6]);
            float3 c7 = asfloat(cb128[7].xyz);
            float2 c15 = asfloat(cb128[15].xy);
            thickPos      = mad(blend, c7.x, c6.x);
            thickScalePos = mad(blend, c7.y, c6.y);
            opacity       = mad(blend, c7.z, c6.z);
            thickScaleNeg = mad(blend, c15.y, c15.x);
            if (blend != 0.0f) {
                float4 c16 = asfloat(cb128[16]);
                float s = smoothstep(c16.x, c16.y, linearZ);
                thickScaleNeg = lerp(thickScaleNeg, c16.z, s);
                thickPos      = lerp(thickPos,      c16.w, s);
                opacity       = lerp(opacity,       asfloat(cb128[17].x), s);
            }
        }

        uint flags = cb128[15].w;
        if (!useShort && blend != 0.0f && blend > dither01) flags &= ~16u;

        float rayLen;
        if (blend == 0.0f) {
            rayLen = min(useShort ? 0.2f : 8.0f, max(linearZ, useShort ? 0.4f : 2.5f) * thickPos);
        } else {
            float maxLen = max(linearZ, 2.5f) * thickPos * mad(0.65f, blend, 1.0f);
            rayLen = lerp(8.0f, maxLen, blend);
        }

        float fadeParam = (!useShort && blend != 0.0f && ((gbuf7 - 3u) > 1u))
                        ? asfloat(cb128[9].w) : asfloat(0x3C4CCCCDu);
        float frontFacing = (dot(L_fwd, N) < 0.0f) ? 1.0f : 0.0f;
        float stepScalePx = (cb128[18].z != 0u) ? 2.0f : 1.0f;
        float stepGrowth  = useShort ? 1.15f : 1.25f;
        float invSteps    = 1.0f / (useShort ? 6.0f : 32.0f);

        float sqrtOpacity  = sqrt(opacity);
        float solidOpacity = ((flags & 4u) != 0u) ? ((bit3 == 0u) ? asfloat(cb128[17].y) : 0.9f) : sqrtOpacity;
        float effThickNeg  = ((flags & 4u) != 0u) ? thickScaleNeg : thickScalePos;
        const bool isModeB  = ((cb128[15].w & 32u) != 0u);
        bool  useThickB     = (((flags >> 9) & 1u) != 0u);
        bool  skipOpaqueGe4 = ((flags & 16u) != 0u);

        float3 P_bias = P_camRel + (asfloat(cb128[6].w) * linearZ) * N;
        bool applyBias2 = (bit6 == 1u || useShort)
                       || (bit6 == 0u && !useShort && gbuf7 != 5u && ((layerFlags & 3104u) == 0u) && (coatWeight > 0.0f));
        float3 P_start = P_bias;
        if (applyBias2) {
            float ndotg = dot(N_geo, N);
            float n4 = (ndotg * ndotg) * (ndotg * ndotg);
            float bias2 = saturate(1.0f - n4) * mad(0.005f, dither01, 0.005f);
            P_start += bias2 * N_geo;
        }
        float3 P_end   = P_start - L_fwd * rayLen;

        float4 clipEnd = P_end.x * asfloat(cb128[31]) + P_end.y * asfloat(cb128[32])
                       + P_end.z * asfloat(cb128[33]) + asfloat(cb128[34]);
        float invEndW = 1.0f / clipEnd.w;
        float2 uvEnd = float2(0.5f * (clipEnd.w + clipEnd.x), 0.5f * (clipEnd.w - clipEnd.y)) * invEndW;
        float zEnd = clipEnd.z * invEndW;

        float2 cStartZW = P_start.x * asfloat(cb130[22].zw) + P_start.y * asfloat(cb130[23].zw)
                        + P_start.z * asfloat(cb130[24].zw) + asfloat(cb130[25].zw);
        float zStart = cStartZW.x / cStartZW.y;

        float2 stepUV = (uvEnd - uvStart) * invSteps;
        float  stepZ  = (zEnd  - zStart)  * invSteps;
        float2 stepPx = stepUV * scr.xy;
        float  invStepPx = rsqrt(dot(stepPx, stepPx));

        float3 base = float3(uvStart + (stepUV * stepScalePx) * invStepPx,
                             zStart  + (stepZ  * stepScalePx) * invStepPx);
        float3 dp = float3(stepUV, stepZ);
        float thickTolParam = useThickB ? max(abs(zEnd - base.z), 2.0f * base.z - zEnd) : 1.0f;
        float zBias = 1.0f + cb128_3.w;

        float transmittance = 1.0f;
        float tolScale = invSteps;

        [loop]
        for (uint step = 0u; step < 12u; ++step) {
            if (step == 4u && isModeB) {
                float2 t10UV = lerp(base.xy, uvEnd, dither01);
                float t10Val = runContact ? t10.SampleLevel(s4, t10UV, 0.0f).x : 0.0f;
                if (!WaveActiveAnyTrue(runContact && (t10Val < 0.0f))) break;
            }
            float3 p = base + dp * dither01;
            float rawSample = runContact ? h_contact.SampleLevel(s4, p.xy, 0.0f).x : 0.0f;
            bool isNeg = (rawSample < 0.0f);
            float absD = asfloat(asuint(rawSample) & 0x7FFFFFFFu);

            float hitOp;
            if (isNeg) {
                hitOp = sqrtOpacity;
            } else if (step < 4u) {
                hitOp = solidOpacity;
            } else {
                hitOp = (!isModeB && !skipOpaqueGe4) ? solidOpacity : 0.0f;
            }

            bool hit;
            if (!useThickB) {
                float tScale = isNeg ? effThickNeg : thickScalePos;
                hit = (absD >= p.z) && ((zBias - p.z) < tScale * (zBias - absD));
            } else {
                float tol = thickTolParam * tolScale;
                hit = abs((p.z + tol) - absD) < tol;
            }
            if (runContact && hit) {
                transmittance *= (1.0f - hitOp);
            }
            base += dp;
            dp *= stepGrowth;
            tolScale *= stepGrowth;
        }

        if (runContact) {
            float fadeT = saturate(fadeParam * linearZ);
            float contactFaced = lerp(1.0f, transmittance, frontFacing);
            float contactShadow = saturate(lerp(contactFaced, transmittance, fadeT));
            combinedScalar = contactShadow * shadowAfterMicro;
        }
    }

    float ambientFloor = asfloat(cb128[5].z);
    if (active) {
        res.scalar = lerp(combinedScalar, 1.0f, ambientFloor);
        res.rgb    = lerp(pcssRGB,        1.0f, ambientFloor);
        res.fallback = fallbackMiss;
    }
    return res;
}

[WaveSize(32)]
[numthreads(256, 1, 1)]
void main(uint3 gid3 : SV_GroupID, uint tid : SV_GroupThreadID) {
    // 8x4 Morton wave tiling inside the 16x16 pixel tile (improves 2D shadow/depth cache locality)
    const uint localX = ((tid & 32u) >> 2) | ((tid & 16u) >> 2) | ((tid & 4u) >> 1) | (tid & 1u);
    const uint localY = ((tid >> 4) & 12u) | ((tid & 8u) >> 2) | ((tid & 2u) >> 1);

    const uint cb0_2x = cb0[2].x;
    const uint tileBase = t4.Load(((cb135[0].x & 31u) << 3) + ((cb0_2x >> 20) & 12u));
    const uint tileWord = asuint(u0[min(tileBase + gid3.x + cb0[1].w, 134217727u)].x);
    const uint tilePixelX = (tileWord & 255u) << 4;
    const uint tilePixelY = ((tileWord >> 8) & 255u) << 4;
    const uint tileFlags  = tileWord >> 16;

    const uint off0 = (cb0_2x & 3u) << 2;
    const float4 scr = asfloat(t128.Load4(68u + off0));
    const uint2 pixel = uint2(tilePixelX + localX, tilePixelY + localY);
    const bool inBounds = ((float)pixel.x < scr.x) && ((float)pixel.y < scr.y);
    bool laneFallback = false;

    if (WaveActiveAnyTrue(inBounds)) {
    const Texture2D<float4> h_contact = ResourceDescriptorHeap[min(cb133[33].z & 0x07FFFFFFu, 606782u)];

    const uint2 pCoord = inBounds ? pixel : uint2(0u, 0u);
    const float2 uv = float2(((float)pixel.x + 0.5f) * scr.z, ((float)pixel.y + 0.5f) * scr.w);
    const float2 ndc = float2(mad(uv.x, 2.0f, -1.0f), mad(uv.y, -2.0f, 1.0f));

    // G-buffer loads
    const float4 gb5 = t27.Load(int3(pCoord, 0));
    const float  gb6w = t23.Load(int3(pCoord, 0)).w;
    const float4 gb7 = t26.Load(int3(pCoord, 0));
    const float  rawDepth = t10.Load(int3(pCoord, 0)).x;
    const uint   gbufY = inBounds ? t22.Load(int3(pCoord, 0)).y : 0u;
    const float4 gb10 = t24.Load(int3(pCoord, 0));

    const float absDepth = asfloat(asuint(rawDepth) & 0x7FFFFFFFu);
    const uint matId = inBounds ? (((uint)(255.0f * gb6w)) & 31u) : 0u;
    const uint matFlags = inBounds ? kMatFlags[matId] : 0u;
    const uint gb7Packed = inBounds ? (((uint)(255.0f * gb7.w) << 8) | (uint)(255.0f * gb7.z)) : 0u;

    const uint off1 = cb0_2x & 12u;
    const float t1_308 = asfloat(t129.Load(308u + off1));
    float rawBias405 = inBounds
        ? (t1_308 * (mad(gb7.x, asfloat(0x40B84A12u), asfloat(0xC0384A12u)) * abs(mad(gb7.x, 2.0f, -1.0f))))
        : 0.0f;

    // View ray & world direction
    const float4 cb128_0 = asfloat(cb128[0]);
    const float4 cb128_1 = asfloat(cb128[1]);
    const float3 cb128_2 = asfloat(cb128[2].xyz);
    const float2 cb128_4 = asfloat(cb128[4].xy);
    const float3 viewRay = inBounds
        ? (cb128_0.xyz * ((ndc.x + cb128_4.x) * cb128_0.w)
         + cb128_1.xyz * ((ndc.y + cb128_4.y) * cb128_1.w) - cb128_2)
        : float3(0.0f, 0.0f, 0.0f);
    const float3 worldDir = inBounds
        ? (asfloat(cb129[0].xyz) * viewRay.x + asfloat(cb129[1].xyz) * viewRay.y + asfloat(cb129[2].xyz) * viewRay.z)
        : float3(0.0f, 0.0f, 0.0f);

    // Primary octahedral normal
    float3 N = inBounds ? decodeOct24(gb5.yzw, true) : float3(0.0f, 0.0f, 0.0f);

    // Linear depth & finite-difference geometric normal
    const float4 t0_8  = asfloat(t128.Load4(8u  + off0));
    const float4 t0_24 = asfloat(t128.Load4(24u + off0));
    const float3 t0_40 = asfloat(t128.Load3(40u + off0));
    const float zBase = t0_8.y + 1.0f;
    const float linearZ = (t0_8.x == 0.0f) ? 0.0f : (t0_8.x / (zBase - absDepth));
    const float3 P_camRel = linearZ * viewRay;

    const int maxX = (int)(scr.x - 1.0f);
    const int maxY = (int)(scr.y - 1.0f);
    const int stepX = ((float)pCoord.x == (scr.x - 1.0f)) ? -1 : 1;
    const int stepY = ((float)pCoord.y == (scr.y - 1.0f)) ? -1 : 1;
    const int2 cX = int2(clamp((int)pCoord.x + stepX, 0, maxX), clamp((int)pCoord.y, 0, maxY));
    const int2 cY = int2(clamp((int)pCoord.x, 0, maxX), clamp((int)pCoord.y + stepY, 0, maxY));
    const float dX = abs(t10.Load(int3(cX, 0)).x);
    const float dY = abs(t10.Load(int3(cY, 0)).x);
    const float linZX = (t0_8.x == 0.0f) ? 0.0f : (t0_8.x / (zBase - dX));
    const float linZY = (t0_8.x == 0.0f) ? 0.0f : (t0_8.x / (zBase - dY));

    const float ndcX = mad(((float)pCoord.x + 0.5f) * 2.0f, scr.z, -1.0f);
    const float ndcY = mad(((float)pCoord.y + 0.5f) * -2.0f, scr.w, 1.0f);
    const float ndcX1 = mad((float)stepX * 2.0f, scr.z, ndcX);
    const float ndcY1 = mad((float)stepY * -2.0f, scr.w, ndcY);

    const float3 rayX1 = float3(
        mad(t0_8.z,  ndcX1, mad(t0_8.w,  ndcY, t0_24.x)),
        mad(t0_24.y, ndcX1, mad(t0_24.z, ndcY, t0_24.w)),
        mad(t0_40.x, ndcX1, mad(t0_40.y, ndcY, t0_40.z)));
    const float3 rayY1 = float3(
        mad(t0_8.z,  ndcX, mad(t0_8.w,  ndcY1, t0_24.x)),
        mad(t0_24.y, ndcX, mad(t0_24.z, ndcY1, t0_24.w)),
        mad(t0_40.x, ndcX, mad(t0_40.y, ndcY1, t0_40.z)));

    const float3 dPx = rayX1 * linZX - P_camRel;
    const float3 dPy = rayY1 * linZY - P_camRel;
    const float flipSign = (stepX != stepY) ? -1.0f : 1.0f;
    float3 cr = cross(dPy, dPx);
    float3 crN = cr * (rsqrt(dot(cr, cr)) * flipSign);
    float3 N_geo = crN * rsqrt(dot(crN, crN));

    // Coat / dual-layer flag remap & normal blend (%789..%1520)
    uint layerFlags = matFlags;
    float coatWeight = 0.0f;
    float surfRough = inBounds ? (1.0f - gb5.x) : 0.0f;
    if (inBounds && ((matFlags & 0x80u) == 0u)) {
        if ((matFlags & 0x2400u) == 0u) {
            if ((matFlags & 5u) != 5u) {
                bool isSpecial = ((matFlags & 32769u) == 32769u) || ((matFlags & 3u) == 3u) || ((matFlags & 4097u) == 4097u);
                if (!isSpecial) {
                    if ((matFlags & 12u) == 12u || (matFlags & 10u) == 10u) {
                        coatWeight = gb10.w;
                        if (gb10.w > 0.0f) layerFlags |= 16u;
                    } else if ((matFlags & 32832u) != 32832u) {
                        if ((matFlags & 4096u) == 0u) {
                            if ((matFlags & 16u) == 0u) {
                                if ((matFlags & 16897u) == 0u && matFlags != 0u && gb10.w > 0.0f) {
                                    coatWeight = gb10.w;
                                    layerFlags |= 16u;
                                }
                            } else if (matId == 27u) {
                                coatWeight = (float)(((uint)(255.0f * gb10.w) >> 4) & 15u) * asfloat(0x3D888889u);
                            } else {
                                coatWeight = gb10.w;
                            }
                        } else if ((matFlags & 131088u) == 131088u) {
                            coatWeight = (float)(((uint)(255.0f * gb10.w) >> 4) & 15u) * asfloat(0x3D888889u);
                        }
                    }
                }
            }
        } else {
            // Dual-layer / coat materials (matId in {20, 21, 28})
            rawBias405 = 0.0f;
            coatWeight = 0.0f;
            uint flatIdx = (uint)mad(scr.x, (float)pCoord.y, (float)pCoord.x);
            uint dualWord = asuint(t20[min(flatIdx >> 5, 134217727u)].x);
            bool hasDualBit = ((dualWord & (1u << (flatIdx & 31u))) != 0u);
            float4 gb11 = t25.Load(int3(pCoord, 0));
            float4 gb13 = t28.Load(int3(pCoord, 0));
            float3 N1 = decodeOct24(gb11.xyz, false);
            float coatAlpha = 1.0f - gb11.w;

            if ((layerFlags & 0x2000u) == 0u) {
                if (((layerFlags >> 10) & 1u) != 0u) {
                    uint g13y = (uint)(255.0f * gb13.y);
                    uint g13x = (uint)(255.0f * gb13.x);
                    uint matIdx11 = ((g13y << 8) & 1792u) | g13x;
                    float detailW = ((g13y & 8u) == 0u) ? gb13.z : 0.0f;
                    if (matIdx11 != 2047u) {
                        uint offT1 = (cb0_2x >> 26) & 12u;
                        float3 bA = asfloat(t1.Load3(min((matIdx11 << 5) + offT1, 2147483584u)));
                        float3 bB = asfloat(t1.Load3(min((matIdx11 << 5) + 12u + offT1, 2147483584u)));
                        float3 T = bA - bB * dot(bA, bB);
                        T *= rsqrt(max(dot(T, T), asfloat(0x00800000u)));
                        float3 B = normalize(cross(bB, bA));
                        if (gb13.z < 1.0f) {
                            float2 c4_3 = asfloat(cb132[3].zw);
                            float2 dn = t21.SampleLevel(s0, gb10.yz * c4_3.y, 0.0f).xy;
                            float2 d2 = (dn * 2.0f - 1.0f) * c4_3.x;
                            N = normalize(N + (1.0f - gb13.z) * (T * d2.x + B * d2.y));
                        }
                        N1 = normalize(lerp(N, N1, coatAlpha));
                        layerFlags |= 1u;
                        if (detailW > asfloat(0x3CA0A0A1u)) {
                            float3 c4_5 = asfloat(cb132[5].xyz);
                            float2 duv = gb10.yz * 2.0f - 1.0f;
                            float3 tangentDir = normalize(T * duv.x + B * duv.y);
                            float pwr = exp2(c4_5.z * log2(saturate(c4_5.x * length(duv))));
                            float3 pert = normalize(lerp(bB, -tangentDir, c4_5.y * (1.0f - pwr)));
                            N = normalize(lerp(N, pert, detailW));
                            layerFlags |= 2053u;
                            surfRough = asfloat(cb132[4].x);
                        }
                    } else {
                        N1 = normalize(lerp(N, N1, coatAlpha));
                        layerFlags |= 1u;
                    }
                    if (hasDualBit) {
                        coatWeight = coatAlpha;
                        N = normalize(lerp(N, N1, coatAlpha));
                    }
                }
            } else {
                layerFlags |= 16u;
                if (hasDualBit) {
                    coatWeight = coatAlpha;
                    N1 = normalize(lerp(N, N1, coatAlpha));
                    N = normalize(lerp(N, N1, coatAlpha));
                }
            }
        }
    }

    // Mutually exclusive Layer 0 (opaque, front-facing) vs Layer 1 (SSS/foliage/hair/coat)
    const bool validPixel = inBounds && ((gbufY & 7u) != 7u);
    const bool isLayer1   = validPixel && ((layerFlags & 0x490u) != 0u);
    const uint off2 = (cb0_2x >> 2) & 12u;
    const float3 L_fwd = asfloat(t130.Load3(272u + off2));
    const bool isLayer0   = validPixel && !isLayer1 && ((dot(-N, L_fwd) + asfloat(0x3C23D70Au)) >= 0.0f);
    const bool runShadow  = isLayer0 || isLayer1;

    ShadowRes s = evalShadowLayer(
        runShadow, pCoord, uv, scr, cb0_2x, tileFlags, gbufY, layerFlags, gb7Packed, matId,
        linearZ, coatWeight, surfRough, rawBias405, t1_308, viewRay, worldDir, P_camRel, N, N_geo, L_fwd, h_contact);

    if (inBounds) {
        float outScalar = runShadow ? s.scalar : 0.0f;
        float3 outRGB   = runShadow ? s.rgb    : float3(0.0f, 0.0f, 0.0f);
        float sq = sqrt(saturate(outScalar));
        u2[pixel] = float4(sq, sq, sq, sq);
        u1[pixel] = float4(outRGB.x, outRGB.y, outRGB.z, outRGB.x);
        laneFallback = s.fallback;
    }
    } // if (WaveActiveAnyTrue(inBounds))

    const uint waveFb = WaveActiveAnyTrue(laneFallback) ? 1u : 0u;
    if (WaveIsFirstLane()) {
        s_needFallback[tid >> 5] = waveFb;
    }
    GroupMemoryBarrierWithGroupSync();
    if (tid == 0u) {
        uint anyFb = s_needFallback[0] | s_needFallback[1] | s_needFallback[2] | s_needFallback[3]
                   | s_needFallback[4] | s_needFallback[5] | s_needFallback[6] | s_needFallback[7];
        if (anyFb != 0u) {
            uint tw = ((uint)scr.x + 15u) >> 4;
            uint th = ((uint)scr.y + 15u) >> 4;
            uint tidx = min((tilePixelY >> 4) * tw + (tilePixelX >> 4) + ((tw * th) << 1), 134217727u);
            uint oldW = asuint(u0[tidx].x);
            float newF = asfloat(oldW | 0x4000u);
            u0[tidx] = float4(newF, newF, newF, newF);
        }
    }
}
