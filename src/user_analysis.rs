//! Built-in per-user analyzers for `user_batch` tools.
//!
//! `quizgate_readiness` mirrors QuizGate `levelUpPolicy.mjs` (soft gates, per-question accuracy).
//! It only **proposes** a next level; it never edits `profile.json`.
//! Cases in `tests/fixtures/level_up_golden.json` are shared with the JS and Java ports.

use serde_json::{json, Map, Value};

pub const DEFAULT_MIN_ACCURACY_PCT: i64 = 75;
pub const DEFAULT_MIN_CORRECT: i64 = 5;
/// Sentinel: use `skipped <= answered` instead of a percent cap.
pub const DEFAULT_MAX_SKIP_PCT: i64 = -1;
pub const PACK_MAX_LEVEL: i64 = 3;
pub const ANALYSIS_WINDOW_DAYS: usize = 7;
pub const ANALYSIS_SCHEMA: &str = "quizgate.analysis.v1";

const ACCURACY_BASIS_QUESTION: &str = "first_try_per_question";
const ACCURACY_BASIS_TAPS: &str = "right_over_taps";

fn num(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        Value::Bool(true) => Some(1.0),
        Value::Bool(false) => Some(0.0),
        _ => None,
    }
}

fn non_neg(v: Option<&Value>) -> i64 {
    v.and_then(num)
        .filter(|n| n.is_finite() && *n > 0.0)
        .map(|n| n.floor() as i64)
        .unwrap_or(0)
}

fn parse_min_accuracy(raw: &Value) -> i64 {
    match num(raw) {
        Some(n) if n.is_finite() && (1.0..=100.0).contains(&n) => n.floor() as i64,
        _ => DEFAULT_MIN_ACCURACY_PCT,
    }
}

fn parse_min_correct(raw: &Value) -> i64 {
    match num(raw) {
        Some(n) if n.is_finite() && (1.0..=10_000.0).contains(&n) => n.floor() as i64,
        _ => DEFAULT_MIN_CORRECT,
    }
}

fn parse_max_skip(raw: &Value) -> i64 {
    match num(raw) {
        Some(n) if n.is_finite() && (0.0..=100.0).contains(&n) => n.floor() as i64,
        _ => DEFAULT_MAX_SKIP_PCT,
    }
}

fn is_set(v: Option<&Value>) -> bool {
    !matches!(v, None | Some(Value::Null)) && v != Some(&Value::String(String::new()))
}

/// Port of `evaluateLevelUp(counts, settings)`; returns the same JSON shape.
pub fn evaluate_level_up(counts: &Value, settings: &Value) -> Value {
    let asked = non_neg(counts.get("asked"));
    let right = non_neg(counts.get("right"));
    let wrong = non_neg(counts.get("wrong"));
    let skipped = non_neg(counts.get("skipped"));
    let first_try = non_neg(counts.get("first_try").or_else(|| counts.get("firstTry")));
    let missed = non_neg(counts.get("missed"));
    let per_question = first_try + missed > 0;

    let min_accuracy_pct = match settings.get("level_up_min_accuracy_pct") {
        Some(v) if !v.is_null() => parse_min_accuracy(v),
        _ => DEFAULT_MIN_ACCURACY_PCT,
    };
    let min_correct = match settings.get("level_up_min_correct") {
        Some(v) if !v.is_null() => parse_min_correct(v),
        _ => DEFAULT_MIN_CORRECT,
    };
    let max_skip_pct = match settings.get("level_up_max_skip_pct") {
        v if is_set(v) => parse_max_skip(v.unwrap()),
        _ => DEFAULT_MAX_SKIP_PCT,
    };

    let answered = if per_question { first_try + missed } else { right + wrong };
    let accuracy_pct = if per_question {
        (100.0 * first_try as f64 / (first_try + missed) as f64).round() as i64
    } else if answered > 0 {
        (100.0 * right as f64 / answered as f64).round() as i64
    } else {
        0
    };
    let skip_pct = if asked > 0 {
        (100.0 * skipped as f64 / asked as f64).round() as i64
    } else {
        0
    };
    let enough_correct = right >= min_correct;
    let accurate_enough = answered > 0 && accuracy_pct >= min_accuracy_pct;
    let skips_ok = if max_skip_pct < 0 {
        answered + skipped > 0 && skipped <= answered
    } else {
        asked > 0 && skip_pct <= max_skip_pct
    };
    let eligible = enough_correct && accurate_enough && skips_ok;

    let mut reasons: Vec<&str> = vec![];
    if !enough_correct {
        reasons.push("below_min_correct");
    }
    if !accurate_enough {
        reasons.push(if answered == 0 { "no_answered_samples" } else { "below_min_accuracy" });
    }
    if !skips_ok {
        reasons.push(if answered + skipped == 0 {
            "no_asks"
        } else if max_skip_pct < 0 {
            "skips_exceed_answered"
        } else {
            "skip_rate_too_high"
        });
    }
    if eligible {
        reasons.push("level_up_thresholds_met");
    }

    json!({
        "eligible": eligible,
        "enough_correct": enough_correct,
        "accurate_enough": accurate_enough,
        "skips_ok": skips_ok,
        "accuracy_basis": if per_question { ACCURACY_BASIS_QUESTION } else { ACCURACY_BASIS_TAPS },
        "observed": {
            "asked": asked,
            "solved": right,
            "first_try": first_try,
            "missed": missed,
            "wrong_taps": wrong,
            "skipped": skipped,
            "accuracy_pct": accuracy_pct,
            "skip_pct": skip_pct,
            "right": right,
            "wrong": wrong,
        },
        "thresholds": {
            "min_accuracy_pct": min_accuracy_pct,
            "min_correct": min_correct,
            "max_skip_pct": if max_skip_pct < 0 { Value::Null } else { json!(max_skip_pct) },
            "skip_rule": if max_skip_pct < 0 { "skipped_le_answered" } else { "max_skip_pct_of_asked" },
        },
        "reasons": reasons,
    })
}

