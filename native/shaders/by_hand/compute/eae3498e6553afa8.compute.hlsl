// eae3498e6553afa8, compute: CS_CalcRasterClassificationListCounts.
// Native promoted-register port of shaders/replace/eae3498e6553afa8.compute.hlsl.
// Wave-size independent ([numthreads(1024, 1, 1)], no [WaveSize]).
//
// Bindings (zero_mark = 0x557e3b785e0faff9):
// - b0, space0: UserData (ud[1].z = base_group, ud[1].w = raw_shifts)
// - b128, space1: Params (table 1 +0x60: flags, totalTiles, tilesX)
// - t128, space1: ByteAddressBuffer (table 1 +0x00: screenSize at +68/+72, shift_index 0)
// - u0, space2: RWByteAddressBuffer (table 1 +0x40: per-group 25-bin counts, stride 100, shift_index 15)
// - u1, space2: RWBuffer<uint> (table 0 +0x780: tile classification buffer, R32_UINT)

cbuffer UserData : register(b0, space0) { uint4 ud[2]; };
cbuffer Params : register(b128, space1) { uint4 c0; };
ByteAddressBuffer dimBuf : register(t128, space1);
RWByteAddressBuffer outBuf : register(u0, space2);
RWBuffer<uint> classBuf : register(u1, space2);

static const uint RAW_MAX_OFFSET = 2147483584u;

uint raw_shift_t(uint idx) { return ((ud[1].w >> (idx << 1u)) & 3u) << 2u; }
uint raw_shift_u(uint idx) { return ((ud[1].w >> (30u - (idx << 1u))) & 3u) << 2u; }

uint raw_off(uint base_off, uint off)
{
    uint sum = base_off + off;
    return min((sum < base_off) ? off : sum, RAW_MAX_OFFSET);
}

groupshared uint g_counts[25];
groupshared uint g_tid0_valid;

[numthreads(1024, 1, 1)]
void main(uint3 gid : SV_GroupID, uint tid : SV_GroupIndex)
{
    const uint groupId    = gid.x + ud[1].z;
    const uint flags      = c0.x;
    const uint totalTiles = c0.y;
    const uint tilesX     = max(c0.z, 1u);

    if ((groupId << 10u) >= totalTiles)
        return;

    if (tid < 25u)
        g_counts[tid] = 0u;

    uint dimBase = raw_shift_t(0u);
    float2 screenSize = asfloat(dimBuf.Load2(raw_off(dimBase, 68u)));

    const uint tileIdx = (groupId << 10u) + tid;
    const uint tileY   = tileIdx / tilesX;
    const uint tileX   = tileIdx - tileY * tilesX;

    const bool valid =
        (tileIdx < totalTiles) &&
        (screenSize.x > (float)(tileX << 4u)) &&
        (screenSize.y > (float)(tileY << 4u));

    if (tid == 0u)
        g_tid0_valid = valid ? 1u : 0u;

    uint mask = 0u;
    if (valid)
    {
        uint bufIdx = min((totalTiles << 1u) + tileIdx, 134217727u);
        uint val = classBuf[bufIdx];

        if ((val & 1u) != 0u)
        {
            const uint flag8 = (flags >> 8u) & 1u;
            const bool b10   = ((val >> 10u) & 1u) != 0u;
            const bool b11   = ((val >> 11u) & 1u) != 0u;
            const bool condX = (((val & 16u) | flag8) != 0u) && ((val & 512u) == 0u);

            uint clsA;
            if ((val & 2u) == 0u)
                clsA = (b11 ? 9u : 0u) + (b10 ? 6u : (condX ? 3u : 1u));
            else
                clsA = (b11 ? 9u : 0u) + (b10 ? (condX ? 5u : 4u) : (condX ? 2u : 0u));
            mask = 1u << clsA;

            if ((val & 8196u) != 0u)
            {
                uint clsB = (((val >> 13u) & 1u) != 0u ? 20u : 18u) + ((val >> 6u) & 1u);
                mask |= (1u << clsB);
            }
        }
    }

    GroupMemoryBarrierWithGroupSync();

    uint waveMask = WaveActiveBitOr(mask);
    while (waveMask != 0u)
    {
        uint bin = firstbitlow(waveMask);
        waveMask &= waveMask - 1u;
        uint cnt = WaveActiveCountBits((mask & (1u << bin)) != 0u);
        if (WaveIsFirstLane())
            InterlockedAdd(g_counts[bin], cnt);
    }

    GroupMemoryBarrierWithGroupSync();

    if (tid < 25u && g_tid0_valid != 0u)
    {
        uint outBase = raw_shift_u(0u);
        uint byteOff = groupId * 100u + (tid << 2u);
        outBuf.Store(raw_off(outBase, byteOff), g_counts[tid]);
    }
}
