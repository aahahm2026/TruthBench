// Append-only JSONL history store + pinned baseline.
// Corrupted/torn lines are skipped, never fatal (Review Focus #5).

use crate::types::RunRecord;
use serde::Deserialize;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;

pub struct History {
    pub dir: PathBuf,
}

#[derive(Deserialize)]
struct PinnedBaseline {
    pinned_run_id: String,
}

impl History {
    pub fn open(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn jsonl_path(&self) -> PathBuf {
        self.dir.join("history.jsonl")
    }

    fn baseline_path(&self) -> PathBuf {
        self.dir.join("baseline.json")
    }

    pub fn append(&self, rec: &RunRecord) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let mut file = OpenOptions::new().create(true).append(true).open(self.jsonl_path())?;
        let mut line = serde_json::to_string(rec)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        line.push('\n');
        file.write_all(line.as_bytes())?;
        file.flush()?;
        Ok(())
    }

    pub fn load(&self) -> Vec<RunRecord> {
        let Ok(file) = File::open(self.jsonl_path()) else {
            return vec![];
        };
        let reader = BufReader::new(file);
        let mut out = Vec::new();
        for line in reader.lines() {
            // Review Focus #5: a torn or corrupted line is skipped, never fatal.
            if let Ok(line) = line {
                if let Ok(rec) = serde_json::from_str::<RunRecord>(&line) {
                    out.push(rec);
                }
            }
        }
        out
    }

    pub fn last(&self) -> Option<RunRecord> {
        self.load().pop()
    }

    pub fn previous_before(&self, run_id: &str) -> Option<RunRecord> {
        let records = self.load();
        let idx = records.iter().position(|r| r.run_id == run_id)?;
        if idx == 0 {
            return None;
        }
        records.get(idx - 1).cloned()
    }

    pub fn pinned(&self) -> Option<RunRecord> {
        let text = std::fs::read_to_string(self.baseline_path()).ok()?;
        let parsed: PinnedBaseline = serde_json::from_str(&text).ok()?;
        self.load()
            .into_iter()
            .find(|r| r.run_id == parsed.pinned_run_id)
    }

    pub fn pin(&self, run_id: &str) -> Result<(), String> {
        let found = self.load().iter().any(|r| r.run_id == run_id);
        if !found {
            return Err(format!("run '{}' not found in history", run_id));
        }
        std::fs::create_dir_all(&self.dir).map_err(|e| e.to_string())?;
        let json = serde_json::json!({ "pinned_run_id": run_id });
        std::fs::write(self.baseline_path(), json.to_string()).map_err(|e| e.to_string())
    }

    pub fn unpin(&self) -> std::io::Result<()> {
        match std::fs::remove_file(self.baseline_path()) {
            Ok(()) => Ok(()),
            // Idempotent: unpinning with nothing pinned is not an error.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    pub fn resolve_baseline(
        &self,
        latest: Option<&RunRecord>,
    ) -> (Option<RunRecord>, Option<String>) {
        if let Some(rec) = self.pinned() {
            return (Some(rec), Some("pinned".to_string()));
        }
        if let Some(rec) = latest {
            return (Some(rec.clone()), Some("previous".to_string()));
        }
        (None, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{HardwareInfo, ProjectKind, RunMetrics, RunRecord, Verdict};
    use std::io::Write;

    fn temp_dir(name: &str) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("tb_test_history_{}", name));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn rec(run_id: &str) -> RunRecord {
        RunRecord {
            run_id: run_id.to_string(),
            ts_ms: 1_700_000_000_000,
            project_path: r"C:\projects\my app".to_string(),
            project_kind: ProjectKind::Rust,
            skip_build: false,
            baseline_used: None,
            verdict: Verdict::Verified,
            metrics: RunMetrics {
                startup_ms: None,
                build_ms: None,
                tests_ms: None,
                peak_ram_mb: None,
                peak_cpu_pct: None,
                vram_mb: None,
            },
            steps: vec![],
            warnings: vec![],
            regressions: vec![],
            hardware: HardwareInfo {
                cpu: "test-cpu".to_string(),
                ram_total_mb: 16384,
                gpu: None,
                vram_mb: None,
            },
            screenshot: None,
        }
    }

    #[test]
    fn append_three_loads_in_order() {
        let dir = temp_dir("order");
        let h = History::open(dir.clone());
        h.append(&rec("r1")).unwrap();
        h.append(&rec("r2")).unwrap();
        h.append(&rec("r3")).unwrap();
        let loaded = h.load();
        assert_eq!(loaded.len(), 3);
        assert_eq!(loaded[0].run_id, "r1");
        assert_eq!(loaded[1].run_id, "r2");
        assert_eq!(loaded[2].run_id, "r3");
        assert_eq!(h.last().unwrap().run_id, "r3");
    }

    #[test]
    fn torn_last_line_is_skipped() {
        // Review Focus #5: crash mid-append leaves a torn JSONL line; the
        // loader must skip it and keep working.
        let dir = temp_dir("torn");
        let h = History::open(dir.clone());
        h.append(&rec("r1")).unwrap();
        h.append(&rec("r2")).unwrap();
        let path = dir.join("history.jsonl");
        let mut f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"{\"run_id\": \"r3\", \"trunca").unwrap();
        f.flush().unwrap();
        drop(f);
        let loaded = h.load();
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].run_id, "r1");
        assert_eq!(loaded[1].run_id, "r2");
    }

    #[test]
    fn pin_and_unpin() {
        let dir = temp_dir("pin");
        let h = History::open(dir.clone());
        h.append(&rec("r1")).unwrap();
        h.append(&rec("r2")).unwrap();
        h.pin("r2").unwrap();
        assert_eq!(h.pinned().unwrap().run_id, "r2");
        assert!(h.pin("nope").is_err());
        h.unpin().unwrap();
        assert!(h.pinned().is_none());
    }

    #[test]
    fn resolve_baseline_empty_history() {
        // Review Focus #2: first run — no crash, no baseline, no deltas.
        let dir = temp_dir("empty");
        let h = History::open(dir.clone());
        let (baseline, label) = h.resolve_baseline(h.last().as_ref());
        assert!(baseline.is_none());
        assert!(label.is_none());
    }

    #[test]
    fn resolve_baseline_prefers_pinned() {
        let dir = temp_dir("pref");
        let h = History::open(dir.clone());
        h.append(&rec("r1")).unwrap();
        h.append(&rec("r2")).unwrap();
        h.append(&rec("r3")).unwrap();
        // No pin -> previous (the last run), labeled "previous".
        let (baseline, label) = h.resolve_baseline(h.last().as_ref());
        assert_eq!(baseline.as_ref().unwrap().run_id, "r3");
        assert_eq!(label.as_deref(), Some("previous"));
        // Pin r2 -> pinned wins over the latest.
        h.pin("r2").unwrap();
        let (baseline, label) = h.resolve_baseline(h.last().as_ref());
        assert_eq!(baseline.as_ref().unwrap().run_id, "r2");
        assert_eq!(label.as_deref(), Some("pinned"));
    }

    #[test]
    fn previous_before_finds_predecessor() {
        let dir = temp_dir("prev");
        let h = History::open(dir.clone());
        h.append(&rec("r1")).unwrap();
        h.append(&rec("r2")).unwrap();
        h.append(&rec("r3")).unwrap();
        assert_eq!(h.previous_before("r2").unwrap().run_id, "r1");
        assert!(h.previous_before("r1").is_none());
        assert!(h.previous_before("nope").is_none());
    }
}