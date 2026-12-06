//! Versioned, deterministic physical input plans.

pub const CLICK_PLANNER_VERSION: u32 = 1;
pub const MIN_CLICK_SPEED: f64 = 0.5;
pub const MAX_CLICK_SPEED: f64 = 2.0;

pub const SCROLL_PLANNER_VERSION: u32 = 1;

#[derive(Debug, PartialEq, Eq)]
pub struct ScrollPlan {
    /// Delays after the previous detent, never a catch-up schedule.
    pub intervals_ms: Vec<u32>,
}

impl ScrollPlan {
    pub fn duration_ms(&self) -> u32 {
        self.intervals_ms.iter().sum()
    }
}

/// The first detent is immediate. Each subsequent delay draws 25..=45 ms
/// from the same fixed LCG, then divides by speed and rounds to milliseconds.
pub fn plan_scroll(notches: u8, seed: u32, speed: f64) -> Option<ScrollPlan> {
    if !(1..=30).contains(&notches) || !(MIN_CLICK_SPEED..=MAX_CLICK_SPEED).contains(&speed) {
        return None;
    }
    let mut rng = Rng(seed);
    Some(ScrollPlan {
        intervals_ms: (1..notches)
            .map(|_| (f64::from(25 + rng.draw(21)) / speed).round() as u32)
            .collect(),
    })
}

type Point = (i32, i32);

/// Inclusive screen-pixel bounds, in the coordinate space of the backend.
#[derive(Clone, Copy, Debug)]
pub struct ClickBounds {
    pub min: Point,
    pub max: Point,
}

impl ClickBounds {
    pub fn contains(self, (x, y): Point) -> bool {
        (self.min.0..=self.max.0).contains(&x) && (self.min.1..=self.max.1).contains(&y)
    }

    fn constrain(self, x: f64, y: f64) -> Point {
        (
            (x.round() as i32).clamp(self.min.0, self.max.0),
            (y.round() as i32).clamp(self.min.1, self.max.1),
        )
    }

