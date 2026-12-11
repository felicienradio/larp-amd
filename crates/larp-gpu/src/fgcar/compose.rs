//! The vehicle pass (`compose.hlsl`), after FSR 3.1's generation of one frame:
//! over AMD's generated frame, where a vehicle, its sun shadow or a lookup off
//! the screen is involved, a halfway picture made by us from both real frames,
//! every vehicle's. It keeps the previous frame's picture, depth, motion
//! vectors and sun shadow.
//!
//! The sun shadow is the title's own mask, the R8 target of
//! `CS_ShadowRenderTiledCascades` (0 shadow, 1 lit), read at the present.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;

use crate::host::transition;
use crate::resource::HostTexture;

const SOURCE: &str = include_str!("compose.hlsl");

/// `CS_ShadowRenderTiledCascades`: the sun's cascaded shadows, per screen tile.
pub(crate) const SHADOW_SHADER: &str = "191ecaed66eea3b1";
/// The entry of its table of views the mask is written through (byte 0x7e0).
pub(crate) const SHADOW_ENTRY: u32 = 0x7e0 / 32;

/// The shader's PASS numbers.
mod pass {
    pub const CLEAR: usize = 0;
    pub const SPLAT: usize = 1;
    pub const SEEDS_SPLAT: usize = 2;
    pub const FLOOD_NEAREST: usize = 3;
    pub const MID: usize = 4;
    pub const COARSE: usize = 5;
    pub const SHADOW_FLOOD: usize = 6;
    pub const SHADOW: usize = 7;
    pub const SEEDS_LAYER: usize = 8;
    pub const SPREAD: usize = 9;
    pub const MASKS: usize = 10;
    pub const MAX_H: usize = 11;
    pub const MAX_V: usize = 12;
    pub const BLUR_H: usize = 13;
    pub const BLUR_V: usize = 14;
    pub const ROAD_SEEDS: usize = 15;
    pub const ROAD: usize = 16;
    pub const VIGNETTE: usize = 17;
    pub const NEED: usize = 18;
    pub const NEED_MAX_H: usize = 19;
    pub const NEED_MAX_V: usize = 20;
    pub const NEED_BLUR_H: usize = 21;
    pub const NEED_BLUR_V: usize = 22;
    pub const COMPOSE: usize = 23;
    pub const FILL: usize = 24;
    pub const CELLS: usize = 25;
    pub const CELLS_FINE_H: usize = 26;
    pub const CELLS_FINE_V: usize = 27;
    pub const CELLS_WIDE_H: usize = 28;
    pub const CELLS_WIDE_V: usize = 29;
    pub const FIELD: usize = 30;
    pub const ROAD_SPREAD: usize = 31;
    pub const ABOARD: usize = 32;
    pub const OWN_ANCHOR: usize = 33;
    pub const OWN_SPLIT: usize = 34;
    pub const FOREIGN_SPLAT: usize = 35;
    pub const FOREIGN: usize = 36;
    pub const COUNT: usize = 37;
}

/// Our textures, by place in [`Compose::own`].
mod own {
    pub const SPLAT_CUR: usize = 0;
    pub const SPLAT_PREV: usize = 1;
    pub const SEEDS_A: usize = 2;
    pub const SEEDS_B: usize = 3;
    pub const COARSE_A: usize = 4;
    pub const COARSE_B: usize = 5;
    pub const MID: usize = 6;
    pub const LAYER: usize = 7;
    pub const SPREAD: usize = 8;
    pub const MASKS_A: usize = 9;
    pub const MASKS_B: usize = 10;
    pub const ROAD_A: usize = 11;
    pub const ROAD: usize = 12;
    pub const STRENGTH: usize = 13;
    pub const NEED_A: usize = 14;
    pub const NEED_B: usize = 15;
    pub const OUT: usize = 16;
    pub const MID_RAW: usize = 17;
    pub const CELLS_RAW: usize = 18;
    pub const CELLS_TMP: usize = 19;
    pub const CELLS_FINE: usize = 20;
    pub const CELLS_WIDE: usize = 21;
    pub const FIELD: usize = 22;
    pub const ROAD_B: usize = 23;
    /// The stencil's value where a pixel is the player's own vehicle's
    /// ([`super::pass::OWN_SPLIT`]).
    pub const BODY_PREV: usize = 24;
    pub const BODY_CUR: usize = 25;
    /// ... where it is any vehicle's ([`super::pass::ABOARD`]).
    pub const ANY_PREV: usize = 26;
    pub const ANY_CUR: usize = 27;
    pub const ANCHOR: usize = 28;
    /// Other vehicles and people ([`super::pass::FOREIGN`]), spread.
    pub const OTHERS_A: usize = 29;
    pub const OTHERS_B: usize = 30;
}

/// t0-t9 and u0-u1.
const SRVS: u32 = 10;
const UAVS: u32 = 2;
const TABLE: u32 = SRVS + UAVS;
/// A ring of tables, each in use until its list has run; a frame takes about 110.
const TABLES: u32 = 2048;
/// Rounds of the nearest-seed flood, steps halving to 1: for the splat's
/// (to 128 pixels) and the layer's (to 16: only its surroundings are asked).
const NEAREST_ROUNDS: u32 = 8;
const AROUND_ROUNDS: u32 = 5;
/// Rounds of the shadow's flood over its 4x4 cells, a cell a round. Longer
/// steps jump gaps and take the scene's own shadows for a vehicle's.
const SHADOW_ROUNDS: usize = 64;
/// Rounds of the road's search along rows: to 1023 pixels.
const ROAD_ROUNDS: u32 = 10;

