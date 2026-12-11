//! The vehicle pass run on a card over a capture of frame generation
//! (the files of the removed `LARP_FG_SHADOW_CHECK`), for looking at what it
//! makes and what it costs.
//!
//! `LARP_FG_VEHICLE_DUMP` names the capture's folder, `LARP_FG_VEHICLE_OUT`
//! the folder the pictures go to (as raw RGBA rows), `LARP_FG_VEHICLE_BURSTS`
//! the runs to take (`0,3,7`). For each, frame 0 fills the history and frame 1
//! is composed. `LARP_FG_VEHICLE_HUD=1` gives a picture without the interface
//! that differs in a box ([`HUD`]): AMD's pixels must stay there.
//! `LARP_FG_VEHICLE_NOSHADOW=1` gives no sun shadow.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use windows::Win32::Foundation::CloseHandle;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory4, IDXGIAdapter1};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, WaitForSingleObject};
use windows::core::Interface;

use super::*;

struct Dump {
    size: [u32; 2],
    pitch: usize,
    bytes: Vec<u8>,
}

fn dump(folder: &Path, name: &str) -> Dump {
    let about = std::fs::read_to_string(folder.join(format!("{name}.txt"))).expect("the capture's txt");
    let n: Vec<u32> = about.split_whitespace().map(|v| v.parse().expect("a number")).collect();
    let bytes = std::fs::read(folder.join(format!("{name}.raw"))).expect("the capture's raw");
    Dump { size: [n[0], n[1]], pitch: n[2] as usize, bytes }
}

fn info(folder: &Path, tag: &str) -> HashMap<String, String> {
    std::fs::read_to_string(folder.join(format!("{tag}-info.txt")))
        .expect("the capture's info")
        .lines()
        .filter_map(|line| line.trim().split_once(' '))
        .map(|(k, v)| (k.to_owned(), v.to_owned()))
        .collect()
}

fn pair(text: &str) -> [f32; 2] {
    let mut n = text.trim_matches(['[', ']']).split(',').map(|v| v.trim().parse().expect("a number"));
    [n.next().expect("x"), n.next().expect("y")]
}

fn buffer(device: &ID3D12Device, kind: D3D12_HEAP_TYPE, bytes: u64, state: D3D12_RESOURCE_STATES) -> ID3D12Resource {
    let heap = D3D12_HEAP_PROPERTIES { Type: kind, ..Default::default() };
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Width: bytes,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        ..Default::default()
    };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: plain creation.
    unsafe { device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, &desc, state, None, &mut made) }.expect("a buffer");
    made.expect("a buffer")
}

fn texture(size: [u32; 2], format: DXGI_FORMAT, flags: D3D12_RESOURCE_FLAGS) -> ID3D12Resource {
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Width: u64::from(size[0]),
        Height: size[1],
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Flags: flags,
        ..Default::default()
    };
    crate::dlssfg::texture(&desc, REST).expect("a texture")
}

/// Records the filling of subresource `sub` of `to` (in `state`, left so).
fn upload(
    device: &ID3D12Device,
    list: &ID3D12GraphicsCommandList,
    to: &ID3D12Resource,
    sub: u32,
    state: D3D12_RESOURCE_STATES,
    from: &Dump,
    keep: &mut Vec<ID3D12Resource>,
) {
    let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
    let mut rows = 0;
    let mut total = 0;
    // SAFETY: a live texture; outputs for one subresource.
    unsafe {
        let desc = to.GetDesc();
        device.GetCopyableFootprints(&desc, sub, 1, 0, Some(&mut footprint), Some(&mut rows), None, Some(&mut total));
    }
    let staged = buffer(device, D3D12_HEAP_TYPE_UPLOAD, total, D3D12_RESOURCE_STATE_GENERIC_READ);
    let pitch = footprint.Footprint.RowPitch as usize;
    let mut data = std::ptr::null_mut();
    // SAFETY: an upload buffer; the mapping spans it.
    unsafe { staged.Map(0, None, Some(&mut data)) }.expect("map");
    // SAFETY: `total` bytes were mapped.
    let mapped = unsafe { std::slice::from_raw_parts_mut(data.cast::<u8>(), total as usize) };
    for row in 0..rows as usize {
        let take = pitch.min(from.pitch);
        let (src, dst) = (row * from.pitch, row * pitch);
        let take = take.min(from.bytes.len().saturating_sub(src)).min(mapped.len().saturating_sub(dst));
        mapped[dst..dst + take].copy_from_slice(&from.bytes[src..src + take]);
    }
    // SAFETY: mapped above.
    unsafe { staged.Unmap(0, None) };
    // SAFETY: an open list; locations naming live resources.
    unsafe {
        list.ResourceBarrier(&[transition(to, state, D3D12_RESOURCE_STATE_COPY_DEST)]);
        let dst = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(to),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: sub },
        };
        let src = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(&staged),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
        };
        list.CopyTextureRegion(&dst, 0, 0, 0, &src, None);
        list.ResourceBarrier(&[transition(to, D3D12_RESOURCE_STATE_COPY_DEST, state)]);
    }
    keep.push(staged);
}

