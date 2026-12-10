//! The mouse in the title's own menus (the pause menu, its tabs and lists,
//! dialogs): the item under the Windows cursor takes the menu's selection,
//! a left click presses A, a right click B, the side buttons LB and RB, and
//! the wheel moves the selection up and down. Build 1.0.2.1 only (RVAs from
//! the preferred base `0x140000000`); nothing is hooked unless every
//! prologue matches. `LARP_MENU_MOUSE=0` turns it off.
//!
//! Ported from Darner (`crates/darner-hle/src/mousehook/menumouse.rs`,
//! GPL-3.0, TrustNo1, git.gtahub.st/trustno1/Darner, main 9035bee): the hit
//! test of the title's focus controllers and managers, and the calls that
//! move their selection.

use super::{bytes, is_menu_or_paused, is_radial_wheel_active, ptr_ok, PREFERRED};
use crate::mapmouse::is_map_active;
use crate::modules::gameinput::mouse;
use larp_loader::callhook::{self, Regs};
use std::sync::{Mutex, atomic::Ordering};
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::UI::WindowsAndMessaging as wm;

/// UI focus & hover hit-test RVAs & prologues (v1.0.2.1, base `0x140000000`).
const UI_SCREENS_LOOP: usize = 0x022b_f310;
const UI_SCREENS_LOOP_PROLOGUE: [u8; 7] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x20];
const FWUI_GET_BOUNDS: usize = 0x0108_abf0;
const FWUI_GET_BOUNDS_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x40, 0x48];
const FWUI_IS_FOCUSABLE_1: usize = 0x0232_f250;
const FWUI_IS_FOCUSABLE_1_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x48, 0x8d];
const FWUI_IS_FOCUSABLE_2: usize = 0x02a2_95f0;
const FWUI_IS_FOCUSABLE_2_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x48, 0x8d];
const FWUI_DYN_LIST_WIDGET: usize = 0x008e_84e0;
const FWUI_DYN_LIST_WIDGET_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x48, 0x8d];
const FWUI_LIST_ITEM_ID0: usize = 0x02a2_bc50;
const FWUI_LIST_ITEM_ID0_PROLOGUE: [u8; 8] = [0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x89, 0xd6];
const FWUI_CTRL_PROCESS_FOCUS: usize = 0x0232_e580;
const FWUI_CTRL_PROCESS_FOCUS_PROLOGUE: [u8; 8] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57];
const FWUI_CTRL_SET_TARGET: usize = 0x0232_f300;
const FWUI_CTRL_SET_TARGET_PROLOGUE: [u8; 8] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54];
const FWUI_MGR_PROCESS_FOCUS: usize = 0x02a2_8670;
const FWUI_MGR_PROCESS_FOCUS_PROLOGUE: [u8; 8] = [0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53];
const FWUI_MGR_SET_TARGET: usize = 0x02a2_8820;
const FWUI_MGR_SET_TARGET_PROLOGUE: [u8; 8] = [0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57];

#[repr(C, align(16))]
#[derive(Default)]
struct AlignedVec4([f32; 4]);

#[repr(C)]
#[derive(Clone, Copy)]
struct FwuiHitTarget {
    widget: u64,
    slot_idx: i32,
    sub_idx: i32,
    item_id0: i32,
    item_id1: i32,
}

impl FwuiHitTarget {
    fn widget(widget: u64) -> Self {
        Self {
            widget,
            slot_idx: -1,
            sub_idx: -1,
            item_id0: -1,
            item_id1: -1,
        }
    }
}

unsafe fn widget_from_holder(holder: u64) -> Option<u64> {
    if !ptr_ok(holder) {
        return None;
    }
    // SAFETY: `holder` is a validated widget holder (`0x14530dc70` reads `+0x10`).
    let w = unsafe { ((holder + 0x10) as *const u64).read_unaligned() };
    ptr_ok(w).then_some(w)
}