const REST: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;
const WRITE: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_UNORDERED_ACCESS;

#[repr(C)]
#[derive(Clone, Copy)]
struct Settings {
    render: [u32; 2],
    size: [u32; 2],
    vectors_size: [u32; 2],
    motion_scale: [f32; 2],
    focal: f32,
    near: f32,
    far: f32,
    inverted: u32,
    step: u32,
    has_hud: u32,
    has_shadow: u32,
}
const SETTINGS: u32 = (size_of::<Settings>() / 4) as u32;
const _: () = assert!(size_of::<Settings>() == 60);

/// The masks written since the last present, one of each shape, newest last:
/// a view of another size may run the same program.
static TITLE: Mutex<Vec<Arc<HostTexture>>> = Mutex::new(Vec::new());

/// Whether the dispatch of the program `hash` writes the mask the pass reads.
pub(crate) fn wants(hash: &str) -> bool {
    super::vehicle_on() && hash.eq_ignore_ascii_case(SHADOW_SHADER)
}

/// Whether `texture` can be the sun shadow's mask.
pub(crate) fn is_mask(texture: &ID3D12Resource) -> bool {
    // SAFETY: a live resource.
    let d = unsafe { texture.GetDesc() };
    d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
        && d.SampleDesc.Count == 1
        && d.DepthOrArraySize == 1
        && d.MipLevels == 1
        && d.Width >= 640
        && matches!(d.Format, DXGI_FORMAT_R8_UNORM | DXGI_FORMAT_R8_TYPELESS)
}

/// The pass was dispatched with `copy` as its mask's target.
pub(crate) fn shadow_written(copy: &Arc<HostTexture>) {
    if is_mask(&copy.texture) {
        let mut written = TITLE.lock().unwrap_or_else(|e| e.into_inner());
        written.retain(|old| shape(&old.texture) != shape(&copy.texture));
        if written.len() >= 4 {
            written.remove(0);
        }
        written.push(copy.clone());
    }
}

/// The mask of the render size written since the last call, if any.
pub(crate) fn take_shadow(render: [u32; 2]) -> Option<Arc<HostTexture>> {
    let written = std::mem::take(&mut *TITLE.lock().unwrap_or_else(|e| e.into_inner()));
    let found = written.iter().rev().find(|copy| sized(&copy.texture, render)).cloned();
    if let (None, Some(other)) = (&found, written.last()) {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            let (width, height, _) = shape(&other.texture);
            tracing::warn!(
                "FSR frame generation vehicle pass: a sun shadow of {width}x{height}, not the render size; \
                 left out (said once)"
            );
        }
    }
    found
}

fn sized(texture: &ID3D12Resource, size: [u32; 2]) -> bool {
    let (width, height, _) = shape(texture);
    width == u64::from(size[0]) && height == size[1]
}

/// This frame's sun shadow.
pub(crate) enum Shadow<'a> {
    None,
    /// The title's texture, as it is at the present.
    Title(&'a HostTexture),
    /// A texture at rest in [`REST`].
    #[cfg_attr(not(test), allow(dead_code))]
    Plain(&'a ID3D12Resource),
}

/// One generated frame's inputs.
pub(crate) struct Frame<'a> {
    /// The current real frame, in [`REST`].
    pub color: &'a ID3D12Resource,
    /// AMD's generated frame, in unordered access; ours is written over it.
    pub generated: &'a ID3D12Resource,
    /// In [`REST`].
    pub depth: &'a ID3D12Resource,
    /// In [`REST`].
    pub vectors: &'a ID3D12Resource,
    /// The current frame without the interface, in [`REST`].
    pub hudless: Option<&'a ID3D12Resource>,
    pub shadow: Shadow<'a>,
    pub size: [u32; 2],
    pub render: [u32; 2],
    pub vectors_size: [u32; 2],
    pub vectors_scale: [f32; 2],
    pub depth_inverted: bool,
    pub planes: [f32; 2],
    /// Vertical field of view, in radians.
    pub fov: f32,
    /// The previous frame is not this one's predecessor.
    pub reset: bool,
    /// The title's frame count: a gap also loses the previous frame.
    pub number: u64,
}

struct Shared {
    root: ID3D12RootSignature,
    pipelines: Vec<ID3D12PipelineState>,
    views: ID3D12DescriptorHeap,
    cpu: usize,
    gpu: u64,
    step: u32,
    next: AtomicU32,
}

// SAFETY: D3D12 objects are free-threaded.
unsafe impl Send for Shared {}
// SAFETY: as above.
unsafe impl Sync for Shared {}

static SHARED: OnceLock<Result<Shared, String>> = OnceLock::new();

fn shared(device: &ID3D12Device) -> Result<&'static Shared, String> {
    SHARED.get_or_init(|| Shared::new(device)).as_ref().map_err(Clone::clone)
}

