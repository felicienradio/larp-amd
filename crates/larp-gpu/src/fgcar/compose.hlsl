// Lays our own halfway picture over AMD's generated frame where a vehicle, its
// sun shadow or a lookup off the screen is involved (crates/larp-gpu/src/fgcar,
// `compose.rs`), for FSR 3.1 frame generation at one generated frame.
//
// Motion vectors point to where a surface was in the previous real frame:
// previous = current + v. All "render pixels" below are integer pixel indices.
//
// 0. What counts as a vehicle's (ABOARD): its body, and a person inside or
//    riding one. Of those only the player's own is worked on (OWN_ANCHOR,
//    OWN_SPLIT): the one low in the middle of the screen, close to the camera,
//    and none while the player is on foot. Other vehicles, people and birds are
//    left to AMD's frame, and nothing of ours is taken from over them
//    (FOREIGN_SPLAT, FOREIGN): laid over them it drags what is around them.
// 1. Every vehicle's pixels are carried to the halfway instant (CLEAR, SPLAT):
//    the current frame's, and the previous frame's only where the current frame
//    cannot reach (the vehicle has since left the screen), moving as the
//    current frame's part of it does (SEEDS_SPLAT, FLOOD_NEAREST, MID). Slits
//    left inside the outline (glass, an outline stretched on the way) are
//    filled (FILL).
// 2. The sun shadow joined to a vehicle: dark in both real frames when moved
//    with that vehicle, and lying within reach of it in space (COARSE,
//    SHADOW_FLOOD, SHADOW). It moves as the vehicle does on the whole, smoothly
//    (CELLS, CELLS_*, FIELD): taken pixel by pixel from wheels, bumpers and
//    neighbours, its edge breaks into lines.
// 3. Masks of what the road's lookups must keep off (SEEDS_LAYER, SPREAD, MASKS,
//    MAX, BLUR), the road's motion under the vehicles (ROAD_SEEDS, ROAD_SPREAD,
//    ROAD),
//    and the title's vignette, which a sample moved across the screen carries
//    with it (VIGNETTE).
// 4. Where all this matters (NEED...), and the picture (COMPOSE).

cbuffer Settings : register(b0)
{
    uint2 R;             // render size
    uint2 D;             // picture size
    uint2 VectorsSize;   // the part of the motion vector textures in use
    float2 MotionScale;  // motion vectors to pixels of VectorsSize
    float Focal;         // in render pixels
    float Near;
    float Far;
    uint Inverted;       // 1: depth 1 is near
    uint Step;           // the round's step
    uint HasHud;         // 1: a picture without the interface is given
    uint HasShadow;      // 1: the title wrote its sun shadow this frame and the one before
}

static const uint Empty = 0xffffffffu;
static const uint IndexBits = 21;
static const uint IndexMask = (1u << IndexBits) - 1;
static const float Beyond = 24.0f;      // render pixels inside the edge the current frame still serves
static const float Extend = 160.0f;     // how far the current frame's motion stands for the previous part
static const float ShadowReach = 6.0f;  // metres
static const int Slit = 6;              // render pixels searched each way for a vehicle's far side

uint2 Quarter(uint2 s) { return (s + 3) / 4; }
uint2 Eighth(uint2 s) { return (s + 7) / 8; }
uint Pack(int2 p) { return uint(p.x) | (uint(p.y) << 16); }
int2 Unpack(uint s) { return int2(s & 0xffffu, s >> 16); }
float Dist2(int2 a, int2 b) { const float2 d = float2(a - b); return dot(d, d); }
bool InRender(int2 p) { return all(p >= 0) && all(p < int2(R)); }
int2 ClampRender(int2 p) { return clamp(p, int2(0, 0), int2(R) - 1); }
bool InPicture(float2 p) { return all(p >= 0.0f) && all(p <= float2(D) - 1.0f); }
bool IsVehicle(uint stencil) { return stencil == 0x42u || stencil == 0x41u; }

// Depth to distance along the view.
float ViewZ(float d)
{
    const float under = Inverted ? Near + d * (Far - Near) : Far - d * (Far - Near);
    return Near * Far / max(under, 1e-9f);
}

float3 Space(float2 p, float z)
{
    return float3((p - 0.5f * float2(R)) * (z / Focal), z);
}

// The motion at render pixel p, in render pixels.
float2 Motion(Texture2D<float2> t, int2 p)
{
    const float2 to = float2(VectorsSize) / float2(R);
    const uint2 v = min(uint2((float2(p) + 0.5f) * to), VectorsSize - 1);
    return t.Load(int3(v, 0)) * MotionScale / to;
}

// Bilinear, at a point given in picture pixels, from a texture of any size.
#define BILINEAR(NAME, TYPE)                                                          \
    TYPE NAME(Texture2D<TYPE> t, float2 p)                                            \
    {                                                                                 \
        uint2 size;                                                                   \
        t.GetDimensions(size.x, size.y);                                              \
        const float2 f = clamp((p + 0.5f) * float2(size) / float2(D) - 0.5f, 0.0f,    \
                               float2(size) - 1.001f);                                \
        const int2 a = int2(f);                                                       \
        const float2 w = f - float2(a);                                               \
        const TYPE top = lerp(t.Load(int3(a, 0)), t.Load(int3(a + int2(1, 0), 0)), w.x); \
        const TYPE low = lerp(t.Load(int3(a + int2(0, 1), 0)), t.Load(int3(a + int2(1, 1), 0)), w.x); \
        return lerp(top, low, w.y);                                                   \
    }
BILINEAR(At1, float)
BILINEAR(At2, float2)
BILINEAR(At4, float4)

// The radial shape of the title's vignette, at a picture pixel.
float Shape(float2 p)
{
    const float2 n = (p - 0.5f * float2(D)) / (0.5f * float(D.x));
    const float r2 = dot(n, n);
    return r2 - 0.4f * r2 * r2;
}

// ---------------------------------------------------------------------------
#if PASS == 0  // CLEAR
RWTexture2D<uint> SplatCur : register(u0);
RWTexture2D<uint> SplatPrev : register(u1);

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (any(id.xy >= R)) return;
    SplatCur[id.xy] = 0;
    SplatPrev[id.xy] = 0;
}