unsafe fn is_widget_visible(w: u64) -> bool {
    if !ptr_ok(w) {
        return false;
    }
    // SAFETY: `w` is a validated `fwuiWidget*`; checks vtable pointer and visibility bytes
    // matching `0x14530e200` and `0x142a2b0b9..0x142a2b0c9`.
    unsafe {
        let vtbl = (w as *const u64).read_unaligned();
        if !ptr_ok(vtbl) {
            return false;
        }
        let flags = ((w + 0x148) as *const u32).read_unaligned();
        (flags & 0x400) == 0
            && ((w + 0x153) as *const u8).read() == 1
            && ((w + 0x155) as *const u8).read() == 1
    }
}

unsafe fn is_focus_input_active(ctrl_or_mgr: u64) -> bool {
    if !ptr_ok(ctrl_or_mgr) {
        return false;
    }
    // SAFETY: matches `0x14232f2f0`: `*(ptr + 0x48)` != 0 && `u8[p48 + 0x20]` != 0.
    unsafe {
        let p48 = ((ctrl_or_mgr + 0x48) as *const u64).read_unaligned();
        ptr_ok(p48) && ((p48 + 0x20) as *const u8).read() != 0
    }
}

unsafe fn top_root_widget(mut w: u64) -> u64 {
    for _ in 0..16 {
        if !ptr_ok(w) {
            break;
        }
        // SAFETY: `w` is a validated `fwuiWidget*` with parent link at `+0x70`.
        let parent = unsafe { ((w + 0x70) as *const u64).read_unaligned() };
        if !ptr_ok(parent) || parent == w {
            break;
        }
        w = parent;
    }
    w
}

unsafe fn widget_bounds(base: usize, w: u64) -> Option<[f32; 4]> {
    if base == 0 || !ptr_ok(w) {
        return None;
    }
    let mut rect = AlignedVec4::default();
    // SAFETY: `w` is a validated `fwuiWidget*` and `FWUI_GET_BOUNDS` prologue was verified.
    unsafe {
        type GetBoundsFn = unsafe extern "C" fn(u64, *mut [f32; 4]);
        let get_bounds: GetBoundsFn = std::mem::transmute(base + FWUI_GET_BOUNDS);
        get_bounds(w, &mut rect.0);
    }
    if rect.0.iter().all(|v| v.is_finite()) && rect.0[2] > 1e-4 && rect.0[3] > 1e-4 {
        Some(rect.0)
    } else {
        None
    }
}

fn rect_contains(rect: [f32; 4], px: f32, py: f32) -> Option<f32> {
    let [x, y, w, h] = rect;
    if !px.is_finite()
        || !py.is_finite()
        || !x.is_finite()
        || !y.is_finite()
        || !w.is_finite()
        || !h.is_finite()
        || w <= 0.0
        || h <= 0.0
    {
        return None;
    }
    const EPS: f32 = 0.001;
    if px >= x - EPS && px <= x + w + EPS && py >= y - EPS && py <= y + h + EPS {
        Some(w * h)
    } else {
        None
    }
}

#[derive(Clone, Copy)]
enum HoverAction {
    CtrlWidget {
        root_ctrl: u64,
        widget: u64,
    },
    CtrlListItem {
        root_ctrl: u64,
        list_ctrl: u64,
        list_ctrl_widget: u64,
        id0: i32,
    },
    MgrWidget {
        root_mgr: u64,
        widget: u64,
    },
    MgrListItem {
        root_mgr: u64,
        list_mgr: u64,
        list_mgr_widget: u64,
        id0: i32,
    },
}

struct HoverBest {
    area: f32,
    action: HoverAction,
}

impl HoverBest {
    fn consider(&mut self, area: f32, action: HoverAction) {
        if area > 0.0 && area < self.area {
            self.area = area;
            self.action = action;
        }
    }
}