/// Whether the pass's programs are built. The first call starts building them
/// on a thread of their own: it takes over a second, which no present is to
/// wait for.
pub(crate) fn prepared() -> bool {
    if SHARED.get().is_some() {
        return true;
    }
    static STARTED: AtomicBool = AtomicBool::new(false);
    if !STARTED.swap(true, Relaxed) {
        let spawned = std::thread::Builder::new().name("fg vehicle shaders".to_owned()).spawn(|| {
            if let Some(host) = crate::host::host() {
                // A failure is kept, and said by the pass that asks next.
                let _ = shared(&host.device);
            }
        });
        if spawned.is_err() {
            STARTED.store(false, Relaxed);
        }
    }
    false
}

impl Shared {
    fn new(device: &ID3D12Device) -> Result<Shared, String> {
        let range = |kind, count, at| D3D12_DESCRIPTOR_RANGE {
            RangeType: kind,
            NumDescriptors: count,
            BaseShaderRegister: 0,
            RegisterSpace: 0,
            OffsetInDescriptorsFromTableStart: at,
        };
        let ranges = [
            range(D3D12_DESCRIPTOR_RANGE_TYPE_SRV, SRVS, 0),
            range(D3D12_DESCRIPTOR_RANGE_TYPE_UAV, UAVS, SRVS),
        ];
        let params = [
            crate::host::root_param_constants(0, SETTINGS),
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                        NumDescriptorRanges: ranges.len() as u32,
                        pDescriptorRanges: ranges.as_ptr(),
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            },
        ];
        let root = crate::host::root_signature_from_params(device, &params)
            .map_err(|e| format!("its root signature ({e})"))?;
        let kind = D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV;
        // SAFETY: plain creation.
        let views: ID3D12DescriptorHeap = unsafe {
            device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: kind,
                NumDescriptors: TABLE * TABLES,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                NodeMask: 0,
            })
        }
        .map_err(|e| format!("its heap ({e})"))?;
        let mut pipelines = Vec::with_capacity(pass::COUNT);
        for which in 0..pass::COUNT {
            let source = format!("#define PASS {which}\n{SOURCE}");
            let code = crate::host::compile(&source, windows::core::s!("main"), windows::core::s!("cs_5_1"))
                .map_err(|e| format!("its pass {which} did not compile ({e})"))?;
            // SAFETY: the description points at the live code and root signature through the call.
            let pso = unsafe {
                device.CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: std::mem::transmute_copy(&root),
                    CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                    ..Default::default()
                })
            }
            .map_err(|e| format!("its pass {which}'s pipeline ({e})"))?;
            pipelines.push(pso);
        }
        // SAFETY: plain queries of a live heap and device.
        unsafe {
            Ok(Shared {
                cpu: views.GetCPUDescriptorHandleForHeapStart().ptr,
                gpu: views.GetGPUDescriptorHandleForHeapStart().ptr,
                step: device.GetDescriptorHandleIncrementSize(kind),
                views,
                root,
                pipelines,
                next: AtomicU32::new(0),
            })
        }
    }
}

/// For the test's timing: a timestamp query heap, and the passes stamped so far.
#[cfg(test)]
static STAMPS: Mutex<Option<(ID3D12QueryHeap, Vec<usize>)>> = Mutex::new(None);

/// A texture and the format its views take.
#[derive(Clone)]
struct Tex {
    texture: ID3D12Resource,
    view: DXGI_FORMAT,
}

fn made(size: [u32; 2], format: DXGI_FORMAT, what: &str) -> Result<Tex, String> {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(size[0].max(1)),
        Height: size[1].max(1),
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
        ..Default::default()
    };
    let texture = crate::dlssfg::texture(&desc, REST).ok_or_else(|| format!("{what} could not be made"))?;
    Ok(Tex { texture, view: format })
}

/// A copy's destination like `source`, at rest in [`REST`].
fn like(source: &ID3D12Resource, view: DXGI_FORMAT, what: &str) -> Result<Tex, String> {
    // SAFETY: a live resource.
    let mut desc = unsafe { source.GetDesc() };
    desc.Alignment = 0;
    desc.Flags &= D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL;
    let texture = crate::dlssfg::texture(&desc, REST).ok_or_else(|| format!("{what} could not be made"))?;
    Ok(Tex { texture, view })
}

/// Room for one pixel of [`own::ANCHOR`], as a copy lays it out.
fn predicate_buffer(device: &ID3D12Device) -> Result<ID3D12Resource, String> {
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: 256,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: plain creation.
    unsafe {
        device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, D3D12_RESOURCE_STATE_COMMON, None, &mut made)
    }
    .map_err(|e| format!("its predicate ({e})"))?;
    made.ok_or_else(|| "its predicate could not be made".to_owned())
}

fn shape(texture: &ID3D12Resource) -> (u64, u32, i32) {
    // SAFETY: a live resource.
    let d = unsafe { texture.GetDesc() };
    (d.Width, d.Height, d.Format.0)
}

/// The colour format the pass can write.
fn colour_view(format: DXGI_FORMAT) -> Option<DXGI_FORMAT> {
    match format {
        DXGI_FORMAT_R8G8B8A8_UNORM => Some(DXGI_FORMAT_R8G8B8A8_UNORM),
        DXGI_FORMAT_R10G10B10A2_UNORM => Some(DXGI_FORMAT_R10G10B10A2_UNORM),
        _ => None,
    }
}

/// What a [`Compose`] is made for.
type Key = [(u64, u32, i32); 3];

fn key_of(f: &Frame) -> (Key, [u32; 2]) {
    ([shape(f.generated), shape(f.depth), shape(f.vectors)], f.render)
}