// ---------------------------------------------------------------------------
#elif PASS == 32  // ABOARD: the stencil's value where a pixel is a vehicle's, else 0
Texture2D<uint2> StencilPrev : register(t0);
Texture2D<uint2> StencilCur : register(t1);
Texture2D<float> DepthPrev : register(t2);
Texture2D<float> DepthCur : register(t3);
RWTexture2D<uint2> OutPrev : register(u0);  // value in .y, as the stencil plane's view has it
RWTexture2D<uint2> OutCur : register(u1);

static const int Cabin = 96;     // render pixels searched each way for the body around a person
static const int Saddle = 48;    // ... and straight under a rider
static const float Seat = 1.5f;  // metres in depth between a rider and what they ride

bool Body(Texture2D<uint2> stencil, int2 p) { return InRender(p) && stencil.Load(int3(p, 0)).g == 0x42u; }

uint Counted(Texture2D<uint2> stencil, Texture2D<float> depth, int2 p)
{
    const uint s = stencil.Load(int3(p, 0)).g;
    if (s != 0x41u) return s == 0x42u ? s : 0u;
    bool left = false;
    bool right = false;
    bool above = false;
    int below = 0;
    [loop] for (int d = 1; d <= Cabin; d++) {
        left = left || Body(stencil, p - int2(d, 0));
        right = right || Body(stencil, p + int2(d, 0));
        above = above || Body(stencil, p - int2(0, d));
        if (below == 0 && Body(stencil, p + int2(0, d))) below = d;
    }
    if ((left && right) || (above && below != 0)) return s;
    if (below == 0 || below > Saddle) return 0u;
    const float gap = ViewZ(depth.Load(int3(p + int2(0, below), 0))) - ViewZ(depth.Load(int3(p, 0)));
    return abs(gap) < Seat ? s : 0u;
}

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (any(id.xy >= R)) return;
    const int2 p = int2(id.xy);
    OutPrev[p] = uint2(0u, Counted(StencilPrev, DepthPrev, p));
    OutCur[p] = uint2(0u, Counted(StencilCur, DepthCur, p));
}

// ---------------------------------------------------------------------------
#elif PASS == 33  // OWN_ANCHOR: where the player's own vehicle is: its near side in space, and 1
Texture2D<uint2> StencilCur : register(t0);  // the title's
Texture2D<uint2> BodyCur : register(t1);     // ABOARD's
Texture2D<float> DepthCur : register(t2);
RWTexture2D<float4> Anchor : register(u0);

// The window of the screen the camera holds the driven vehicle in.
static const float2 From = float2(0.35f, 0.40f);
static const float2 To = float2(0.65f, 0.85f);
static const float Close = 14.0f;    // metres: the vehicle in the window
static const float Walking = 8.0f;   // metres: a person on foot who is the player
static const float Enough = 0.0086f; // of the render's pixels, for either

groupshared uint Nearest;
groupshared uint Held;
groupshared uint People;
groupshared int Sum[3];
groupshared uint Count;
groupshared uint Limit;

[numthreads(64, 1, 1)]
void main(uint3 id : SV_GroupThreadID)
{
    if (id.x == 0) {
        Nearest = 0xffffffffu;
        Held = 0;
        People = 0;
        Sum[0] = 0;
        Sum[1] = 0;
        Sum[2] = 0;
        Count = 0;
    }
    GroupMemoryBarrierWithGroupSync();
    const uint2 from = uint2(From * float2(R));
    const uint2 span = uint2((To - From) * float2(R)) / 4;  // every fourth pixel
    uint unused;
    [loop] for (uint i = id.x; i < span.x * span.y; i += 64) {
        const int2 p = int2(from + 4 * uint2(i % span.x, i / span.x));
        const float z = ViewZ(DepthCur.Load(int3(p, 0)));
        if (BodyCur.Load(int3(p, 0)).g != 0x42u || z >= Close) continue;
        InterlockedAdd(Held, 1, unused);
        InterlockedMin(Nearest, uint(z * 1000.0f), unused);
    }
    const uint2 all = R / 8;  // every eighth pixel
    [loop] for (uint j = id.x; j < all.x * all.y; j += 64) {
        const int2 p = int2(8 * uint2(j % all.x, j / all.x));
        if (StencilCur.Load(int3(p, 0)).g != 0x41u || BodyCur.Load(int3(p, 0)).g != 0u) continue;
        if (ViewZ(DepthCur.Load(int3(p, 0))) < Walking) InterlockedAdd(People, 1, unused);
    }
    GroupMemoryBarrierWithGroupSync();
    if (id.x == 0) Limit = Nearest;
    GroupMemoryBarrierWithGroupSync();
    const float limit = Limit * 0.001f + 2.5f;
    [loop] for (uint k = id.x; k < span.x * span.y; k += 64) {
        const int2 p = int2(from + 4 * uint2(k % span.x, k / span.x));
        const float z = ViewZ(DepthCur.Load(int3(p, 0)));
        if (BodyCur.Load(int3(p, 0)).g != 0x42u || z >= Close || z >= limit) continue;
        const int3 at = int3(round(Space(float2(p), z) * 100.0f));
        int before;
        InterlockedAdd(Sum[0], at.x, before);
        InterlockedAdd(Sum[1], at.y, before);
        InterlockedAdd(Sum[2], at.z, before);
        InterlockedAdd(Count, 1, unused);
    }
    GroupMemoryBarrierWithGroupSync();
    if (id.x == 0) {
        const float whole = float(R.x) * float(R.y) * Enough;
        const bool driving = Count != 0 && Held * 16.0f > whole && People * 64.0f < whole;
        const float3 at = float3(Sum[0], Sum[1], Sum[2]) * 0.01f / max(float(Count), 1.0f);
        // all zero where not: the passes after this one are skipped on it
        Anchor[uint2(0, 0)] = driving ? float4(at, 1.0f) : float4(0.0f, 0.0f, 0.0f, 0.0f);
    }
}