unsafe fn find_hovered_list_item(
    base: usize,
    root_w: u64,
    px: f32,
    py: f32,
    depth: usize,
) -> Option<(i32, f32)> {
    // SAFETY: `root_w` is validated and prologues for `FWUI_DYN_LIST_WIDGET` / `FWUI_LIST_ITEM_ID0` matched.
    unsafe {
        if depth > 5 || !is_widget_visible(root_w) {
            return None;
        }
        let count = ((root_w + 0x16c) as *const i32).read_unaligned();
        let arr = ((root_w + 0x170) as *const u64).read_unaligned();
        if !(1..=512).contains(&count) || !ptr_ok(arr) {
            return None;
        }
        type DynListFn = unsafe extern "C" fn(u64) -> u64;
        type ItemId0Fn = unsafe extern "C" fn(u64, i32) -> i32;
        let dyn_list: DynListFn = std::mem::transmute(base + FWUI_DYN_LIST_WIDGET);
        let item_id0: ItemId0Fn = std::mem::transmute(base + FWUI_LIST_ITEM_ID0);
        let is_list = dyn_list(root_w) != 0;

        let mut best: Option<(i32, f32)> = None;
        for i in 0..(count as usize) {
            let child = ((arr + (i * 8) as u64) as *const u64).read_unaligned();
            if !is_widget_visible(child) {
                continue;
            }
            if let Some((nested_id, nested_area)) =
                find_hovered_list_item(base, child, px, py, depth + 1)
                && best.is_none_or(|(_, b_area)| nested_area < b_area)
            {
                best = Some((nested_id, nested_area));
            }
            if is_list
                && let Some(bounds) = widget_bounds(base, child)
                && let Some(area) = rect_contains(bounds, px, py)
                && best.is_none_or(|(_, b_area)| area < b_area)
            {
                let id0 = item_id0(root_w, i as i32);
                if id0 != -1 {
                    best = Some((id0, area));
                }
            }
        }
        best
    }
}

unsafe fn walk_focus_ctrl(
    base: usize,
    root_ctrl: u64,
    node: u64,
    px: f32,
    py: f32,
    depth: usize,
    best: &mut Option<HoverBest>,
) {
    // SAFETY: caller validated `root_ctrl` and `node` as active `fwuiFocusController` instances.
    unsafe {
        if depth > 6 || !ptr_ok(node) || !is_focus_input_active(node) {
            return;
        }
        let child_count = ((node + 0x68) as *const u16).read_unaligned() as usize;
        let children = ((node + 0x60) as *const u64).read_unaligned();
        type IsFocus1Fn = unsafe extern "C" fn(u64) -> u8;
        let is_focus1: IsFocus1Fn = std::mem::transmute(base + FWUI_IS_FOCUSABLE_1);

        if child_count > 0 && child_count <= 256 && ptr_ok(children) {
            for i in 0..child_count {
                let child_ctrl = ((children + (i * 8) as u64) as *const u64).read_unaligned();
                if !ptr_ok(child_ctrl) || !is_focus_input_active(child_ctrl) {
                    continue;
                }
                let Some(cw) = widget_from_holder(((child_ctrl + 0x30) as *const u64).read_unaligned())
                else {
                    continue;
                };
                if !is_widget_visible(cw) {
                    continue;
                }
                let sub_count = ((child_ctrl + 0x68) as *const u16).read_unaligned();
                if sub_count > 0 {
                    walk_focus_ctrl(base, root_ctrl, child_ctrl, px, py, depth + 1, best);
                }
                if is_focus1(child_ctrl) == 0 {
                    continue;
                }
                if ((child_ctrl + 0x1a8) as *const u32).read_unaligned() != 0 {
                    if let Some((id0, area)) = find_hovered_list_item(base, cw, px, py, 0) {
                        let action = HoverAction::CtrlListItem {
                            root_ctrl,
                            list_ctrl: child_ctrl,
                            list_ctrl_widget: cw,
                            id0,
                        };
                        match best {
                            Some(b) => b.consider(area, action),
                            None => *best = Some(HoverBest { area, action }),
                        }
                    }
                } else if sub_count == 0
                    && let Some(bounds) = widget_bounds(base, cw)
                    && let Some(area) = rect_contains(bounds, px, py)
                {
                    let action = HoverAction::CtrlWidget {
                        root_ctrl,
                        widget: cw,
                    };
                    match best {
                        Some(b) => b.consider(area, action),
                        None => *best = Some(HoverBest { area, action }),
                    }
                }
            }
        } else if ((node + 0x1a8) as *const u32).read_unaligned() != 0
            && is_focus1(node) != 0
            && let Some(nw) = widget_from_holder(((node + 0x30) as *const u64).read_unaligned())
            && let Some((id0, area)) = find_hovered_list_item(base, nw, px, py, 0)
        {
            let action = HoverAction::CtrlListItem {
                root_ctrl,
                list_ctrl: node,
                list_ctrl_widget: nw,
                id0,
            };
            match best {
                Some(b) => b.consider(area, action),
                None => *best = Some(HoverBest { area, action }),
            }
        }
    }
}