    fn room(self, (x, y): Point, (dx, dy): (f64, f64)) -> f64 {
        fn axis(value: i32, min: i32, max: i32, direction: f64) -> f64 {
            if direction == 0.0 {
                f64::INFINITY
            } else {
                let edge = if direction > 0.0 { max } else { min };
                (f64::from(edge) - f64::from(value)) / direction
            }
        }
        axis(x, self.min.0, self.max.0, dx).min(axis(y, self.min.1, self.max.1, dy))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ClickMove {
    pub at_ms: u32,
    pub point: Point,
    /// Past the landing point. The dispatcher must prove the element hit here too.
    pub overshoot: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ClickPlan {
    pub moves: Vec<ClickMove>,
    pub movement_ms: u32,
    pub settle_ms: u32,
    pub hold_ms: u32,
}

impl ClickPlan {
    pub fn duration_ms(&self) -> u32 {
        self.movement_ms + self.settle_ms + self.hold_ms
    }
}

#[derive(Clone, Copy)]
pub struct ClickGeometry {
    pub start: Point,
    pub target: Point,
    pub window: ClickBounds,
    pub hit: ClickBounds,
    pub allow_overshoot: bool,
}

/// Fixed 32-bit LCG. Changes to arithmetic, draw order or rounding require
/// bumping the planner version because a saved seed may be replayed.
struct Rng(u32);

impl Rng {
    fn draw(&mut self, range: u32) -> u32 {
        self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (self.0 >> 8) % range
    }
}

fn smooth(t: f64) -> f64 {
    t * t * t * (10.0 + t * (-15.0 + 6.0 * t))
}

/// The backend supplies its fresh landing rectangle and window bounds. Each
/// generated pixel still needs the backend's window and hit checks at dispatch.
pub fn plan_click(
    geometry: ClickGeometry,
    seed: u32,
    speed: f64,
    hold_ms: Option<u16>,
) -> Option<ClickPlan> {
    let ClickGeometry {
        start,
        target,
        window,
        hit,
        allow_overshoot,
    } = geometry;
    if !(MIN_CLICK_SPEED..=MAX_CLICK_SPEED).contains(&speed)
        || !window.contains(start)
        || !window.contains(target)
        || !hit.contains(target)
        || matches!(hold_ms, Some(0 | 5001..))
    {
        return None;
    }
    let mut rng = Rng(seed);
    let jitter = f64::from(rng.draw(17)) - 8.0;
    let bend = (f64::from(rng.draw(101)) - 50.0) / 50.0;
    let overshoot = rng.draw(5) == 0;
    let overshoot_px = 3.0 + f64::from(rng.draw(5));
    let scaled = |ms: f64| (ms / speed).round() as u32;
    let mut plan = ClickPlan {
        moves: Vec::new(),
        movement_ms: 0,
        settle_ms: scaled(f64::from(24 + rng.draw(17))),
        hold_ms: hold_ms.map_or_else(|| scaled(f64::from(55 + rng.draw(31))), u32::from),
    };
    if start == target {
        return Some(plan);
    }

    let dx = f64::from(target.0) - f64::from(start.0);
    let dy = f64::from(target.1) - f64::from(start.1);
    let distance = dx.hypot(dy);
    let along = (dx / distance, dy / distance);
    let across = (-along.1, along.0);
    let forward_room = hit.room(target, along).min(window.room(target, along));
    let width = (1.0 + hit.room(target, along) + hit.room(target, (-along.0, -along.1))).max(1.0);
    let duration = scaled(
        (115.0 + 65.0 * (1.0 + distance / width).log2() + jitter)
            .round()
            .clamp(160.0, 650.0),
    );
    plan.movement_ms = duration;
    let extra =
        if allow_overshoot && overshoot && distance >= 48.0 && forward_room >= overshoot_px + 1.0 {
            overshoot_px
        } else {
            0.0
        };
    let correction = if extra == 0.0 { 0 } else { scaled(40.0) };
    let approach = duration - correction;
    let bend = bend.signum() * (0.35 + 0.65 * bend.abs()) * (distance * 0.16).min(44.0);
    let mut previous = start;
    let mut sample = |at_ms, progress: f64, offset: f64| {
        let mut point = window.constrain(
            f64::from(start.0) + along.0 * progress + across.0 * offset,
            f64::from(start.1) + along.1 * progress + across.1 * offset,
        );
        if at_ms == duration || (progress > distance && !hit.contains(point)) {
            point = target;
        }
        if point != previous || at_ms == duration {
            plan.moves.push(ClickMove {
                at_ms,
                point,
                overshoot: progress > distance && point != target,
            });
            previous = point;
        }
    };
    for at in (8..approach).step_by(8) {
        let progress = smooth(f64::from(at) / f64::from(approach));
        let offset = bend * 16.0 * (progress * (1.0 - progress)).powi(2);
        let progress = (distance + extra) * progress;
        // Once past the landing point, keep the return segment on the proved
        // approach axis. A rounded pixel outside the hit box stays at target.
        sample(at, progress, if progress > distance { 0.0 } else { offset });
    }
    if correction != 0 {
        sample(approach, distance + extra, 0.0);
        for at in (8..correction).step_by(8) {
            let progress = smooth(f64::from(at) / f64::from(correction));
            sample(approach + at, distance + extra * (1.0 - progress), 0.0);
        }
    }
    sample(duration, distance, 0.0);
    Some(plan)
}

pub const DRAG_PLANNER_VERSION: u32 = 1;

/// Fresh pointer origin and both observed endpoint rectangles for one drag.
/// The window is the bound client area; each hit box is the observed element.
#[derive(Clone, Copy, Debug)]
pub struct DragGeometry {
    pub start: Point,
    pub source: Point,
    pub destination: Point,
    pub window: ClickBounds,
    pub source_hit: ClickBounds,
    pub destination_hit: ClickBounds,
    /// Seeded overshoot is allowed only on the approach, where no button is
    /// down yet and every overshoot point stays inside the source element.
    pub allow_overshoot: bool,
}

/// Two click plans joined by a held carry. Timings are in dispatch order.
#[derive(Debug, PartialEq, Eq)]
pub struct DragPlan {
    pub approach: Vec<ClickMove>,
    pub approach_ms: u32,
    /// After reaching the source, before the button goes down.
    pub settle_ms: u32,
    /// Button held at the source, before the first carry move.
    pub hold_ms: u32,
    pub carry: Vec<ClickMove>,
    pub carry_ms: u32,
    /// After reaching the destination, before the button comes up.
    pub release_settle_ms: u32,
}

impl DragPlan {
    pub fn duration_ms(&self) -> u32 {
        self.approach_ms + self.settle_ms + self.hold_ms + self.carry_ms + self.release_settle_ms
    }
}

/// The carry draws its own deterministic sequence from the input seed so the
/// approach and carry do not share a random stream.
fn carry_seed(seed: u32) -> u32 {
    seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223)
}

/// Plan the pointer approach, the press, the held curve and the release from
/// one fresh observation. Returns None when any endpoint is outside the bound
/// client or its element, so the caller rejects before any input.
pub fn plan_drag(
    geometry: DragGeometry,
    seed: u32,
    speed: f64,
    hold_ms: Option<u16>,
) -> Option<DragPlan> {
    let DragGeometry {
        start,
        source,
        destination,
        window,
        source_hit,
        destination_hit,
        allow_overshoot,
    } = geometry;
    if !(MIN_CLICK_SPEED..=MAX_CLICK_SPEED).contains(&speed)
        || !window.contains(start)
        || !window.contains(source)
        || !window.contains(destination)
        || !source_hit.contains(source)
        || !destination_hit.contains(destination)
        || matches!(hold_ms, Some(0 | 5001..))
    {
        return None;
    }
    // The approach reuses the click model. Its generated hold is exactly the
    // pre-carry pause, and an explicit hold keeps its own value.
    let approach = plan_click(
        ClickGeometry {
            start,
            target: source,
            window,
            hit: source_hit,
            allow_overshoot,
        },
        seed,
        speed,
        hold_ms,
    )?;
    // The carry accelerates and decelerates on a seeded curve but never
    // overshoots the destination; it ends exactly on the destination point.
    let carry = plan_click(
        ClickGeometry {
            start: source,
            target: destination,
            window,
            hit: destination_hit,
            allow_overshoot: false,
        },
        carry_seed(seed),
        speed,
        None,
    )?;
    Some(DragPlan {
        approach: approach.moves,
        approach_ms: approach.movement_ms,
        settle_ms: approach.settle_ms,
        hold_ms: approach.hold_ms,
        carry: carry.moves,
        carry_ms: carry.movement_ms,
        release_settle_ms: carry.settle_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scroll_seed_and_speed_preserve_detents_and_bound_intervals() {
        let normal = plan_scroll(5, 42, 1.0).unwrap();
        assert_eq!(normal.intervals_ms, [32, 33, 38, 44]);
        assert_eq!(normal, plan_scroll(5, 42, 1.0).unwrap());
        assert_ne!(normal, plan_scroll(5, 43, 1.0).unwrap());
        assert_eq!(
            plan_scroll(5, 42, 2.0).unwrap().intervals_ms,
            [16, 17, 19, 22]
        );
        assert_eq!(plan_scroll(5, 42, 0.5).unwrap().duration_ms(), 294);
        assert_eq!(plan_scroll(1, 0, 1.0).unwrap().duration_ms(), 0);
        for seed in 0..256 {
            let plan = plan_scroll(30, seed, 1.0).unwrap();
            assert_eq!(plan.intervals_ms.len(), 29);
            assert!(plan.intervals_ms.iter().all(|ms| (25..=45).contains(ms)));
        }
        for speed in [f64::NAN, f64::INFINITY, 0.49, 2.01] {
            assert!(plan_scroll(3, 0, speed).is_none());
        }
        assert!(plan_scroll(0, 0, 1.0).is_none());
        assert!(plan_scroll(31, 0, 1.0).is_none());
    }

    fn geometry(distance: i32, width: i32) -> ClickGeometry {
        ClickGeometry {
            start: (100, 100),
            target: (100 + distance, 100),
            window: ClickBounds {
                min: (0, 0),
                max: (900, 300),
            },
            hit: ClickBounds {
                min: (100 + distance - width / 2, 90),
                max: (100 + distance + width / 2 - 1, 110),
            },
            allow_overshoot: true,
        }
    }

    #[test]
    fn seed_geometry_and_speed_determine_the_timetable() {
        let plan = |d, w, speed| plan_click(geometry(d, w), 42, speed, Some(123)).unwrap();
        let near = plan(120, 48, 1.0);
        let far = plan(720, 48, 1.0);
        assert_eq!(near, plan(120, 48, 1.0));
        assert!(near.movement_ms < far.movement_ms);
        assert!(near.movement_ms < plan(120, 12, 1.0).movement_ms);
        assert!(far.movement_ms < plan(720, 12, 1.0).movement_ms);
        let fast = plan(720, 48, 2.0);
        assert_eq!(fast.hold_ms, 123);
        assert!(fast.settle_ms < far.settle_ms);
        assert!(fast.movement_ms < far.movement_ms);
        assert_eq!(far.moves.last().unwrap().point, (820, 100));
        assert!(far.moves.iter().any(|event| event.point.1 != 100));
        let largest_step = far
            .moves
            .windows(2)
            .map(|p| p[1].point.0 - p[0].point.0)
            .max()
            .unwrap();
        let last = &far.moves[far.moves.len() - 2..];
        assert!((last[1].point.0 - last[0].point.0).abs() < largest_step);
    }

    fn drag_geometry() -> DragGeometry {
        DragGeometry {
            start: (120, 100),
            source: (200, 100),
            destination: (820, 100),
            window: ClickBounds {
                min: (0, 0),
                max: (900, 300),
            },
            source_hit: ClickBounds {
                min: (180, 90),
                max: (219, 110),
            },
            destination_hit: ClickBounds {
                min: (800, 90),
                max: (839, 110),
            },
            allow_overshoot: true,
        }
    }

    #[test]
    fn drag_plan_joins_approach_and_carry_on_their_endpoints() {
        let g = drag_geometry();
        let plan = plan_drag(g, 42, 1.0, None).unwrap();
        assert_eq!(plan, plan_drag(g, 42, 1.0, None).unwrap());
        assert_eq!(plan.approach.last().unwrap().point, g.source);
        assert_eq!(plan.carry.last().unwrap().point, g.destination);
        assert!(plan.carry.iter().all(|m| !m.overshoot));
        assert_eq!(
            plan.duration_ms(),
            plan.approach_ms
                + plan.settle_ms
                + plan.hold_ms
                + plan.carry_ms
                + plan.release_settle_ms
        );
        assert!(plan.approach.len() <= 165);
        assert!(plan.carry.len() <= 165);
    }

    #[test]
    fn drag_approach_overshoot_stays_inside_the_source_hit() {
        let g = drag_geometry();
        let seed = (0..256)
            .find(|s| {
                plan_drag(g, *s, 1.0, None)
                    .unwrap()
                    .approach
                    .iter()
                    .any(|m| m.overshoot)
            })
            .unwrap();
        let plan = plan_drag(g, seed, 1.0, None).unwrap();
        assert!(plan
            .approach
            .iter()
            .filter(|m| m.overshoot)
            .all(|m| g.source_hit.contains(m.point)));
        assert_eq!(plan.approach.last().unwrap().point, g.source);
        assert!(plan.carry.iter().all(|m| !m.overshoot));
    }

    #[test]
    fn drag_speed_scales_motion_but_not_an_explicit_hold() {
        let g = drag_geometry();
        let slow = plan_drag(g, 7, 0.5, Some(300)).unwrap();
        let fast = plan_drag(g, 7, 2.0, Some(300)).unwrap();
        assert_eq!(slow.hold_ms, 300);
        assert_eq!(fast.hold_ms, 300);
        assert!(fast.approach_ms < slow.approach_ms);
        assert!(fast.carry_ms < slow.carry_ms);
        assert!(fast.settle_ms < slow.settle_ms);
        assert!(fast.release_settle_ms < slow.release_settle_ms);
    }

    #[test]
    fn drag_with_pointer_already_on_source_has_no_approach_moves() {
        let mut g = drag_geometry();
        g.start = g.source;
        let plan = plan_drag(g, 42, 1.0, Some(80)).unwrap();
        assert!(plan.approach.is_empty());
        assert_eq!(plan.approach_ms, 0);
        assert_eq!(plan.hold_ms, 80);
        assert_eq!(plan.carry.last().unwrap().point, g.destination);
    }

    #[test]
    fn drag_rejects_bad_speed_and_out_of_bounds_endpoints() {
        let g = drag_geometry();
        assert!(plan_drag(g, 1, 1.0, None).is_some());
        assert!(plan_drag(g, 1, f64::NAN, None).is_none());
        assert!(plan_drag(g, 1, 0.4, None).is_none());
        assert!(plan_drag(g, 1, 2.5, None).is_none());
        assert!(plan_drag(g, 1, 1.0, Some(0)).is_none());
        assert!(plan_drag(g, 1, 1.0, Some(5001)).is_none());
        let mut outside = g;
        outside.start = (1000, 100);
        assert!(plan_drag(outside, 1, 1.0, None).is_none());
        let mut off_source = g;
        off_source.source = (250, 100);
        assert!(plan_drag(off_source, 1, 1.0, None).is_none());
        let mut off_dest = g;
        off_dest.destination = (850, 100);
        assert!(plan_drag(off_dest, 1, 1.0, None).is_none());
    }

    #[test]
    fn overshoot_is_seeded_and_stays_inside_the_hit_rectangle() {
        let roomy = geometry(720, 48);
        let seed = (0..256)
            .find(|seed| {
                plan_click(roomy, *seed, 1.0, None)
                    .unwrap()
                    .moves
                    .iter()
                    .any(|p| p.overshoot)
            })
            .unwrap();
        let wide = plan_click(roomy, seed, 1.0, None).unwrap();
        assert_eq!(wide.moves.last().unwrap().point, roomy.target);
        assert!(wide
            .moves
            .iter()
            .filter(|p| p.overshoot)
            .all(|p| roomy.hit.contains(p.point)));
        let mut edge = roomy;
        edge.hit.max.0 = edge.target.0;
        let plan = plan_click(edge, seed, 1.0, None).unwrap();
        assert!(plan
            .moves
            .iter()
            .all(|p| !p.overshoot && p.point.0 <= edge.target.0));
        edge.start = edge.target;
        assert!(plan_click(edge, seed, 1.0, None).unwrap().moves.is_empty());
        assert!(plan_click(edge, seed, f64::NAN, None).is_none());
    }
}

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{json, Value};

pub const MIN_TYPE_INTERVAL_MS: u32 = 1;
pub const MAX_TYPE_INTERVAL_MS: u32 = 2_000;
pub const TYPING_PLANNER_VERSION: u32 = 2;
pub const MIN_TYPING_SPEED: f64 = 0.5;
pub const MAX_TYPING_SPEED: f64 = 2.0;
pub const MAX_TYPING_HOLD_MS: u32 = 300;

/// Keeping the wire shape here gives native workflows and control the same
/// validation rules without a dependency on either runner.
#[derive(Clone, Copy, Debug, Serialize, PartialEq)]
#[serde(untagged)]
pub enum InputTiming {
    Fixed {
        interval_ms: u32,
    },
    Timed {
        #[serde(skip_serializing_if = "Option::is_none")]
        speed: Option<f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        seed: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        typo_correction: Option<bool>,
    },
}

impl InputTiming {
    pub fn validate(self) -> Result<(), &'static str> {
        match self {
            Self::Fixed { interval_ms }
                if !(MIN_TYPE_INTERVAL_MS..=MAX_TYPE_INTERVAL_MS).contains(&interval_ms) =>
            {
                Err("interval_ms must be 1..=2000")
            }
            Self::Timed {
                speed: Some(speed), ..
            } if !(MIN_TYPING_SPEED..=MAX_TYPING_SPEED).contains(&speed) => {
                Err("speed must be 0.5..=2")
            }
            _ => Ok(()),
        }
    }

    pub fn validate_text(self, keys: bool, text: &str) -> Result<(), &'static str> {
        self.validate()?;
        if matches!(
            self,
            Self::Timed {
                typo_correction: Some(true),
                ..
            }
        ) && (!keys || !text.bytes().all(|byte| matches!(byte, b' '..=b'~')))
        {
            return Err("typo_correction requires mode=keys and single-line ASCII text");
        }
        Ok(())
    }

    pub fn unsupported_message(self) -> &'static str {
        match self {
            Self::Fixed { .. } => "a fixed keystroke interval is only available on Linux X11",
            Self::Timed { .. } => "human typing rhythm is only available on Linux X11",
        }
    }
}

impl<'de> Deserialize<'de> for InputTiming {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::{value::MapAccessDeserializer, Error, MapAccess, Visitor};

