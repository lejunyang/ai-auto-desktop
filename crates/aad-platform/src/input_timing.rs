//! Deterministic movement and timing for physical input.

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
