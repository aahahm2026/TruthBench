// Command runner: exit codes, output capture, timeout kill, PATH-miss handling.
// Blocking by design — the pipeline (Task 8) wraps exec() in spawn_blocking.

use crate::types::{StepPlan, StepResult, StepStatus};
use std::io::Read;
use std::path::PathBuf;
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
        // spaces/Unicode must work end-to-end. Resolve before spawn: on
        // Windows CreateProcess assumes .exe for extension-less names (bare
        // "npm" -> npm.exe, while Node.js ships npm.cmd) — the partner-
        // reported NodeWeb bug fix; unresolved names fall through unchanged,
        // keeping the fail-fast error path below intact.
        let mut cmd = apply_no_window(Command::new(resolve_command(&plan.command[0])));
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
                        let _ = apply_no_window(Command::new("taskkill"))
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

// --- Console-window suppression (partner request, 2026-12-24) ----------------
//
// TruthBench runs GUI-only: launched from Explorer, its process tree has no
// console. A console-subsystem child (cmd.exe shims around npm.cmd / npx.cmd,
// taskkill, node, nvidia-smi, where) can then make CreateProcess allocate a
// console — flashing a terminal window on screen. Every child here speaks
// through piped or nulled stdio, so detaching them from any console loses no
// output. CREATE_NO_WINDOW (0x0800_0000) is the documented fix; the winctl
// probe's raw CreateProcessW gets the same flag directly (it redirects no
// stdio at all, making it the likeliest flash source of all).

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Give a spawned child no console window (Windows); identity elsewhere —
/// POSIX children never flash console windows.
#[cfg(windows)]
pub(crate) fn apply_no_window(mut cmd: Command) -> Command {
    // creation_flags lives on the Windows CommandExt trait, not on Command.
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

#[cfg(not(windows))]
pub(crate) fn apply_no_window(cmd: Command) -> Command {
    cmd
}

// --- Windows command resolution (partner-reported bug fix) ------------------
//
// CreateProcess does NOT resolve PATHEXT extensions: bare "npm" makes it look
// for "npm.exe", while Node.js ships npm.cmd/npx.cmd (plus extension-less
// shims CreateProcess cannot execute at all) — the "npm not found on PATH"
// failure on NodeWeb projects. Bare names are resolved before spawning:
// candidate extensions are searched in the inherited PATH, then common
// install dirs as a fallback. Names with a separator or an explicit extension
// pass through unchanged (CreateProcess runs .cmd/.bat — Task 10 verified).

/// Extensions CreateProcess can execute, searched per dir in this order
/// (.exe first: preserves today's behavior for tools that ship an .exe).
#[cfg(windows)]
const RESOLVE_EXTS: &[&str] = &[".exe", ".cmd", ".bat", ".com"];

/// Common Node.js install locations, checked when the inherited PATH lacks
/// the tool (the app may be launched from a stripped environment).
#[cfg(windows)]
const NODEJS_FALLBACK_DIRS: &[&str] = &[
    r"C:\Program Files\nodejs",
    r"C:\Program Files (x86)\nodejs",
    r"C:\nodejs",
];

/// Pure resolution core: search the given dirs (PATH first, then fallbacks),
/// trying each extension per dir — dir precedence beats extension precedence,
/// mirroring cmd.exe's PATHEXT semantics. Dirs are injectable so tests can
/// exercise the fallback branch without touching process-global env (Task 10
/// ruling: edition 2024 `set_var` is unsafe and races parallel tests).
#[cfg(windows)]
fn resolve_with(name: &str, path_dirs: &[PathBuf], fallback_dirs: &[PathBuf]) -> Option<PathBuf> {
    let p = std::path::Path::new(name);
    // A separator or an explicit extension already names something
    // CreateProcess can run — pass it through unchanged.
    if p.components().count() > 1 || p.extension().is_some() {
        return Some(PathBuf::from(name));
    }
    for dir in path_dirs.iter().chain(fallback_dirs.iter()) {
        for ext in RESOLVE_EXTS {
            let candidate = dir.join(format!("{name}{ext}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Resolve `plan.command[0]` to something CreateProcess can actually launch.
/// Unresolved names fall through unchanged, preserving the runner's fail-fast
/// error path (and its message) for genuinely missing tools. Non-Windows:
/// identity — POSIX names carry no PATHEXT.
#[cfg(windows)]
pub fn resolve_command(name: &str) -> PathBuf {
    let path_dirs: Vec<PathBuf> =
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()).collect();
    let fallback_dirs: Vec<PathBuf> = NODEJS_FALLBACK_DIRS.iter().map(PathBuf::from).collect();
    resolve_with(name, &path_dirs, &fallback_dirs).unwrap_or_else(|| PathBuf::from(name))
}

#[cfg(not(windows))]
pub fn resolve_command(name: &str) -> PathBuf {
    PathBuf::from(name)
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

    // Partner-reported bug (2026-12-24): NodeWeb projects' Build/Typecheck
    // steps die instantly with "npm not found on PATH". Root cause:
    // CreateProcess assumes .exe for extension-less names, but Node.js ships
    // npm.cmd/npx.cmd (and extension-less shims it cannot execute). This
    // test reproduces the failure through the real runner before the fix.
    #[test]
    fn bare_npm_command_execs() {
        let r = TokioExec.exec(&plan_with(
            vec![s("npm"), s("--version")],
            std::env::temp_dir(),
            60,
        ));
        assert_eq!(r.status, StepStatus::Passed, "errors were: {:?}", r.errors);
        assert_eq!(r.exit_code, Some(0));
    }

    // Partner request (2026-12-24): no console windows may flash when checks
    // run from the GUI. The child reports its OWN GetConsoleWindow(): 0 means
    // console-less (CREATE_NO_WINDOW applied). Before the fix the child
    // inherits (or is allocated) the test harness's console, so this test
    // fails with a non-zero handle — a real behavioral RED, not a mock.
    #[cfg(windows)]
    #[test]
    fn spawned_children_get_no_console_window() {
        // The P/Invoke one-liner rides the argument-array path untouched
        // (no shell quoting involved).
        let probe = r#"Add-Type -MemberDefinition '[DllImport("kernel32.dll")] public static extern IntPtr GetConsoleWindow();' -Name K -Namespace N; [N.K]::GetConsoleWindow()"#;
        let r = TokioExec.exec(&plan_with(
            vec![s("powershell"), s("-NoProfile"), s("-Command"), s(probe)],
            std::env::temp_dir(),
            60,
        ));
        assert_eq!(r.status, StepStatus::Passed, "errors were: {:?}", r.errors);
        let reported = r.tail.lines().next().unwrap_or("").trim();
        assert_eq!(
            reported, "0",
            "child's GetConsoleWindow() was {:?} — full tail: {:?}",
            reported, r.tail
        );
    }

    // Review finding (2026-12-24, Important): CREATE_NO_WINDOW is a per-process
    // flag — it does not propagate to grandchildren. npm.cmd/npx.cmd are cmd.exe
    // scripts, and cmd.exe then spawns node.exe via its own CreateProcess. This
    // test mirrors that exact shape: runner -> cmd.exe (flagged direct child)
    // -> powershell (grandchild) reports its OWN GetConsoleWindow().
    // The probe rides -EncodedCommand (UTF-16LE base64): a quoted .ps1 path
    // passed through cmd /C gets mangled by cmd's quote-stripping rules (the
    // first draft died with no output — errors []); base64 is quote- and
    // space-free, so the chain survives.
    // PASS => suppression holds through the cmd intermediate for every
    // check shape TruthBench runs (npm/npx/cargo/powershell/user commands).
    #[cfg(windows)]
    #[test]
    fn cmd_intermediate_grandchild_gets_no_console_window() {
        use base64::Engine as _;
        let probe = concat!(
            "Add-Type -MemberDefinition '[DllImport(\"kernel32.dll\")] ",
            "public static extern IntPtr GetConsoleWindow();' -Name K -Namespace N; ",
            "Write-Output ('TBGC:' + [N.K]::GetConsoleWindow())",
        );
        let utf16_le: Vec<u8> = probe
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        let b64 = base64::engine::general_purpose::STANDARD.encode(utf16_le);
        let r = TokioExec.exec(&plan_with(
            vec![
                s("cmd"),
                s("/C"),
                format!("powershell -NoProfile -EncodedCommand {}", b64),
            ],
            std::env::temp_dir(),
            60,
        ));
        assert_eq!(r.status, StepStatus::Passed, "errors were: {:?}", r.errors);
        let reported = r
            .tail
            .lines()
            .find(|l| l.starts_with("TBGC:"))
            .unwrap_or("")
            .trim();
        assert_eq!(
            reported, "TBGC:0",
            "grandchild's GetConsoleWindow() was {:?} — full tail: {:?}",
            reported, r.tail
        );
    }

    // --- Windows command resolution (partner-reported bug fix) ---------------
    //
    // The injected-dir tests exercise the resolver without mutating
    // process-global env (Task 10 ruling: edition 2024 `set_var` is unsafe
    // and races parallel tests). Machine-dependent tests follow the Task 10
    // precedent of hardcoding C:\Program Files\nodejs (this repo strictly
    // targets Windows 11 with Node.js installed).

    #[cfg(windows)]
    #[test]
    fn resolve_bare_npm_finds_cmd_in_path() {
        let nodejs = PathBuf::from(r"C:\Program Files\nodejs");
        let got = resolve_with("npm", &[nodejs], &[]);
        assert!(got.is_some(), "npm.cmd should resolve via the injected dir");
        assert!(got.unwrap().to_string_lossy().ends_with("npm.cmd"));
    }

    #[cfg(windows)]
    #[test]
    fn resolve_falls_back_to_common_dirs_when_path_misses() {
        // PATH without nodejs (app launched from a stripped environment):
        // the fallback list must still find npm.cmd.
        let fallback: Vec<PathBuf> = NODEJS_FALLBACK_DIRS.iter().map(PathBuf::from).collect();
        let got = resolve_with("npm", &[], &fallback);
        assert!(got.is_some(), "fallback dirs must find npm.cmd");
        assert!(got.unwrap().to_string_lossy().ends_with("npm.cmd"));
    }

    #[cfg(windows)]
    #[test]
    fn resolve_bare_prefers_exe_over_cmd() {
        // node.exe exists in the nodejs dir: .exe (first candidate) wins —
        // today's working behavior for tools that ship an .exe is preserved.
        let nodejs = PathBuf::from(r"C:\Program Files\nodejs");
        let got = resolve_with("node", &[nodejs], &[]).expect("node.exe should resolve");
        assert!(got.to_string_lossy().ends_with("node.exe"));
    }

    #[cfg(windows)]
    #[test]
    fn resolve_bare_npx_finds_cmd() {
        let nodejs = PathBuf::from(r"C:\Program Files\nodejs");
        let got = resolve_with("npx", &[nodejs], &[]).expect("npx.cmd should resolve");
        assert!(got.to_string_lossy().ends_with("npx.cmd"));
    }

    #[cfg(windows)]
    #[test]
    fn resolve_separator_or_extension_passes_through() {
        // A separator or explicit extension already names something
        // CreateProcess can run (Task 10: .cmd spawns fine).
        assert_eq!(
            resolve_with(r"C:\Windows\System32\cmd.exe", &[], &[]),
            Some(PathBuf::from(r"C:\Windows\System32\cmd.exe"))
        );
        assert_eq!(resolve_with("npm.cmd", &[], &[]), Some(PathBuf::from("npm.cmd")));
    }

    #[cfg(windows)]
    #[test]
    fn resolve_unknown_name_returns_none() {
        assert_eq!(resolve_with("definitely_not_a_tool_xyz", &[], &[]), None);
    }

    // The public API never fails: an unresolved name falls through unchanged,
    // preserving the runner's fail-fast error path for genuinely missing tools.
    #[test]
    fn resolve_command_unknown_falls_through() {
        let got = resolve_command("definitely_not_a_tool_xyz");
        assert_eq!(got, PathBuf::from("definitely_not_a_tool_xyz"));
    }

    #[cfg(windows)]
    #[test]
    fn resolve_command_npm_on_this_machine() {
        // End-to-end through the real PATH: nodejs is installed (Task 10
        // precedent); bare "npm" must land on npm.cmd and be a real file.
        // (If PATH lacks nodejs, the fallback dirs still land there.)
        let got = resolve_command("npm");
        assert!(got.to_string_lossy().ends_with("npm.cmd"), "resolved to: {:?}", got);
        assert!(got.is_file());
    }
}