// ---------------------------------------------------------------------------
#elif PASS == 34  // OWN_SPLIT: of ABOARD's values, those of the player's own vehicle
Texture2D<uint2> BodyPrev : register(t0);
Texture2D<uint2> BodyCur : register(t1);
Texture2D<float> DepthPrev : register(t2);
Texture2D<float> DepthCur : register(t3);
Texture2D<float4> Anchor : register(t4);
RWTexture2D<uint2> OutPrev : register(u0);
RWTexture2D<uint2> OutCur : register(u1);

static const float Length = 3.2f;  // metres from the anchor a vehicle's own pixels lie

uint Own(Texture2D<uint2> body, Texture2D<float> depth, int2 p, float4 anchor)
{
    const uint s = body.Load(int3(p, 0)).g;
    if (s == 0u || anchor.w < 0.5f) return 0u;
    return distance(Space(float2(p), ViewZ(depth.Load(int3(p, 0)))), anchor.xyz) < Length ? s : 0u;
}

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (any(id.xy >= R)) return;
    const int2 p = int2(id.xy);
    const float4 anchor = Anchor.Load(int3(0, 0, 0));
    OutPrev[p] = uint2(0u, Own(BodyPrev, DepthPrev, p, anchor));
    OutCur[p] = uint2(0u, Own(BodyCur, DepthCur, p, anchor));
}

// ---------------------------------------------------------------------------
#elif PASS == 35 || PASS == 36  // FOREIGN_SPLAT, FOREIGN: other vehicles and people
Texture2D<uint2> StencilPrev : register(t0);  // the title's
Texture2D<uint2> StencilCur : register(t1);
Texture2D<uint2> OwnPrev : register(t2);      // OWN_SPLIT's
Texture2D<uint2> OwnCur : register(t3);

bool Foreign(Texture2D<uint2> stencil, Texture2D<uint2> own, int2 p)
{
    const uint s = stencil.Load(int3(p, 0)).g;
    return (s == 0x42u || s == 0x41u) && own.Load(int3(p, 0)).g == 0u;
}

#if PASS == 35  // where they are at the halfway instant
Texture2D<float2> VecPrev : register(t4);
Texture2D<float2> VecCur : register(t5);
RWTexture2D<uint> HalfCur : register(u0);
RWTexture2D<uint> HalfPrev : register(u1);

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (any(id.xy >= R)) return;
    const int2 p = int2(id.xy);
    if (Foreign(StencilCur, OwnCur, p)) {
        const int2 at = int2(floor(float2(p) + 0.5f * Motion(VecCur, p)));
        [unroll] for (int i = 0; i < 4; i++) {
            const int2 q = at + int2(i & 1, i >> 1);
            if (InRender(q)) InterlockedMax(HalfCur[q], 1u);
        }
    }
    if (Foreign(StencilPrev, OwnPrev, p)) {
        const int2 at = int2(floor(float2(p) - 0.5f * Motion(VecPrev, p)));
        [unroll] for (int i = 0; i < 4; i++) {
            const int2 q = at + int2(i & 1, i >> 1);
            if (InRender(q)) InterlockedMax(HalfPrev[q], 1u);
        }
    }
}
#else  // x, y: there in the previous, current frame, or halfway
Texture2D<uint> HalfCur : register(t4);
Texture2D<uint> HalfPrev : register(t5);
RWTexture2D<unorm float4> Out : register(u0);

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (any(id.xy >= R)) return;
    const int2 p = int2(id.xy);
    const bool half_ = HalfCur.Load(int3(p, 0)) != 0 || HalfPrev.Load(int3(p, 0)) != 0;
    Out[p] = float4(Foreign(StencilPrev, OwnPrev, p) || half_, Foreign(StencilCur, OwnCur, p) || half_, 0.0f, 0.0f);
}
#endif

// ---------------------------------------------------------------------------
#elif PASS == 1  // SPLAT: vehicle pixels carried to the halfway instant, the nearest winning
Texture2D<uint2> StencilPrev : register(t0);
Texture2D<uint2> StencilCur : register(t1);
Texture2D<float> DepthPrev : register(t2);
Texture2D<float> DepthCur : register(t3);
Texture2D<float2> VecPrev : register(t4);
Texture2D<float2> VecCur : register(t5);
RWTexture2D<uint> SplatCur : register(u0);
RWTexture2D<uint> SplatPrev : register(u1);

uint Key(float z, int2 p)
{
    const float t = saturate(log2(max(z / Near, 1.0f)) / log2(Far / Near));
    const uint near_first = 2047u - uint(t * 2046.0f);
    return (near_first << IndexBits) | uint(p.y * int(R.x) + p.x);
}

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (any(id.xy >= R)) return;
    const int2 p = int2(id.xy);
    if (IsVehicle(StencilCur.Load(int3(p, 0)).g)) {
        const int2 at = int2(floor(float2(p) + 0.5f * Motion(VecCur, p)));
        const uint key = Key(ViewZ(DepthCur.Load(int3(p, 0))), p);
        [unroll] for (int i = 0; i < 4; i++) {
            const int2 q = at + int2(i & 1, i >> 1);
            if (InRender(q)) InterlockedMax(SplatCur[q], key);
        }
    }
    if (IsVehicle(StencilPrev.Load(int3(p, 0)).g)) {
        const int2 at = int2(floor(float2(p) - 0.5f * Motion(VecPrev, p)));
        const uint key = Key(ViewZ(DepthPrev.Load(int3(p, 0))), p);
        [unroll] for (int i = 0; i < 4; i++) {
            const int2 q = at + int2(i & 1, i >> 1);
            if (InRender(q)) InterlockedMax(SplatPrev[q], key);
        }
    }
}

// ---------------------------------------------------------------------------
#elif PASS == 2  // SEEDS_SPLAT
Texture2D<uint> SplatCur : register(t0);
RWTexture2D<uint> Seeds : register(u0);

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (any(id.xy >= R)) return;
    Seeds[id.xy] = SplatCur.Load(int3(id.xy, 0)) != 0 ? Pack(int2(id.xy)) : Empty;
}

