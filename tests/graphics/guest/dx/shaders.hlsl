// Compiled to DXBC at build time, one entry point each.
cbuffer C : register(b0) { float4 scale; float4 tint[1]; };
struct V { float4 pos : SV_Position; float4 col : COLOR0; };
V vs(float3 p : POSITION, float4 c : COLOR0) { V o; o.pos = float4(p * scale.xyz, 1); o.col = c; return o; }
float4 ps(V i) : SV_Target { return i.col * tint[0]; }

StructuredBuffer<uint> src : register(t0);
RWStructuredBuffer<uint> dst : register(u0);
[numthreads(64, 1, 1)] void cs(uint3 id : SV_DispatchThreadID) { dst[id.x] = src[id.x] * 2654435761u + (id.x ^ 2016u); }
