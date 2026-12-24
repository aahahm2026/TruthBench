//! Task 9 — Windows process control for UI smoke probes.
//!
//! Launches a target exe suspended inside a kill-on-close job, waits for its
//! first visible window, pings it for liveness, captures a PNG screenshot via
//! PrintWindow, then tears the whole tree down by closing the job handle.
//!
//! Every `windows` FFI call is `unsafe` and wrapped with a `// SAFETY:`
//! comment (plan Task 9 Step 2). API facts verified against the
//! windows-0.101.0 registry source before writing code (see ledger rulings):
//! - `CreateProcessW`: `P0: Param<PCWSTR>` app name (pass `&HSTRING`),
//!   `Option<PWSTR>` cmdline, `*const STARTUPINFOW`, `*mut PROCESS_INFORMATION`.
//! - `WaitForSingleObject` -> `Foundation::WAIT_EVENT` (compare via `.0`).
//! - `windows_core::BOOL` = `windows_result::BOOL` = `pub struct BOOL(pub i32)`
//!   with `.as_bool()`; `windows::core` re-exports `windows_core`.
//! - `PrintWindow` lives in `Win32::Storage::Xps` (needs `Win32_Storage_Xps`);
//!   `PW_RENDERFULLCONTENT` is a bare `u32 = 2` const there, and
//!   `PRINT_WINDOW_FLAGS` is a pub tuple struct, so wrap `2` manually.
//! - `image::encode_png` (plan) does not exist; real API is
//!   `image::save_buffer(.., ExtendedColorType::Rgba8)`.
//! - `STARTUPINFOW` does not implement `Default` -> `zeroed()` + set `cb`.
//! - MSDN: `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` **requires**
//!   `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` (class 9); setting it via
//!   `JobObjectBasicLimitInformation` (class 2) is rejected by the kernel
//!   with `ERROR_INVALID_PARAMETER` (verified empirically + documented).

use crate::pipeline::{ProbeOutcome, StartupProbe};
use std::ffi::c_void;
use std::io::{Error, ErrorKind};
use std::mem::{size_of, size_of_val, zeroed};
use std::path::Path;
use std::time::{Duration, Instant};
use windows::core::{BOOL, HSTRING};
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HWND, LPARAM, RECT, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject,
    GetDIBits, GetDC, ReleaseDC, SelectObject, BITMAPINFO, BITMAPINFOHEADER,
    DIB_RGB_COLORS, HGDIOBJ, SRCCOPY,
};
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
    JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    SetInformationJobObject,
};
use windows::Win32::System::Threading::{
    CreateProcessW, GetExitCodeProcess, ResumeThread, TerminateProcess,
    WaitForSingleObject, CREATE_SUSPENDED, CREATE_NO_WINDOW, PROCESS_INFORMATION, STARTUPINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindowRect, GetWindowThreadProcessId, IsHungAppWindow,
    IsWindowVisible, SendMessageTimeoutW, SMTO_ABORTIFHUNG, WM_NULL,
};

/// RAII guard around a job handle. Dropping it closes the handle, which —
/// because the job was configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` —
/// kills the target process and every process it spawned. Never leaves
/// orphans (plan Review Focus #4).
pub struct JobGuard(HANDLE);