// ---------------------------------------------------------------------------
#elif PASS == 3  // FLOOD_NEAREST: the nearest seed, in rounds of halving steps
Texture2D<uint> In : register(t0);
RWTexture2D<uint> Out : register(u0);

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (any(id.xy >= R)) return;
    const int2 p = int2(id.xy);
    uint best = In.Load(int3(p, 0));
    float far = best == Empty ? 1e20f : Dist2(p, Unpack(best));
    [loop] for (int y = -1; y <= 1; y++) {
        [loop] for (int x = -1; x <= 1; x++) {
            const int2 q = p + int2(x, y) * int(Step);
            if (!InRender(q)) continue;
            const uint s = In.Load(int3(q, 0));
            if (s == Empty) continue;
            const float d = Dist2(p, Unpack(s));
            if (d < far) { far = d; best = s; }
        }
    }
    Out[p] = best;
}

// ---------------------------------------------------------------------------
#elif PASS == 4  // MID: the vehicles at the halfway instant: motion, distance, 2
Texture2D<uint> SplatCur : register(t0);
Texture2D<uint> SplatPrev : register(t1);
Texture2D<uint> Seeds : register(t2);
Texture2D<float> DepthPrev : register(t3);
Texture2D<float> DepthCur : register(t4);
Texture2D<float2> VecPrev : register(t5);
Texture2D<float2> VecCur : register(t6);
RWTexture2D<float4> Mid : register(u0);

int2 Source(uint key)
{
    const uint i = key & IndexMask;
    return int2(i % R.x, i / R.x);
}

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (any(id.xy >= R)) return;
    const int2 p = int2(id.xy);
    float4 result = 0.0f;
    const uint cur = SplatCur.Load(int3(p, 0));
    const uint prev = SplatPrev.Load(int3(p, 0));
    if (cur != 0) {
        const int2 q = Source(cur);
        result = float4(Motion(VecCur, q), ViewZ(DepthCur.Load(int3(q, 0))), 2.0f);
    } else if (prev != 0) {
        const int2 q = Source(prev);
        float2 v = Motion(VecPrev, q);
        const uint s = Seeds.Load(int3(p, 0));
        if (s != Empty && Dist2(p, Unpack(s)) < Extend * Extend) {
            const uint k = SplatCur.Load(int3(Unpack(s), 0));
            if (k != 0) v = Motion(VecCur, Source(k));
        }
        const float2 now = float2(p) - 0.5f * v;
        if (any(now < Beyond) || any(now > float2(R) - 1.0f - Beyond))
            result = float4(v, ViewZ(DepthPrev.Load(int3(q, 0))), 2.0f);
    }
    Mid[p] = result;
}

// ---------------------------------------------------------------------------
#elif PASS == 5  // COARSE: per 4x4, the nearest vehicle pixel
Texture2D<float4> Mid : register(t0);
RWTexture2D<uint> Out : register(u0);

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (any(id.xy >= Quarter(R))) return;
    uint seed = Empty;
    float closest = 1e20f;
    [loop] for (int y = 0; y < 4; y++) {
        [loop] for (int x = 0; x < 4; x++) {
            const int2 p = int2(id.xy) * 4 + int2(x, y);
            if (!InRender(p)) continue;
            const float4 m = Mid.Load(int3(p, 0));
            if (m.w > 1.5f && m.z < closest) { closest = m.z; seed = Pack(p); }
        }
    }
    Out[id.xy] = seed;
}

// ---------------------------------------------------------------------------
#elif PASS == 6 || PASS == 7  // SHADOW_FLOOD (per 4x4), SHADOW (per pixel)
Texture2D<uint> In : register(t0);
Texture2D<float4> Mid : register(t1);
Texture2D<float> ShadowPrev : register(t2);
Texture2D<float> ShadowCur : register(t3);
Texture2D<float> DepthCur : register(t4);
Texture2D<float2> VecCur : register(t5);
Texture2D<float2> VehicleMotion : register(t6);  // per 8x8
#if PASS == 6
RWTexture2D<uint> Out : register(u0);
#else
RWTexture2D<float4> Out : register(u0);  // motion, distance, kind: 2 vehicle, 1 its shadow
#endif

float ShadowAt(Texture2D<float> t, int2 p)
{
    uint2 size;
    t.GetDimensions(size.x, size.y);
    return t.Load(int3(min(uint2((float2(p) + 0.5f) * float2(size) / float2(R)), size - 1), 0));
}

// The vehicles' motion on the whole, around render pixel p.
float2 Around(int2 p)
{
    const float2 f = clamp((float2(p) + 0.5f) / 8.0f - 0.5f, 0.0f, float2(Eighth(R)) - 1.001f);
    const int2 a = int2(f);
    const float2 w = f - float2(a);
    const float2 top = lerp(VehicleMotion.Load(int3(a, 0)), VehicleMotion.Load(int3(a + int2(1, 0), 0)), w.x);
    const float2 low = lerp(VehicleMotion.Load(int3(a + int2(0, 1), 0)), VehicleMotion.Load(int3(a + int2(1, 1), 0)), w.x);
    return lerp(top, low, w.y);
}

// The motion the shadow of the vehicle pixel s has at c: the one around c
// where it is much the one around s (so no seam where the nearest vehicle
// pixel changes), else the one around s.
float2 Carried(int2 c, int2 s)
{
    const float2 here = Around(c);
    const float2 there = Around(s);
    return there + (here - there) * saturate(2.0f - length(here - there) / 24.0f);
}

// Whether the pixel c lies in the shadow that moves with the vehicle pixel s.
bool Casts(int2 c, int2 s)
{
    const float4 m = Mid.Load(int3(s, 0));
    // beside a vehicle going quite another way, whose it is cannot be told
    if (length(Around(c) - Around(s)) >= 48.0f) return false;
    const float2 v = Carried(c, s);
    const int2 a = int2(floor(float2(c) + 0.5f * v + 0.5f));
    const int2 b = int2(floor(float2(c) - 0.5f * v + 0.5f));
    const bool in_a = InRender(a);
    const bool in_b = InRender(b);
    if (!in_a && !in_b) return false;
    if (in_a && ShadowAt(ShadowPrev, a) >= 0.5f) return false;
    if (in_b && ShadowAt(ShadowCur, b) >= 0.5f) return false;
    // the ground at c, found along its own motion
    const int2 g = ClampRender(int2(floor(float2(c) - 0.5f * Motion(VecCur, c) + 0.5f)));
    const float3 gap = Space(float2(c), ViewZ(DepthCur.Load(int3(g, 0)))) - Space(float2(s), m.z);
    return dot(gap, gap) <= ShadowReach * ShadowReach;
}

