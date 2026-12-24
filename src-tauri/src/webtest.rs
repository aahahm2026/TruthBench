// Task 10 — optional Playwright web smoke test.
//
// Gives NodeWeb / StaticHtml projects a UI-smoke step without bundling a
// browser into the verdict path: `web_smoke` drives `scripts/webcheck.mjs`
// (headless Chromium via Playwright) and maps its JSON result onto a
// StepResult. Every precondition failure (no Playwright, no script, no node)
// degrades to `Skipped` with a note — the run never crashes (plan: "fast-fail,
// never crash the run").
//
// Rulings recorded in the ledger:
// - The npx fallback in `playwright_available` is HARD-BOUNDED to 3 s: on this
//   machine `npx --no-install playwright --version` takes ~3 s even for a
//   bogus package, so an unbounded probe could hang the pipeline. Any
//   spawn-failure / timeout / non-zero exit => unavailable.
// - The checker writes its JSON to BOTH stdout and the json_out file;
//   `web_smoke` reads json_out (robust against extra stdout noise).
// - The script path resolves via CARGO_MANIFEST_DIR (dev/test). Bundling the
//   script as a Tauri resource for distributed builds is deferred (see ledger).

use crate::runner::apply_no_window;
use crate::types::{Plan, StepId, StepResult, StepStatus};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// Root `index.html` wins; else `dist/index.html`; else None. Pure path logic
/// (no kind gating): a project without either file simply has no web entry.
pub fn html_entry(plan: &Plan) -> Option<PathBuf> {
    let root = plan.project_path.join("index.html");
    if root.exists() {
        return Some(root);
    }
    let dist = plan.project_path.join("dist").join("index.html");
    if dist.exists() {
        return Some(dist);
    }
    None
}

/// True when Playwright can drive the checker for `dir`.
///
/// Primary (reliable) signal: `dir/node_modules/playwright` exists. Fallback:
/// a HARD-BOUNDED (3 s) `npx --no-install playwright --version` probe. Any
/// spawn failure, timeout, or non-zero exit is treated as "unavailable" — the
/// probe must never hang the pipeline.
pub fn playwright_available(dir: &Path) -> bool {
    if dir.join("node_modules").join("playwright").exists() {
        return true;
    }
    npx_playwright_resolvable()
}

/// Bounded probe: `npx --no-install playwright --version` must exit 0 within
/// 3 s. Tree-killed on timeout so no orphan node.exe lingers.
fn npx_playwright_resolvable() -> bool {
    let mut child = match apply_no_window(Command::new("npx"))
        .args(["--no-install", "playwright", "--version"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(_) => return false, // npx not resolvable => unavailable (fast).
    };
    let pid = child.id();
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    // Kill the whole tree (npx.cmd may spawn node.exe).
                    let _ = apply_no_window(Command::new("taskkill"))
                        .args(["/pid", &pid.to_string(), "/T", "/F"])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                    return false;
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(_) => return false,
        }
    }
}

/// Location of the bundled checker script. CARGO_MANIFEST_DIR is the
/// src-tauri folder at COMPILE time, so this is correct for `cargo test` and
/// `tauri dev` on the build machine; resource bundling for distributed builds
/// is a deferred follow-up (ledger ruling).
fn webcheck_script_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("scripts")
        .join("webcheck.mjs")
}

/// A Skipped StepResult carrying a human note in `tail`.
fn skipped(duration_ms: u64, note: &str) -> StepResult {
    StepResult {
        id: StepId::UiSmoke,
        status: StepStatus::Skipped,
        exit_code: None,
        duration_ms,
        tail: note.to_string(),
        errors: vec![],
    }
}