unsafe fn walk_focus_mgr(
    base: usize,
    root_mgr: u64,
    node: u64,
    px: f32,
    py: f32,
    depth: usize,
    best: &mut Option<HoverBest>,
) {
    // SAFETY: caller validated `root_mgr` and `node` as active sibling focus manager instances.
    unsafe {
        if depth > 6 || !ptr_ok(node) || !is_focus_input_active(node) {
            return;
        }
        let child_count = ((node + 0x60) as *const u16).read_unaligned() as usize;
        let children = ((node + 0x58) as *const u64).read_unaligned();
        type IsFocus2Fn = unsafe extern "C" fn(u64) -> u8;
        let is_focus2: IsFocus2Fn = std::mem::transmute(base + FWUI_IS_FOCUSABLE_2);

        if child_count > 0 && child_count <= 256 && ptr_ok(children) {
            for i in 0..child_count {
                let child_mgr = ((children + (i * 8) as u64) as *const u64).read_unaligned();
                if !ptr_ok(child_mgr) || !is_focus_input_active(child_mgr) {
                    continue;
                }
                let Some(cw) = widget_from_holder(((child_mgr + 0x30) as *const u64).read_unaligned())
                else {
                    continue;
                };
                if !is_widget_visible(cw) {
                    continue;
                }
                let sub_count = ((child_mgr + 0x60) as *const u16).read_unaligned();
                if sub_count > 0 {
                    walk_focus_mgr(base, root_mgr, child_mgr, px, py, depth + 1, best);
                }
                if is_focus2(child_mgr) == 0 {
                    continue;
                }
                if ((child_mgr + 0x198) as *const u32).read_unaligned() != 0 {
                    if let Some((id0, area)) = find_hovered_list_item(base, cw, px, py, 0) {
                        let action = HoverAction::MgrListItem {
                            root_mgr,
                            list_mgr: child_mgr,
                            list_mgr_widget: cw,
                            id0,
                        };
                        match best {
                            Some(b) => b.consider(area, action),
                            None => *best = Some(HoverBest { area, action }),
                        }
                    }
                } else if sub_count == 0
                    && let Some(bounds) = widget_bounds(base, cw)
                    && let Some(area) = rect_contains(bounds, px, py)
                {
                    let action = HoverAction::MgrWidget {
                        root_mgr,
                        widget: cw,
                    };
                    match best {
                        Some(b) => b.consider(area, action),
                        None => *best = Some(HoverBest { area, action }),
                    }
                }
            }
        } else if ((node + 0x198) as *const u32).read_unaligned() != 0
            && is_focus2(node) != 0
            && let Some(nw) = widget_from_holder(((node + 0x30) as *const u64).read_unaligned())
            && let Some((id0, area)) = find_hovered_list_item(base, nw, px, py, 0)
        {
            let action = HoverAction::MgrListItem {
                root_mgr,
                list_mgr: node,
                list_mgr_widget: nw,
                id0,
            };
            match best {
                Some(b) => b.consider(area, action),
                None => *best = Some(HoverBest { area, action }),
            }
        }
    }
}