#if PASS == 6
[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    const uint2 q = Quarter(R);
    if (any(id.xy >= q)) return;
    const int2 cell = int2(id.xy);
    const int2 c = ClampRender(cell * 4 + 2);
    uint best = In.Load(int3(cell, 0));
    float far = best == Empty ? 1e20f : Dist2(c, Unpack(best));
    uint refused = Empty;  // the last seed refused here: neighbours often share it
    [loop] for (int y = -1; y <= 1; y++) {
        [loop] for (int x = -1; x <= 1; x++) {
            const int2 n = cell + int2(x, y);
            if (any(n < 0) || any(n >= int2(q))) continue;
            const uint s = In.Load(int3(n, 0));
            if (s == Empty || s == best || s == refused) continue;
            const float d = Dist2(c, Unpack(s));
            if (d >= far || HasShadow == 0) continue;
            if (Casts(c, Unpack(s))) { far = d; best = s; }
            else refused = s;
        }
    }
    Out[cell] = best;
}
#else
[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (any(id.xy >= R)) return;
    const int2 p = int2(id.xy);
    float4 result = Mid.Load(int3(p, 0));
    if (result.w < 1.5f) {
        result = 0.0f;
        uint best = Empty;
        float far = 1e20f;
        [loop] for (int y = -1; y <= 1; y++) {
            [loop] for (int x = -1; x <= 1; x++) {
                const int2 n = p / 4 + int2(x, y);
                if (any(n < 0) || any(n >= int2(Quarter(R)))) continue;
                const uint s = In.Load(int3(n, 0));
                if (s == Empty || s == best) continue;
                const float d = Dist2(p, Unpack(s));
                if (d < far && HasShadow != 0 && Casts(p, Unpack(s))) { far = d; best = s; }
            }
        }
        if (best != Empty)
            result = float4(Carried(p, Unpack(best)), Mid.Load(int3(Unpack(best), 0)).z, 1.0f);
    }
    Out[p] = result;
}
#endif

// ---------------------------------------------------------------------------
#elif PASS == 8  // SEEDS_LAYER
Texture2D<float4> Layer : register(t0);
RWTexture2D<uint> Seeds : register(u0);

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (any(id.xy >= R)) return;
    Seeds[id.xy] = Layer.Load(int3(id.xy, 0)).w > 0.5f ? Pack(int2(id.xy)) : Empty;
}

// ---------------------------------------------------------------------------
#elif PASS == 9  // SPREAD: the layer's motion carried out, its distance, the pixel's own kind
Texture2D<uint> Seeds : register(t0);
Texture2D<float4> Layer : register(t1);
RWTexture2D<float4> Out : register(u0);

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (any(id.xy >= R)) return;
    const int2 p = int2(id.xy);
    const uint s = Seeds.Load(int3(p, 0));
    float4 result = float4(0.0f, 0.0f, 10000.0f, 0.0f);
    if (s != Empty) {
        const int2 q = Unpack(s);
        result = float4(Layer.Load(int3(q, 0)).xy, sqrt(Dist2(p, q)), Layer.Load(int3(p, 0)).w);
    }
    Out[p] = result;
}

// ---------------------------------------------------------------------------
#elif PASS == 10  // MASKS: x, y: held by a vehicle or its shadow in the previous, current frame; z: near the layer; w: vehicle
Texture2D<float4> Spread : register(t0);
Texture2D<uint2> StencilPrev : register(t1);
Texture2D<uint2> StencilCur : register(t2);
Texture2D<float> ShadowPrev : register(t3);
Texture2D<float> ShadowCur : register(t4);
RWTexture2D<unorm float4> Out : register(u0);

float ShadowAt(Texture2D<float> t, int2 p)
{
    uint2 size;
    t.GetDimensions(size.x, size.y);
    return t.Load(int3(min(uint2((float2(p) + 0.5f) * float2(size) / float2(R)), size - 1), 0));
}

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (any(id.xy >= R)) return;
    const int2 p = int2(id.xy);
    const float4 s = Spread.Load(int3(p, 0));
    const bool reach = HasShadow != 0 && s.z <= 8.0f;
    const bool held_prev = IsVehicle(StencilPrev.Load(int3(p, 0)).g) || (reach && ShadowAt(ShadowPrev, p) < 0.5f);
    const bool held_cur = IsVehicle(StencilCur.Load(int3(p, 0)).g) || (reach && ShadowAt(ShadowCur, p) < 0.5f);
    Out[p] = float4(held_prev, held_cur, s.z <= 12.0f, s.w > 1.5f);
}

// ---------------------------------------------------------------------------
#elif PASS >= 11 && PASS <= 14  // MAX_H, MAX_V, BLUR_H, BLUR_V
Texture2D<float4> In : register(t0);
RWTexture2D<unorm float4> Out : register(u0);

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (any(id.xy >= R)) return;
    const int2 p = int2(id.xy);
#if PASS == 11 || PASS == 13
    const int2 along = int2(1, 0);
#else
    const int2 along = int2(0, 1);
#endif
    float4 result = In.Load(int3(p, 0));
#if PASS <= 12
    [loop] for (int i = -4; i <= 4; i++)
        result.xy = max(result.xy, In.Load(int3(ClampRender(p + along * i), 0)).xy);
#else
    float4 sum = 0.0f;
    [loop] for (int i = -18; i <= 18; i++) {
        const float4 v = In.Load(int3(ClampRender(p + along * i), 0));
        const float far = abs(i);
        sum.xy += v.xy * (max(7.0f - far, 0.0f) / 49.0f);
        sum.z += v.z * ((19.0f - far) / 361.0f);
        sum.w += far <= 1.0f ? v.w / 3.0f : 0.0f;
    }
    result = sum;
#endif
    Out[p] = result;
}

