// Task 13 — the single-screen Truth Verdict UI. All state lives here (no
// framework): selection, detected plan, editable rows, live chips, verdict
// rendering, baseline pinning, report export. ui.ts renders, dialog.ts
// picks; everything else is the Task 12 command/event surface.

import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { pickExe, pickFolder } from "./dialog";
import {
  baselineText,
  chipLabel,
  phaseToKind,
  renderCards,
  renderDetected,
  renderLogs,
  renderScreenshot,
  renderStepRows,
  resetChips,
  setBanner,
  showToast,
  stepKindOf,
  upsertChip,
  verdictBannerText,
  verdictVariant,
} from "./ui";
import type { Plan, RowSpec, RunOpts, RunRecord, StepId, StepResult } from "./ui";

interface AppState {
  selectedPath: string | null;
  plan: Plan | null;
  rows: RowSpec[];
  running: boolean;
  currentRunId: string | null;
  pinnedRunId: string | null;
  lastRec: RunRecord | null;
}

const state: AppState = {
  selectedPath: null,
  plan: null,
  rows: [],
  running: false,
  currentRunId: null,
  pinnedRunId: null,
  lastRec: null,
};

/** Renders once per run_id: the tb://done event and the invoke() return
 *  both deliver the record — the guard makes the double path harmless. */
let lastDoneRunId: string | null = null;

function el<T extends HTMLElement>(id: string): T {
  const node = document.getElementById(id);
  if (node === null) {
    throw new Error(`#${id} is missing`);
  }
  return node as T;
}

// --- selection ------------------------------------------------------------

async function setSelected(path: string): Promise<void> {
  state.selectedPath = path;
  state.plan = null;
  state.rows = [];
  try {
    const plan = await invoke<Plan>("detect_preview", { path });
    state.plan = plan;
    if (plan.kind === "Unknown") {
      // Generic editable rows (plan Task 13): mapped on send to
      // Build / UnitTests / UiSmoke via overrides.
      state.rows = [
        { id: "Build", label: "Build", command: "", gate: "Hard" },
        { id: "UnitTests", label: "Tests", command: "", gate: "Hard" },
        { id: "UiSmoke", label: "Run", command: "", gate: "Soft" },
      ];
    } else {
      state.rows = plan.steps.map((s) => ({
        id: s.id,
        label: s.label,
        command: s.command.join(" "),
        gate: s.gate,
      }));
    }
    renderDetected(el("detected"), plan);
    renderStepRows(el("steps"), state.rows);
    resetChips(el("chips"));
    for (const row of state.rows) {
      upsertChip(el("chips"), row.id, row.label, "idle");
    }
  } catch (err) {
    showToast(String(err));
  }
}

// --- run flow ---------------------------------------------------------------

function splitArgs(text: string): string[] {
  return text.split(/\s+/).filter((s) => s.length > 0);
}

async function runCheck(): Promise<void> {
  if (state.selectedPath === null || state.running) {
    return;
  }
  const skipBuild = el<HTMLInputElement>("skip-build").checked;
  const thresholdRaw = Number(el<HTMLInputElement>("threshold").value);
  const threshold = Number.isFinite(thresholdRaw) && thresholdRaw > 0 ? thresholdRaw : 20;
  const opts: RunOpts = {
    skip_build: skipBuild,
    overrides: state.rows.map((r) => ({ id: r.id, command: splitArgs(r.command) })),
    threshold_pct: threshold,
  };

  state.running = true;
  const runBtn = el<HTMLButtonElement>("btn-run");
  runBtn.disabled = true;
  resetChips(el("chips"));
  for (const row of state.rows) {
    upsertChip(el("chips"), row.id, row.label, "idle");
  }
  setBanner(el("banner"), "Running…");
  el("cards").replaceChildren();
  el("shot").replaceChildren();
  renderLogs(el<HTMLDetailsElement>("logs").querySelector<HTMLPreElement>("pre")!, [], []);

  try {
    const rec = await invoke<RunRecord>("run_truth_check", {
      path: state.selectedPath,
      opts,
    });
    state.currentRunId = rec.run_id;
    // The tb://done listener normally renders first; this call is the
    // safety net (idempotent via lastDoneRunId).
    onDone(rec);
  } catch (err) {
    showToast(String(err));
    setBanner(el("banner"), "Run failed");
  } finally {
    state.running = false;
    runBtn.disabled = false;
  }
}

// --- live event streams -----------------------------------------------------

function rowLabel(id: StepId): string | undefined {
  return state.rows.find((r) => r.id === id)?.label;
}

function onStep(r: StepResult): void {
  upsertChip(
    el("chips"),
    r.id,
    rowLabel(r.id) ?? chipLabel(r.id),
    r.status,
    r.duration_ms
  );
}