fn adapter_name(device: &ID3D12Device) -> String {
    // SAFETY: plain DXGI queries.
    unsafe {
        let factory: IDXGIFactory4 = CreateDXGIFactory1().expect("a factory");
        let adapter: IDXGIAdapter1 = factory.EnumAdapterByLuid(device.GetAdapterLuid()).expect("the adapter");
        let desc = adapter.GetDesc1().expect("its description");
        String::from_utf16_lossy(&desc.Description).trim_end_matches('\0').to_owned()
    }
}

/// The box the interface is made to cover: columns, then rows.
const HUD: [std::ops::Range<usize>; 2] = [600..1300, 650..1000];

#[test]
#[ignore = "requires a D3D12 adapter and a capture folder"]
fn the_vehicle_pass_over_a_capture() {
    let Some(folder) = std::env::var_os("LARP_FG_VEHICLE_DUMP").map(PathBuf::from) else { return };
    let out = PathBuf::from(std::env::var_os("LARP_FG_VEHICLE_OUT").expect("LARP_FG_VEHICLE_OUT"));
    std::fs::create_dir_all(&out).expect("the output folder");
    let bursts: Vec<u32> = std::env::var("LARP_FG_VEHICLE_BURSTS")
        .unwrap_or_else(|_| "0".to_owned())
        .split(',')
        .map(|v| v.trim().parse().expect("a burst's number"))
        .collect();
    let host = crate::host::host().expect("a D3D12 device");
    let device = &host.device;
    println!("adapter: {}", adapter_name(device));
    // SAFETY: plain creation of a queue and what goes with it.
    let (queue, alloc, list, fence, event) = unsafe {
        let queue: ID3D12CommandQueue = device
            .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC { Type: D3D12_COMMAND_LIST_TYPE_DIRECT, ..Default::default() })
            .expect("a queue");
        let alloc: ID3D12CommandAllocator =
            device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).expect("an allocator");
        let list: ID3D12GraphicsCommandList =
            device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &alloc, None).expect("a list");
        list.Close().expect("close");
        let fence: ID3D12Fence = device.CreateFence(0, D3D12_FENCE_FLAG_NONE).expect("a fence");
        (queue, alloc, list, fence, CreateEventW(None, false, false, None).expect("an event"))
    };
    // SAFETY: a live queue.
    let frequency = unsafe { queue.GetTimestampFrequency() }.expect("a frequency");
    let query_desc = D3D12_QUERY_HEAP_DESC { Type: D3D12_QUERY_HEAP_TYPE_TIMESTAMP, Count: 512, NodeMask: 0 };
    let mut queries: Option<ID3D12QueryHeap> = None;
    // SAFETY: plain creation.
    unsafe { device.CreateQueryHeap(&query_desc, &mut queries) }.expect("a query heap");
    let queries = queries.expect("a query heap");
    let times = buffer(device, D3D12_HEAP_TYPE_READBACK, 512 * 8, D3D12_RESOURCE_STATE_COPY_DEST);

    let mut signal = 0u64;
    let mut pass: Option<Compose> = None;
    for burst in bursts {
        // SAFETY: the list is closed and the allocator's work done.
        unsafe {
            alloc.Reset().expect("reset");
            list.Reset(&alloc, None).expect("reset");
        }
        let tags = [format!("b{burst:02}-f0"), format!("b{burst:02}-f1")];
        let parts = |tag: &str| {
            ["color", "generated", "depth", "stencil", "vectors", "shadowlate"].map(|p| dump(&folder, &format!("{tag}-{p}")))
        };
        let first = parts(&tags[0]);
        let size = first[0].size;
        let render = first[2].size;
        let colour = texture(size, DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_NONE);
        let generated = texture(size, DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS);
        let depth = texture(render, DXGI_FORMAT_R32G8X24_TYPELESS, D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL);
        let vectors = texture(first[4].size, DXGI_FORMAT_R16G16_FLOAT, D3D12_RESOURCE_FLAG_NONE);
        let shadow = texture(first[5].size, DXGI_FORMAT_R8_UNORM, D3D12_RESOURCE_FLAG_NONE);
        let with_hud = std::env::var_os("LARP_FG_VEHICLE_HUD").is_some();
        let no_shadow = std::env::var_os("LARP_FG_VEHICLE_NOSHADOW").is_some();
        let bare = texture(size, DXGI_FORMAT_R8G8B8A8_UNORM, D3D12_RESOURCE_FLAG_NONE);
        let mut staged = Vec::new();
        let mut result = None;
        let mut stamped = Vec::new();
        for (index, tag) in tags.iter().enumerate() {
            let data = if index == 0 { parts(&tags[0]) } else { parts(&tags[1]) };
            let about = info(&folder, tag);
            upload(device, &list, &colour, 0, REST, &data[0], &mut staged);
            // `LARP_FG_VEHICLE_MARK=1`: AMD's picture is magenta, so what
            // comes out otherwise is what the pass wrote.
            if std::env::var_os("LARP_FG_VEHICLE_MARK").is_some() {
                let mut marked = Dump { size: data[1].size, pitch: data[1].pitch, bytes: data[1].bytes.clone() };
                marked.bytes.chunks_exact_mut(4).for_each(|v| v.copy_from_slice(&[255, 0, 255, 255]));
                upload(device, &list, &generated, 0, REST, &marked, &mut staged);
            } else {
                upload(device, &list, &generated, 0, REST, &data[1], &mut staged);
            }
            upload(device, &list, &depth, 0, REST, &data[2], &mut staged);
            upload(device, &list, &depth, 1, REST, &data[3], &mut staged);
            upload(device, &list, &vectors, 0, REST, &data[4], &mut staged);
            upload(device, &list, &shadow, 0, REST, &data[5], &mut staged);
            if with_hud {
                let mut without = Dump { size: data[0].size, pitch: data[0].pitch, bytes: data[0].bytes.clone() };
                for row in HUD[1].clone() {
                    for column in HUD[0].clone() {
                        let at = row * without.pitch + column * 4;
                        without.bytes[at..at + 3].iter_mut().for_each(|v| *v ^= 0x80);
                    }
                }
                upload(device, &list, &bare, 0, REST, &without, &mut staged);
            }
            // SAFETY: an open list.
            unsafe { list.ResourceBarrier(&[transition(&generated, REST, WRITE)]) };
            let frame = Frame {
                color: &colour,
                generated: &generated,
                depth: &depth,
                vectors: &vectors,
                hudless: with_hud.then_some(&bare),
                shadow: if no_shadow { Shadow::None } else { Shadow::Plain(&shadow) },
                size,
                render,
                vectors_size: first[4].size,
                vectors_scale: pair(&about["vectors_scale"]),
                depth_inverted: about["depth_inverted"] == "true",
                planes: pair(&about["planes"]),
                fov: about["fov"].parse().expect("the field of view"),
                reset: index == 0,
                number: index as u64,
            };
            if !pass.as_ref().is_some_and(|p| p.fits(&frame)) {
                let started = std::time::Instant::now();
                pass = Some(Compose::new(&frame).expect("the pass"));
                println!("made in {:.0} ms", started.elapsed().as_secs_f64() * 1000.0);
            }
            let pass = pass.as_mut().expect("made above");
            // SAFETY: an open list.
            unsafe {
                if index == 1 {
                    *STAMPS.lock().unwrap() = Some((queries.clone(), Vec::new()));
                    list.EndQuery(&queries, D3D12_QUERY_TYPE_TIMESTAMP, 0);
                }
            }
            let composed = pass.record(&list, &frame).expect("recorded");
            assert_eq!(composed, index == 1);
            // SAFETY: an open list.
            unsafe {
                if index == 1 {
                    stamped = STAMPS.lock().unwrap().take().map(|(_, passes)| passes).unwrap_or_default();
                    list.ResolveQueryData(&queries, D3D12_QUERY_TYPE_TIMESTAMP, 0, stamped.len() as u32 + 1, &times, 0);
                    list.ResourceBarrier(&[transition(&generated, WRITE, D3D12_RESOURCE_STATE_COPY_SOURCE)]);
                    result = crate::capture::read_back(device, &list, &generated);
                    list.ResourceBarrier(&[transition(&generated, D3D12_RESOURCE_STATE_COPY_SOURCE, REST)]);
                    // A frame after a gap is only kept.
                    let late = Frame { number: 9, reset: false, ..frame };
                    assert!(!pass.record(&list, &late).expect("recorded"));
                } else {
                    list.ResourceBarrier(&[transition(&generated, WRITE, REST)]);
                }
            }
        }
        signal += 1;
        // SAFETY: a closed list, run and waited for.
        unsafe {
            list.Close().expect("close");
            queue.ExecuteCommandLists(&[Some(list.cast().expect("a command list"))]);
            queue.Signal(&fence, signal).expect("signal");
            fence.SetEventOnCompletion(signal, event).expect("the event");
            WaitForSingleObject(event, INFINITE);
            device.GetDeviceRemovedReason().expect("the device is still there");
        }
        let (read, footprint) = result.expect("a copy of the result");
        let pitch = footprint.Footprint.RowPitch as usize;
        let mut data = std::ptr::null_mut();
        // SAFETY: the copy has run; the mapping spans the buffer.
        unsafe { read.Map(0, None, Some(&mut data)) }.expect("map");
        // SAFETY: the buffer holds the footprint's rows.
        let bytes = unsafe { std::slice::from_raw_parts(data.cast::<u8>(), pitch * (size[1] as usize - 1) + size[0] as usize * 4) };
        let mut tight = Vec::with_capacity(size[0] as usize * size[1] as usize * 4);
        for row in 0..size[1] as usize {
            tight.extend_from_slice(&bytes[row * pitch..row * pitch + size[0] as usize * 4]);
        }
        // SAFETY: mapped above.
        unsafe { read.Unmap(0, None) };
        std::fs::write(out.join(format!("b{burst:02}.rgba")), tight).expect("written");
        let mut stamps = std::ptr::null_mut();
        // SAFETY: the resolved timestamps.
        unsafe { times.Map(0, None, Some(&mut stamps)) }.expect("map");
        // SAFETY: as above.
        let stamps_read = unsafe { std::slice::from_raw_parts(stamps.cast::<u64>(), stamped.len() + 1) };
        let ms = (stamps_read[stamped.len()] - stamps_read[0]) as f64 * 1000.0 / frequency as f64;
        let mut by_pass = [0.0f64; pass::COUNT];
        for (at, &which) in stamped.iter().enumerate() {
            by_pass[which] += (stamps_read[at + 1] - stamps_read[at]) as f64 * 1000.0 / frequency as f64;
        }
        let parts: Vec<String> =
            by_pass.iter().enumerate().filter(|(_, t)| **t > 0.05).map(|(w, t)| format!("{w}:{t:.2}")).collect();
        println!("b{burst:02} by pass: {}", parts.join(" "));
        // SAFETY: mapped above.
        unsafe { times.Unmap(0, None) };
        println!("b{burst:02}: the pass took {ms:.2} ms on the card");
    }
    // SAFETY: ours.
    unsafe { CloseHandle(event) }.expect("closed");
}