// ---------------------------------------------------------------------------
#elif PASS == 15  // ROAD_SEEDS: where the road shows, its column for the two sides' searches
Texture2D<uint2> StencilCur : register(t0);
RWTexture2D<uint> Out : register(u0);

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (any(id.xy >= R)) return;
    const int2 p = int2(id.xy);
    bool hole = false;
    [loop] for (int y = -2; y <= 2; y++) {
        const int reach = 2 - abs(y);
        [loop] for (int x = -reach; x <= reach; x++)
            hole = hole || IsVehicle(StencilCur.Load(int3(ClampRender(p + int2(x, y)), 0)).g);
    }
    // low half: the column + 1, high half: R.x - the column, both grown by max
    Out[p] = hole ? 0u : uint(p.x + 1) | ((R.x - uint(p.x)) << 16);
}

// ---------------------------------------------------------------------------
#elif PASS == 31  // ROAD_SPREAD: the nearest road column to each side, in doubling steps
Texture2D<uint> In : register(t0);
RWTexture2D<uint> Out : register(u0);

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (any(id.xy >= R)) return;
    const int2 p = int2(id.xy);
    const uint own = In.Load(int3(p, 0));
    uint left = own & 0xffffu;
    uint right = own >> 16;
    if (id.x >= Step) left = max(left, In.Load(int3(p - int2(Step, 0), 0)) & 0xffffu);
    if (id.x + Step < R.x) right = max(right, In.Load(int3(p + int2(Step, 0), 0)) >> 16);
    Out[p] = left | (right << 16);
}

// ---------------------------------------------------------------------------
#elif PASS == 16  // ROAD: the road's motion, filled along rows under the vehicles
Texture2D<uint> Near_ : register(t0);
Texture2D<float2> VecCur : register(t1);
Texture2D<float> DepthCur : register(t2);
RWTexture2D<float2> Road : register(u0);

bool Apart(float a, float b) { return abs(a - b) > 0.2f * min(a, b); }

// A road pixel's motion. Foliage is drawn as a screen door, pixels of what is
// behind between its own, and taken pixel by pixel it moves in dots: where the
// depth along the row or column through p goes apart twice or more within two
// pixels, the pixels around p move as one, as the nearest surface there where
// it holds enough of them. At one edge alone each keeps its own motion, which
// would else draw a line along every solid outline. (None of the pixels read is
// a vehicle's, ROAD_SEEDS.)
float2 Front(int2 p)
{
    float row[5];
    float column[5];
    [unroll] for (int i = 0; i < 5; i++) {
        row[i] = ViewZ(DepthCur.Load(int3(ClampRender(p + int2(i - 2, 0)), 0)));
        column[i] = ViewZ(DepthCur.Load(int3(ClampRender(p + int2(0, i - 2)), 0)));
    }
    int across = 0;
    int down = 0;
    [unroll] for (int j = 0; j < 4; j++) {
        across += Apart(row[j], row[j + 1]) ? 1 : 0;
        down += Apart(column[j], column[j + 1]) ? 1 : 0;
    }
    if (across < 2 && down < 2) return Motion(VecCur, p);
    float z[13];
    int2 at[13];
    int n = 0;
    int front = 0;
    int back = 0;
    [unroll] for (int y = -2; y <= 2; y++) {
        const int reach = 2 - abs(y);
        [unroll] for (int x = -reach; x <= reach; x++) {
            at[n] = ClampRender(p + int2(x, y));
            z[n] = ViewZ(DepthCur.Load(int3(at[n], 0)));
            if (z[n] < z[front]) front = n;
            if (z[n] > z[back]) back = n;
            n++;
        }
    }
    int near_ones = 0;
    [unroll] for (int k = 0; k < 13; k++) near_ones += Apart(z[k], z[front]) ? 0 : 1;
    // a stray pixel or two before the background is left to it
    return Motion(VecCur, at[near_ones >= 3 ? front : back]);
}

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (any(id.xy >= R)) return;
    const int2 p = int2(id.xy);
    const uint s = Near_.Load(int3(p, 0));
    const uint left = s & 0xffffu;
    const uint right = s >> 16;
    float2 v;
    if (left == id.x + 1) {
        v = Front(p);
    } else {
        const int l = int(left) - 1;
        const int r = int(R.x) - int(right);
        if (left != 0 && right != 0)
            v = lerp(Front(int2(l, p.y)), Front(int2(r, p.y)), float(p.x - l) / max(float(r - l), 1.0f));
        else if (left != 0)
            v = Front(int2(l, p.y));
        else if (right != 0)
            v = Front(int2(r, p.y));
        else
            v = Motion(VecCur, p);
    }
    Road[p] = v;
}

// ---------------------------------------------------------------------------
#elif PASS == 17  // VIGNETTE: its strength, fitted to this pair of frames
Texture2D<float4> ColorPrev : register(t0);
Texture2D<float4> ColorCur : register(t1);
Texture2D<float2> VecCur : register(t2);
RWTexture2D<float> Strength : register(u0);

static const uint Across = 96;
static const uint Down = 54;
groupshared int Sxy;
groupshared int Sxx;
groupshared float Fitted;

[numthreads(64, 1, 1)]
void main(uint3 id : SV_GroupThreadID)
{
    if (id.x == 0) Fitted = 0.0f;
    [unroll] for (int round_ = 0; round_ < 3; round_++) {
        if (id.x == 0) { Sxy = 0; Sxx = 0; }
        GroupMemoryBarrierWithGroupSync();
        const float k = Fitted;
        [loop] for (uint i = id.x; i < Across * Down; i += 64) {
            const float2 g = (float2(i % Across, i / Across) + 0.5f) * float2(D) / float2(Across, Down);
            const int2 r = ClampRender(int2(g * float2(R) / float2(D)));
            const float2 v = Motion(VecCur, r) * float2(D) / float2(R);
            const float2 a = g + v;
            if (!(all(a > 0.0f) && all(a < float2(D) - 1.0f) && length(v) > 16.0f)) continue;
            const float3 weights = float3(0.2126f, 0.7152f, 0.0722f);
            const float now = dot(ColorCur.Load(int3(int2(g), 0)).rgb, weights);
            const float before = dot(ColorPrev.Load(int3(int2(a), 0)).rgb, weights);
            if (now <= 0.02f || before <= 0.02f) continue;
            const float y = log(before / now);
            if (abs(y) >= 0.8f) continue;
            const float x = Shape(a) - Shape(g);
            const float w = 1.0f / max(abs(y - k * x) / 0.08f, 1.0f);
            int unused;
            InterlockedAdd(Sxy, int(round(w * x * y * 100000.0f)), unused);
            InterlockedAdd(Sxx, int(round(w * x * x * 100000.0f)), unused);
        }
        GroupMemoryBarrierWithGroupSync();
        if (id.x == 0) Fitted = clamp((Sxy / 100000.0f) / max(Sxx / 100000.0f, 0.001f), -2.0f, 0.0f);
        GroupMemoryBarrierWithGroupSync();
    }
    if (id.x == 0) Strength[uint2(0, 0)] = Fitted;
}