function onPhase(phase: string): void {
  setBanner(el("banner"), `Phase: ${phase}`);
  const kind = phaseToKind(phase);
  if (kind === null) {
    return;
  }
  // Pulse the rows of this kind while they run (idle -> running).
  for (const row of state.rows) {
    if (stepKindOf(row.id) === kind) {
      upsertChip(el("chips"), row.id, row.label, "running");
    }
  }
}

function onDone(rec: RunRecord): void {
  if (lastDoneRunId === rec.run_id) {
    return; // event + invoke return: render once
  }
  lastDoneRunId = rec.run_id;
  state.currentRunId = rec.run_id;
  state.lastRec = rec;

  // Final chip states for every step (covers any missed step events).
  for (const s of rec.steps) {
    upsertChip(
      el("chips"),
      s.id,
      rowLabel(s.id) ?? chipLabel(s.id),
      s.status,
      s.duration_ms
    );
  }

  setBanner(el("banner"), verdictBannerText(rec.verdict), verdictVariant(rec.verdict));
  renderCards(el("cards"), rec.regressions);
  const logs = el<HTMLDetailsElement>("logs");
  renderLogs(logs.querySelector<HTMLPreElement>("pre")!, rec.steps, rec.warnings);
  const hasIssues = rec.steps.some((s) => s.errors.length > 0) || rec.warnings.length > 0;
  logs.open = hasIssues;

  // Screenshot preview (async; failure is non-fatal).
  if (rec.screenshot !== null) {
    invoke<string>("load_screenshot", { path: rec.screenshot })
      .then((uri) => renderScreenshot(el("shot"), uri))
      .catch((err) => showToast(`Screenshot preview failed: ${err}`));
  }

  updateBaselineUI();
}

// --- baseline controls (adjustment #4) --------------------------------------

function updateBaselineUI(): void {
  el("baseline-state").textContent = baselineText(state.lastRec, state.pinnedRunId);
  el<HTMLButtonElement>("btn-pin").textContent =
    state.pinnedRunId !== null ? "Unpin baseline" : "Pin as baseline";
}

async function togglePin(): Promise<void> {
  try {
    if (state.pinnedRunId !== null) {
      await invoke("unpin_baseline");
      state.pinnedRunId = null;
      showToast("Baseline unpinned");
    } else {
      if (state.currentRunId === null) {
        showToast("Run a truth check first");
        return;
      }
      await invoke("pin_baseline", { runId: state.currentRunId });
      state.pinnedRunId = state.currentRunId;
      showToast("Run pinned as baseline");
    }
    updateBaselineUI();
  } catch (err) {
    showToast(String(err));
  }
}

// --- report export ----------------------------------------------------------

async function exportReport(): Promise<void> {
  if (state.currentRunId === null) {
    showToast("Run a truth check first");
    return;
  }
  try {
    const path = await invoke<string>("export_report", { runId: state.currentRunId });
    showToast(`Report saved: ${path}`);
  } catch (err) {
    showToast(String(err));
  }
}

// --- boot -------------------------------------------------------------------

function boot(): void {
  el<HTMLButtonElement>("btn-folder").addEventListener("click", () => {
    void (async () => {
      const p = await pickFolder();
      if (p !== null) await setSelected(p);
    })();
  });
  el<HTMLButtonElement>("btn-exe").addEventListener("click", () => {
    void (async () => {
      const p = await pickExe();
      if (p !== null) await setSelected(p);
    })();
  });
  el<HTMLButtonElement>("btn-run").addEventListener("click", () => {
    void runCheck();
  });

  // Drag & drop: try file.path; WebView2 usually cannot expose it, so the
  // toast + automatic folder dialog is the guaranteed path (adjustment #2).
  const zone = el("dropzone");
  zone.addEventListener("dragover", (e) => {
    e.preventDefault();
    zone.classList.add("dragover");
  });
  zone.addEventListener("dragleave", () => {
    zone.classList.remove("dragover");
  });
  zone.addEventListener("drop", (e) => {
    e.preventDefault();
    zone.classList.remove("dragover");
    const file = e.dataTransfer?.files?.[0];
    const path = (file as unknown as { path?: string })?.path;
    if (typeof path === "string" && path.length > 0) {
      void setSelected(path);
    } else {
      showToast("Drag & drop can't expose paths in this webview — use Select");
      void (async () => {
        const p = await pickFolder();
        if (p !== null) await setSelected(p);
      })();
    }
  });

  el<HTMLButtonElement>("btn-pin").addEventListener("click", () => {
    void togglePin();
  });
  el<HTMLButtonElement>("btn-export").addEventListener("click", () => {
    void exportReport();
  });

  // Live streams: steps, phases, completion.
  void listen<StepResult>("tb://step", (evt) => {
    onStep(evt.payload);
  });
  void listen<string>("tb://phase", (evt) => {
    onPhase(evt.payload);
  });
  void listen<RunRecord>("tb://done", (evt) => {
    onDone(evt.payload);
  });

  updateBaselineUI();
}

// Module scripts are deferred: the DOM is parsed when this runs.
boot();