unsafe extern "C" fn ui_screens_before(regs: *mut Regs) {
    if crate::settings::is_open()
        || !enabled()
        || is_map_active()
        || is_radial_wheel_active()
        || !is_menu_or_paused()
    {
        return;
    }
    let Some([nx, ny]) = take_cursor() else {
        return;
    };
    let base = super::IMAGE.load(Ordering::Acquire);
    if base == 0 {
        return;
    }
    // SAFETY: `callhook`'s saved volatile registers.
    let regs = unsafe { &*regs };
    let count = (regs.rcx as u32) as usize;
    let screens = regs.rdx;
    if !(1..=64).contains(&count) || !ptr_ok(screens) {
        return;
    }

    let _ = std::panic::catch_unwind(|| {
        // SAFETY: `screens` is a validated array of `count` active screen focus wrappers,
        // and all `fwui*` prologues were verified before installing this hook.
        unsafe {
            let mut best: Option<HoverBest> = None;
            for idx in 0..count {
                let wrapper = ((screens + (idx * 8) as u64) as *const u64).read_unaligned();
                if !ptr_ok(wrapper) {
                    continue;
                }
                let kind = ((wrapper + 8) as *const u8).read();
                let obj = (wrapper as *const u64).read_unaligned();
                if !ptr_ok(obj) || !is_focus_input_active(obj) {
                    continue;
                }
                let Some(root_w) = widget_from_holder(((obj + 0x30) as *const u64).read_unaligned())
                else {
                    continue;
                };
                if !is_widget_visible(root_w) {
                    continue;
                }
                let top_w = top_root_widget(root_w);
                let (px, py) = if let Some([rx, ry, rw, rh]) = widget_bounds(base, top_w) {
                    (rx + nx * rw, ry + ny * rh)
                } else {
                    (nx, ny)
                };
                match kind {
                    0 => walk_focus_ctrl(base, obj, obj, px, py, 0, &mut best),
                    1 => walk_focus_mgr(base, obj, obj, px, py, 0, &mut best),
                    _ => {}
                }
            }

            let Some(HoverBest { action, .. }) = best else {
                return;
            };
            match action {
                HoverAction::CtrlWidget { root_ctrl, widget } => {
                    type SetTargetFn = unsafe extern "C" fn(u64, *const FwuiHitTarget, u32);
                    let set_target: SetTargetFn = std::mem::transmute(base + FWUI_CTRL_SET_TARGET);
                    let target = FwuiHitTarget::widget(widget);
                    set_target(root_ctrl, &target, 3);
                }
                HoverAction::CtrlListItem {
                    root_ctrl,
                    list_ctrl,
                    list_ctrl_widget,
                    id0,
                } => {
                    if list_ctrl != root_ctrl {
                        type SetTargetFn = unsafe extern "C" fn(u64, *const FwuiHitTarget, u32);
                        let set_target: SetTargetFn =
                            std::mem::transmute(base + FWUI_CTRL_SET_TARGET);
                        let target = FwuiHitTarget::widget(list_ctrl_widget);
                        set_target(root_ctrl, &target, 3);
                    }
                    if ((list_ctrl + 0x19c) as *const i32).read_unaligned() != id0 {
                        ((list_ctrl + 0x180) as *mut u32).write_unaligned(id0 as u32);
                        ((list_ctrl + 0x184) as *mut u32).write_unaligned(u32::MAX);
                        type ProcessFocusFn = unsafe extern "C" fn(u64, u32, u8);
                        let process_focus: ProcessFocusFn =
                            std::mem::transmute(base + FWUI_CTRL_PROCESS_FOCUS);
                        process_focus(list_ctrl, 3, 1);
                    }
                }
                HoverAction::MgrWidget { root_mgr, widget } => {
                    type SetTargetFn = unsafe extern "C" fn(u64, *const FwuiHitTarget, u32);
                    let set_target: SetTargetFn = std::mem::transmute(base + FWUI_MGR_SET_TARGET);
                    let target = FwuiHitTarget::widget(widget);
                    set_target(root_mgr, &target, 2);
                }
                HoverAction::MgrListItem {
                    root_mgr,
                    list_mgr,
                    list_mgr_widget,
                    id0,
                } => {
                    if list_mgr != root_mgr {
                        type SetTargetFn = unsafe extern "C" fn(u64, *const FwuiHitTarget, u32);
                        let set_target: SetTargetFn =
                            std::mem::transmute(base + FWUI_MGR_SET_TARGET);
                        let target = FwuiHitTarget::widget(list_mgr_widget);
                        set_target(root_mgr, &target, 2);
                    }
                    if ((list_mgr + 0x190) as *const i32).read_unaligned() != id0 {
                        ((list_mgr + 0x178) as *mut u32).write_unaligned(id0 as u32);
                        ((list_mgr + 0x17c) as *mut u32).write_unaligned(u32::MAX);
                        type ProcessFocusFn = unsafe extern "C" fn(u64, u32, u8);
                        let process_focus: ProcessFocusFn =
                            std::mem::transmute(base + FWUI_MGR_PROCESS_FOCUS);
                        process_focus(list_mgr, 2, 1);
                    }
                }
            }
        }
    });
}