/// Drive the Playwright checker against `entry`, screenshot to `out_png`.
///
/// Precondition failures => Skipped (never crash). A successful run maps:
/// console errors / failed requests / blank page => Failed (soft — warning,
/// never BROKEN, per the hard-gate rule); clean => Passed.
pub fn web_smoke(entry: &Path, out_png: &Path) -> StepResult {
    let started = Instant::now();
    let dir = entry.parent().unwrap_or(Path::new("."));

    // Fast-fail preconditions (plan: never crash the run).
    if !playwright_available(dir) {
        return skipped(started.elapsed().as_millis() as u64,
            "Playwright unavailable — web smoke skipped");
    }
    let script = webcheck_script_path();
    if !script.exists() {
        return skipped(
            started.elapsed().as_millis() as u64,
            "webcheck.mjs missing — web smoke skipped",
        );
    }

    let json_out = out_png.with_extension("json");
    let _ = std::fs::remove_file(&json_out);

    // Argument array (never a shell string) — Review Focus #1.
    let mut cmd = apply_no_window(Command::new("node"));
    cmd.args([
        script.as_os_str(),
        entry.as_os_str(),
        out_png.as_os_str(),
        json_out.as_os_str(),
    ])
        .current_dir(dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return skipped(
                started.elapsed().as_millis() as u64,
                &format!("node unavailable — web smoke skipped ({e})"),
            );
        }
    };
    let pid = child.id();

    // Bounded wait (30 s), tree-kill on timeout (same pattern as runner.rs).
    let timeout = Duration::from_secs(30);
    let mut timed_out = false;
    let mut exit_code = None;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                exit_code = status.code().and_then(|c| u32::try_from(c).ok());
                break;
            }
            Ok(None) => {
                if started.elapsed() >= timeout {
                    let _ = apply_no_window(Command::new("taskkill"))
                        .args(["/pid", &pid.to_string(), "/T", "/F"])
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status();
                    timed_out = true;
                    break;
                }
                thread::sleep(Duration::from_millis(50));
            }
            Err(_) => break,
        }
    }

    // Read + parse the checker's JSON result.
    let raw = std::fs::read_to_string(&json_out).unwrap_or_default();
    let parsed = serde_json::from_str::<Value>(&raw).unwrap_or(Value::Null);
    let _ = std::fs::remove_file(&json_out);

    // No usable result (missing/invalid JSON, checker error, timeout) => Skipped.
    if parsed.is_null() || parsed.get("error").is_some() {
        let note = match parsed.get("error").and_then(|e| e.as_str()) {
            Some(m) => format!("webcheck reported: {m} — web smoke skipped"),
            None if timed_out => "web smoke timed out after 30s — skipped".to_string(),
            None => "web smoke produced no result — skipped".to_string(),
        };
        return skipped(started.elapsed().as_millis() as u64, &note);
    }

    let field_strings = |key: &str| -> Vec<String> {
        parsed
            .get(key)
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default()
    };
    let console_errors = field_strings("consoleErrors");
    let failed_requests = field_strings("failedRequests");
    let blank = parsed.get("blank").and_then(|v| v.as_bool()).unwrap_or(false);

    // Capture counts before `console_errors` is moved into `errors`.
    let n_console = console_errors.len();
    let n_failed = failed_requests.len();

    // Any signal => Failed (soft); clean => Passed.
    let mut errors: Vec<String> = Vec::new();
    errors.extend(console_errors);
    for url in &failed_requests {
        errors.push(format!("request failed: {url}"));
    }
    if blank {
        errors.push("page rendered blank (no visible text)".to_string());
    }

    let status = if errors.is_empty() {
        StepStatus::Passed
    } else {
        StepStatus::Failed
    };

    let tail = format!(
        "web smoke: {n_console} console error(s), {n_failed} failed request(s), blank={blank}"
    );

    StepResult {
        id: StepId::UiSmoke,
        status,
        exit_code,
        duration_ms: started.elapsed().as_millis() as u64,
        tail,
        errors,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Plan, ProjectKind, StepStatus};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    /// Unique, freshly-created temp directory per call (nanos + pid keep
    /// parallel tests from colliding).
    fn temp_dir(tag: &str) -> PathBuf {
        let nano = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!(
            "truthbench_webtest_{tag}_{}_{nano}",
            std::process::id()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn plan_for(dir: &Path) -> Plan {
        Plan {
            project_path: dir.to_path_buf(),
            kind: ProjectKind::StaticHtml,
            steps: vec![],
            exe_path: None,
        }
    }

    // (a) html_entry: root index.html wins; else dist/index.html; else None.
    #[test]
    fn html_entry_prefers_root_index() {
        let d = temp_dir("static");
        std::fs::write(d.join("index.html"), "<!doctype html><html></html>").unwrap();
        assert_eq!(html_entry(&plan_for(&d)), Some(d.join("index.html")));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn html_entry_falls_back_to_dist() {
        let d = temp_dir("dist");
        std::fs::create_dir_all(d.join("dist")).unwrap();
        std::fs::write(
            d.join("dist").join("index.html"),
            "<!doctype html><html></html>",
        )
        .unwrap();
        assert_eq!(
            html_entry(&plan_for(&d)),
            Some(d.join("dist").join("index.html"))
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn html_entry_none_when_absent() {
        let d = temp_dir("empty");
        assert_eq!(html_entry(&plan_for(&d)), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    // (b) playwright_available: false + never hangs when playwright is absent.
    //
    // Ruling: we do NOT strip PATH (edition 2024 makes std::env::set_var
    // unsafe + process-global, racing parallel tests). Instead we rely on the
    // bounded npx probe inside playwright_available: whatever the machine's
    // npx speed, the function must return false well under 4 s.
    #[test]
    fn playwright_available_false_without_hang() {
        let d = temp_dir("nopw");
        let start = Instant::now();
        let avail = playwright_available(&d);
        let elapsed = start.elapsed();
        assert!(!avail, "playwright should be unavailable in a bare temp dir");
        assert!(
            elapsed < Duration::from_secs(4),
            "playwright_available took {elapsed:?} — it must not hang"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    // (c) web_smoke: Skipped with the unavailable note; must not spawn node.
    #[test]
    fn web_smoke_skips_when_playwright_unavailable() {
        let d = temp_dir("skip");
        std::fs::write(d.join("index.html"), "<!doctype html><html></html>").unwrap();
        let entry = d.join("index.html");
        let out_png = d.join("shot.png");
        let start = Instant::now();
        let r = web_smoke(&entry, &out_png);
        let elapsed = start.elapsed();
        assert_eq!(r.status, StepStatus::Skipped, "result was {r:?}");
        assert!(
            r.tail.contains("Playwright unavailable"),
            "skip note missing, tail was {:?}",
            r.tail
        );
        assert!(
            elapsed < Duration::from_secs(10),
            "web_smoke took {elapsed:?} — it should fast-fail, not spawn node"
        );
        assert!(!out_png.exists(), "skipped run must not write a screenshot");
        let _ = std::fs::remove_dir_all(&d);
    }
}