        // A present null differs from an omitted field in the public schema.
        fn present<'de, D: Deserializer<'de>, T: Deserialize<'de>>(
            deserializer: D,
        ) -> Result<Option<T>, D::Error> {
            T::deserialize(deserializer).map(Some)
        }

        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Fields {
            #[serde(default, deserialize_with = "present")]
            interval_ms: Option<u32>,
            #[serde(default, deserialize_with = "present")]
            speed: Option<f64>,
            #[serde(default, deserialize_with = "present")]
            seed: Option<u32>,
            #[serde(default, deserialize_with = "present")]
            typo_correction: Option<bool>,
        }

        struct TimingObject;
        impl<'de> Visitor<'de> for TimingObject {
            type Value = Fields;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("an input_timing object")
            }

            fn visit_map<A: MapAccess<'de>>(self, fields: A) -> Result<Fields, A::Error> {
                Fields::deserialize(MapAccessDeserializer::new(fields))
            }
        }

        let Fields {
            interval_ms,
            speed,
            seed,
            typo_correction,
        } = deserializer.deserialize_map(TimingObject)?;
        let timing = if let Some(interval_ms) = interval_ms {
            if speed.is_some() || seed.is_some() || typo_correction.is_some() {
                return Err(D::Error::custom(
                    "interval_ms is mutually exclusive with speed, seed and typo_correction",
                ));
            }
            Self::Fixed { interval_ms }
        } else {
            Self::Timed {
                speed,
                seed,
                typo_correction,
            }
        };
        timing.validate().map_err(D::Error::custom)?;
        Ok(timing)
    }
}

