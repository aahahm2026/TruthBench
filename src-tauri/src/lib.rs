pub mod types;
pub mod paths;
pub mod detect;
pub mod runner;
pub mod telemetry;
pub mod history;
pub mod verdict;
pub mod pipeline;
#[cfg(windows)]
pub mod winctl;
pub mod webtest;
pub mod report;
pub mod tauri_sink;

use base64::Engine as _;
use pipeline::{RunOpts, StartupProbe, StepSink};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tauri::Emitter as _;
use types::{Plan, RunRecord, StepId};

/// Frontend-facing preview: detection only — no side effects, no execution.
/// (Task 12 ruling: returns Result rather than the plan's bare Plan — detect
/// fails on missing/non-.exe paths and the UI must surface that.)
#[tauri::command]
fn detect_preview(path: String) -> Result<Plan, String> {
    detect::detect(&PathBuf::from(path))
}

/// The full truth check: ensure portable dirs -> open history -> detect ->
/// resolve baseline BEFORE running -> telemetry + probe -> pipeline ->
/// verdict -> persist -> emit "tb://done". Thin composition of Tasks 3-11;
/// all logic lives there (plan Task 12 Step 3).
#[tauri::command]
async fn run_truth_check(
    path: String,
    opts: RunOpts,
    app: tauri::AppHandle,
) -> Result<RunRecord, String> {
    let root = paths::app_root();
    paths::ensure_dirs(&root).map_err(|e| format!("cannot create app data dirs: {e}"))?;
    let history = history::History::open(root.join("history"));
    let plan = detect::detect(&PathBuf::from(path))?;

    // Baseline resolved BEFORE the run: pinned beats the last run.
    let (baseline, baseline_label) = history.resolve_baseline(history.last().as_ref());
    let baseline_metrics = baseline.as_ref().map(|r| r.metrics.clone());
    let hardware = telemetry::hardware_info();

    // Probe wiring: exe projects get the winctl startup probe. Web projects
    // have no executable to probe — their UI smoke is a direct web_smoke
    // call injected after the pipeline (plan: "call web_smoke directly in
    // the wiring ... and inject its StepResult"; pipeline stays Tauri-free).
    let probe: Option<Arc<dyn StartupProbe>> = if plan.exe_path.is_some() {
        #[cfg(windows)]
        {
            Some(Arc::new(winctl::WinctlProbe) as Arc<dyn StartupProbe>)
        }
        #[cfg(not(windows))]
        {
            None
        }
    } else {
        None
    };

    let mut metrics = telemetry::SysinfoSource::new();
    let sink = tauri_sink::TauriSink::new(tauri_sink::AppEmitter::new(app.clone()));
    let outcome = pipeline::run_plan(
        &plan,
        &opts,
        Arc::new(runner::TokioExec),
        &sink,
        &mut metrics,
        probe,
    )
    .await;

    // Web-smoke injection + screenshot resolution. The screenshot path is a
    // pure function of run_id (Task 8 ruling), reconstructed here; file
    // existence is the source of truth (probe/webcheck only write on success).
    // A user-supplied UI smoke command (Task 13: generic "Run" row or an
    // edited detected row) already executed through the pipeline — never
    // clobber its result with the automatic web smoke.
    let user_smoke = opts
        .overrides
        .iter()
        .any(|o| o.id == StepId::UiSmoke && !o.command.is_empty());
    let mut steps = outcome.steps;
    let shot = root.join("screenshots").join(format!("{}.png", outcome.run_id));
    if plan.exe_path.is_none() && !user_smoke {
        if let Some(entry) = webtest::html_entry(&plan) {
            let wr = webtest::web_smoke(&entry, &shot);
            if let Some(pos) = steps.iter().position(|s| s.id == StepId::UiSmoke) {
                steps[pos] = wr;
                sink.on_step(&steps[pos]); // refresh the live chip
            }
        }
    }
    let screenshot = if shot.exists() {
        Some(shot.display().to_string())
    } else {
        None
    };

    // Verdict: hard/soft gates + deltas vs the resolved baseline. The gate
    // map comes from the pipeline (Task 13 follow-up): materialized override
    // steps (Unknown projects' generic rows) carry their derived gates, so a
    // Failed Build/Tests escalates to BROKEN instead of defaulting to Soft.
    // The synthetic Benchmark chip stays out of the map and defaults to Soft
    // — it can never escalate the run (Task 7 ruling).
    let evaluation = verdict::evaluate(
        &steps,
        &outcome.gates,
        &outcome.metrics,
        baseline_metrics.as_ref(),
        opts.threshold_pct,
    );

    let rec = RunRecord {
        run_id: outcome.run_id,
        ts_ms: now_ms(),
        project_path: plan.project_path.display().to_string(),
        project_kind: plan.kind,
        skip_build: opts.skip_build,
        baseline_used: baseline_label,
        verdict: evaluation.verdict,
        metrics: outcome.metrics,
        steps,
        warnings: evaluation.warnings,
        regressions: evaluation.regressions,
        hardware,
        screenshot,
    };
    history.append(&rec).map_err(|e| format!("cannot append history: {e}"))?;
    let _ = app.emit("tb://done", &rec);
    Ok(rec)
}

