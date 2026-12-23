// Shared data model for TruthBench. Every struct/enum here is serde-enabled so
// RunRecords can be stored append-only in history/history.jsonl and streamed
// to the frontend as events.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProjectKind {
    Rust,
    NodeWeb,
    StaticHtml,
    Python,
    Exe,
    Unknown,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StepId {
    Build,
    Typecheck,
    Lint,
    Format,
    UnitTests,
    UiSmoke,
    Benchmark,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Gate {
    Hard,
    Soft,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StepKind {
    Build,
    Check,
    Test,
    UiSmoke,
    Telemetry,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum StepStatus {
    Passed,
    Failed,
    Warning,
    Skipped,
    Unavailable,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct StepPlan {
    pub id: StepId,
    pub label: String,
    pub command: Vec<String>,
    pub cwd: PathBuf,
    pub gate: Gate,
    pub kind: StepKind,
    pub depends_on: Vec<StepId>,
    pub timeout_secs: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct StepOverride {
    pub id: StepId,
    pub command: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct StepResult {
    pub id: StepId,
    pub status: StepStatus,
    pub exit_code: Option<u32>,
    pub duration_ms: u64,
    pub tail: String,
    pub errors: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct RunMetrics {
    pub startup_ms: Option<u64>,
    pub build_ms: Option<u64>,
    pub tests_ms: Option<u64>,
    pub peak_ram_mb: Option<f64>,
    pub peak_cpu_pct: Option<f64>,
    pub vram_mb: Option<u64>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Verified,
    Broken,
    Slowdown,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Delta {
    pub metric: String,
    pub before: f64,
    pub after: f64,
    pub pct: f64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct HardwareInfo {
    pub cpu: String,
    pub ram_total_mb: u64,
    pub gpu: Option<String>,
    pub vram_mb: Option<u64>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct RunRecord {
    pub run_id: String,
    pub ts_ms: u64,
    pub project_path: String,
    pub project_kind: ProjectKind,
    pub skip_build: bool,
    pub baseline_used: Option<String>,
    pub verdict: Verdict,
    pub metrics: RunMetrics,
    pub steps: Vec<StepResult>,
    pub warnings: Vec<String>,
    pub regressions: Vec<Delta>,
    pub hardware: HardwareInfo,
    pub screenshot: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Plan {
    pub project_path: PathBuf,
    pub kind: ProjectKind,
    pub steps: Vec<StepPlan>,
    pub exe_path: Option<PathBuf>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_record_serde_roundtrip() {
        let rec = RunRecord {
            run_id: "abc123".to_string(),
            ts_ms: 1_700_000_000_000,
            project_path: r"C:\projects\my app".to_string(),
            project_kind: ProjectKind::Rust,
            skip_build: false,
            baseline_used: Some("previous".to_string()),
            verdict: Verdict::Slowdown,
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
                    id: StepId::Lint,
                    status: StepStatus::Failed,
                    exit_code: Some(1),
                    duration_ms: 800,
                    tail: String::new(),
                    errors: vec!["error: unused variable".to_string()],
                },
            ],
            warnings: vec!["Lint failed: error: unused variable".to_string()],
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
            screenshot: Some(r"C:\app\screenshots\abc123.png".to_string()),
        };

        let json = serde_json::to_string(&rec).expect("serialize");
        let back: RunRecord = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(rec, back);
    }
}