pub fn typing_options_schema() -> Value {
    json!({
        "description": "Optional Linux X11 timing. Use a fixed interval or enable human typing rhythm with a seeded schedule.",
        "oneOf": [
            {
                "type": "object", "additionalProperties": false, "required": ["interval_ms"],
                "properties": {"interval_ms": {"type": "integer", "minimum": MIN_TYPE_INTERVAL_MS, "maximum": MAX_TYPE_INTERVAL_MS}}
            },
            {
                "type": "object", "additionalProperties": false,
                "properties": {
                    "speed": {"type": "number", "minimum": MIN_TYPING_SPEED, "maximum": MAX_TYPING_SPEED, "default": 1},
                    "seed": {"type": "integer", "minimum": 0, "maximum": u32::MAX, "description": "Generated and reported when omitted."},
                    "typo_correction": {"type": "boolean", "default": false, "description": "Allow at most one corrected typo, with a seeded 5% trigger, in a provable ordinary single-line field with mode=keys and ASCII text."}
                }
            }
        ]
    })
}

pub struct TypingRequest<'a> {
    pub chars: &'a [char],
    pub seed: u32,
    pub speed: f64,
    pub typo: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StrokeRole {
    Text,
    Typo,
    Backspace,
    Retype,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TypingStroke {
    pub ch: char,
    pub down_at_ms: u32,
    pub hold_ms: u32,
    pub role: StrokeRole,
}

#[derive(Debug, PartialEq, Eq)]
pub struct TypingPlan {
    pub version: u32,
    pub seed: u32,
    pub strokes: Vec<TypingStroke>,
    pub typo_index: Option<usize>,
    pub duration_ms: u32,
}

// One neighboring key per letter on US QWERTY. The backend checks both
// the intended character and its substitute against the live key map.
const LETTER_NEIGHBORS: &[u8; 26] = b"svxswdfguhjknbiowearycqztx";

fn neighboring_letter(ch: char) -> Option<char> {
    let lower = ch.to_ascii_lowercase();
    if !lower.is_ascii_lowercase() {
        return None;
    }
    let neighbor = char::from(LETTER_NEIGHBORS[lower as usize - 'a' as usize]);
    Some(if ch.is_ascii_uppercase() {
        neighbor.to_ascii_uppercase()
    } else {
        neighbor
    })
}

fn extra_gap(previous: char, next: char) -> u32 {
    let mut extra = match previous {
        ' ' => 30,
        ch if ch.is_ascii_punctuation()
            || matches!(ch, '，' | '。' | '！' | '？' | '、' | '；' | '：') =>
        {
            70
        }
        _ => 0,
    };
    if previous == next {
        extra += 35;
    }
    if (previous.is_uppercase() && next.is_lowercase())
        || (previous.is_lowercase() && next.is_uppercase())
    {
        extra += 45;
    }
    extra
}

pub fn plan_typing(request: TypingRequest<'_>) -> Option<TypingPlan> {
    let TypingRequest {
        chars,
        seed,
        speed,
        typo,
    } = request;
    if chars.is_empty() || !(MIN_TYPING_SPEED..=MAX_TYPING_SPEED).contains(&speed) {
        return None;
    }
    let mut rng = Rng(seed);
    let typo = if typo && chars.len() >= 3 && chars.iter().all(char::is_ascii) {
        let candidates: Vec<_> = chars
            .iter()
            .enumerate()
            .filter_map(|(index, &ch)| neighboring_letter(ch).map(|wrong| (index, wrong)))
            .collect();
        // Version 2 draws once per eligible, explicitly enabled action. Five
        // outcomes out of 100 permit one correction; the next draw selects its
        // position. Disabled or ineligible actions consume no trigger draw.
        if candidates.is_empty() || rng.draw(100) >= 5 {
            None
        } else {
            Some(candidates[rng.draw(candidates.len() as u32) as usize])
        }
    } else {
        None
    };
    let events = chars.iter().enumerate().flat_map(|(index, &ch)| {
        if let Some((_, wrong)) = typo.filter(|(at, _)| *at == index) {
            [
                Some((wrong, StrokeRole::Typo)),
                Some(('\u{8}', StrokeRole::Backspace)),
                Some((ch, StrokeRole::Retype)),
            ]
        } else {
            [Some((ch, StrokeRole::Text)), None, None]
        }
    });
    let scaled = |ms: u32| (f64::from(ms) / speed).round() as u32;
    let mut strokes: Vec<TypingStroke> =
        Vec::with_capacity(chars.len() + 2 * usize::from(typo.is_some()));
    for (ch, role) in events.flatten() {
        let down_at_ms = match strokes.last() {
            Some(previous) => previous
                .down_at_ms
                .checked_add(scaled(140 + rng.draw(81) + extra_gap(previous.ch, ch)))?,
            None => 0,
        };
        strokes.push(TypingStroke {
            ch,
            down_at_ms,
            hold_ms: scaled(94 + rng.draw(45)),
            role,
        });
    }
    let last = strokes.last()?;
    Some(TypingPlan {
        version: TYPING_PLANNER_VERSION,
        seed,
        typo_index: typo.map(|(index, _)| index),
        duration_ms: last.down_at_ms.checked_add(last.hold_ms)?,
        strokes,
    })
}

#[cfg(test)]
mod typing_tests {
    use super::*;

    fn plan(text: &str, seed: u32, speed: f64, typo: bool) -> Option<TypingPlan> {
        plan_typing(TypingRequest {
            chars: &text.chars().collect::<Vec<_>>(),
            seed,
            speed,
            typo,
        })
    }

    #[test]
    fn version_two_has_stable_draws_and_speed_scaling() {
        let text = "AaLLoo!!, .? Zz";
        let normal = plan(text, 42, 1.0, false).unwrap();
        assert_eq!(normal, plan(text, 42, 1.0, false).unwrap());
        let different = plan(text, 43, 1.0, false).unwrap();
        let fast = plan(text, 42, 2.0, false).unwrap();
        let slow = plan(text, 42, 0.5, false).unwrap();
        assert_eq!(normal.version, 2);
        assert_eq!(normal.seed, 42);
        assert_eq!(
            normal.strokes.iter().map(|s| s.ch).collect::<String>(),
            text
        );
        assert_eq!(normal.strokes[0].down_at_ms, 0);
        assert_eq!(normal.strokes[0].hold_ms, 98);
        assert_ne!(
            normal.strokes[1].down_at_ms,
            different.strokes[1].down_at_ms
        );
        assert_ne!(normal.strokes[0].hold_ms, different.strokes[0].hold_ms);
        for ((stroke, fast), slow) in normal.strokes.iter().zip(&fast.strokes).zip(&slow.strokes) {
            assert!((94..=138).contains(&stroke.hold_ms));
            assert_eq!(fast.hold_ms, stroke.hold_ms.div_ceil(2));
            assert_eq!(slow.hold_ms, stroke.hold_ms * 2);
            assert!(slow.hold_ms <= MAX_TYPING_HOLD_MS);
        }
        assert!(fast.duration_ms < normal.duration_ms && normal.duration_ms < slow.duration_ms);
    }

    #[test]
    fn transition_penalties_are_separate_from_seeded_jitter() {
        let gap = |text| plan(text, 42, 1.0, false).unwrap().strokes[1].down_at_ms;
        let base = gap("ab");
        assert!((140..=220).contains(&base));
        assert_eq!(gap("aa"), base + 35);
        assert_eq!(gap("aA"), base + 45);
        assert_eq!(gap(" a"), base + 30);
        assert_eq!(gap("!a"), base + 70);
        assert_eq!(gap("，好"), gap("你好") + 70);
    }

    #[test]
    fn correction_has_one_layout_neighbor_backspace_and_retype() {
        let text = "AaLLoo!!, .? Zz";
        let plain = plan(text, 347, 1.0, false).unwrap();
        assert_eq!(plain.typo_index, None);
        assert!(plain.strokes.iter().all(|s| s.role == StrokeRole::Text));
        let mut hits = 0;
        for seed in 0..1000 {
            let disabled = plan(text, seed, 1.0, false).unwrap();
            assert_eq!(disabled.typo_index, None);
            let corrected = plan(text, seed, 1.0, true).unwrap();
            let Some(at) = corrected.typo_index else {
                assert_eq!(corrected.strokes.len(), plain.strokes.len());
                assert!(corrected.strokes.iter().all(|s| s.role == StrokeRole::Text));
                continue;
            };
            hits += 1;
            let original = plain.strokes[at].ch;
            assert_eq!(corrected.strokes.len(), plain.strokes.len() + 2);
            assert_eq!(corrected.strokes[at].role, StrokeRole::Typo);
            assert_ne!(corrected.strokes[at].ch, original);
            assert_eq!(
                corrected.strokes[at].ch.is_uppercase(),
                original.is_uppercase()
            );
            assert_eq!(
                (corrected.strokes[at + 1].role, corrected.strokes[at + 1].ch),
                (StrokeRole::Backspace, '\u{8}')
            );
            assert_eq!(
                (corrected.strokes[at + 2].role, corrected.strokes[at + 2].ch),
                (StrokeRole::Retype, original)
            );
            assert_eq!(
                corrected
                    .strokes
                    .iter()
                    .filter(|s| matches!(s.role, StrokeRole::Text | StrokeRole::Retype))
                    .map(|s| s.ch)
                    .collect::<String>(),
                text
            );
        }
        assert_eq!(hits, 51, "version 2: 51 of seeds 0..1000 trigger a typo");
        for text in ["你好，世界！你好。", "Ab", "!?."] {
            assert_eq!(plan(text, 42, 1.0, true), plan(text, 42, 1.0, false));
        }
    }

    #[test]
    fn fixed_typo_samples_cover_hit_miss_and_disabled() {
        let text = "AaLLoo!!, .? Zz";
        for (name, seed, enabled, hit) in [
            ("hit", 18, true, true),
            ("miss", 42, true, false),
            ("disabled", 18, false, false),
        ] {
            let sample = plan(text, seed, 1.0, enabled).unwrap();
            assert_eq!(sample, plan(text, seed, 1.0, enabled).unwrap());
            assert_eq!(sample.typo_index.is_some(), hit);
            println!("{name}: speed=1 typo={enabled} {sample:?}");
        }
    }

    #[test]
    fn empty_text_and_invalid_speeds_have_no_plan() {
        assert!(plan("", 0, 1.0, false).is_none());
        for speed in [0.49, 2.01, f64::NAN, f64::INFINITY] {
            assert!(plan("a", 0, speed, false).is_none());
        }
    }
}