pub(crate) struct Compose {
    key: (Key, [u32; 2]),
    own: Vec<Tex>,
    colour_before: Tex,
    depth_before: Tex,
    vectors_before: Tex,
    depth_view: DXGI_FORMAT,
    stencil_view: DXGI_FORMAT,
    vectors_view: DXGI_FORMAT,
    /// The sun shadow of this frame and the one before, by turns.
    shadows: Option<[Tex; 2]>,
    shadow_at: usize,
    shadow_before: bool,
    /// The [`Frame::number`] of the kept frame.
    history: Option<u64>,
    /// A copy of [`own::ANCHOR`], at rest in the common state: the card skips
    /// everything after finding the own vehicle where there is none.
    drives: ID3D12Resource,
}

// SAFETY: D3D12 resources are free-threaded.
unsafe impl Send for Compose {}

/// What a dispatch reads.
#[derive(Clone, Copy)]
enum Read<'a> {
    /// One of ours.
    Own(usize),
    /// A texture already at rest in [`REST`]: its view's format and plane.
    There(&'a ID3D12Resource, DXGI_FORMAT, u32),
    Nothing,
}

/// The recording of one frame's passes: our textures' states and the barriers
/// between dispatches.
struct Recording<'a> {
    list: &'a ID3D12GraphicsCommandList,
    device: &'a ID3D12Device,
    shared: &'static Shared,
    own: &'a [Tex],
    states: Vec<D3D12_RESOURCE_STATES>,
    settings: Settings,
}

impl Recording<'_> {
    fn to(&mut self, which: usize, state: D3D12_RESOURCE_STATES) {
        let before = self.states[which];
        if before != state {
            // SAFETY: an open list; our texture in the state we track.
            unsafe { self.list.ResourceBarrier(&[transition(&self.own[which].texture, before, state)]) };
            self.states[which] = state;
        }
    }

    fn dispatch(&mut self, which: usize, step: u32, reads: &[Read], writes: &[usize], groups: [u32; 2]) {
        let shared = self.shared;
        for read in reads {
            if let Read::Own(t) = *read {
                self.to(t, REST);
            }
        }
        let mut again = false;
        for &t in writes {
            again |= self.states[t] == WRITE;
            self.to(t, WRITE);
        }
        let slot = shared.next.fetch_add(1, Relaxed) % TABLES * TABLE;
        let cpu = |at: u32| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: shared.cpu + ((slot + at) * shared.step) as usize };
        for at in 0..SRVS {
            let (resource, format, plane) = match reads.get(at as usize).copied().unwrap_or(Read::Nothing) {
                Read::Own(t) => (Some(&self.own[t].texture), self.own[t].view, 0),
                Read::There(resource, format, plane) => (Some(resource), format, plane),
                Read::Nothing => (None, DXGI_FORMAT_R8_UNORM, 0),
            };
            let desc = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: format,
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D12_TEX2D_SRV { MostDetailedMip: 0, MipLevels: 1, PlaneSlice: plane, ..Default::default() },
                },
            };
            // SAFETY: a live resource or none, and a slot of our heap.
            unsafe { self.device.CreateShaderResourceView(resource, Some(&desc), cpu(at)) };
        }
        for at in 0..UAVS {
            let (resource, format) = match writes.get(at as usize) {
                Some(&t) => (Some(&self.own[t].texture), self.own[t].view),
                None => (None, DXGI_FORMAT_R8_UNORM),
            };
            let desc = D3D12_UNORDERED_ACCESS_VIEW_DESC {
                Format: format,
                ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
                Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_UAV { MipSlice: 0, PlaneSlice: 0 } },
            };
            // SAFETY: as above.
            unsafe { self.device.CreateUnorderedAccessView(resource, None::<&ID3D12Resource>, Some(&desc), cpu(SRVS + at)) };
        }
        self.settings.step = step;
        // SAFETY: an open list with our heap and root signature set; the
        // table is written; every texture read is at rest, every one written
        // in unordered access.
        unsafe {
            if again {
                let barrier = D3D12_RESOURCE_BARRIER { Type: D3D12_RESOURCE_BARRIER_TYPE_UAV, ..Default::default() };
                self.list.ResourceBarrier(std::slice::from_ref(&barrier));
            }
            self.list.SetPipelineState(&shared.pipelines[which]);
            self.list.SetComputeRoot32BitConstants(0, SETTINGS, (&raw const self.settings).cast(), 0);
            self.list
                .SetComputeRootDescriptorTable(1, D3D12_GPU_DESCRIPTOR_HANDLE { ptr: shared.gpu + u64::from(slot * shared.step) });
            self.list.Dispatch(groups[0], groups[1], 1);
        }
        #[cfg(test)]
        if let Some((heap, passes)) = STAMPS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
            // SAFETY: an open list; a slot of the test's heap.
            unsafe { self.list.EndQuery(&*heap, D3D12_QUERY_TYPE_TIMESTAMP, passes.len() as u32 + 1) };
            passes.push(which);
        }
    }
}

