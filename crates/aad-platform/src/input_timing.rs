//! Versioned, deterministic input schedules.

pub const TYPING_PLANNER_VERSION: u32 = 1;
pub const MIN_TYPING_SPEED: f64 = 0.5;
pub const MAX_TYPING_SPEED: f64 = 2.0;
pub const MAX_TYPING_HOLD_MS: u32 = 300;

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

/// Fixed 32-bit LCG, shared in design with the click planner. Changes to
/// arithmetic, draw order, or rounding require a new planner version.
struct Rng(u32);

impl Rng {
    fn draw(&mut self, range: u32) -> u32 {
        self.0 = self.0.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        (self.0 >> 8) % range
    }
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
        if candidates.is_empty() {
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
mod tests {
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
    fn version_one_has_stable_draws_and_speed_scaling() {
        let text = "AaLLoo!!, .? Zz";
        let normal = plan(text, 42, 1.0, false).unwrap();
        assert_eq!(normal, plan(text, 42, 1.0, false).unwrap());
        let different = plan(text, 43, 1.0, false).unwrap();
        let fast = plan(text, 42, 2.0, false).unwrap();
        let slow = plan(text, 42, 0.5, false).unwrap();
        assert_eq!(normal.version, 1);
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
        for seed in 0..100 {
            let corrected = plan(text, seed, 1.0, true).unwrap();
            let at = corrected.typo_index.unwrap();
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
        for text in ["你好，世界！你好。", "Ab", "!?."] {
            assert_eq!(plan(text, 42, 1.0, true), plan(text, 42, 1.0, false));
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