// ---------------------------------------------------------------------------
#elif PASS == 18 || PASS == 23  // NEED, COMPOSE
#if PASS == 18
Texture2D<float4> Masks : register(t0);
Texture2D<float2> Road : register(t1);
Texture2D<float4> Anchor : register(t2);  // w: 1 while the player drives
RWTexture2D<unorm float> Out : register(u0);
#else
Texture2D<float4> ColorPrev : register(t0);
Texture2D<float4> ColorCur : register(t1);
Texture2D<float4> Generated : register(t2);
Texture2D<float4> Masks : register(t3);
Texture2D<float2> Road : register(t4);
Texture2D<float4> Spread : register(t5);
Texture2D<float> Need : register(t6);
Texture2D<float> Strength : register(t7);
Texture2D<float4> NoHud : register(t8);
Texture2D<float4> Others : register(t9);  // FOREIGN, spread
RWTexture2D<unorm float4> Out : register(u0);
#endif

// The mask's part `which` met by the road's lookup q of the pixel p, eased
// along the lookup's way.
float Meets(uint which, float2 q, float2 p)
{
    const float2 way = q - p;
    float sum = 0.0f;
    [unroll] for (int i = -3; i <= 3; i++) {
        if (i == 0) continue;
        const float t = 0.2f * i;
        sum += At4(Masks, q + t * way)[which] * (1.0f - abs(t));
    }
    return max(At4(Masks, q)[which], sum / 3.6f);
}

#if PASS == 18
static const float Ground = 0.58f;  // of the picture's height

bool Needed(float2 p)
{
    const float4 m = At4(Masks, p);
    if (any(m > 0.01f)) return true;
    const float2 h = 0.5f * At2(Road, p) * float2(D) / float2(R);
    // (the screen's edges too: the own vehicle's long shadow reaches into them,
    // and left to AMD there it shakes where the two pictures meet)
    if (!InPicture(p + h) || !InPicture(p - h)) return true;
    return Meets(0, p + h, p) > 0.01f || Meets(1, p - h, p) > 0.01f;
}

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (any(id.xy >= Quarter(D))) return;
    const float2 base = float2(id.xy) * 4.0f;
    // nothing on foot
    if (Anchor.Load(int3(0, 0, 0)).w < 0.5f) {
        Out[id.xy] = 0.0f;
        return;
    }
    // The whole of the road below, in one picture: patches of AMD's left in it
    // between the vehicle's surroundings and the screen's edges showed as
    // square corners that moved with the speed.
    const bool need = base.y > Ground * float(D.y) || Needed(base + float2(0.5f, 0.5f)) || Needed(base + float2(2.5f, 0.5f))
        || Needed(base + float2(0.5f, 2.5f)) || Needed(base + float2(2.5f, 2.5f));
    Out[id.xy] = need ? 1.0f : 0.0f;
}
#else
// 1 well inside the picture, 0 off it; the further the lookup went, the wider.
float Ramp(float2 q, float2 p)
{
    if (!InPicture(q)) return 0.0f;
    const float wide = clamp(1.2f * length(q - p), 128.0f, 384.0f);
    const float2 to = min(q, float2(D) - 1.0f - q);
    return saturate(min(to.x, to.y) / wide);
}

float Inside(float2 q, float2 p) { return InPicture(q) ? 0.002f + Ramp(q, p) : 0.0f; }

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (any(id.xy >= D)) return;
    const int2 at = int2(id.xy);
    const float2 p = float2(at);
    const float4 generated = Generated.Load(int3(at, 0));
    float over = saturate(At1(Need, p));
    // never under the interface
    if (over > 0.0f && HasHud != 0
        && any(abs(NoHud.Load(int3(at, 0)).rgb - ColorCur.Load(int3(at, 0)).rgb) > 1.5f / 255.0f))
        over = 0.0f;
    if (over <= 0.0f) {
        Out[at] = generated;
        return;
    }
    const float strength = Strength.Load(int3(0, 0, 0));
    const float here = Shape(p);
    // a sample from q, lit as the vignette lights this spot
    #define LIT(t, q) (At4(t, q).rgb * exp(clamp(strength * (here - Shape(clamp(q, 0.0f, float2(D) - 1.0f))), -0.6f, 0.6f)))
    const float2 scale = float2(D) / float2(R);

    // the road, along its own motion, keeping off vehicles and their shadows
    const float2 h = 0.5f * At2(Road, p) * scale;
    const float2 a = p + h;
    const float2 b = p - h;
    const float3 from_prev = LIT(ColorPrev, a);
    const float3 from_cur = LIT(ColorCur, b);
    float fa = saturate(1.0f - 1.1f * Meets(0, a, p));
    float fb = saturate(1.0f - 1.1f * Meets(1, b, p));
    fa = Inside(a, p) * fa * fa;
    fb = Inside(b, p) * fb * fb;
    const float3 still = 0.5f * (ColorPrev.Load(int3(at, 0)).rgb + ColorCur.Load(int3(at, 0)).rgb);
    float3 ours = (from_prev * fa + from_cur * fb) / max(fa + fb, 1e-6f);
    ours = lerp(still, ours, saturate((fa + fb) / 0.8f));

    // the vehicles and their shadows, along the vehicle's motion
    const float2 h2 = 0.5f * At4(Spread, p).xy * scale;
    const float2 a2 = p + h2;
    const float2 b2 = p - h2;
    const float3 layer_prev = LIT(ColorPrev, a2);
    const float3 layer_cur = LIT(ColorCur, b2);
    const float ia = Inside(a2, p);
    const float ib = Inside(b2, p);
    const float ga = ia * (0.02f + At4(Masks, a2).x);
    const float gb = ib * (0.02f + At4(Masks, b2).y);
    const float3 body = (layer_prev * ga + layer_cur * gb) / max(ga + gb, 1e-6f);
    const float3 shade = (layer_prev * ia + layer_cur * ib) / max(ia + ib, 1e-6f);
    const float4 m = At4(Masks, p);
    ours = lerp(ours, shade, saturate(m.z * 1.3f));
    ours = lerp(ours, body, saturate((m.w - 0.25f) * 2.0f));

    // AMD's where another vehicle or a person is, or ours would be taken from
    // one: the road's lookups know nothing of them and would draw them twice
    const float4 there = At4(Others, p);
    const float met = max(max(there.x, there.y), max(At4(Others, a).x, At4(Others, b).y));
    over *= 1.0f - saturate(met * 1.5f) * (1.0f - saturate(m.w * 2.0f));

    Out[at] = float4(lerp(generated.rgb, ours, over), generated.a);
}
#endif

