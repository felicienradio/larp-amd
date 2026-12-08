//! The host pads' buttons as the player set them (`LARP_PAD_MAP`), for
//! Julia's Launcher's Controls page.
//!
//! `LARP_PAD_MAP=A=B,B=A,LT=RT,RT=LT,Y=None`: each pair is
//! `<pressed>=<what the title gets>`, in Darner's `bindings.ini` names (A, B,
//! X, Y, LB, RB, LS, RS, Menu, View, DpadUp, DpadDown, DpadLeft, DpadRight,
//! LT, RT); `None` makes a control press nothing. A control the list does not
//! name stays itself. Two controls set to the same one press it together. A
//! trigger set to a button presses it past half way; a button set to a
//! trigger pulls it all the way. The sticks are not moved. Unset or empty:
//! the pads as they are. Applied to the host's pads only, before anything
//! reads them; the keyboard's bindings are `bindings.ini`'s (`mnk`).
//!
//! `LARP_PAD_MAP_PS`: the same for a PlayStation pad (DualShock 4, DualSense,
//! by position: cross is A, circle B, square X, triangle Y, L1 LB, L2 LT,
//! Options Menu, Share/Create View). While one is connected (`playstation`,
//! looked at every few seconds) it is used in place of `LARP_PAD_MAP`; unset,
//! a PlayStation pad uses `LARP_PAD_MAP` too.

use std::sync::LazyLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use super::{
    A, B, DOWN, LEFT, LEFT_SHOULDER, LEFT_STICK, MENU, PadState, RIGHT, RIGHT_SHOULDER,
    RIGHT_STICK, UP, VIEW, X, Y,
};

/// A control a pair names: one of the buttons (its bit), or a trigger.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Control {
    Button(u32),
    LeftTrigger,
    RightTrigger,
}

const NAMES: [(&str, Control); 16] = [
    ("A", Control::Button(A)),
    ("B", Control::Button(B)),
    ("X", Control::Button(X)),
    ("Y", Control::Button(Y)),
    ("LB", Control::Button(LEFT_SHOULDER)),
    ("RB", Control::Button(RIGHT_SHOULDER)),
    ("LS", Control::Button(LEFT_STICK)),
    ("RS", Control::Button(RIGHT_STICK)),
    ("Menu", Control::Button(MENU)),
    ("View", Control::Button(VIEW)),
    ("DpadUp", Control::Button(UP)),
    ("DpadDown", Control::Button(DOWN)),
    ("DpadLeft", Control::Button(LEFT)),
    ("DpadRight", Control::Button(RIGHT)),
    ("LT", Control::LeftTrigger),
    ("RT", Control::RightTrigger),
];

fn control(name: &str) -> Option<Control> {
    let name = name.trim();
    NAMES
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|&(_, c)| c)
}

/// Each control of [`NAMES`] (by its place there) and what it presses: `None`
/// for nothing.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct PadMap([Option<Control>; 16]);

impl PadMap {
    /// The list as `LARP_PAD_MAP` gives it; `None` when it changes nothing.
    /// A pair that names no control is left out (and logged by [`MAP`]).
    fn parse(text: &str) -> (Option<PadMap>, Vec<String>) {
        let mut map: [Option<Control>; 16] = std::array::from_fn(|i| Some(NAMES[i].1));
        let mut bad = Vec::new();
        for pair in text.split([',', ';']).map(str::trim).filter(|p| !p.is_empty()) {
            let Some((from, to)) = pair.split_once('=') else {
                bad.push(pair.to_owned());
                continue;
            };
            let Some(at) = NAMES.iter().position(|(n, _)| n.eq_ignore_ascii_case(from.trim())) else {
                bad.push(pair.to_owned());
                continue;
            };
            if to.trim().eq_ignore_ascii_case("None") {
                map[at] = None;
            } else if let Some(c) = control(to) {
                map[at] = Some(c);
            } else {
                bad.push(pair.to_owned());
            }
        }
        let changed = map.iter().zip(NAMES.iter()).any(|(m, (_, c))| *m != Some(*c));
        (changed.then_some(PadMap(map)), bad)
    }

    /// `pad` as the title should see it.
    fn apply(&self, pad: PadState) -> PadState {
        let mut out = PadState {
            buttons: 0,
            left_trigger: 0.0,
            right_trigger: 0.0,
            ..pad
        };
        for (i, (_, from)) in NAMES.iter().enumerate() {
            let level = match *from {
                Control::Button(bit) => {
                    if pad.buttons & bit != 0 { 1.0 } else { 0.0 }
                }
                Control::LeftTrigger => pad.left_trigger,
                Control::RightTrigger => pad.right_trigger,
            };
            if level <= 0.0 {
                continue;
            }
            match self.0[i] {
                None => {}
                Some(Control::Button(bit)) => {
                    // A trigger presses a button past half way.
                    if level > 0.5 {
                        out.buttons |= bit;
                    }
                }
                Some(Control::LeftTrigger) => out.left_trigger = out.left_trigger.max(level),
                Some(Control::RightTrigger) => out.right_trigger = out.right_trigger.max(level),
            }
        }
        out
    }
}