/// Sum the `today` counters of day files (any order).
pub fn window_counts(days: &[(String, Value)]) -> Value {
    let keys = ["asked", "right", "wrong", "skipped", "first_try", "missed"];
    let mut sums = Map::new();
    for k in keys {
        let total: i64 = days
            .iter()
            .map(|(_, d)| non_neg(d.get("today").and_then(|t| t.get(k))))
            .sum();
        sums.insert(k.to_string(), json!(total));
    }
    Value::Object(sums)
}

/// Build `analysis.json` for one user. `days` are `(day, json)` pairs, newest first; at most
/// [`ANALYSIS_WINDOW_DAYS`] are used. `profile` supplies `settings` (thresholds, current level).
pub fn quizgate_readiness(user: &str, days: &[(String, Value)], profile: Option<&Value>, now_ms: u64) -> Value {
    let window: Vec<(String, Value)> = days.iter().take(ANALYSIS_WINDOW_DAYS).cloned().collect();
    let counts = window_counts(&window);
    let settings = profile
        .and_then(|p| p.get("settings"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let level_up = evaluate_level_up(&counts, &settings);
    let level = settings
        .get("curriculum_level")
        .and_then(num)
        .filter(|n| n.is_finite())
        .map(|n| n.floor().max(0.0) as i64)
        .unwrap_or(0);
    let eligible = level_up["eligible"].as_bool().unwrap_or(false);
    let next_level = if eligible && level < PACK_MAX_LEVEL {
        json!((level + 1).min(PACK_MAX_LEVEL))
    } else {
        Value::Null
    };
    json!({
        "schema": ANALYSIS_SCHEMA,
        "user_uuid": user,
        "updated_at_ms": now_ms,
        "window_days": window.iter().map(|(d, _)| d.clone()).collect::<Vec<_>>(),
        "window": counts,
        "level": level,
        "level_up": level_up,
        "proposal": {
            "next_level": next_level,
            "requires_parent_confirm": true,
            "applied": false,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_cases_match_the_shared_fixture() {
        let text = include_str!("../tests/fixtures/level_up_golden.json");
        let cases: Value = serde_json::from_str(text).unwrap();
        for c in cases["cases"].as_array().unwrap() {
            let got = evaluate_level_up(&c["counts"], c.get("settings").unwrap_or(&json!({})));
            let want = &c["expect"];
            let name = c["name"].as_str().unwrap_or("?");
            assert_eq!(got["eligible"], want["eligible"], "{name}: eligible");
            assert_eq!(got["accuracy_basis"], want["accuracy_basis"], "{name}: basis");
            assert_eq!(got["observed"]["accuracy_pct"], want["accuracy_pct"], "{name}: accuracy_pct");
            assert_eq!(got["reasons"], want["reasons"], "{name}: reasons");
        }
    }

    #[test]
    fn readiness_proposes_but_never_applies() {
        let day = json!({"today": {"asked": 12, "right": 10, "wrong": 2, "skipped": 0, "first_try": 9, "missed": 1}});
        let days = vec![("2026-12-20".to_string(), day)];
        let profile = json!({"settings": {"curriculum_level": 1}});
        let a = quizgate_readiness("u", &days, Some(&profile), 5);
        assert_eq!(a["level_up"]["eligible"], true);
        assert_eq!(a["proposal"]["next_level"], 2);
        assert_eq!(a["proposal"]["applied"], false);
        let maxed = json!({"settings": {"curriculum_level": 3}});
        assert!(quizgate_readiness("u", &days, Some(&maxed), 5)["proposal"]["next_level"].is_null());
    }
}
