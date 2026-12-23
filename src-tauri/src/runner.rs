// Command runner: exit codes, output capture, timeout kill, PATH-miss handling.
// Blocking by design — the pipeline (Task 8) wraps exec() in spawn_blocking.

use crate::types::{StepPlan, StepResult, StepStatus};
use std::io::Read;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

pub trait Exec: Send + Sync {
    fn exec(&self, plan: &StepPlan) -> StepResult;
}

pub struct TokioExec;

impl Exec for TokioExec {
    fn exec(&self, plan: &StepPlan) -> StepResult {
        let started = Instant::now();
        let id = plan.id;

        if plan.command.is_empty() {
            // Defensive: UiSmoke steps carry no command (the probe/web-smoke path
            // handles them); never index [0] on an empty array.
            return StepResult {
                id,
                status: StepStatus::Skipped,
                exit_code: None,
                duration_ms: 0,
                tail: String::new(),
                errors: vec!["no command configured".to_string()],
            };
        }

        // Argument array (never a shell string) — Review Focus #1: paths with
        // spaces/Unicode must work end-to-end.
        let mut cmd = Command::new(plan.command[0].as_str());
        cmd.args(plan.command[1..].iter().map(|a| a.as_str()))
            .current_dir(&plan.cwd)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                // Review Focus #3: toolchain missing from PATH — fail fast,
                // never hang, never a silent PASS.
                let errors = if e.kind() == std::io::ErrorKind::NotFound {
                    vec![format!("{} not found on PATH", plan.command[0])]
                } else {
                    vec![format!("spawn failed: {}", e)]
                };
                return StepResult {
                    id,
                    status: StepStatus::Failed,
                    exit_code: None,
                    duration_ms: started.elapsed().as_millis() as u64,
                    tail: String::new(),
                    errors,
                };
            }
        };

        let pid = child.id();
        let out_reader = spawn_reader(child.stdout.take().expect("stdout was piped"));
        let err_reader = spawn_reader(child.stderr.take().expect("stderr was piped"));

        let timeout = Duration::from_secs(plan.timeout_secs);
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
                        // Kill the whole tree; taskkill is present on every
                        // Windows 11 (plan: no CreateToolhelp32Snapshot needed).
                        let _ = Command::new("taskkill")
                            .args(["/pid", &pid.to_string(), "/T", "/F"])
                            .stdout(Stdio::null())
                            .stderr(Stdio::null())
                            .status();
                        if let Ok(status) = child.wait() {
                            exit_code = status.code().and_then(|c| u32::try_from(c).ok());
                        }
                        timed_out = true;
                        break;
                    }
                    thread::sleep(Duration::from_millis(50));
                }
                Err(_) => break,
            }
        }

        // The pipes close when the process tree is dead, so both reader joins
        // return promptly (no grandchild-holds-pipe edge case handled in v1).
        let out = out_reader.join().unwrap_or_default();
        let err = err_reader.join().unwrap_or_default();
        let output = format!("{out}\n{err}");

        let errors: Vec<String> = if timed_out {
            vec![format!("timeout after {}s", plan.timeout_secs)]
        } else {
            output
                .lines()
                .filter(|l| {
                    let lower = l.to_lowercase();
                    lower.contains("error") || l.contains("FAILED") || lower.contains("error[")
                })
                .take(50)
                .map(String::from)
                .collect()
        };

        let lines: Vec<&str> = output.lines().collect();
        let tail = if lines.is_empty() {
            String::new()
        } else {
            let start = lines.len().saturating_sub(200);
            lines[start..].join("\n")
        };

        let status = if timed_out || exit_code != Some(0) {
            StepStatus::Failed
        } else {
            StepStatus::Passed
        };

        StepResult {
            id,
            status,
            exit_code,
            duration_ms: started.elapsed().as_millis() as u64,
            tail,
            errors,
        }
    }
}

