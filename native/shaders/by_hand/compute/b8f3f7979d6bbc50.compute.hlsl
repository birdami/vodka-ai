// b8f3f7979d6bbc50, compute: CS_WriteRasterClassificationResults.
// Native promoted-register port of shaders/replace/b8f3f7979d6bbc50.compute.hlsl.
// Keeps the unmodified console 8-bit tile packing (x | (y << 8) | (word << 16)) used by Native's
// render.pack readers.
//
// Bindings (zero_mark = 0x3a94d5b232368921):
// - b0, space0: UserData (ud[1].z = base_group, ud[1].w = raw_shifts)
// - b128, space1: Params (table 1 +0x60: flags, count, width)
// - t128, space1: ByteAddressBuffer (table 1 +0x00: edge_x/edge_y at +68/+72, shift_index 0)
// - u0, space2: RWByteAddressBuffer (table 1 +0x20: class base offsets, stride 8, shift_index 15)
// - u1, space2: RWByteAddressBuffer (table 1 +0x40: per-group class offsets, stride 100, shift_index 14)
// - u2, space2: RWBuffer<uint> (table 0 +0x780: tile classification input & output list, R32_UINT)

cbuffer UserData : register(b0, space0) { uint4 ud[2]; };
cbuffer Params : register(b128, space1) { uint4 k; };
ByteAddressBuffer sv : register(t128, space1);
RWByteAddressBuffer fv : register(u0, space2);
RWByteAddressBuffer bv : register(u1, space2);
RWBuffer<uint> words : register(u2, space2);

static const uint MAX_BYTE = 2147483584u;
static const uint MAX_ELEMENT = 134217727u;

groupshared uint lds[825];
groupshared uint xch[32 * 26];

uint raw_shift_t(uint idx) { return ((ud[1].w >> (idx << 1u)) & 3u) << 2u; }
uint raw_shift_u(uint idx) { return ((ud[1].w >> (30u - (idx << 1u))) & 3u) << 2u; }

void divide(uint n, uint d, out uint q, out uint r)
{
    float rd = 1.0f / float(d);
    float rds = 4294966784.0f * rd;
    uint e = uint(rds);
    q = uint((uint64_t(n) * uint64_t(e + uint((uint64_t(e) * uint64_t((0u - d) * e)) >> 32ull))) >> 32ull);
    r = n - q * d;
    if (d <= r) { r -= d; q += 1u; }
    if (d <= r) { r -= d; q += 1u; }
}

[numthreads(1024, 1, 1)]
[WaveSize(32)]
void main(uint3 group_id : SV_GroupID, uint t : SV_GroupIndex)
{
    uint group = group_id.x + ud[1].z;
    uint lane = WaveGetLaneIndex();
    uint host_wave = t >> 5u;
    uint w = t >> 6u;
    bool upper = (host_wave & 1u) != 0u;

    uint gid = (group << 10u) + t;
    uint count = k.y;
    uint width = k.z;

    uint x, y;
    divide(gid, width, y, x);

    uint ss = raw_shift_t(0u);
    float edge_x = asfloat(sv.Load(68u + ss));
    float edge_y = asfloat(sv.Load(72u + ss));
    bool in_x = edge_x > float(x << 4u);
    bool in_y = edge_y > float(y << 4u);

    bool live = false;
    uint word = 0u;
    if (in_x && in_y && gid < count)
    {
        word = words[min((count << 1u) + gid, MAX_ELEMENT)];
        live = true;
    }

    uint x0, y0;
    divide(group << 10u, width, y0, x0);
    bool live0 = edge_x > float(x0 << 4u) && edge_y > float(y0 << 4u) && (group << 10u) < count;

    uint mask = 0u;
    if (live && (word & 1u) != 0u)
    {
        bool b10 = ((word >> 10u) & 1u) != 0u;
        bool b11 = ((word >> 11u) & 1u) != 0u;
        bool b13 = ((word >> 13u) & 1u) != 0u;
        bool a = (word & 0x200u) == 0u && ((word & 16u) | ((k.x >> 8u) & 1u)) != 0u;
        uint c0;
        if ((word & 2u) == 0u)
        {
            if (b11) c0 = b10 ? 15u : (a ? 12u : 10u);
            else c0 = b10 ? 6u : (a ? 3u : 1u);
        }
        else
        {
            if (b11) c0 = a ? (b10 ? 14u : 11u) : (b10 ? 13u : 9u);
            else c0 = a ? (b10 ? 5u : 2u) : (b10 ? 4u : 0u);
        }
        mask = 1u << c0;
        if ((word & 0x2004u) != 0u)
        {
            uint c1 = (((word >> 6u) & 1u) | 18u) + (b13 ? 2u : 0u);
            mask |= 1u << c1;
        }
    }

    uint below[25];
    uint live_lanes = WaveActiveBallot(live).x;
    [unroll]
    for (uint c = 0u; c < 25u; c += 1u)
    {
        bool in_c = live && (mask & (1u << c)) != 0u;
        below[c] = WavePrefixCountBits(in_c);
        uint n = WaveActiveCountBits(in_c);
        if (lane == 0u)
            xch[host_wave * 26u + c] = n;
    }
    if (lane == 0u)
        xch[host_wave * 26u + 25u] = (live_lanes != 0u) ? 1u : 0u;

    if (live0 && t < 800u)
        lds[t] = 0u;
    GroupMemoryBarrierWithGroupSync();

    uint lower_wave = (host_wave & ~1u) * 26u;
    uint upper_wave = lower_wave + 26u;
    bool writer = live && lane == firstbitlow(live_lanes) && (!upper || xch[lower_wave + 25u] == 0u);
    if (writer)
    {
        [unroll]
        for (uint c = 0u; c < 25u; c += 1u)
            lds[(w + (c << 5u))] = xch[lower_wave + c] + xch[upper_wave + c];
    }
    GroupMemoryBarrierWithGroupSync();

    if (live0 && t < 25u)
    {
        uint c = t;
        uint sum = 0u;
        [unroll]
        for (uint v = 0u; v < 16u; v += 1u)
        {
            uint at = v + (c << 5u);
            uint n = lds[at];
            lds[at] = sum;
            sum += n;
        }
        uint bs = raw_shift_u(1u);
        uint off = group * 100u + (c << 2u);
        uint off_s = off + bs;
        lds[800u + c] = bv.Load(min(off_s < bs ? off : off_s, MAX_BYTE));
    }
    GroupMemoryBarrierWithGroupSync();

    if (live)
    {
        uint fs = raw_shift_u(0u);
        uint value = x | (y << 8u) | (word << 16u);
        [unroll]
        for (uint c = 0u; c < 25u; c += 1u)
        {
            if ((mask & (1u << c)) != 0u)
            {
                uint first_c = fv.Load((c << 3u) + fs);
                uint in_wave = below[c] + (upper ? xch[lower_wave + c] : 0u);
                uint at = first_c + lds[800u + c] + lds[w + (c << 5u)] + in_wave;
                words[min(at, MAX_ELEMENT)] = value;
            }
        }
    }
}