/// Skips the dispatches and copies recorded from here on where `anchor`'s
/// pixel is zero (its third and fourth numbers are looked at).
///
/// # Safety
/// An open list; `anchor` live and a copy's source; `buffer` from
/// [`predicate_buffer`], in the common state (left a predicate).
unsafe fn predicate_on(list: &ID3D12GraphicsCommandList, anchor: &ID3D12Resource, buffer: &ID3D12Resource) {
    let footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT {
        Offset: 0,
        Footprint: D3D12_SUBRESOURCE_FOOTPRINT {
            Format: DXGI_FORMAT_R32G32B32A32_FLOAT,
            Width: 1,
            Height: 1,
            Depth: 1,
            RowPitch: 256,
        },
    };
    // SAFETY: the caller's; the locations borrow live resources for the call.
    unsafe {
        list.ResourceBarrier(&[transition(buffer, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST)]);
        let to = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(buffer),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(anchor),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: 0 },
        };
        list.CopyTextureRegion(&to, 0, 0, 0, &from, None);
        list.ResourceBarrier(&[transition(buffer, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_PREDICATION)]);
        list.SetPredication(buffer, 8, D3D12_PREDICATION_OP_EQUAL_ZERO);
    }
}

/// Copies `from` (in `state`, left so) to `to` (at rest in [`REST`], left so).
///
/// # Safety
/// An open list; both textures live, alike, and in the states said.
unsafe fn copy(list: &ID3D12GraphicsCommandList, from: &ID3D12Resource, state: D3D12_RESOURCE_STATES, to: &ID3D12Resource) {
    // SAFETY: the caller's.
    unsafe {
        list.ResourceBarrier(&[
            transition(from, state, D3D12_RESOURCE_STATE_COPY_SOURCE),
            transition(to, REST, D3D12_RESOURCE_STATE_COPY_DEST),
        ]);
        list.CopyResource(to, from);
        list.ResourceBarrier(&[
            transition(from, D3D12_RESOURCE_STATE_COPY_SOURCE, state),
            transition(to, D3D12_RESOURCE_STATE_COPY_DEST, REST),
        ]);
    }
}

impl Compose {
    /// For frames like `f`.
    pub(crate) fn new(f: &Frame) -> Result<Compose, String> {
        let host = crate::host::host().ok_or("no host device")?;
        shared(&host.device)?;
        let (size, render) = (f.size, f.render);
        // SAFETY: live resources.
        let (generated, depth, vectors) = unsafe { (f.generated.GetDesc(), f.depth.GetDesc(), f.vectors.GetDesc()) };
        let colour = colour_view(generated.Format).ok_or_else(|| format!("a picture of format {}", generated.Format.0))?;
        if [generated.Width as u32, generated.Height] != size {
            return Err("the generated frame is not of the picture's size".to_owned());
        }
        let (depth_view, stencil_view) = super::mask::plane_views(depth.Format)
            .ok_or_else(|| format!("the depth (format {}) has no stencil", depth.Format.0))?;
        let vectors_view = super::mask::motion_view(vectors.Format)
            .ok_or_else(|| format!("motion vectors of format {}", vectors.Format.0))?;
        if render[0] < 64 || render[1] < 64 || render[0] * render[1] >= 1 << 21 {
            return Err(format!("render size {}x{}", render[0], render[1]));
        }
        if depth.Width < u64::from(render[0]) || depth.Height < render[1] {
            return Err("the depth is smaller than the render size".to_owned());
        }
        let quarter = |s: [u32; 2]| [s[0].div_ceil(4), s[1].div_ceil(4)];
        let uint = DXGI_FORMAT_R32_UINT;
        let marks = DXGI_FORMAT_R8G8_UINT;
        let half4 = DXGI_FORMAT_R16G16B16A16_FLOAT;
        let byte4 = DXGI_FORMAT_R8G8B8A8_UNORM;
        let byte = DXGI_FORMAT_R8_UNORM;
        let float4 = DXGI_FORMAT_R32G32B32A32_FLOAT;
        let eighth = [render[0].div_ceil(8), render[1].div_ceil(8)];
        // In `own`'s order.
        let own = [
            (render, uint),
            (render, uint),
            (render, uint),
            (render, uint),
            (quarter(render), uint),
            (quarter(render), uint),
            (render, half4),
            (render, half4),
            (render, half4),
            (render, byte4),
            (render, byte4),
            (render, uint),
            (render, DXGI_FORMAT_R16G16_FLOAT),
            ([1, 1], DXGI_FORMAT_R32_FLOAT),
            (quarter(size), byte),
            (quarter(size), byte),
            (size, colour),
            (render, half4),
            (eighth, float4),
            (eighth, float4),
            (eighth, float4),
            (eighth, float4),
            (eighth, DXGI_FORMAT_R16G16_FLOAT),
            (render, uint),
            (render, marks),
            (render, marks),
            (render, marks),
            (render, marks),
            ([1, 1], float4),
            (render, byte4),
            (render, byte4),
        ]
        .into_iter()
        .map(|(size, format)| made(size, format, "a texture of the vehicle pass"))
        .collect::<Result<Vec<_>, _>>()?;
        Ok(Compose {
            key: key_of(f),
            own,
            colour_before: like(f.generated, colour, "the previous picture")?,
            depth_before: like(f.depth, depth.Format, "the previous depth")?,
            vectors_before: like(f.vectors, vectors_view, "the previous motion vectors")?,
            depth_view,
            stencil_view,
            vectors_view,
            shadows: None,
            shadow_at: 0,
            shadow_before: false,
            history: None,
            drives: predicate_buffer(&host.device)?,
        })
    }

    pub(crate) fn fits(&self, f: &Frame) -> bool {
        self.key == key_of(f)
    }