/// Pin the given run as the comparison baseline for future runs.
#[tauri::command]
fn pin_baseline(run_id: String) -> Result<(), String> {
    let history = history::History::open(paths::app_root().join("history"));
    history.pin(&run_id)
}

/// Remove the pinned baseline (idempotent — never an error, Task 6 ruling).
#[tauri::command]
fn unpin_baseline() -> Result<(), String> {
    let history = history::History::open(paths::app_root().join("history"));
    history.unpin().map_err(|e| e.to_string())
}

/// Export the standalone HTML report for a recorded run; returns its path.
#[tauri::command]
fn export_report(run_id: String) -> Result<String, String> {
    let root = paths::app_root();
    let history = history::History::open(root.join("history"));
    let rec = history
        .load()
        .into_iter()
        .find(|r| r.run_id == run_id)
        .ok_or_else(|| format!("run '{run_id}' not found in history"))?;
    let path =
        report::export_html(&rec, &root).map_err(|e| format!("report export failed: {e}"))?;
    Ok(path.display().to_string())
}

/// Load a screenshot as a base64 data-URI for the UI preview. The guard
/// (plan Task 12) keeps the frontend from reading anything outside the app
/// folder's screenshots directory.
#[tauri::command]
fn load_screenshot(path: String) -> Result<String, String> {
    let root = paths::app_root();
    let shots = root.join("screenshots");
    let safe = guard_screenshot(Path::new(&path), &shots)?;
    let bytes = std::fs::read(&safe).map_err(|e| format!("cannot read screenshot: {e}"))?;
    Ok(format!(
        "data:image/png;base64,{}",
        base64::engine::general_purpose::STANDARD.encode(&bytes)
    ))
}

/// Canonicalize and require the path to live under `screenshots`
/// (portability/security guard, plan Task 12).
fn guard_screenshot(path: &Path, screenshots: &Path) -> Result<PathBuf, String> {
    let canonical = path
        .canonicalize()
        .map_err(|e| format!("path not accessible: {e}"))?;
    let root = screenshots
        .canonicalize()
        .map_err(|e| format!("screenshots folder not available: {e}"))?;
    if !canonical.starts_with(root) {
        return Err("path outside app folder".to_string());
    }
    Ok(canonical)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock before UNIX epoch")
        .as_millis() as u64
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            detect_preview,
            run_truth_check,
            pin_baseline,
            unpin_baseline,
            export_report,
            load_screenshot
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    /// Unique, freshly-created temp directory per call (nanos + pid keep
    /// parallel tests from colliding).
    fn temp_dir(tag: &str) -> PathBuf {
        let nano = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!(
            "truthbench_guard_{tag}_{}_{nano}",
            std::process::id()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    // (a) A path outside the screenshots folder is rejected with the plan's
    // exact message — including the plan's example (a real system file).
    #[test]
    fn guard_rejects_path_outside_screenshots() {
        let d = temp_dir("outside");
        let shots = d.join("screenshots");
        std::fs::create_dir_all(&shots).unwrap();
        let outside = d.join("outside.png");
        std::fs::write(&outside, b"not a screenshot").unwrap();
        let err = guard_screenshot(&outside, &shots).expect_err("outside path must be rejected");
        assert_eq!(err, "path outside app folder");
        // Plan example: C:\Windows\win.ini — exists on Windows (rejected as
        // outside), absent elsewhere (canonicalize fails -> still rejected).
        assert!(guard_screenshot(Path::new(r"C:\Windows\win.ini"), &shots).is_err());
        let _ = std::fs::remove_dir_all(&d);
    }

    // (a) A real file under screenshots/ is accepted and canonicalized.
    #[test]
    fn guard_accepts_file_inside_screenshots() {
        let d = temp_dir("inside");
        let shots = d.join("screenshots");
        std::fs::create_dir_all(&shots).unwrap();
        let shot = shots.join("run-1.png");
        std::fs::write(&shot, b"pngbytes").unwrap();
        let ok = guard_screenshot(&shot, &shots).expect("inside path must be accepted");
        assert!(ok.exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    // Traversal (`screenshots/..\outside.png`) resolves outside the folder
    // after canonicalization and must be rejected too.
    #[test]
    fn guard_rejects_parent_traversal() {
        let d = temp_dir("traversal");
        let shots = d.join("screenshots");
        std::fs::create_dir_all(&shots).unwrap();
        let outside = d.join("outside.png");
        std::fs::write(&outside, b"x").unwrap();
        let sneaky = shots.join("..").join("outside.png");
        assert!(
            guard_screenshot(&sneaky, &shots).is_err(),
            "traversal must not escape the guard"
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
