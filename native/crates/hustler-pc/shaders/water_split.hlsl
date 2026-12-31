// VODKA Continued, 2026-12-31. Split a water resolve's group record into at most 65,535-group parts.
// Group rule adapted from the split branch of crates/larp-gpu/src/indirect.rs, for Native.
// SPDX-License-Identifier: GPL-3.0-or-later
//
// Root constants: group_limit, max_parts. SRV t0: the full record's three group words. UAV u0: max_parts records
// of 12 bytes for ExecuteIndirect, with the counts the card wrote (not the CPU's estimate of the tile grid).
#define WATER_SPLIT_RS "RootConstants(num32BitConstants=4, b0), SRV(t0), UAV(u0)"

cbuffer Params : register(b0) {
    uint group_limit;
    uint max_parts;
    uint2 pad;
};
ByteAddressBuffer src_args : register(t0);
RWByteAddressBuffer dst_args : register(u0);

[RootSignature(WATER_SPLIT_RS)]
[numthreads(1, 1, 1)]
void main() {
    uint3 given = src_args.Load3(0);
    uint3 g = min(given, uint3(group_limit, group_limit, group_limit));
    // Same rule as Legacy's `split` branch: one-dimensional records name groups in x.
    if (given.y <= 1u && given.z <= 1u && given.x <= max_parts * group_limit) {
        g.x = given.x;
    }
    for (uint p = 0; p < max_parts; p++) {
        uint before = p * group_limit;
        uint x = g.x > before ? min(g.x - before, group_limit) : 0u;
        dst_args.Store3(p * 12u, uint3(x, g.y, g.z));
    }
}