// ---------------------------------------------------------------------------
#elif PASS >= 19 && PASS <= 22  // NEED_MAX_H, NEED_MAX_V, NEED_BLUR_H, NEED_BLUR_V
Texture2D<float> In : register(t0);
RWTexture2D<unorm float> Out : register(u0);

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    const int2 size = int2(Quarter(D));
    if (any(int2(id.xy) >= size)) return;
    const int2 p = int2(id.xy);
#if PASS == 19 || PASS == 21
    const int2 along = int2(1, 0);
#else
    const int2 along = int2(0, 1);
#endif
    float result = 0.0f;
    [loop] for (int i = -10; i <= 10; i++) {
        const float v = In.Load(int3(clamp(p + along * i, int2(0, 0), size - 1), 0));
#if PASS <= 20
        result = max(result, v);
#else
        result += v * ((11.0f - abs(i)) / 121.0f);
#endif
    }
    Out[p] = result;
}

// ---------------------------------------------------------------------------
#elif PASS == 24  // FILL: a pixel with vehicle on both sides of it, close, is vehicle
Texture2D<float4> In : register(t0);
RWTexture2D<float4> Out : register(u0);

// The first vehicle pixel from p along `way`: its distance (1000: none).
int Along(int2 p, int2 way, out float4 found)
{
    found = 0.0f;
    [loop] for (int d = 1; d <= Slit; d++) {
        const int2 q = p + way * d;
        if (!InRender(q)) break;
        const float4 m = In.Load(int3(q, 0));
        if (m.w > 1.5f) { found = m; return d; }
    }
    return 1000;
}

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (any(id.xy >= R)) return;
    const int2 p = int2(id.xy);
    float4 result = In.Load(int3(p, 0));
    if (result.w < 1.5f) {
        const int2 ways[4] = { int2(1, 0), int2(0, 1), int2(1, 1), int2(-1, 1) };
        int best = 1000;
        [loop] for (int i = 0; i < 4; i++) {
            float4 one;
            float4 other;
            const int near_one = Along(p, ways[i], one);
            const int near_other = Along(p, -ways[i], other);
            if (near_one == 1000 || near_other == 1000) continue;
            if (near_other < best) { best = near_other; result = other; }
            if (near_one < best) { best = near_one; result = one; }
        }
    }
    Out[p] = result;
}

// ---------------------------------------------------------------------------
#elif PASS == 25  // CELLS: per 8x8, the vehicle pixels' motion summed and their count
Texture2D<float4> Mid : register(t0);
RWTexture2D<float4> Out : register(u0);

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (any(id.xy >= Eighth(R))) return;
    float4 sum = 0.0f;
    [loop] for (int y = 0; y < 8; y++) {
        [loop] for (int x = 0; x < 8; x++) {
            const int2 p = int2(id.xy) * 8 + int2(x, y);
            if (!InRender(p)) continue;
            const float4 m = Mid.Load(int3(p, 0));
            if (m.w > 1.5f) sum += float4(m.xy, 1.0f, 0.0f);
        }
    }
    Out[id.xy] = sum;
}

// ---------------------------------------------------------------------------
#elif PASS >= 26 && PASS <= 29  // CELLS_FINE_H, _V (6 cells), CELLS_WIDE_H, _V (24 cells)
Texture2D<float4> In : register(t0);
RWTexture2D<float4> Out : register(u0);

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    const int2 size = int2(Eighth(R));
    if (any(int2(id.xy) >= size)) return;
#if PASS == 26 || PASS == 28
    const int2 along = int2(1, 0);
#else
    const int2 along = int2(0, 1);
#endif
#if PASS <= 27
    const int reach = 6;
    const float whole = 49.0f;
#else
    const int reach = 24;
    const float whole = 625.0f;
#endif
    float4 sum = 0.0f;
    [loop] for (int i = -reach; i <= reach; i++)
        sum += In.Load(int3(clamp(int2(id.xy) + along * i, int2(0, 0), size - 1), 0)) * ((reach + 1 - abs(i)) / whole);
    Out[id.xy] = sum;
}

// ---------------------------------------------------------------------------
#elif PASS == 30  // FIELD: the vehicles' motion on the whole, the close ones' where there are any
Texture2D<float4> Fine : register(t0);
Texture2D<float4> Wide : register(t1);
RWTexture2D<float2> Out : register(u0);

[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID)
{
    if (any(id.xy >= Eighth(R))) return;
    const float4 fine = Fine.Load(int3(id.xy, 0));
    const float4 wide = Wide.Load(int3(id.xy, 0));
    Out[id.xy] = lerp(wide.xy / max(wide.z, 1e-6f), fine.xy / max(fine.z, 1e-6f), saturate(fine.z / 2.0f));
}
#endif
