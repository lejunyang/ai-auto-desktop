//! Print the exact plan the running `plan_typing` produces for the GTK
//! acceptance harness, so the harness pairs real application events with this
//! build's plan instead of re-implementing the planner.
//!
//! Usage: typing_plan <text> <seed> <speed> <typo:0|1>

use aad_platform::input_timing::{plan_typing, StrokeRole, TypingRequest};
use serde_json::json;

fn role_name(role: StrokeRole) -> &'static str {
    match role {
        StrokeRole::Text => "text",
        StrokeRole::Typo => "typo",
        StrokeRole::Backspace => "backspace",
        StrokeRole::Retype => "retype",
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [text, seed, speed, typo] = args.as_slice() else {
        eprintln!("usage: typing_plan <text> <seed> <speed> <typo:0|1>");
        std::process::exit(2);
    };
    let seed: u32 = seed.parse().expect("seed must be a u32");
    let speed: f64 = speed.parse().expect("speed must be a number");
    let typo = match typo.as_str() {
        "1" | "true" => true,
        "0" | "false" => false,
        other => {
            eprintln!("typo must be 0 or 1, got {other:?}");
            std::process::exit(2);
        }
    };
    let chars: Vec<char> = text.chars().collect();
    let Some(plan) = plan_typing(TypingRequest {
        chars: &chars,
        seed,
        speed,
        typo,
    }) else {
        eprintln!("plan_typing rejected the request");
        std::process::exit(3);
    };
    let strokes: Vec<_> = plan
        .strokes
        .iter()
        .map(|stroke| {
            json!({
                "ch": stroke.ch.to_string(),
                "codepoint": stroke.ch as u32,
                "role": role_name(stroke.role),
                "down_at_ms": stroke.down_at_ms,
                "hold_ms": stroke.hold_ms,
            })
        })
        .collect();
    println!(
        "{}",
        json!({
            "version": plan.version,
            "seed": plan.seed,
            "typo_index": plan.typo_index,
            "duration_ms": plan.duration_ms,
            "strokes": strokes,
        })
    );
}