fn spawn_reader<R: Read + Send + 'static>(mut pipe: R) -> std::thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Gate, StepId, StepKind, StepPlan, StepStatus};
    use std::path::PathBuf;
    use std::time::Instant;

    fn plan_with(cmd: Vec<String>, cwd: PathBuf, timeout_secs: u64) -> StepPlan {
        StepPlan {
            id: StepId::Lint,
            label: "test-step".to_string(),
            command: cmd,
            cwd,
            gate: Gate::Soft,
            kind: StepKind::Check,
            depends_on: vec![],
            timeout_secs,
        }
    }

    fn s(v: &str) -> String {
        v.to_string()
    }

    #[test]
    fn exit_zero_passes() {
        let r = TokioExec.exec(&plan_with(
            vec![s("cmd"), s("/C"), s("exit"), s("0")],
            std::env::temp_dir(),
            30,
        ));
        assert_eq!(r.status, StepStatus::Passed);
        assert_eq!(r.exit_code, Some(0));
    }

    #[test]
    fn exit_nonzero_fails() {
        let r = TokioExec.exec(&plan_with(
            vec![s("cmd"), s("/C"), s("exit"), s("3")],
            std::env::temp_dir(),
            30,
        ));
        assert_eq!(r.status, StepStatus::Failed);
        assert_eq!(r.exit_code, Some(3));
    }

    #[test]
    fn output_captured_in_tail() {
        let r = TokioExec.exec(&plan_with(
            vec![s("cmd"), s("/C"), s("echo"), s("hello"), s("world")],
            std::env::temp_dir(),
            30,
        ));
        assert!(r.tail.contains("hello world"), "tail was: {}", r.tail);
    }

    #[test]
    fn error_lines_captured() {
        let r = TokioExec.exec(&plan_with(
            vec![s("cmd"), s("/C"), s("echo ERROR: boom & exit 2")],
            std::env::temp_dir(),
            30,
        ));
        assert_eq!(r.status, StepStatus::Failed);
        assert!(
            r.errors.iter().any(|e| e.contains("ERROR: boom")),
            "errors were: {:?}",
            r.errors
        );
    }

    #[test]
    fn missing_program_fails_fast() {
        let start = Instant::now();
        let r = TokioExec.exec(&plan_with(
            vec![s("definitely_not_a_tool_xyz")],
            std::env::temp_dir(),
            30,
        ));
        assert!(start.elapsed().as_secs() < 2, "took {:?} — hang?", start.elapsed());
        assert_eq!(r.status, StepStatus::Failed);
        assert!(
            r.errors.iter().any(|e| e.contains("not found")),
            "errors were: {:?}",
            r.errors
        );
    }

    #[test]
    fn timeout_kills_process() {
        // Plan pinned `timeout /T 60`, but Windows `timeout` refuses to run when
        // stdin is redirected (test harness has no console). `ping -n 60` on
        // loopback is console-independent and runs ~59 s; wrapping it in cmd.exe
        // also exercises taskkill /T tree-kill (cmd -> ping) — no orphans.
        let start = Instant::now();
        let r = TokioExec.exec(&plan_with(
            vec![s("cmd"), s("/C"), s("ping -n 60 127.0.0.1 -w 1000 >nul")],
            std::env::temp_dir(),
            1,
        ));
        assert!(start.elapsed().as_secs() < 5, "took {:?} — not killed?", start.elapsed());
        assert_eq!(r.status, StepStatus::Failed);
        assert!(
            r.errors.iter().any(|e| e.contains("timeout")),
            "errors were: {:?}",
            r.errors
        );
    }

    #[test]
    fn cwd_with_spaces_works() {
        let dir = std::env::temp_dir().join("tb_test_runner_temp dir");
        std::fs::create_dir_all(&dir).unwrap();
        let r = TokioExec.exec(&plan_with(
            vec![s("cmd"), s("/C"), s("exit"), s("0")],
            dir,
            30,
        ));
        assert_eq!(r.status, StepStatus::Passed);
    }
}