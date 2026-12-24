// Parallel DAG pipeline: bounded concurrency, skip-build, overrides, probe
// integration. Tauri-free — the StepSink seam is wired by lib.rs (Task 12).
//
// Design notes:
// - exec/probe enter as Arc<...>: spawn_blocking requires 'static, and a
//   dropped JoinSet detaches blocking tasks, so borrowed refs would dangle
//   if the command future were cancelled (plan pinned &dyn — ruling logged).
// - Steps stream to the sink as they finish; phases are emitted once per
//   kind at launch (deduplicated). "detect" is the caller's phase.
// - Hard+Failed blocks all transitive dependents ("dependency failed");
//   Skipped (non-hard, e.g. skip-build placeholder) does NOT block.

use crate::runner::Exec;
use crate::telemetry::MetricsSource;
use crate::types::{
    Gate, Plan, ProjectKind, RunMetrics, StepId, StepKind, StepOverride, StepPlan, StepResult,
    StepStatus,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use uuid::Uuid;

// Task 12 ruling: serde derives added here (not in Task 8) because the
// `run_truth_check` command takes RunOpts as a frontend-supplied argument.
#[derive(Serialize, Deserialize, Clone)]
pub struct RunOpts {
    pub skip_build: bool,
    pub overrides: Vec<StepOverride>,
    pub threshold_pct: f64,
}

pub trait StepSink: Send + Sync {
    fn on_step(&self, r: &StepResult);
    fn on_phase(&self, phase: &str);
}

#[derive(Default)]
pub struct RecordingSink {
    pub seen: Mutex<Vec<StepResult>>,
    pub phases: Mutex<Vec<String>>,
}

impl StepSink for RecordingSink {
    fn on_step(&self, r: &StepResult) {
        self.seen.lock().unwrap().push(r.clone());
    }
    fn on_phase(&self, phase: &str) {
        self.phases.lock().unwrap().push(phase.to_string());
    }
}

#[derive(Clone, Debug)]
pub struct ProbeOutcome {
    pub startup_ms: Option<u64>,
    pub screenshot: Option<PathBuf>,
    pub hung: bool,
    pub crashed_early: bool,
    pub note: String,
}

pub trait StartupProbe: Send + Sync {
    fn probe(&self, exe: &Path, timeout_ms: u64, out_png: &Path) -> ProbeOutcome;
}

pub struct RunOutcome {
    pub steps: Vec<StepResult>,
    pub metrics: RunMetrics,
    pub run_id: String,
    /// id -> gate for every step the run can report: detected steps keep
    /// their gates, materialized override steps carry the derived ones, and
    /// the skip-build placeholder keeps Build's entry. lib.rs feeds this map
    /// to the verdict (Task 13 follow-up): map-absent steps default to Soft
    /// in verdict.rs, so a map built from plan.steps alone would judge
    /// materialized Build/UnitTests as Soft — a broken build could report
    /// VERIFIED. The pipeline is the single source of truth for gates.
    pub gates: HashMap<StepId, Gate>,
}

pub async fn run_plan(
    plan: &Plan,
    opts: &RunOpts,
    exec: Arc<dyn Exec>,
    sink: &dyn StepSink,
    metrics: &mut dyn MetricsSource,
    probe: Option<Arc<dyn StartupProbe>>,
) -> RunOutcome {
    let run_id = Uuid::new_v4().to_string();
    let t0 = Instant::now();

    // 1. Apply overrides: replace the command of a matching step, or add
    //    the step when the plan lacks it (Task 13 ruling: unknown projects
    //    present three generic rows that must materialize as real steps;
    //    derived defaults mirror detect.rs conventions).
    let mut steps: Vec<StepPlan> = plan.steps.clone();
    for ov in &opts.overrides {
        if let Some(sp) = steps.iter_mut().find(|s| s.id == ov.id) {
            sp.command = ov.command.clone();
        } else {
            let (gate, kind) = match ov.id {
                StepId::Build => (Gate::Hard, StepKind::Build),
                StepId::UnitTests => (Gate::Hard, StepKind::Test),
                StepId::UiSmoke => (Gate::Soft, StepKind::UiSmoke),
                StepId::Benchmark => (Gate::Soft, StepKind::Telemetry),
                _ => (Gate::Soft, StepKind::Check), // Typecheck / Lint / Format
            };
            steps.push(StepPlan {
                id: ov.id,
                label: format!("{:?}", ov.id),
                command: ov.command.clone(),
                cwd: plan.project_path.clone(),
                gate,
                kind,
                depends_on: vec![],
                timeout_secs: 900, // DEFAULT_TIMEOUT_SECS (detect.rs)
            });
        }
    }

    // 1b. Effective gate map — built AFTER overrides materialize steps and
    //     BEFORE the skip-build removal, so the Build placeholder's entry
    //     survives for the verdict (its Exe missing-artifact form is Failed
    //     and must escalate to BROKEN, not default to Soft).
    let gates: HashMap<StepId, Gate> = steps.iter().map(|s| (s.id, s.gate)).collect();

    // 2. Skip-build: drop the Build step, emit a placeholder. An Exe project
    //    with no artifact instead fails fast ("artifact not found") — its
    //    dependents are then skipped by the normal hard-failure path rather
    //    than hanging on a missing binary.
    let mut placeholders: Vec<StepResult> = Vec::new();
    if opts.skip_build {
        if let Some(pos) = steps.iter().position(|s| s.id == StepId::Build) {
            steps.remove(pos);
            let missing_artifact = plan.kind == ProjectKind::Exe && plan.exe_path.is_none();
            placeholders.push(StepResult {
                id: StepId::Build,
                status: if missing_artifact {
                    StepStatus::Failed
                } else {
                    StepStatus::Skipped
                },
                exit_code: None,
                duration_ms: 0,
                tail: if missing_artifact {
                    "artifact not found".to_string()
                } else {
                    "skipped by user".to_string()
                },
                errors: if missing_artifact {
                    vec!["artifact not found".to_string()]
                } else {
                    vec![]
                },
            });
        }
    }

    // 3. Graph state.
    let by_id: HashMap<StepId, StepPlan> = steps.iter().cloned().map(|s| (s.id, s)).collect();
    let mut rev: HashMap<StepId, Vec<StepId>> = HashMap::new();
    for sp in &steps {
        for d in &sp.depends_on {
            rev.entry(*d).or_default().push(sp.id);
        }
    }

    let mut results: HashMap<StepId, StepResult> = HashMap::new();
    let mut emitted: HashSet<StepId> = HashSet::new();
    let mut blocked: HashSet<StepId> = HashSet::new();
    let mut launched: HashSet<StepId> = HashSet::new();
    let mut phases_seen: HashSet<&'static str> = HashSet::new();
    let mut all: Vec<StepResult> = Vec::new();

    for r in &placeholders {
        results.insert(r.id, r.clone());
        emit(&mut all, &mut emitted, sink, r);
        if r.status == StepStatus::Failed {
            block_dependents(r.id, &rev, &mut blocked, &mut emitted, &mut all, sink);
        }
    }

    // 4. Telemetry spans the whole run; the probe's startup_ms is funnelled
    //    back through shared state (the probe task can't return it directly).
    metrics.start();
    let startup_out: Arc<Mutex<Option<u64>>> = Arc::new(Mutex::new(None));
    let sem = Arc::new(Semaphore::new(3));
    let mut joinset: JoinSet<StepResult> = JoinSet::new();

    loop {
        // Launch pass: everything whose deps are resolved and unblocked.
        for sp in &steps {
            if launched.contains(&sp.id) || blocked.contains(&sp.id) {
                continue;
            }
            if sp
                .depends_on
                .iter()
                .any(|d| blocked.contains(d) || !results.contains_key(d))
            {
                continue;
            }
            launched.insert(sp.id);
            let phase = match sp.kind {
                StepKind::Check => "checks",
                StepKind::Build => "build",
                StepKind::Test => "test",
                StepKind::UiSmoke => "smoke",
                StepKind::Telemetry => "telemetry",
            };
            if phases_seen.insert(phase) {
                sink.on_phase(phase);
            }
            let permit = sem.clone().acquire_owned().await.expect("semaphore closed");
            let sp = sp.clone();
            let ex = exec.clone();
            if sp.id == StepId::UiSmoke {
                // UI smoke runs through the startup probe, never exec —
                // its command is empty by design (Task 4 ruling).
                let pr = probe.clone();
                let exe = plan.exe_path.clone();
                let rid = run_id.clone();
                let sout = startup_out.clone();
                let _ = joinset.spawn_blocking(move || {
                    let _permit = permit;
                    match (exe, pr) {
                        (Some(exe), Some(pr)) => {
                            // Path is a pure function of run_id, so lib.rs
                            // (Task 12) can reconstruct it for RunRecord.
                            let out_png =
                                crate::paths::app_root().join("screenshots").join(format!("{rid}.png"));
                            let pt = Instant::now();
                            let outcome = pr.probe(&exe, 15_000, &out_png);
                            *sout.lock().unwrap() = outcome.startup_ms;
                            let (status, errors, tail) = if outcome.crashed_early {
                                (StepStatus::Failed, vec![outcome.note.clone()], outcome.note)
                            } else if outcome.hung {
                                (StepStatus::Warning, vec![outcome.note.clone()], outcome.note)
                            } else {
                                (
                                    StepStatus::Passed,
                                    vec![],
                                    format!("window verified; screenshot: {}", out_png.display()),
                                )
                            };
                            StepResult {
                                id: StepId::UiSmoke,
                                status,
                                exit_code: None,
                                duration_ms: pt.elapsed().as_millis() as u64,
                                tail,
                                errors,
                            }
                        }
                        _ => {
                            // Task 13 ruling: a user-supplied UI smoke command
                            // (generic "Run" row or an edited detected row)
                            // executes through exec; detected UI smoke steps
                            // carry no command (Task 4 ruling) and keep the
                            // probe/Skipped semantics.
                            if sp.command.is_empty() {
                                StepResult {
                                    id: StepId::UiSmoke,
                                    status: StepStatus::Skipped,
                                    exit_code: None,
                                    duration_ms: 0,
                                    tail: "no executable to probe".to_string(),
                                    errors: vec![],
                                }
                            } else {
                                ex.exec(&sp)
                            }
                        }
                    }
                });
            } else {
                let _ = joinset.spawn_blocking(move || {
                    let _permit = permit;
                    ex.exec(&sp)
                });
            }
        }

        if joinset.is_empty() {
            // Nothing running: either everything resolved, or a dependency
            // cycle stranded steps (defensive: never hang, never lose chips).
            for sp in &steps {
                if !emitted.contains(&sp.id) && !blocked.contains(&sp.id) {
                    let r = StepResult {
                        id: sp.id,
                        status: StepStatus::Skipped,
                        exit_code: None,
                        duration_ms: 0,
                        tail: "dependency unresolved (cycle?)".to_string(),
                        errors: vec![],
                    };
                    emit(&mut all, &mut emitted, sink, &r);
                }
            }
            break;
        }

        match joinset.join_next().await {
            Some(Ok(r)) => {
                results.insert(r.id, r.clone());
                emit(&mut all, &mut emitted, sink, &r);
                let gate = by_id.get(&r.id).map(|s| s.gate).unwrap_or(Gate::Hard);
                if r.status == StepStatus::Failed && gate == Gate::Hard {
                    block_dependents(r.id, &rev, &mut blocked, &mut emitted, &mut all, sink);
                }
            }
            Some(Err(e)) => {
                // A step task panicked. JoinError doesn't name the step, so
                // attribute the failure to the first launched-but-unemitted
                // step (defensive; panic=abort makes this unreachable in
                // release builds).
                let victim = steps
                    .iter()
                    .find(|sp| launched.contains(&sp.id) && !emitted.contains(&sp.id))
                    .map(|sp| sp.id);
                if let Some(id) = victim {
                    let r = StepResult {
                        id,
                        status: StepStatus::Failed,
                        exit_code: None,
                        duration_ms: 0,
                        tail: format!("step task panicked: {e}"),
                        errors: vec![format!("step task panicked: {e}")],
                    };
                    results.insert(id, r.clone());
                    emit(&mut all, &mut emitted, sink, &r);
                    let gate = by_id.get(&id).map(|s| s.gate).unwrap_or(Gate::Hard);
                    if gate == Gate::Hard {
                        block_dependents(id, &rev, &mut blocked, &mut emitted, &mut all, sink);
                    }
                }
            }
            None => break,
        }
    }

    // 5. Merge sampled peaks with measured durations. Skipped steps
    //    (skip-build placeholder) contribute no duration.
    let mut m = metrics.finish();
    if let Some(r) = results.get(&StepId::Build) {
        if r.status != StepStatus::Skipped {
            m.build_ms = Some(r.duration_ms);
        }
    }
    if let Some(r) = results.get(&StepId::UnitTests) {
        if r.status != StepStatus::Skipped {
            m.tests_ms = Some(r.duration_ms);
        }
    }
    if let Some(s) = *startup_out.lock().unwrap() {
        m.startup_ms = Some(s);
    }

    // 6. Synthetic Benchmark chip (the UI's 4th chip).
    sink.on_phase("telemetry");
    let bench = StepResult {
        id: StepId::Benchmark,
        status: if m.peak_ram_mb.is_some() {
            StepStatus::Passed
        } else {
            StepStatus::Warning
        },
        exit_code: None,
        duration_ms: t0.elapsed().as_millis() as u64,
        tail: "telemetry sampled".to_string(),
        errors: vec![],
    };
    emit(&mut all, &mut emitted, sink, &bench);

    RunOutcome {
        steps: all,
        metrics: m,
        run_id,
        gates,
    }
}

fn emit(all: &mut Vec<StepResult>, emitted: &mut HashSet<StepId>, sink: &dyn StepSink, r: &StepResult) {
    all.push(r.clone());
    sink.on_step(r);
    emitted.insert(r.id);
}

/// Mark every transitive dependent of a hard-failed step as Skipped
/// ("dependency failed") and stream them immediately.
fn block_dependents(
    root: StepId,
    rev: &HashMap<StepId, Vec<StepId>>,
    blocked: &mut HashSet<StepId>,
    emitted: &mut HashSet<StepId>,
    all: &mut Vec<StepResult>,
    sink: &dyn StepSink,
) {
    let mut stack = vec![root];
    while let Some(id) = stack.pop() {
        if let Some(deps) = rev.get(&id) {
            for d in deps {
                if blocked.insert(*d) {
                    let r = StepResult {
                        id: *d,
                        status: StepStatus::Skipped,
                        exit_code: None,
                        duration_ms: 0,
                        tail: "dependency failed".to_string(),
                        errors: vec![],
                    };
                    emit(all, emitted, sink, &r);
                    stack.push(*d);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::FakeMetricsSource;
    use crate::types::{ProjectKind, StepOverride};
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    // --- test doubles -----------------------------------------------------

    struct FakeExec {
        results: Mutex<HashMap<StepId, StepResult>>,
        seen: Mutex<Vec<StepPlan>>,
        delay: Duration,
    }

    impl FakeExec {
        fn new() -> Self {
            Self {
                results: Mutex::new(HashMap::new()),
                seen: Mutex::new(Vec::new()),
                delay: Duration::ZERO,
            }
        }
        fn with_delay(ms: u64) -> Self {
            let mut s = Self::new();
            s.delay = Duration::from_millis(ms);
            s
        }
        fn fail(id: StepId) -> Self {
            let s = Self::new();
            s.results.lock().unwrap().insert(id, fail_result(id));
            s
        }
        fn seen_commands(&self, id: StepId) -> Vec<Vec<String>> {
            self.seen
                .lock()
                .unwrap()
                .iter()
                .filter(|p| p.id == id)
                .map(|p| p.command.clone())
                .collect()
        }
    }

    impl Exec for FakeExec {
        fn exec(&self, plan: &StepPlan) -> StepResult {
            self.seen.lock().unwrap().push(plan.clone());
            if !self.delay.is_zero() {
                std::thread::sleep(self.delay);
            }
            self.results
                .lock()
                .unwrap()
                .get(&plan.id)
                .cloned()
                .unwrap_or_else(|| ok_result(plan.id))
        }
    }

    fn ok_result(id: StepId) -> StepResult {
        StepResult {
            id,
            status: StepStatus::Passed,
            exit_code: Some(0),
            duration_ms: 10,
            tail: String::new(),
            errors: vec![],
        }
    }

    fn fail_result(id: StepId) -> StepResult {
        StepResult {
            id,
            status: StepStatus::Failed,
            exit_code: Some(1),
            duration_ms: 10,
            tail: String::new(),
            errors: vec!["boom".to_string()],
        }
    }

    struct FakeProbe {
        outcome: ProbeOutcome,
        calls: Mutex<Vec<(PathBuf, u64, PathBuf)>>,
    }

    impl StartupProbe for FakeProbe {
        fn probe(&self, exe: &Path, timeout_ms: u64, out_png: &Path) -> ProbeOutcome {
            self.calls
                .lock()
                .unwrap()
                .push((exe.to_path_buf(), timeout_ms, out_png.to_path_buf()));
            self.outcome.clone()
        }
    }

    fn probe_outcome(startup: Option<u64>, hung: bool, crashed: bool, note: &str) -> ProbeOutcome {
        ProbeOutcome {
            startup_ms: startup,
            screenshot: None,
            hung,
            crashed_early: crashed,
            note: note.to_string(),
        }
    }

    fn sp(
        id: StepId,
        kind: StepKind,
        gate: Gate,
        deps: Vec<StepId>,
    ) -> StepPlan {
        StepPlan {
            id,
            label: format!("{:?}", id),
            command: vec!["cmd".to_string()],
            cwd: std::env::temp_dir(),
            gate,
            kind,
            depends_on: deps,
            timeout_secs: 30,
        }
    }

    fn plan(steps: Vec<StepPlan>) -> Plan {
        Plan {
            project_path: std::env::temp_dir(),
            kind: ProjectKind::Rust,
            steps,
            exe_path: None,
        }
    }

    fn opts(skip_build: bool) -> RunOpts {
        RunOpts {
            skip_build,
            overrides: vec![],
            threshold_pct: crate::verdict::DEFAULT_THRESHOLD_PCT,
        }
    }

    fn fake_metrics() -> FakeMetricsSource {
        FakeMetricsSource {
            metrics: RunMetrics {
                startup_ms: None,
                build_ms: None,
                tests_ms: None,
                peak_ram_mb: Some(100.0),
                peak_cpu_pct: None,
                vram_mb: None,
            },
        }
    }

    fn find(seen: &Mutex<Vec<StepResult>>, id: StepId) -> StepResult {
        seen.lock()
            .unwrap()
            .iter()
            .find(|r| r.id == id)
            .cloned()
            .expect("step never streamed to sink")
    }

    // --- pinned tests (plan Task 8, step 1) ---------------------------------

    #[tokio::test]
    async fn parallel_soft_steps_all_reach_sink() {
        // (a) three independent soft steps; each FakeExec call sleeps 200 ms,
        // so serial execution would take 600 ms — parallel must be well under.
        let exec = Arc::new(FakeExec::with_delay(200));
        let sink = RecordingSink::default();
        let mut metrics = fake_metrics();
        let p = plan(vec![
            sp(StepId::Lint, StepKind::Check, Gate::Soft, vec![]),
            sp(StepId::Format, StepKind::Check, Gate::Soft, vec![]),
            sp(StepId::Typecheck, StepKind::Check, Gate::Soft, vec![]),
        ]);
        let t0 = Instant::now();
        let out = run_plan(&p, &opts(false), exec.clone(), &sink, &mut metrics, None).await;
        assert!(
            t0.elapsed().as_millis() < 450,
            "took {:?} — steps did not run in parallel",
            t0.elapsed()
        );
        for id in [StepId::Lint, StepId::Format, StepId::Typecheck] {
            assert!(
                sink.seen.lock().unwrap().iter().any(|r| r.id == id),
                "missing {:?} in sink",
                id
            );
        }
        let guard = sink.phases.lock().unwrap();
        let ph: Vec<&str> = guard.iter().map(|s| s.as_str()).collect();
        assert_eq!(ph, vec!["checks", "telemetry"]);
        assert_eq!(out.steps.len(), 4); // 3 checks + synthetic Benchmark
        assert!(!out.run_id.is_empty());
    }

    #[tokio::test]
    async fn hard_fail_skips_dependents() {
        // (b) Build Hard-fails -> UnitTests + (transitively) UiSmoke are
        // Skipped "dependency failed"; independent Lint still runs.
        let exec = Arc::new(FakeExec::fail(StepId::Build));
        let sink = RecordingSink::default();
        let mut metrics = fake_metrics();
        let p = plan(vec![
            sp(StepId::Build, StepKind::Build, Gate::Hard, vec![]),
            sp(StepId::Lint, StepKind::Check, Gate::Soft, vec![]),
            sp(StepId::UnitTests, StepKind::Test, Gate::Hard, vec![StepId::Build]),
            // transitive: UiSmoke depends on UnitTests, not on Build directly
            sp(StepId::UiSmoke, StepKind::UiSmoke, Gate::Soft, vec![StepId::UnitTests]),
        ]);
        let out = run_plan(&p, &opts(false), exec.clone(), &sink, &mut metrics, None).await;
        assert_eq!(find(&sink.seen, StepId::Build).status, StepStatus::Failed);
        let u = find(&sink.seen, StepId::UnitTests);
        assert_eq!(u.status, StepStatus::Skipped);
        assert!(u.tail.contains("dependency failed"), "tail: {}", u.tail);
        let ui = find(&sink.seen, StepId::UiSmoke);
        assert_eq!(ui.status, StepStatus::Skipped);
        assert!(ui.tail.contains("dependency failed"), "tail: {}", ui.tail);
        assert_eq!(find(&sink.seen, StepId::Lint).status, StepStatus::Passed);
        assert_eq!(out.steps.len(), 5); // 4 steps + synthetic Benchmark
    }

    #[tokio::test]
    async fn skip_build_placeholder_and_metrics() {
        // (c) skip_build: Build placeholder Skipped "skipped by user",
        // UnitTests still runs, outcome build_ms stays None.
        let exec = Arc::new(FakeExec::new());
        let sink = RecordingSink::default();
        let mut metrics = fake_metrics();
        let p = plan(vec![
            sp(StepId::Build, StepKind::Build, Gate::Hard, vec![]),
            sp(StepId::UnitTests, StepKind::Test, Gate::Hard, vec![StepId::Build]),
        ]);
        let out = run_plan(&p, &opts(true), exec.clone(), &sink, &mut metrics, None).await;
        let b = find(&sink.seen, StepId::Build);
        assert_eq!(b.status, StepStatus::Skipped);
        assert!(b.tail.contains("skipped by user"), "tail: {}", b.tail);
        assert_eq!(find(&sink.seen, StepId::UnitTests).status, StepStatus::Passed);
        assert!(out.metrics.build_ms.is_none(), "build_ms must stay None when skipped");
        assert!(out.metrics.tests_ms.is_some());
    }

    #[tokio::test]
    async fn override_replaces_command() {
        // (d) override replaces the step's command before execution.
        let exec = Arc::new(FakeExec::new());
        let sink = RecordingSink::default();
        let mut metrics = fake_metrics();
        let mut p = plan(vec![sp(StepId::Lint, StepKind::Check, Gate::Soft, vec![])]);
        p.steps[0].command = vec!["orig-tool".to_string()];
        let o = RunOpts {
            skip_build: false,
            overrides: vec![StepOverride {
                id: StepId::Lint,
                command: vec!["custom-lint".to_string()],
            }],
            threshold_pct: 20.0,
        };
        let out = run_plan(&p, &o, exec.clone(), &sink, &mut metrics, None).await;
        assert_eq!(exec.seen_commands(StepId::Lint), vec![vec!["custom-lint".to_string()]]);
        assert_eq!(find(&sink.seen, StepId::Lint).status, StepStatus::Passed);
        let _ = out;
    }

    #[tokio::test]
    async fn probe_crash_early_fails_uismoke() {
        // (e) probe crashed_early -> UiSmoke Failed with note; exe path with
        // spaces survives intact (Review Focus #1); probe timeout pinned 15 s.
        let exec = Arc::new(FakeExec::new());
        let probe = Arc::new(FakeProbe {
            outcome: probe_outcome(None, false, true, "process exited before window appeared"),
            calls: Mutex::new(Vec::new()),
        });
        let sink = RecordingSink::default();
        let mut metrics = fake_metrics();
        let mut p = plan(vec![
            sp(StepId::Build, StepKind::Build, Gate::Hard, vec![]),
            sp(StepId::UiSmoke, StepKind::UiSmoke, Gate::Soft, vec![StepId::Build]),
        ]);
        p.exe_path = Some(PathBuf::from(r"C:\apps\my app\app.exe"));
        let out = run_plan(&p, &opts(false), exec.clone(), &sink, &mut metrics, Some(probe.clone())).await;
        let u = find(&sink.seen, StepId::UiSmoke);
        assert_eq!(u.status, StepStatus::Failed);
        assert!(u.errors.iter().any(|e| e.contains("before window")), "errors: {:?}", u.errors);
        let (exe, tmo, png) = probe.calls.lock().unwrap()[0].clone();
        assert_eq!(exe, PathBuf::from(r"C:\apps\my app\app.exe"));
        assert_eq!(tmo, 15_000);
        assert!(
            png.to_string_lossy().ends_with(&format!("{}.png", out.run_id)),
            "png path was: {}",
            png.display()
        );
    }

    #[tokio::test]
    async fn phases_and_completion_order() {
        // (f) strict dependency chain -> deterministic completion order and
        // phase sequence; probe startup_ms lands in merged metrics.
        let exec = Arc::new(FakeExec::new());
        let probe = Arc::new(FakeProbe {
            outcome: probe_outcome(Some(300), false, false, "window appeared"),
            calls: Mutex::new(Vec::new()),
        });
        let sink = RecordingSink::default();
        let mut metrics = fake_metrics();
        let mut p = plan(vec![
            sp(StepId::Typecheck, StepKind::Check, Gate::Soft, vec![]),
            sp(StepId::Build, StepKind::Build, Gate::Hard, vec![StepId::Typecheck]),
            sp(StepId::UnitTests, StepKind::Test, Gate::Hard, vec![StepId::Build]),
            sp(StepId::UiSmoke, StepKind::UiSmoke, Gate::Soft, vec![StepId::UnitTests]),
        ]);
        p.exe_path = Some(PathBuf::from(r"C:\apps\my app\app.exe"));
        let out = run_plan(&p, &opts(false), exec.clone(), &sink, &mut metrics, Some(probe.clone())).await;
        let guard = sink.phases.lock().unwrap();
        let ph: Vec<&str> = guard.iter().map(|s| s.as_str()).collect();
        assert_eq!(ph, vec!["checks", "build", "test", "smoke", "telemetry"]);
        let ids: Vec<StepId> = sink.seen.lock().unwrap().iter().map(|r| r.id).collect();
        assert_eq!(
            ids,
            vec![
                StepId::Typecheck,
                StepId::Build,
                StepId::UnitTests,
                StepId::UiSmoke,
                StepId::Benchmark
            ]
        );
        assert_eq!(out.metrics.startup_ms, Some(300));
        assert_eq!(out.metrics.build_ms, Some(10));
        assert_eq!(out.metrics.tests_ms, Some(10));
        let bench = find(&sink.seen, StepId::Benchmark);
        assert_eq!(bench.status, StepStatus::Passed);
        assert!(bench.tail.contains("telemetry sampled"));
    }

    // --- Task 13 additions: overrides materialize unknown-project rows -----

    #[tokio::test]
    async fn override_adds_missing_step() {
        // (g) Unknown-project shape: empty plan; user rows materialize as
        // real steps with derived gate/kind, the project cwd, no deps.
        let exec = Arc::new(FakeExec::new());
        let sink = RecordingSink::default();
        let mut metrics = fake_metrics();
        let p = Plan {
            project_path: std::env::temp_dir(),
            kind: ProjectKind::Unknown,
            steps: vec![],
            exe_path: None,
        };
        let o = RunOpts {
            skip_build: false,
            overrides: vec![
                StepOverride {
                    id: StepId::Build,
                    command: vec!["cmd".to_string()],
                },
                StepOverride {
                    id: StepId::UnitTests,
                    command: vec!["cmd".to_string()],
                },
            ],
            threshold_pct: 20.0,
        };
        run_plan(&p, &o, exec.clone(), &sink, &mut metrics, None).await;
        assert_eq!(find(&sink.seen, StepId::Build).status, StepStatus::Passed);
        assert_eq!(find(&sink.seen, StepId::UnitTests).status, StepStatus::Passed);
        assert_eq!(
            exec.seen_commands(StepId::Build),
            vec![vec!["cmd".to_string()]]
        );
        let seen = exec.seen.lock().unwrap();
        let b = seen.iter().find(|s| s.id == StepId::Build).unwrap();
        assert_eq!(b.gate, Gate::Hard, "Build must be a hard gate");
        assert_eq!(b.kind, StepKind::Build);
        assert_eq!(b.cwd, std::env::temp_dir());
        assert!(b.depends_on.is_empty());
    }

    #[tokio::test]
    async fn uismoke_override_command_execs() {
        // (h) No exe/probe: a user-supplied UI smoke command executes through
        // exec instead of being skipped as "no executable to probe".
        let exec = Arc::new(FakeExec::new());
        let sink = RecordingSink::default();
        let mut metrics = fake_metrics();
        let p = plan(vec![]);
        let o = RunOpts {
            skip_build: false,
            overrides: vec![StepOverride {
                id: StepId::UiSmoke,
                command: vec!["my-run".to_string()],
            }],
            threshold_pct: 20.0,
        };
        run_plan(&p, &o, exec.clone(), &sink, &mut metrics, None).await;
        assert_eq!(find(&sink.seen, StepId::UiSmoke).status, StepStatus::Passed);
        assert_eq!(
            exec.seen_commands(StepId::UiSmoke),
            vec![vec!["my-run".to_string()]]
        );
    }

    #[tokio::test]
    async fn uismoke_detected_step_with_override_command_execs() {
        // (i) A detected UI smoke step carries no command (Task 4 ruling);
        // an override supplying one must exec, not hit the probe branch.
        let exec = Arc::new(FakeExec::new());
        let sink = RecordingSink::default();
        let mut metrics = fake_metrics();
        let mut p = plan(vec![sp(
            StepId::UiSmoke,
            StepKind::UiSmoke,
            Gate::Soft,
            vec![],
        )]);
        p.steps[0].command = vec![]; // detected reality: no command
        let o = RunOpts {
            skip_build: false,
            overrides: vec![StepOverride {
                id: StepId::UiSmoke,
                command: vec!["user-run".to_string()],
            }],
            threshold_pct: 20.0,
        };
        run_plan(&p, &o, exec.clone(), &sink, &mut metrics, None).await;
        assert_eq!(find(&sink.seen, StepId::UiSmoke).status, StepStatus::Passed);
        assert_eq!(
            exec.seen_commands(StepId::UiSmoke),
            vec![vec!["user-run".to_string()]]
        );
    }

    // --- Task 13 follow-up: outcome.gates must cover every reported step --
    //
    // The gap: lib.rs built the verdict gate map from plan.steps — empty for
    // Unknown projects — while run_plan materializes Build/UnitTests as Hard
    // from user overrides. verdict::evaluate defaults map-absent steps to
    // Soft, so a Failed materialized Build warned instead of escalating to
    // BROKEN. The pipeline is the single source of truth for effective
    // gates; RunOutcome now carries the map and lib.rs consumes it.

    #[tokio::test]
    async fn outcome_gates_cover_materialized_steps() {
        // (j) Unknown-project shape: empty plan, three user rows materialize
        // with derived gates — the outcome map must report those real gates
        // so the verdict can judge materialized hard steps as hard.
        let exec = Arc::new(FakeExec::new());
        let sink = RecordingSink::default();
        let mut metrics = fake_metrics();
        let p = Plan {
            project_path: std::env::temp_dir(),
            kind: ProjectKind::Unknown,
            steps: vec![],
            exe_path: None,
        };
        let o = RunOpts {
            skip_build: false,
            overrides: vec![
                StepOverride {
                    id: StepId::Build,
                    command: vec!["cmd".to_string()],
                },
                StepOverride {
                    id: StepId::UnitTests,
                    command: vec!["cmd".to_string()],
                },
                StepOverride {
                    id: StepId::UiSmoke,
                    command: vec!["cmd".to_string()],
                },
            ],
            threshold_pct: 20.0,
        };
        let out = run_plan(&p, &o, exec.clone(), &sink, &mut metrics, None).await;
        assert_eq!(out.gates.get(&StepId::Build), Some(&Gate::Hard));
        assert_eq!(out.gates.get(&StepId::UnitTests), Some(&Gate::Hard));
        assert_eq!(out.gates.get(&StepId::UiSmoke), Some(&Gate::Soft));
        // The synthetic Benchmark chip stays out of the map: verdict.rs
        // defaults it to Soft (Task 7 ruling — it can never escalate).
        assert!(out.gates.get(&StepId::Benchmark).is_none());
    }

    #[tokio::test]
    async fn outcome_gates_keep_skipped_build() {
        // (k) skip_build removes Build from execution, but its placeholder
        // still lands in outcome.steps — the map must keep the entry so the
        // verdict judges it (the Exe missing-artifact placeholder is Failed
        // and must escalate to BROKEN, not default to Soft).
        let exec = Arc::new(FakeExec::new());
        let sink = RecordingSink::default();
        let mut metrics = fake_metrics();
        let p = plan(vec![
            sp(StepId::Build, StepKind::Build, Gate::Hard, vec![]),
            sp(StepId::UnitTests, StepKind::Test, Gate::Hard, vec![StepId::Build]),
        ]);
        let out = run_plan(&p, &opts(true), exec.clone(), &sink, &mut metrics, None).await;
        assert_eq!(out.gates.get(&StepId::Build), Some(&Gate::Hard));
        assert_eq!(out.gates.get(&StepId::UnitTests), Some(&Gate::Hard));
        assert!(find(&sink.seen, StepId::Build).tail.contains("skipped by user"));
    }
}