/// The list a variable gives, logged.
fn from_var(var: &str) -> Option<Option<PadMap>> {
    let text = std::env::var(var).ok()?;
    let (map, bad) = PadMap::parse(&text);
    if !bad.is_empty() {
        tracing::warn!(var, ?bad, "pad buttons: pairs left out (names: A B X Y LB RB LS RS Menu View DpadUp DpadDown DpadLeft DpadRight LT RT, or None)");
    }
    if map.is_some() {
        tracing::info!(var, map = %text, "host pads: buttons set by the player");
    }
    Some(map)
}

static MAP: LazyLock<Option<PadMap>> = LazyLock::new(|| from_var("LARP_PAD_MAP").flatten());
/// `None`: unset, a PlayStation pad uses [`MAP`].
static MAP_PS: LazyLock<Option<Option<PadMap>>> = LazyLock::new(|| from_var("LARP_PAD_MAP_PS"));

/// Whether a PlayStation pad is connected, looked at again every 3 seconds
/// (a look lists the HID devices: not at every poll).
fn playstation_now() -> bool {
    static START: LazyLock<Instant> = LazyLock::new(Instant::now);
    static LOOKED: AtomicU64 = AtomicU64::new(0);
    static PRESENT: AtomicBool = AtomicBool::new(false);
    let now = START.elapsed().as_millis() as u64 + 1;
    let last = LOOKED.load(Ordering::Relaxed);
    if last == 0 || now - last >= 3000 {
        LOOKED.store(now, Ordering::Relaxed);
        PRESENT.store(super::playstation::present(), Ordering::Relaxed);
    }
    PRESENT.load(Ordering::Relaxed)
}

/// The host's pads, each as the player set its buttons.
pub(super) fn apply<const N: usize>(pads: [Option<PadState>; N]) -> [Option<PadState>; N] {
    let map = match &*MAP_PS {
        Some(ps) if pads.iter().any(Option::is_some) && playstation_now() => ps.as_ref(),
        _ => MAP.as_ref(),
    };
    match map {
        None => pads,
        Some(map) => pads.map(|p| p.map(|p| map.apply(p))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pad(buttons: u32, lt: f32, rt: f32) -> PadState {
        PadState {
            buttons,
            left_trigger: lt,
            right_trigger: rt,
            left_x: 0.25,
            ..PadState::default()
        }
    }

    #[test]
    fn unset_or_same_changes_nothing() {
        assert_eq!(PadMap::parse("").0, None);
        assert_eq!(PadMap::parse("A=A, lt = LT").0, None);
    }

    #[test]
    fn swaps_buttons_and_keeps_the_rest() {
        let map = PadMap::parse("A=B,B=A").0.unwrap();
        let out = map.apply(pad(A | X, 0.3, 0.0));
        assert_eq!(out.buttons, B | X);
        assert_eq!(out.left_trigger, 0.3);
        assert_eq!(out.left_x, 0.25);
    }

    #[test]
    fn triggers_and_buttons_cross() {
        let map = PadMap::parse("LT=RB;RB=RT").0.unwrap();
        assert_eq!(map.apply(pad(0, 0.4, 0.0)).buttons, 0, "under half way");
        let out = map.apply(pad(RIGHT_SHOULDER, 0.9, 0.0));
        assert_eq!(out.buttons, RIGHT_SHOULDER);
        assert_eq!(out.left_trigger, 0.0);
        assert_eq!(out.right_trigger, 1.0);
    }

    #[test]
    fn none_and_two_onto_one() {
        let map = PadMap::parse("Y=None,X=A").0.unwrap();
        assert_eq!(map.apply(pad(Y, 0.0, 0.0)).buttons, 0);
        assert_eq!(map.apply(pad(X | A, 0.0, 0.0)).buttons, A);
    }

    #[test]
    fn bad_pairs_are_left_out() {
        let (map, bad) = PadMap::parse("A=B, Q=A, B=Jump, nonsense");
        assert_eq!(bad, ["Q=A", "B=Jump", "nonsense"]);
        assert_eq!(map.unwrap().apply(pad(A, 0.0, 0.0)).buttons, B);
    }
}