/// What the menu's mouse presses on the pad in one poll (`gameinput::mouse`
/// turns it into pad bits).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct MenuPad {
    pub a: bool,
    pub b: bool,
    pub left_shoulder: bool,
    pub right_shoulder: bool,
    pub up: bool,
    pub down: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Press {
    A,
    B,
    Lb,
    Rb,
    Up,
    Down,
}

/// How long each click or wheel notch holds its pad button (µs).
const PRESS_US: u64 = 70_000;
/// A wheel notch (`WHEEL_DELTA`).
const NOTCH: i32 = 120;

#[derive(Default)]
struct Ui {
    cursor: Option<[f32; 2]>,
    presses: Vec<(Press, u64)>,
    /// Wheel motion not yet a whole notch.
    wheel: i32,
    /// Notches still to press, one after the other (+ up, - down).
    notches: i32,
    /// When the last notch's press ends.
    notch_until: u64,
}

static UI: Mutex<Ui> = Mutex::new(Ui {
    cursor: None,
    presses: Vec::new(),
    wheel: 0,
    notches: 0,
    notch_until: 0,
});

pub(crate) fn enabled() -> bool {
    static WANTED: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        std::env::var("LARP_MENU_MOUSE").map_or(true, |v| {
            !matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no")
        })
    });
    *WANTED && super::IMAGE.load(Ordering::Acquire) != 0 && mouse::mnk_enabled()
}

fn take_cursor() -> Option<[f32; 2]> {
    UI.lock().unwrap_or_else(|e| e.into_inner()).cursor.take()
}

pub(crate) fn clear() {
    *UI.lock().unwrap_or_else(|e| e.into_inner()) = Ui::default();
}

/// A mouse message while a title menu is up and the mouse is let go.
pub(crate) fn on_message(hwnd: HWND, message: u32, wparam: usize, lparam: isize) {
    let mut ui = UI.lock().unwrap_or_else(|e| e.into_inner());
    if matches!(message, wm::WM_MOUSEMOVE | wm::WM_LBUTTONDOWN) {
        let (x, y) = (lparam as i16 as f32, (lparam >> 16) as i16 as f32);
        let mut rect = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        // SAFETY: hwnd is the window delivering the event, rect has room for a RECT.
        if unsafe { wm::GetClientRect(hwnd, &mut rect) } != 0 && rect.right > 0 && rect.bottom > 0 {
            ui.cursor = Some([
                (x / rect.right as f32).clamp(0.0, 1.0),
                (y / rect.bottom as f32).clamp(0.0, 1.0),
            ]);
        }
    }
    let press = match message {
        wm::WM_LBUTTONDOWN => Press::A,
        wm::WM_RBUTTONDOWN => Press::B,
        wm::WM_XBUTTONDOWN if wparam >> 16 == 1 => Press::Lb,
        wm::WM_XBUTTONDOWN if wparam >> 16 == 2 => Press::Rb,
        wm::WM_MOUSEWHEEL => {
            let delta = i32::from((wparam >> 16) as i16);
            let delta = if mouse::wheel_invert() { -delta } else { delta };
            ui.wheel += delta;
            let whole = ui.wheel / NOTCH;
            if whole != 0 {
                ui.wheel -= whole * NOTCH;
                ui.notches = (ui.notches + whole).clamp(-8, 8);
            }
            return;
        }
        _ => return,
    };
    let until = super::now_us() + PRESS_US;
    ui.presses.retain(|&(p, _)| p != press);
    ui.presses.push((press, until));
}