    /// Takes this frame's sun shadow into our copies; whether there is one.
    fn take_in_shadow(
        &mut self,
        list: &ID3D12GraphicsCommandList,
        from: &Shadow,
        render: [u32; 2],
    ) -> Result<bool, String> {
        let source = match from {
            Shadow::None => return Ok(false),
            Shadow::Title(title) => &title.texture,
            Shadow::Plain(texture) => *texture,
        };
        // (Of the render size, which a new pass is made for: our copies stay
        // of one size.)
        if !is_mask(source) || !sized(source, render) {
            return Ok(false);
        }
        if self.shadows.is_none() {
            let one = || like(source, DXGI_FORMAT_R8_UNORM, "a sun shadow");
            self.shadows = Some([one()?, one()?]);
            self.shadow_before = false;
        }
        self.shadow_at = 1 - self.shadow_at;
        let Some(ours) = self.shadows.as_ref().map(|s| &s[self.shadow_at].texture) else { return Ok(false) };
        // SAFETY: an open list; ours at rest; the source in the state said.
        unsafe {
            match from {
                Shadow::Title(title) => {
                    list.ResourceBarrier(&[transition(ours, REST, D3D12_RESOURCE_STATE_COPY_DEST)]);
                    if let Some(rest) = title.rest() {
                        let rest = D3D12_RESOURCE_STATES(rest as i32);
                        let from_rest = rest != D3D12_RESOURCE_STATE_COPY_SOURCE;
                        if from_rest {
                            list.ResourceBarrier(&[transition(source, rest, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                        }
                        list.CopyResource(ours, source);
                        if from_rest {
                            list.ResourceBarrier(&[transition(source, D3D12_RESOURCE_STATE_COPY_SOURCE, rest)]);
                        }
                    } else {
                        let (to, back) = crate::barriers::bracket(title, crate::barriers::ACCESS_COPY_SOURCE);
                        crate::barriers::record_textures(list, &to);
                        list.CopyResource(ours, source);
                        crate::barriers::record_textures(list, &back);
                    }
                    list.ResourceBarrier(&[transition(ours, D3D12_RESOURCE_STATE_COPY_DEST, REST)]);
                }
                _ => copy(list, source, REST, ours),
            }
        }
        Ok(true)
    }

    /// Records the pass into `list` over `f.generated`; false where there is
    /// no previous frame to work from (the frame is only kept).
    pub(crate) fn record(&mut self, list: &ID3D12GraphicsCommandList, f: &Frame) -> Result<bool, String> {
        let host = crate::host::host().ok_or("no host device")?;
        let shared = shared(&host.device)?;
        if f.reset || self.history.is_some_and(|before| before.wrapping_add(1) != f.number) {
            self.history = None;
            self.shadow_before = false;
        }
        let shadow_now = self.take_in_shadow(list, &f.shadow, f.render)?;
        let near = f.planes[0].abs().min(f.planes[1].abs()).max(1e-3);
        let far = f.planes[0].abs().max(f.planes[1].abs()).min(1e7);
        let usable = f.fov > 0.01 && f.fov < 3.1 && far > near;
        let composed = self.history.is_some() && usable;
        if composed {
            let hud = f.hudless.filter(|h| shape(h) == shape(f.color));
            let settings = Settings {
                render: f.render,
                size: f.size,
                vectors_size: [f.vectors_size[0].max(1), f.vectors_size[1].max(1)],
                motion_scale: f.vectors_scale.map(|v| if v == 0.0 { 1.0 } else { v }),
                focal: 0.5 * f.render[1] as f32 / (0.5 * f.fov).tan(),
                near,
                far,
                inverted: u32::from(f.depth_inverted),
                step: 0,
                has_hud: u32::from(hud.is_some()),
                has_shadow: u32::from(shadow_now && self.shadow_before),
            };
            self.passes(list, &host.device, shared, f, hud, settings);
        }
        // SAFETY: an open list; the frame's textures at rest, our copies too.
        unsafe {
            copy(list, f.color, REST, &self.colour_before.texture);
            copy(list, f.depth, REST, &self.depth_before.texture);
            copy(list, f.vectors, REST, &self.vectors_before.texture);
        }
        self.shadow_before = shadow_now;
        self.history = Some(f.number);
        Ok(composed)
    }

    fn passes(
        &self,
        list: &ID3D12GraphicsCommandList,
        device: &ID3D12Device,
        shared: &'static Shared,
        f: &Frame,
        hud: Option<&ID3D12Resource>,
        settings: Settings,
    ) {
        use Read::{Own, There};
        let colour = self.colour_before.view;
        let depth_before = &self.depth_before.texture;
        // The title's stencil, and what of it counts as the own vehicle's.
        let title_prev = There(depth_before, self.stencil_view, 1);
        let title_cur = There(f.depth, self.stencil_view, 1);
        let stencil_prev = Own(own::BODY_PREV);
        let stencil_cur = Own(own::BODY_CUR);
        let depth_prev = There(depth_before, self.depth_view, 0);
        let depth_cur = There(f.depth, self.depth_view, 0);
        let vec_prev = There(&self.vectors_before.texture, self.vectors_view, 0);
        let vec_cur = There(f.vectors, self.vectors_view, 0);
        let colour_prev = There(&self.colour_before.texture, colour, 0);
        let colour_cur = There(f.color, colour, 0);
        let (shadow_prev, shadow_cur) = match &self.shadows {
            Some(s) => (There(&s[1 - self.shadow_at].texture, s[0].view, 0), There(&s[self.shadow_at].texture, s[0].view, 0)),
            None => (Read::Nothing, Read::Nothing),
        };
        let [w, h] = f.render;
        let groups = |s: [u32; 2]| [s[0].div_ceil(8), s[1].div_ceil(8)];
        let all = groups(f.render);
        let coarse = groups([w.div_ceil(4), h.div_ceil(4)]);
        let need = groups([f.size[0].div_ceil(4), f.size[1].div_ceil(4)]);

        let mut r = Recording {
            list,
            device,
            shared,
            own: &self.own,
            states: vec![REST; self.own.len()],
            settings,
        };
        // SAFETY: an open list.
        unsafe {
            list.SetDescriptorHeaps(&[Some(shared.views.clone())]);
            list.SetComputeRootSignature(&shared.root);
        }
        // The nearest seed of the seeds in SEEDS_A; returns where it ends up.
        let nearest = |r: &mut Recording, rounds: u32| {
            let mut at = [own::SEEDS_A, own::SEEDS_B];
            for round in 0..rounds {
                let step = 1 << (rounds - 1 - round);
                r.dispatch(pass::FLOOD_NEAREST, step, &[Own(at[0])], &[at[1]], all);
                at.swap(0, 1);
            }
            at[0]
        };

        r.dispatch(
            pass::ABOARD,
            0,
            &[title_prev, title_cur, depth_prev, depth_cur],
            &[own::ANY_PREV, own::ANY_CUR],
            all,
        );
        r.dispatch(pass::OWN_ANCHOR, 0, &[title_cur, Own(own::ANY_CUR), depth_cur], &[own::ANCHOR], [1, 1]);
        // Neither driving nor riding: the card does nothing further, and AMD's
        // frame stays. (Dispatches and copies are skipped, barriers are not.)
        r.to(own::ANCHOR, D3D12_RESOURCE_STATE_COPY_SOURCE);
        // SAFETY: an open list; ours, in the states said.
        unsafe { predicate_on(list, &self.own[own::ANCHOR].texture, &self.drives) };
        r.dispatch(
            pass::OWN_SPLIT,
            0,
            &[Own(own::ANY_PREV), Own(own::ANY_CUR), depth_prev, depth_cur, Own(own::ANCHOR)],
            &[own::BODY_PREV, own::BODY_CUR],
            all,
        );
        // Others at the halfway instant (through the splats' textures, cleared
        // again below), then spread as the vehicle's masks are.
        r.dispatch(pass::CLEAR, 0, &[], &[own::SPLAT_CUR, own::SPLAT_PREV], all);
        r.dispatch(
            pass::FOREIGN_SPLAT,
            0,
            &[title_prev, title_cur, stencil_prev, stencil_cur, vec_prev, vec_cur],
            &[own::SPLAT_CUR, own::SPLAT_PREV],
            all,
        );
        r.dispatch(
            pass::FOREIGN,
            0,
            &[title_prev, title_cur, stencil_prev, stencil_cur, Own(own::SPLAT_CUR), Own(own::SPLAT_PREV)],
            &[own::OTHERS_A],
            all,
        );
        r.dispatch(pass::MAX_H, 0, &[Own(own::OTHERS_A)], &[own::OTHERS_B], all);
        r.dispatch(pass::MAX_V, 0, &[Own(own::OTHERS_B)], &[own::OTHERS_A], all);
        r.dispatch(pass::BLUR_H, 0, &[Own(own::OTHERS_A)], &[own::OTHERS_B], all);
        r.dispatch(pass::BLUR_V, 0, &[Own(own::OTHERS_B)], &[own::OTHERS_A], all);
        r.dispatch(pass::CLEAR, 0, &[], &[own::SPLAT_CUR, own::SPLAT_PREV], all);
        r.dispatch(
            pass::SPLAT,
            0,
            &[stencil_prev, stencil_cur, depth_prev, depth_cur, vec_prev, vec_cur],
            &[own::SPLAT_CUR, own::SPLAT_PREV],
            all,
        );
        r.dispatch(pass::SEEDS_SPLAT, 0, &[Own(own::SPLAT_CUR)], &[own::SEEDS_A], all);
        let seeds = nearest(&mut r, NEAREST_ROUNDS);
        r.dispatch(
            pass::MID,
            0,
            &[Own(own::SPLAT_CUR), Own(own::SPLAT_PREV), Own(seeds), depth_prev, depth_cur, vec_prev, vec_cur],
            &[own::MID_RAW],
            all,
        );
        r.dispatch(pass::FILL, 0, &[Own(own::MID_RAW)], &[own::MID], all);
        let cells_of = groups([w.div_ceil(8), h.div_ceil(8)]);
        r.dispatch(pass::CELLS, 0, &[Own(own::MID)], &[own::CELLS_RAW], cells_of);
        r.dispatch(pass::CELLS_FINE_H, 0, &[Own(own::CELLS_RAW)], &[own::CELLS_TMP], cells_of);
        r.dispatch(pass::CELLS_FINE_V, 0, &[Own(own::CELLS_TMP)], &[own::CELLS_FINE], cells_of);
        r.dispatch(pass::CELLS_WIDE_H, 0, &[Own(own::CELLS_RAW)], &[own::CELLS_TMP], cells_of);
        r.dispatch(pass::CELLS_WIDE_V, 0, &[Own(own::CELLS_TMP)], &[own::CELLS_WIDE], cells_of);
        r.dispatch(pass::FIELD, 0, &[Own(own::CELLS_FINE), Own(own::CELLS_WIDE)], &[own::FIELD], cells_of);
        r.dispatch(pass::COARSE, 0, &[Own(own::MID)], &[own::COARSE_A], coarse);
        let mut cells = [own::COARSE_A, own::COARSE_B];
        for _ in 0..SHADOW_ROUNDS {
            let reads = [Own(cells[0]), Own(own::MID), shadow_prev, shadow_cur, depth_cur, vec_cur, Own(own::FIELD)];
            r.dispatch(pass::SHADOW_FLOOD, 0, &reads, &[cells[1]], coarse);
            cells.swap(0, 1);
        }
        let reads = [Own(cells[0]), Own(own::MID), shadow_prev, shadow_cur, depth_cur, vec_cur, Own(own::FIELD)];
        r.dispatch(pass::SHADOW, 0, &reads, &[own::LAYER], all);
        r.dispatch(pass::SEEDS_LAYER, 0, &[Own(own::LAYER)], &[own::SEEDS_A], all);
        let seeds = nearest(&mut r, AROUND_ROUNDS);
        r.dispatch(pass::SPREAD, 0, &[Own(seeds), Own(own::LAYER)], &[own::SPREAD], all);
        r.dispatch(
            pass::MASKS,
            0,
            &[Own(own::SPREAD), stencil_prev, stencil_cur, shadow_prev, shadow_cur],
            &[own::MASKS_A],
            all,
        );
        r.dispatch(pass::MAX_H, 0, &[Own(own::MASKS_A)], &[own::MASKS_B], all);
        r.dispatch(pass::MAX_V, 0, &[Own(own::MASKS_B)], &[own::MASKS_A], all);
        r.dispatch(pass::BLUR_H, 0, &[Own(own::MASKS_A)], &[own::MASKS_B], all);
        r.dispatch(pass::BLUR_V, 0, &[Own(own::MASKS_B)], &[own::MASKS_A], all);
        // (Any vehicle or person is a hole in the road, not only the own one.)
        r.dispatch(pass::ROAD_SEEDS, 0, &[title_cur], &[own::ROAD_A], all);
        let mut sides = [own::ROAD_A, own::ROAD_B];
        for round in 0..ROAD_ROUNDS {
            r.dispatch(pass::ROAD_SPREAD, 1 << round, &[Own(sides[0])], &[sides[1]], all);
            sides.swap(0, 1);
        }
        r.dispatch(pass::ROAD, 0, &[Own(sides[0]), vec_cur, depth_cur], &[own::ROAD], all);
        r.dispatch(pass::VIGNETTE, 0, &[colour_prev, colour_cur, vec_cur], &[own::STRENGTH], [1, 1]);
        r.dispatch(pass::NEED, 0, &[Own(own::MASKS_A), Own(own::ROAD), Own(own::ANCHOR)], &[own::NEED_A], need);
        r.dispatch(pass::NEED_MAX_H, 0, &[Own(own::NEED_A)], &[own::NEED_B], need);
        r.dispatch(pass::NEED_MAX_V, 0, &[Own(own::NEED_B)], &[own::NEED_A], need);
        r.dispatch(pass::NEED_BLUR_H, 0, &[Own(own::NEED_A)], &[own::NEED_B], need);
        r.dispatch(pass::NEED_BLUR_V, 0, &[Own(own::NEED_B)], &[own::NEED_A], need);
        // SAFETY: an open list; the generated frame is in unordered access.
        unsafe { list.ResourceBarrier(&[transition(f.generated, WRITE, REST)]) };
        r.dispatch(
            pass::COMPOSE,
            0,
            &[
                colour_prev,
                colour_cur,
                There(f.generated, colour, 0),
                Own(own::MASKS_A),
                Own(own::ROAD),
                Own(own::SPREAD),
                Own(own::NEED_A),
                Own(own::STRENGTH),
                hud.map_or(Read::Nothing, |h| There(h, colour, 0)),
                Own(own::OTHERS_A),
            ],
            &[own::OUT],
            groups(f.size),
        );
        r.to(own::OUT, D3D12_RESOURCE_STATE_COPY_SOURCE);
        // SAFETY: an open list; ours a copy's source; the generated frame,
        // of the same shape, goes back to unordered access. Predication ends
        // before anything that must always happen.
        unsafe {
            list.ResourceBarrier(&[transition(f.generated, REST, D3D12_RESOURCE_STATE_COPY_DEST)]);
            list.CopyResource(f.generated, &self.own[own::OUT].texture);
            list.ResourceBarrier(&[transition(f.generated, D3D12_RESOURCE_STATE_COPY_DEST, WRITE)]);
            list.SetPredication(None, 0, D3D12_PREDICATION_OP_EQUAL_ZERO);
            list.ResourceBarrier(&[transition(&self.drives, D3D12_RESOURCE_STATE_PREDICATION, D3D12_RESOURCE_STATE_COMMON)]);
        }
        for which in 0..self.own.len() {
            r.to(which, REST);
        }
    }
}

#[cfg(test)]
#[path = "compose_tests.rs"]
mod tests;
