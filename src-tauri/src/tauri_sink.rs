// Task 12 — Tauri event sink.
//
// `TauriSink` implements `pipeline::StepSink` and streams every step result
// and phase to the frontend: on_step -> "tb://step" (the full StepResult),
// on_phase -> "tb://phase" (the phase name). Emitting sits behind a small
// `Emitter` trait so the sink is unit-testable without a live AppHandle
// (plan Task 12 Step 1b); `AppEmitter` is the production backend.

use crate::pipeline::StepSink;
use crate::types::StepResult;
use tauri::AppHandle;

/// Anything that can push a Tauri event to the frontend.
pub trait Emitter: Send + Sync {
    fn emit(&self, event: &str, payload: serde_json::Value);
}

/// Production emitter: wraps `AppHandle`. Fire-and-forget — a failed emit
/// must never kill a running check (the run's verdict is computed locally
/// regardless of listener availability).
pub struct AppEmitter {
    app: AppHandle,
}

impl AppEmitter {
    pub fn new(app: AppHandle) -> Self {
        Self { app }
    }
}

impl Emitter for AppEmitter {
    fn emit(&self, event: &str, payload: serde_json::Value) {
        use tauri::Emitter as _;
        let _ = self.app.emit(event, payload);
    }
}

/// `StepSink` that streams every step result and phase to the UI.
pub struct TauriSink<E: Emitter> {
    emitter: E,
}

impl<E: Emitter> TauriSink<E> {
    pub fn new(emitter: E) -> Self {
        Self { emitter }
    }
}

impl<E: Emitter> StepSink for TauriSink<E> {
    fn on_step(&self, r: &StepResult) {
        // StepResult is plain serializable data; conversion cannot fail in
        // practice, but degrade to Null rather than panic mid-run.
        let payload = serde_json::to_value(r).unwrap_or(serde_json::Value::Null);
        self.emitter.emit("tb://step", payload);
    }

    fn on_phase(&self, phase: &str) {
        self.emitter.emit("tb://phase", serde_json::json!(phase));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::StepSink;
    use crate::types::{StepId, StepResult, StepStatus};
    use std::sync::{Arc, Mutex};

    /// Records every (event, payload) pair the sink emits.
    struct FakeEmitter {
        log: Arc<Mutex<Vec<(String, serde_json::Value)>>>,
    }

    impl Emitter for FakeEmitter {
        fn emit(&self, event: &str, payload: serde_json::Value) {
            self.log.lock().unwrap().push((event.to_string(), payload));
        }
    }

    // on_step -> exactly one "tb://step" event carrying the full StepResult.
    #[test]
    fn on_step_emits_tb_step() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = TauriSink::new(FakeEmitter { log: log.clone() });
        let r = StepResult {
            id: StepId::Build,
            status: StepStatus::Passed,
            exit_code: Some(0),
            duration_ms: 42,
            tail: "ok".to_string(),
            errors: vec![],
        };
        sink.on_step(&r);
        let seen = log.lock().unwrap().clone();
        assert_eq!(seen.len(), 1, "exactly one event per on_step");
        assert_eq!(seen[0].0, "tb://step");
        assert_eq!(
            seen[0].1,
            serde_json::to_value(&r).unwrap(),
            "payload must be the full StepResult"
        );
    }

    // on_phase -> exactly one "tb://phase" event carrying the phase string.
    #[test]
    fn on_phase_emits_tb_phase() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let sink = TauriSink::new(FakeEmitter { log: log.clone() });
        sink.on_phase("checks");
        let seen = log.lock().unwrap().clone();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].0, "tb://phase");
        assert_eq!(seen[0].1, serde_json::json!("checks"));
    }
}