impl Drop for JobGuard {
    fn drop(&mut self) {
        // SAFETY: `self.0` is a job handle returned by `CreateJobObjectW`
        // and is closed exactly once, here. `CloseHandle` on a valid handle
        // is safe; the result is deliberately ignored (nothing useful to do
        // on failure during teardown).
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Creates an anonymous job object configured to kill all assigned processes
/// when the returned handle is closed.
pub fn create_job() -> windows::core::Result<HANDLE> {
    // SAFETY: `CreateJobObjectW(NULL, NULL)` creates an anonymous job; there
    // are no preconditions to violate and no caller state to alias. The
    // `None`s resolve to `Option<&PCWSTR>`, the unique `Param<PCWSTR>` impl
    // for `Option`.
    let job = unsafe { CreateJobObjectW(None, None)? };

    // MSDN (JOBOBJECT_BASIC_LIMIT_INFORMATION): JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
    // "requires use of a JOBOBJECT_EXTENDED_LIMIT_INFORMATION structure".
    // Setting it through class 2 is rejected by the kernel with
    // ERROR_INVALID_PARAMETER, so use class 9 (ledger ruling).
    // SAFETY: `ext` is fully initialized (`Default`); we pass its address
    // with the exact struct size, and `job` is the valid handle above.
    let mut ext = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    ext.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    unsafe {
        SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &ext as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION as *const c_void,
            size_of_val(&ext) as u32,
        )?;
    }
    Ok(job)
}

/// One `EnumWindows` sweep: returns the first visible top-level window whose
/// owning process is `pid`.
fn find_window_once(pid: u32) -> Option<HWND> {
    // `state` lives on this stack frame for the whole synchronous
    // `EnumWindows` call, so the callback's borrowed pointer is always valid.
    #[repr(C)]
    struct FindState {
        pid: u32,
        found: HWND,
    }
    let mut state = FindState {
        pid,
        found: HWND(std::ptr::null_mut()),
    };

    // The callback borrows `state` through `lparam`, records the first
    // visible window of `pid`, and returns FALSE to stop enumerating.
    unsafe extern "system" fn find_window_cb(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` points at a `FindState` that outlives the
        // synchronous `EnumWindows` call (single-threaded sweep, stack
        // frame of `find_window_once`).
        let state = unsafe { &mut *(lparam.0 as *mut FindState) };
        let mut owner_pid: u32 = 0;
        // SAFETY: `hwnd` comes from `EnumWindows` (a valid top-level
        // window); `GetWindowThreadProcessId` writes the pid into our stack
        // local and returns the owning thread id (0 on failure).
        let tid = unsafe { GetWindowThreadProcessId(hwnd, Some(&mut owner_pid)) };
        if tid != 0 && owner_pid == state.pid && unsafe { IsWindowVisible(hwnd) }.as_bool() {
            state.found = hwnd;
            BOOL(0) // FALSE: stop enumerating.
        } else {
            BOOL(1) // TRUE: keep enumerating.
        }
    }

    // SAFETY: the callback is a pure `extern "system"` fn with no captures;
    // the `LPARAM` points at `state`, which outlives the synchronous call.
    let _ = unsafe {
        EnumWindows(
            Some(find_window_cb),
            LPARAM(&mut state as *mut FindState as *mut c_void as isize),
        )
    };

    if state.found.0.is_null() {
        None
    } else {
        Some(state.found)
    }
}

/// Polls `EnumWindows` every 50 ms until a visible top-level window owned by
/// `pid` appears, or `timeout_ms` elapses. Returns the window handle.
pub fn wait_for_window(pid: u32, timeout_ms: u64) -> Option<HWND> {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    loop {
        if let Some(hwnd) = find_window_once(pid) {
            return Some(hwnd);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// True when `hwnd` is visible and not flagged hung by the OS.
///
/// Also issues the plan's `SendMessageTimeoutW(WM_NULL, SMTO_ABORTIFHUNG,
/// 1000)` pump ping. Its return value cannot distinguish a live pump (which
/// processes `WM_NULL` and yields 0) from an aborted send (which also yields
/// 0), so liveness is decided by the two checks above (ledger ruling); the
/// ping is still issued to force the pump to idle, bounded to 1 s.
pub fn is_responding(hwnd: HWND) -> bool {
    // SAFETY: `hwnd` comes from `EnumWindows` and the owning process is
    // still alive (the caller keeps it inside the job until capture
    // finishes). All three calls are read-only window queries; none can
    // corrupt state.
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() {
            return false;
        }
        if IsHungAppWindow(hwnd).as_bool() {
            return false;
        }
        let _ =
            SendMessageTimeoutW(hwnd, WM_NULL, WPARAM(0), LPARAM(0), SMTO_ABORTIFHUNG, 1000, None);
        true
    }
}

/// Captures `hwnd`'s current appearance into a PNG at `out`.
///
/// Primary path: `PrintWindow` with `PW_RENDERFULLCONTENT` into a compatible
/// memory DC. Fallback (plan): `BitBlt` `SRCCOPY` of the window's screen
/// region — the literal "window's DC" self-copy is meaningless, so the
/// screen DC at the window rect is used (ledger ruling). Failure is
/// non-fatal: the caller maps `Err` to `screenshot: None` + note.
pub fn capture_png(hwnd: HWND, out: &Path) -> std::io::Result<()> {
    // SAFETY: `hwnd` is live (caller holds the process in its job); the
    // `RECT` is our own stack local.
    let mut rect: RECT = unsafe { zeroed() };
    unsafe { GetWindowRect(hwnd, &mut rect) }
        .map_err(|e| Error::new(ErrorKind::Other, format!("GetWindowRect: {e}")))?;

    let w = (rect.right - rect.left).min(4096);
    let h = (rect.bottom - rect.top).min(4096);
    if w <= 0 || h <= 0 {
        return Err(Error::new(ErrorKind::InvalidInput, "window rect is empty"));
    }

    // SAFETY: `GetDC(NULL)` returns the screen DC, valid until `ReleaseDC`;
    // no ownership transfer.
    let screen = unsafe { GetDC(None) };
    if screen.is_invalid() {
        return Err(Error::new(ErrorKind::Other, "GetDC(screen) failed"));
    }

    // SAFETY: `dc` is a memory DC compatible with `screen`; both are valid
    // GDI handles.
    let dc = unsafe { CreateCompatibleDC(Some(screen)) };
    if dc.is_invalid() {
        unsafe { ReleaseDC(None, screen) };
        return Err(Error::new(ErrorKind::Other, "CreateCompatibleDC failed"));
    }

    // SAFETY: bitmap sized to the (clamped) window rect, compatible with
    // `screen`.
    let bmp = unsafe { CreateCompatibleBitmap(screen, w, h) };
    if bmp.is_invalid() {
        unsafe {
            let _ = DeleteDC(dc);
            ReleaseDC(None, screen);
        }
        return Err(Error::new(ErrorKind::Other, "CreateCompatibleBitmap failed"));
    }

    // SAFETY: `dc` is a valid memory DC; `bmp` is a valid bitmap;
    // `SelectObject` returns the previous object (never NULL for a fresh
    // DC).
    let old = unsafe { SelectObject(dc, HGDIOBJ(bmp.0)) };

    // Primary: render the window contents off-screen.
    // SAFETY: `PrintWindow` paints `hwnd` into our memory DC;
    // `PW_RENDERFULLCONTENT` (2) forces full rendering including
    // DWM-composed content.
    let rendered = unsafe { PrintWindow(hwnd, dc, PRINT_WINDOW_FLAGS(2)) }.as_bool();
    if !rendered {
        // Fallback per plan: copy the window's on-screen region.
        // SAFETY: `BitBlt` copies `w`x`h` from the screen DC at the window's
        // top-left into our memory DC.
        let _ =
            unsafe { BitBlt(dc, 0, 0, w, h, Some(screen), rect.left, rect.top, SRCCOPY) };
    }

    // SAFETY: `bi` describes a 32bpp top-down DIB (negative height =>
    // top-down rows, no vertical flip needed); `buf` is exactly `w*h*4`
    // bytes; `GetDIBits` fills it and returns the line count.
    let mut bi: BITMAPINFO = unsafe { zeroed() };
    bi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    bi.bmiHeader.biWidth = w;
    bi.bmiHeader.biHeight = -h;
    bi.bmiHeader.biPlanes = 1;
    bi.bmiHeader.biBitCount = 32;
    let mut buf = vec![0u8; (w as usize) * (h as usize) * 4];
    let lines = unsafe {
        GetDIBits(
            dc,
            bmp,
            0,
            h as u32,
            Some(buf.as_mut_ptr() as *mut c_void),
            &mut bi,
            DIB_RGB_COLORS,
        )
    };

    // Restore GDI state and release handles (always, even on read failure).
    unsafe {
        SelectObject(dc, old);
        let _ = DeleteObject(HGDIOBJ(bmp.0));
        let _ = DeleteDC(dc);
        ReleaseDC(None, screen);
    }

    if lines == 0 {
        return Err(Error::new(ErrorKind::Other, "GetDIBits returned 0"));
    }

    // BGRA (Windows DIB order) -> RGBA (image crate order).
    for px in buf.chunks_exact_mut(4) {
        px.swap(0, 2);
    }

    image::save_buffer(out, &buf, w as u32, h as u32, image::ExtendedColorType::Rgba8)
        .map_err(|e| Error::new(ErrorKind::Other, format!("save_buffer: {e}")))?;
    Ok(())
}

/// The probe handed to `pipeline::run_plan` for UI Smoke steps.
pub struct WinctlProbe;

impl StartupProbe for WinctlProbe {
    /// Launch `exe` suspended in a kill-on-close job, wait up to
    /// `timeout_ms` for its first visible window, ping liveness, capture a
    /// screenshot to `out_png`, then tear the tree down. Never leaves
    /// orphans: the `JobGuard` drop closes the job (killing the tree), or —
    /// if the job could not be used — the process is terminated directly.
    fn probe(&self, exe: &Path, timeout_ms: u64, out_png: &Path) -> ProbeOutcome {
        let mut note = String::new();
        let mut startup_ms = None;
        let mut screenshot = None;
        let mut hung = false;
        let mut crashed_early = false;

        // STARTUPINFOW does not implement Default in windows 0.101, so zero
        // it and set `cb` (verified: `cb` is the first field, a u32).
        let mut si: STARTUPINFOW = unsafe { zeroed() };
        si.cb = size_of::<STARTUPINFOW>() as u32;

        // SAFETY: `si` and `pi` are initialized stack locals; the app path
        // is a real NUL-terminated HSTRING kept alive across the call;
        // `CREATE_SUSPENDED | CREATE_NO_WINDOW` only delays the first thread
        // and suppresses a console window for the probed exe. Nothing here
        // aliases caller memory.
        let mut pi: PROCESS_INFORMATION = unsafe { zeroed() };
        let app = HSTRING::from(exe.to_string_lossy().as_ref());
        let spawn = unsafe {
            CreateProcessW(
                &app,
                None,
                None,
                None,
                false,
                CREATE_SUSPENDED | CREATE_NO_WINDOW,
                None,
                None,
                &si,
                &mut pi,
            )
        };
        if spawn.is_err() {
            note.push_str(&format!("CreateProcessW failed: {}", spawn.unwrap_err()));
            return ProbeOutcome {
                startup_ms,
                screenshot,
                hung,
                crashed_early,
                note,
            };
        }

        // Job: kill-on-close, assigned before resume so the whole tree is
        // ours to tear down.
        let mut job_guard: Option<JobGuard> = None;
        let mut job_kill = false;
        match create_job() {
            Ok(handle) => {
                // SAFETY: `handle` is a fresh job object; `pi.hProcess` is
                // the process we just created suspended. Assignment is
                // one-shot and safe here.
                job_kill = unsafe { AssignProcessToJobObject(handle, pi.hProcess) }.is_ok();
                job_guard = Some(JobGuard(handle));
                if !job_kill {
                    note.push_str("job assignment failed; will terminate directly; ");
                }
            }
            Err(e) => {
                note.push_str(&format!("job creation failed ({e}); will terminate directly; "));
            }
        }

        // Record the start instant *before* resuming (plan), then release
        // the main thread.
        let t0 = Instant::now();
        // SAFETY: `pi.hThread` is a thread handle of the process we created;
        // the process is alive (suspended), so resuming is valid. Returns
        // the previous suspend count (u32::MAX on failure).
        let resumed = unsafe { ResumeThread(pi.hThread) };
        if resumed == u32::MAX {
            note.push_str("ResumeThread failed; ");
        }

        // Poll: crash-check the process handle and sweep for the window in
        // ~50 ms slices through the shared helper, until the deadline.
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut found: Option<HWND> = None;
        while Instant::now() < deadline && found.is_none() {
            // SAFETY: `pi.hProcess` is a valid process handle created above;
            // a zero-timeout wait only queries the signaled state.
            let ev = unsafe { WaitForSingleObject(pi.hProcess, 0) };
            if ev.0 == WAIT_OBJECT_0.0 {
                crashed_early = true;
                break;
            }
            if let Some(hwnd) = wait_for_window(pi.dwProcessId, 50) {
                found = Some(hwnd);
                break;
            }
        }

        match found {
            Some(hwnd) => {
                startup_ms = Some(t0.elapsed().as_millis() as u64);
                note.push_str(&format!(
                    "window observed after {} ms; ",
                    startup_ms.unwrap()
                ));
                if !is_responding(hwnd) {
                    hung = true;
                    note.push_str("not responding; ");
                }
                // Screenshot is non-fatal (plan): map Err to None + note.
                match capture_png(hwnd, out_png) {
                    Ok(()) => screenshot = Some(out_png.to_path_buf()),
                    Err(e) => note.push_str(&format!("screenshot failed: {e}; ")),
                }
            }
            None => {
                if crashed_early {
                    // SAFETY: `pi.hProcess` is still valid (closed just
                    // below); querying the exit code of an exited process is
                    // safe.
                    let mut code: u32 = 0;
                    let _ = unsafe { GetExitCodeProcess(pi.hProcess, &mut code) };
                    note.push_str(&format!(
                        "process exited before any window appeared (exit code {code})"
                    ));
                } else {
                    note.push_str(&format!("no window within {} ms", timeout_ms));
                }
            }
        }

        // Teardown: never leave orphans. If the job owns the tree, closing
        // the job handle (via the guard) kills it; otherwise terminate the
        // process directly. Then close our own handles.
        if !job_kill {
            // SAFETY: `pi.hProcess` is valid until closed below; terminating
            // a process we created is safe.
            let _ = unsafe { TerminateProcess(pi.hProcess, 0) };
        }
        // SAFETY: both handles came from `CreateProcessW` and are closed
        // exactly once, here.
        let _ = unsafe { CloseHandle(pi.hThread) };
        let _ = unsafe { CloseHandle(pi.hProcess) };
        drop(job_guard); // closes the job -> kills the tree if assigned

        ProbeOutcome {
            startup_ms,
            screenshot,
            hung,
            crashed_early,
            note,
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::pipeline::StartupProbe;
    use std::collections::HashSet;
    use std::path::Path;
    use std::process::Command;
    use std::time::{Duration, Instant};

    #[test]
    fn create_job_succeeds_and_guard_drops_clean() {
        let job = create_job().expect("create_job should succeed");
        assert!(!job.is_invalid(), "job handle should be valid");
        // Taking ownership + dropping must close the handle without panicking
        // (a double-close or use-after-free would abort here).
        let guard = JobGuard(job);
        drop(guard);
    }

    /// Current charmap.exe PIDs via tasklist CSV (robust to pre-existing
    /// instances: we only care that *new* ones do not survive the probe).
    ///
    /// Ruling: the plan targets `System32\notepad.exe`, but on Windows 11
    /// 24H2 that binary (and SysWOW64\notepad.exe, and calc.exe) is a
    /// launcher stub — it exits with code 0 and spawns the real UI in a
    /// separate process (verified empirically). Character Map is a classic
    /// Win32 GUI app present on every Windows, verified to stay alive with
    /// a visible window on this machine.
    fn charmap_pids() -> HashSet<u32> {
        let mut pids = HashSet::new();
        if let Ok(o) = Command::new("tasklist")
            .args(["/FI", "IMAGENAME eq charmap.exe", "/FO", "CSV", "/NH"])
            .output()
        {
            let s = String::from_utf8_lossy(&o.stdout);
            for line in s.lines() {
                // Row: "notepad.exe","5588","Console","1","35,232 K"
                if let Some(q1) = line.find("\",\"") {
                    let rest = &line[q1 + 3..];
                    if let Some(q2) = rest.find('"') {
                        if let Ok(pid) = rest[..q2].parse::<u32>() {
                            pids.insert(pid);
                        }
                    }
                }
            }
        }
        pids
    }

    #[ignore]
    #[test]
    fn probe_charmap() {
        let charmap = Path::new(r"C:\Windows\System32\charmap.exe");
        assert!(charmap.exists(), "charmap.exe must exist on Windows");

        let out_png = std::env::temp_dir().join("truthbench_winctl_e2e.png");
        let _ = std::fs::remove_file(&out_png);

        let before = charmap_pids();
        let outcome = WinctlProbe.probe(charmap, 5_000, &out_png);

        assert!(
            outcome.startup_ms.is_some(),
            "charmap window should appear within 5s (note: {})",
            outcome.note
        );
        assert!(outcome.startup_ms.unwrap() < 5_000);
        assert!(!outcome.crashed_early, "charmap should not crash early");

        assert!(out_png.exists(), "screenshot should be written");
        assert!(
            std::fs::metadata(&out_png).unwrap().len() > 1_024,
            "screenshot should be > 1 KB"
        );

        // The job guard must have killed the charmap we launched. Poll until
        // no *new* charmap PID survives (pre-existing instances are tolerated).
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let now = charmap_pids();
            if now.iter().all(|p| before.contains(p)) || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        let now = charmap_pids();
        assert!(
            now.iter().all(|p| before.contains(p)),
            "job guard should kill the charmap it launched (no orphans)"
        );
    }
}
