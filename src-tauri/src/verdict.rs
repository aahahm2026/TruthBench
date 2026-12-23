// Deterministic verdict evaluation: hard/soft gates, thresholds, deltas.
// Pure function — no I/O, no globals.

use crate::types::{Delta, Gate, RunMetrics, StepId, StepResult, StepStatus, Verdict};
use std::collections::HashMap;

pub const DEFAULT_THRESHOLD_PCT: f64 = 20.0;

pub struct Evaluation {
    pub verdict: Verdict,
    pub warnings: Vec<String>,
    pub regressions: Vec<Delta>,
    pub not_compared: Vec<String>,
}

pub fn evaluate(
    steps: &[StepResult],
    gates: &HashMap<StepId, Gate>,
    metrics: &RunMetrics,
    baseline: Option<&RunMetrics>,
    threshold_pct: f64,
) -> Evaluation {
    let mut warnings = Vec::new();
    let mut broken = false;

    for s in steps {
        // Steps absent from the gate map default to Soft: an unregistered
        // step can never escalate a run to BROKEN on its own.
        let gate = gates.get(&s.id).copied().unwrap_or(Gate::Soft);
        match s.status {
            StepStatus::Failed => {
                if gate == Gate::Hard {
                    broken = true;
                } else {
                    // Adjustment #1: soft failures are warnings only — they
                    // never change the verdict class.
                    let first = s
                        .errors
                        .first()
                        .map(|e| e.as_str())
                        .unwrap_or("no error output");
                    warnings.push(format!("{:?} failed: {}", s.id, first));
                }
            }
            StepStatus::Warning => {
                // Hung/slow probe notes surface without affecting the class.
                for e in &s.errors {
                    warnings.push(format!("{:?}: {}", s.id, e));
                }
            }
            _ => {}
        }
    }

    let mut regressions = Vec::new();
    let mut not_compared = Vec::new();

    // The four comparable metrics (peak_cpu_pct / vram_mb are not compared
    // per plan). Values <= 0 are ignored — a percentage delta is meaningless
    // on a non-positive base.
    let f = |v: Option<u64>| v.map(|x| x as f64);
    for (name, cur, base) in [
        (
            "startup_ms",
            f(metrics.startup_ms),
            baseline.and_then(|b| f(b.startup_ms)),
        ),
        (
            "build_ms",
            f(metrics.build_ms),
            baseline.and_then(|b| f(b.build_ms)),
        ),
        (
            "tests_ms",
            f(metrics.tests_ms),
            baseline.and_then(|b| f(b.tests_ms)),
        ),
        (
            "peak_ram_mb",
            metrics.peak_ram_mb,
            baseline.and_then(|b| b.peak_ram_mb),
        ),
    ] {
        match (cur, base) {
            (Some(c), Some(b)) if c > 0.0 && b > 0.0 => {
                // Strict >: exactly at the threshold is not a regression.
                if c > b * (1.0 + threshold_pct / 100.0) {
                    regressions.push(Delta {
                        metric: name.to_string(),
                        before: b,
                        after: c,
                        pct: (c - b) / b * 100.0,
                    });
                }
            }
            (Some(_), Some(_)) => {} // non-positive: ignored per plan
            (None, _) => not_compared.push(format!(
                "{}: skipped (not measured in current run)",
                name
            )),
            (_, None) => not_compared.push(format!("{}: no baseline", name)),
        }
    }

    // Broken takes precedence over Slowdown (plan: hard gates first).
    let verdict = if broken {
        Verdict::Broken
    } else if !regressions.is_empty() {
        Verdict::Slowdown
    } else {
        Verdict::Verified
    };

    Evaluation {
        verdict,
        warnings,
        regressions,
        not_compared,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Gate, RunMetrics, StepId, StepResult, StepStatus, Verdict};
    use std::collections::HashMap;

    fn step(id: StepId, status: StepStatus, errors: Vec<String>) -> StepResult {
        StepResult {
            id,
            status,
            exit_code: None,
            duration_ms: 100,
            tail: String::new(),
            errors,
        }
    }

    fn metrics(
        startup: Option<u64>,
        build: Option<u64>,
        tests: Option<u64>,
        ram: Option<f64>,
    ) -> RunMetrics {
        RunMetrics {
            startup_ms: startup,
            build_ms: build,
            tests_ms: tests,
            peak_ram_mb: ram,
            peak_cpu_pct: None,
            vram_mb: None,
        }
    }

    fn gates() -> HashMap<StepId, Gate> {
        let mut m = HashMap::new();
        m.insert(StepId::Build, Gate::Hard);
        m.insert(StepId::UnitTests, Gate::Hard);
        m.insert(StepId::Lint, Gate::Soft);
        m.insert(StepId::Format, Gate::Soft);
        m.insert(StepId::Typecheck, Gate::Soft);
        m.insert(StepId::UiSmoke, Gate::Soft);
        m
    }

    #[test]
    fn hard_failure_is_broken() {
        // (a)
        let ev = evaluate(
            &[step(
                StepId::Build,
                StepStatus::Failed,
                vec!["error: cannot find function".to_string()],
            )],
            &gates(),
            &metrics(None, None, None, None),
            None,
            DEFAULT_THRESHOLD_PCT,
        );
        assert_eq!(ev.verdict, Verdict::Broken);
    }

    #[test]
    fn soft_failures_are_warnings_only() {
        // (b) adjustment #1: soft failures never change the verdict class.
        let ev = evaluate(
            &[
                step(StepId::Build, StepStatus::Passed, vec![]),
                step(StepId::UnitTests, StepStatus::Passed, vec![]),
                step(
                    StepId::Lint,
                    StepStatus::Failed,
                    vec!["error: unused variable".to_string()],
                ),
                step(StepId::Format, StepStatus::Failed, vec!["diff found".to_string()]),
            ],
            &gates(),
            &metrics(None, None, None, None),
            None,
            DEFAULT_THRESHOLD_PCT,
        );
        assert_eq!(ev.verdict, Verdict::Verified);
        assert_eq!(ev.warnings.len(), 2);
    }

    #[test]
    fn under_threshold_is_verified() {
        // (c) — plan's numbers were inconsistent (1000 -> 1210 is +21%, not
        // "+11%"); intent kept: below threshold -> Verified.
        let ev = evaluate(
            &[],
            &gates(),
            &metrics(None, None, None, Some(1100.0)),
            Some(&metrics(None, None, None, Some(1000.0))),
            20.0,
        );
        assert_eq!(ev.verdict, Verdict::Verified);
        assert!(ev.regressions.is_empty());
    }

    #[test]
    fn over_threshold_regression_is_slowdown() {
        // (d) 1000 -> 1201 = +20.1%
        let ev = evaluate(
            &[],
            &gates(),
            &metrics(None, None, None, Some(1201.0)),
            Some(&metrics(None, None, None, Some(1000.0))),
            20.0,
        );
        assert_eq!(ev.verdict, Verdict::Slowdown);
        assert_eq!(ev.regressions.len(), 1);
        assert!((ev.regressions[0].pct - 20.1).abs() < 0.01);
    }

    #[test]
    fn exactly_at_threshold_is_verified() {
        // (e) strict >: exactly +20.0% is not a regression.
        let ev = evaluate(
            &[],
            &gates(),
            &metrics(None, None, None, Some(1200.0)),
            Some(&metrics(None, None, None, Some(1000.0))),
            20.0,
        );
        assert_eq!(ev.verdict, Verdict::Verified);
        assert!(ev.regressions.is_empty());
    }

    #[test]
    fn first_run_no_baseline() {
        // (f) Review Focus #2: no crash, no deltas, verdict still computed.
        let ev = evaluate(
            &[],
            &gates(),
            &metrics(Some(300), Some(4200), Some(1100), Some(512.0)),
            None,
            DEFAULT_THRESHOLD_PCT,
        );
        assert_eq!(ev.verdict, Verdict::Verified);
        assert!(!ev.not_compared.is_empty());
        assert!(ev.regressions.is_empty());
    }

    #[test]
    fn broken_takes_precedence_over_slowdown() {
        // (g)
        let ev = evaluate(
            &[step(StepId::Build, StepStatus::Failed, vec!["error".to_string()])],
            &gates(),
            &metrics(None, None, None, Some(1500.0)),
            Some(&metrics(None, None, None, Some(1000.0))),
            20.0,
        );
        assert_eq!(ev.verdict, Verdict::Broken);
        assert!(!ev.regressions.is_empty());
    }

    #[test]
    fn skipped_build_is_not_compared() {
        // (h) adjustment #3: build_ms missing in current -> not_compared
        // with a "skipped" reason. Baseline HAS build_ms (the skip happened
        // in the current run only), per the plan's scenario.
        let ev = evaluate(
            &[],
            &gates(),
            &metrics(Some(300), None, Some(1100), Some(500.0)),
            Some(&metrics(None, Some(4200), None, Some(500.0))),
            20.0,
        );
        assert!(
            ev.not_compared
                .iter()
                .any(|s| s.contains("build_ms") && s.contains("skipped")),
            "not_compared was: {:?}",
            ev.not_compared
        );
        assert_eq!(ev.verdict, Verdict::Verified);
    }

    #[test]
    fn warning_status_step_surfaces_in_warnings() {
        // Additive (beyond plan's test list): Task 8 hung-probe notes must
        // reach the run record without changing the verdict class.
        let ev = evaluate(
            &[step(
                StepId::UiSmoke,
                StepStatus::Warning,
                vec!["window never appeared".to_string()],
            )],
            &gates(),
            &metrics(None, None, None, None),
            None,
            DEFAULT_THRESHOLD_PCT,
        );
        assert_eq!(ev.verdict, Verdict::Verified);
        assert!(ev.warnings.iter().any(|w| w.contains("window never appeared")));
    }
}