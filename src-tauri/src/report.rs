// Task 11 — standalone HTML report export.
//
// `export_html` turns a RunRecord into one self-contained .html file:
// inline dark-theme CSS, zero external references (only `data:` URIs), every
// dynamic string HTML-escaped, and the screenshot embedded as base64 when the
// file is readable (omitted with a note otherwise). The output must never
// depend on anything outside the app folder — it is the portable evidence
// artifact. Rulings recorded in the ledger.

use crate::types::{RunRecord, Verdict};
use base64::{engine::general_purpose, Engine as _};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Escape HTML special characters. `&` must be replaced first (it is the
/// escape character itself); everything dynamic in the report goes through
/// this so error output can never inject markup (plan: "no injection").
fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// Static dark-theme CSS. No `url(...)`, no external fonts/images — the
/// report must be fully self-contained (plan: only `data:` URIs allowed).
const STYLE: &str = r#"
:root { color-scheme: dark; }
body { background:#101417; color:#e6e6e6; font-family:system-ui,'Segoe UI',sans-serif; margin:0; padding:2rem; line-height:1.5; }
header { color:#9aa4af; font-size:.85rem; margin-bottom:1rem; }
code { background:#161c22; padding:.1rem .3rem; border-radius:4px; }
.banner { padding:.9rem 1.4rem; border-radius:8px; font-size:1.3rem; font-weight:700; letter-spacing:.05em; margin:0 0 1rem; }
.banner.verified { background:#1b5e20; color:#c8e6c9; }
.banner.broken { background:#b71c1c; color:#ffcdd2; }
.banner.slowdown { background:#6d4c00; color:#ffe0b2; }
h2 { font-size:.95rem; color:#b0bec5; text-transform:uppercase; letter-spacing:.08em; margin:1.4rem 0 .6rem; font-weight:600; }
table { border-collapse:collapse; width:100%; margin:.4rem 0; }
th, td { border:1px solid #2a333b; padding:.45rem .7rem; text-align:left; }
th { background:#161c22; color:#9aa4af; font-weight:600; }
.card { background:#161c22; border:1px solid #2a333b; border-left:4px solid #b71c1c; border-radius:8px; padding:.7rem 1rem; margin:.5rem 0; }
.card .delta { font-weight:700; color:#ff8a80; }
ul { margin:.4rem 0; padding-left:1.3rem; }
li { margin:.25rem 0; }
.note { color:#9aa4af; font-style:italic; }
img.shot { max-width:100%; border:1px solid #2a333b; border-radius:8px; margin:.5rem 0; }
.status-passed { color:#a5d6a7; }
.status-failed { color:#ff8a80; font-weight:700; }
.status-warning { color:#ffe0b2; }
.status-skipped, .status-unavailable { color:#9aa4af; }
"#;

/// Write `reports/report-<run_id>.html` under `out_dir`; return the path.
pub fn export_html(rec: &RunRecord, out_dir: &Path) -> io::Result<PathBuf> {
    let reports = out_dir.join("reports");
    fs::create_dir_all(&reports)?;
    let path = reports.join(format!("report-{}.html", rec.run_id));
    fs::write(&path, render(rec))?;
    Ok(path)
}

/// Render the full self-contained report document.
fn render(rec: &RunRecord) -> String {
    let mut out = String::with_capacity(8192);

    out.push_str("<!doctype html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n");
    out.push_str(&format!(
        "<title>TruthBench report — {}</title>\n",
        esc(&rec.run_id)
    ));
    out.push_str("<style>");
    out.push_str(STYLE);
    out.push_str("</style>\n</head>\n<body>\n");

    // Identification header (run id, project, kind, skip-build, baseline).
    out.push_str(&format!(
        "<header>TruthBench · run <code>{}</code> · project <code>{}</code> ({}) · {}{}</header>\n",
        esc(&rec.run_id),
        esc(&rec.project_path),
        format!("{:?}", rec.project_kind),
        if rec.skip_build {
            "build skipped · "
        } else {
            ""
        },
        match &rec.baseline_used {
            Some(b) => format!("baseline <code>{}</code>", esc(b)),
            None => "no baseline".to_string(),
        }
    ));

    // Verdict banner (color-coded).
    let (label, class) = match rec.verdict {
        Verdict::Verified => ("VERIFIED", "verified"),
        Verdict::Broken => ("BROKEN", "broken"),
        Verdict::Slowdown => ("SLOWDOWN", "slowdown"),
    };
    out.push_str(&format!(
        "<div class=\"banner {class}\">{label}</div>\n"
    ));

    // Hardware snapshot table.
    out.push_str("<h2>Hardware</h2>\n<table><tr><th>Item</th><th>Value</th></tr>\n");
    out.push_str(&format!(
        "<tr><td>CPU</td><td>{}</td></tr>\n",
        esc(&rec.hardware.cpu)
    ));
    out.push_str(&format!(
        "<tr><td>RAM total</td><td>{} MB</td></tr>\n",
        rec.hardware.ram_total_mb
    ));
    out.push_str(&format!(
        "<tr><td>GPU</td><td>{}</td></tr>\n",
        match &rec.hardware.gpu {
            Some(g) => esc(g),
            None => "—".to_string(),
        }
    ));
    out.push_str(&format!(
        "<tr><td>VRAM</td><td>{}</td></tr>\n",
        match rec.hardware.vram_mb {
            Some(v) => format!("{v} MB"),
            None => "—".to_string(),
        }
    ));
    out.push_str("</table>\n");

    // Metrics table (`—` for None, per plan).
    out.push_str("<h2>Metrics</h2>\n<table><tr><th>Metric</th><th>Value</th></tr>\n");
    let m = &rec.metrics;
    metric_row(&mut out, "Startup", m.startup_ms.map(|v| format!("{v} ms")));
    metric_row(&mut out, "Build", m.build_ms.map(|v| format!("{v} ms")));
    metric_row(&mut out, "Tests", m.tests_ms.map(|v| format!("{v} ms")));
    metric_row(&mut out, "Peak RAM", m.peak_ram_mb.map(|v| format!("{v:.1} MB")));
    metric_row(&mut out, "Peak CPU", m.peak_cpu_pct.map(|v| format!("{v:.1}%")));
    metric_row(&mut out, "VRAM", m.vram_mb.map(|v| format!("{v} MB")));
    out.push_str("</table>\n");

    // Delta cards per regression (+X% / -X% formatting).
    if !rec.regressions.is_empty() {
        out.push_str("<h2>Regressions vs baseline</h2>\n");
        for d in &rec.regressions {
            out.push_str(&format!(
                "<div class=\"card\"><div>{}: {:.1} → {:.1}</div><div class=\"delta\">{:+.1}%</div></div>\n",
                esc(&d.metric), d.before, d.after, d.pct
            ));
        }
    }

    // Step list: status + duration + exit code.
    out.push_str("<h2>Steps</h2>\n<table><tr><th>Step</th><th>Status</th><th>Duration</th><th>Exit</th></tr>\n");
    for s in &rec.steps {
        out.push_str(&format!(
            "<tr><td>{:?}</td><td class=\"status-{}\">{:?}</td><td>{} ms</td><td>{}</td></tr>\n",
            s.id,
            status_class(&s.status),
            s.status,
            s.duration_ms,
            match s.exit_code {
                Some(c) => c.to_string(),
                None => "—".to_string(),
            }
        ));
    }
    out.push_str("</table>\n");

    // Warnings list.
    if !rec.warnings.is_empty() {
        out.push_str("<h2>Warnings</h2>\n<ul>\n");
        for w in &rec.warnings {
            out.push_str(&format!("<li>{}</li>\n", esc(w)));
        }
        out.push_str("</ul>\n");
    }

    // Error lines per step that produced errors (failed steps primarily;
    // warning-status steps with error lines also surface here).
    for s in &rec.steps {
        if !s.errors.is_empty() {
            out.push_str(&format!(
                "<h2>Errors — {:?} ({:?})</h2>\n<ul>\n",
                s.id, s.status
            ));
            for e in &s.errors {
                out.push_str(&format!("<li>{}</li>\n", esc(e)));
            }
            out.push_str("</ul>\n");
        }
    }

    // Screenshot: base64 data-URI when readable; note when not.
    match rec.screenshot.as_deref() {
        Some(p) => match fs::read(p) {
            Ok(bytes) => {
                out.push_str("<h2>Screenshot</h2>\n");
                out.push_str(&format!(
                    "<img class=\"shot\" src=\"data:image/png;base64,{}\" alt=\"run screenshot\">\n",
                    general_purpose::STANDARD.encode(&bytes)
                ));
            }
            Err(_) => {
                out.push_str(&format!(
                    "<p class=\"note\">Screenshot omitted (unreadable): {}</p>\n",
                    esc(p)
                ));
            }
        },
        None => {}
    }

    out.push_str("</body>\n</html>\n");
    out
}

fn metric_row(out: &mut String, label: &str, value: Option<String>) {
    out.push_str(&format!(
        "<tr><td>{}</td><td>{}</td></tr>\n",
        label,
        value.unwrap_or_else(|| "—".to_string())
    ));
}

fn status_class(status: &crate::types::StepStatus) -> &'static str {
    match status {
        crate::types::StepStatus::Passed => "passed",
        crate::types::StepStatus::Failed => "failed",
        crate::types::StepStatus::Warning => "warning",
        crate::types::StepStatus::Skipped => "skipped",
        crate::types::StepStatus::Unavailable => "unavailable",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        Delta, HardwareInfo, ProjectKind, RunMetrics, RunRecord, StepId, StepResult,
        StepStatus, Verdict,
    };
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
            "truthbench_report_{tag}_{}_{nano}",
            std::process::id()
        ));
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    /// Synthetic record: Broken verdict, 2 warnings, 1 regression
    /// (peak_ram_mb +11.4%), one passed + one failed step, full hardware,
    /// vram metric None (metrics table must render an em-dash).
    fn synthetic_record(dir: &Path, screenshot: Option<&Path>, poison: Option<&str>) -> RunRecord {
        let mut errors = vec!["test failed: assertion left".to_string()];
        if let Some(p) = poison {
            errors.push(p.to_string());
        }
        RunRecord {
            run_id: "test-run-001".to_string(),
            ts_ms: 1_700_000_000_000,
            project_path: dir.display().to_string(),
            project_kind: ProjectKind::Rust,
            skip_build: false,
            baseline_used: Some("baseline-run".to_string()),
            verdict: Verdict::Broken,
            metrics: RunMetrics {
                startup_ms: Some(310),
                build_ms: Some(4200),
                tests_ms: Some(1100),
                peak_ram_mb: Some(512.5),
                peak_cpu_pct: Some(87.3),
                vram_mb: None,
            },
            steps: vec![
                StepResult {
                    id: StepId::Build,
                    status: StepStatus::Passed,
                    exit_code: Some(0),
                    duration_ms: 4200,
                    tail: "ok".to_string(),
                    errors: vec![],
                },
                StepResult {
                    id: StepId::UnitTests,
                    status: StepStatus::Failed,
                    exit_code: Some(101),
                    duration_ms: 1100,
                    tail: String::new(),
                    errors,
                },
            ],
            warnings: vec![
                "Lint produced warnings (soft gate)".to_string(),
                "Format check timed out (soft gate)".to_string(),
            ],
            regressions: vec![Delta {
                metric: "peak_ram_mb".to_string(),
                before: 460.0,
                after: 512.5,
                pct: 11.4,
            }],
            hardware: HardwareInfo {
                cpu: "AMD Ryzen 9 5900X".to_string(),
                ram_total_mb: 32768,
                gpu: Some("NVIDIA GeForce RTX 3080 Ti".to_string()),
                vram_mb: Some(16384),
            },
            screenshot: screenshot.map(|p| p.display().to_string()),
        }
    }

    // (a) Broken record + real screenshot file -> returned path exists;
    // output contains the BROKEN banner, the regression metric name and
    // percent, the base64 data-URI embed, warnings, step error lines, and
    // zero external references.
    #[test]
    fn export_html_broken_with_screenshot() {
        let d = temp_dir("broken");
        let png = d.join("shot.png");
        std::fs::write(&png, &[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]).unwrap();
        let rec = synthetic_record(&d, Some(&png), None);
        let out_dir = d.join("reports");
        let path = export_html(&rec, &out_dir).expect("export_html failed");
        assert!(path.exists(), "returned path does not exist: {path:?}");
        assert_eq!(
            path,
            out_dir.join("reports").join("report-test-run-001.html")
        );
        let html = std::fs::read_to_string(&path).expect("read report");
        assert!(html.contains("BROKEN"), "verdict banner missing");
        assert!(html.contains("peak_ram_mb"), "regression metric name missing");
        assert!(html.contains("+11.4%"), "regression percent card missing");
        assert!(
            html.contains("data:image/png;base64,"),
            "screenshot embed missing"
        );
        assert!(
            html.contains("Lint produced warnings"),
            "warnings list missing"
        );
        assert!(
            html.contains("test failed: assertion left"),
            "step error line missing"
        );
        assert!(html.contains("—"), "None metric must render as em-dash");
        assert!(!html.contains("src=\"http"), "external references found");
        let _ = std::fs::remove_dir_all(&d);
    }

    // (b) No screenshot -> export still succeeds, no data:image anywhere.
    #[test]
    fn export_html_without_screenshot() {
        let d = temp_dir("noshot");
        let rec = synthetic_record(&d, None, None);
        let out_dir = d.join("reports");
        let path = export_html(&rec, &out_dir).expect("export_html failed");
        assert!(path.exists());
        let html = std::fs::read_to_string(&path).expect("read report");
        assert!(
            !html.contains("data:image"),
            "absent screenshot leaked an embed"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    // (c) Error line containing markup -> escaped in output, never raw.
    #[test]
    fn export_html_escapes_error_lines() {
        let d = temp_dir("escape");
        let rec = synthetic_record(&d, None, Some("<script>alert(1)</script>"));
        let out_dir = d.join("reports");
        let path = export_html(&rec, &out_dir).expect("export_html failed");
        let html = std::fs::read_to_string(&path).expect("read report");
        assert!(html.contains("&lt;script&gt;"), "error line not escaped");
        assert!(!html.contains("<script>alert"), "raw script tag leaked");
        let _ = std::fs::remove_dir_all(&d);
    }

    // (d) Screenshot path set but file unreadable -> export succeeds, image
    // omitted, note present (plan: "if unreadable, omit image and note it").
    #[test]
    fn export_html_unreadable_screenshot_omitted() {
        let d = temp_dir("unreadable");
        let rec = synthetic_record(
            &d,
            Some(Path::new("/definitely/not/here.png")),
            None,
        );
        let out_dir = d.join("reports");
        let path = export_html(&rec, &out_dir).expect("export_html failed");
        let html = std::fs::read_to_string(&path).expect("read report");
        assert!(
            !html.contains("data:image"),
            "unreadable screenshot must not embed"
        );
        assert!(html.contains("omitted"), "omission note missing");
        let _ = std::fs::remove_dir_all(&d);
    }
}