/// The pad buttons the menu's mouse holds now (none unless a title menu is up).
pub(crate) fn pad() -> MenuPad {
    if !enabled() || is_map_active() || !is_menu_or_paused() {
        clear();
        return MenuPad::default();
    }
    let mut ui = UI.lock().unwrap_or_else(|e| e.into_inner());
    let now = super::now_us();
    ui.presses.retain(|&(_, until)| now < until);
    let mut out = MenuPad::default();
    // The wheel: one press per notch, with a release between two (the
    // title reads a held direction as one press).
    if now >= ui.notch_until + PRESS_US && ui.notches != 0 {
        let up = ui.notches > 0;
        ui.notches -= if up { 1 } else { -1 };
        let until = now + PRESS_US;
        ui.notch_until = until;
        ui.presses.push((if up { Press::Up } else { Press::Down }, until));
    }
    for &(p, _) in &ui.presses {
        match p {
            Press::A => out.a = true,
            Press::B => out.b = true,
            Press::Lb => out.left_shoulder = true,
            Press::Rb => out.right_shoulder = true,
            Press::Up => out.up = true,
            Press::Down => out.down = true,
        }
    }
    out
}

/// The caller has matched the title build and runs before its threads start.
pub(super) unsafe fn install(base: usize) {
    let fwui_ok = bytes(base, FWUI_GET_BOUNDS, FWUI_GET_BOUNDS_PROLOGUE.len())
        == FWUI_GET_BOUNDS_PROLOGUE
        && bytes(base, FWUI_IS_FOCUSABLE_1, FWUI_IS_FOCUSABLE_1_PROLOGUE.len())
            == FWUI_IS_FOCUSABLE_1_PROLOGUE
        && bytes(base, FWUI_IS_FOCUSABLE_2, FWUI_IS_FOCUSABLE_2_PROLOGUE.len())
            == FWUI_IS_FOCUSABLE_2_PROLOGUE
        && bytes(base, FWUI_DYN_LIST_WIDGET, FWUI_DYN_LIST_WIDGET_PROLOGUE.len())
            == FWUI_DYN_LIST_WIDGET_PROLOGUE
        && bytes(base, FWUI_LIST_ITEM_ID0, FWUI_LIST_ITEM_ID0_PROLOGUE.len())
            == FWUI_LIST_ITEM_ID0_PROLOGUE
        && bytes(base, FWUI_CTRL_PROCESS_FOCUS, FWUI_CTRL_PROCESS_FOCUS_PROLOGUE.len())
            == FWUI_CTRL_PROCESS_FOCUS_PROLOGUE
        && bytes(base, FWUI_CTRL_SET_TARGET, FWUI_CTRL_SET_TARGET_PROLOGUE.len())
            == FWUI_CTRL_SET_TARGET_PROLOGUE
        && bytes(base, FWUI_MGR_PROCESS_FOCUS, FWUI_MGR_PROCESS_FOCUS_PROLOGUE.len())
            == FWUI_MGR_PROCESS_FOCUS_PROLOGUE
        && bytes(base, FWUI_MGR_SET_TARGET, FWUI_MGR_SET_TARGET_PROLOGUE.len())
            == FWUI_MGR_SET_TARGET_PROLOGUE;
    if fwui_ok {
        // SAFETY: caller's promise; `hook_entry` validates the exact 7-byte prologue.
        match unsafe {
            callhook::hook_entry(base + UI_SCREENS_LOOP, &UI_SCREENS_LOOP_PROLOGUE, ui_screens_before)
        } {
            Ok(()) => tracing::info!(
                at = format_args!("{:#x}", PREFERRED + UI_SCREENS_LOOP),
                "native menu hover-to-select hook installed"
            ),
            Err(e) => tracing::warn!(
                error = %e,
                "native menu hover-to-select hook skipped: prologue at 0x1422bf310 differs"
            ),
        }
    } else {
        tracing::warn!("native menu hover-to-select hook skipped: fwui helper prologues differ");
    }
}
