// Task 13 — pure render helpers. No state, no I/O, no framework: main.ts
// owns all state and calls these with plain data. The types mirror the
// serde shapes of the Rust backend (string enums, nullables).

export type StepId =
  | "Build"
  | "Typecheck"
  | "Lint"
  | "Format"
  | "UnitTests"
  | "UiSmoke"
  | "Benchmark";

export type Gate = "Hard" | "Soft";

export type StepKind = "Build" | "Check" | "Test" | "UiSmoke" | "Telemetry";

export type StepStatus = "Passed" | "Failed" | "Warning" | "Skipped" | "Unavailable";

export type ProjectKind = "Rust" | "NodeWeb" | "StaticHtml" | "Python" | "Exe" | "Unknown";

export type Verdict = "Verified" | "Broken" | "Slowdown";

export interface StepPlan {
  id: StepId;
  label: string;
  command: string[];
  cwd: string;
  gate: Gate;
  kind: StepKind;
  depends_on: StepId[];
  timeout_secs: number;
}

export interface Plan {
  project_path: string;
  kind: ProjectKind;
  steps: StepPlan[];
  exe_path: string | null;
}

export interface StepOverride {
  id: StepId;
  command: string[];
}

export interface RunOpts {
  skip_build: boolean;
  overrides: StepOverride[];
  threshold_pct: number;
}

export interface StepResult {
  id: StepId;
  status: StepStatus;
  exit_code: number | null;
  duration_ms: number;
  tail: string;
  errors: string[];
}

export interface RunMetrics {
  startup_ms: number | null;
  build_ms: number | null;
  tests_ms: number | null;
  peak_ram_mb: number | null;
  peak_cpu_pct: number | null;
  vram_mb: number | null;
}

export interface Delta {
  metric: string;
  before: number;
  after: number;
  pct: number;
}

export interface HardwareInfo {
  cpu: string;
  ram_total_mb: number;
  gpu: string | null;
  vram_mb: number | null;
}

export interface RunRecord {
  run_id: string;
  ts_ms: number;
  project_path: string;
  project_kind: ProjectKind;
  skip_build: boolean;
  baseline_used: string | null;
  verdict: Verdict;
  metrics: RunMetrics;
  steps: StepResult[];
  warnings: string[];
  regressions: Delta[];
  hardware: HardwareInfo;
  screenshot: string | null;
}

/** One editable step row (from detect_preview, or generic for Unknown). */
export interface RowSpec {
  id: StepId;
  label: string;
  command: string;
  gate: Gate;
}

export type ChipState =
  | "idle"
  | "running"
  | "Passed"
  | "Failed"
  | "Skipped"
  | "Warning"
  | "Unavailable";

export type BannerVariant = "verified" | "broken" | "slowdown";

const CHIP_LABELS: Record<StepId, string> = {
  Build: "Build",
  Typecheck: "Typecheck",
  Lint: "Lint",
  Format: "Format",
  UnitTests: "Tests",
  UiSmoke: "UI Smoke",
  Benchmark: "Benchmark",
};

export function chipLabel(id: StepId): string {
  return CHIP_LABELS[id];
}

const CHIP_CLASS: Record<ChipState, string> = {
  idle: "chip",
  running: "chip running",
  Passed: "chip pass",
  Failed: "chip fail",
  Skipped: "chip skip",
  Warning: "chip warn",
  Unavailable: "chip skip",
};

const CHIP_SYMBOL: Partial<Record<ChipState, string>> = {
  Passed: "✓",
  Failed: "✗",
  Warning: "⚠",
};

export function resetChips(container: HTMLElement): void {
  container.replaceChildren();
}

/** Create-or-update the chip for `id`; label + symbol + duration. */
export function upsertChip(
  container: HTMLElement,
  id: string,
  label: string,
  state: ChipState,
  durationMs?: number
): void {
  let chip = container.querySelector<HTMLElement>(`[data-step="${id}"]`);
  if (chip === null) {
    chip = document.createElement("div");
    chip.dataset.step = id;
    container.appendChild(chip);
  }
  chip.className = CHIP_CLASS[state];
  const symbol = CHIP_SYMBOL[state] ?? "";
  const dur = durationMs === undefined ? "" : ` · ${durationMs} ms`;
  chip.textContent = `${label}${symbol === "" ? "" : ` ${symbol}`}${dur}`;
}

export function setBanner(container: HTMLElement, text: string, variant?: BannerVariant): void {
  container.textContent = text;
  container.className = variant === undefined ? "banner" : `banner ${variant}`;
}

export function verdictBannerText(v: Verdict): string {
  return v === "Verified" ? "VERIFIED" : v === "Broken" ? "BROKEN" : "SLOWDOWN";
}

export function verdictVariant(v: Verdict): BannerVariant {
  return v === "Verified" ? "verified" : v === "Broken" ? "broken" : "slowdown";
}

/** Phase name -> step kind (mirrors pipeline.rs phase emission). */
export function phaseToKind(phase: string): StepKind | null {
  switch (phase) {
    case "checks":
      return "Check";
    case "build":
      return "Build";
    case "test":
      return "Test";
    case "smoke":
      return "UiSmoke";
    case "telemetry":
      return "Telemetry";
    default:
      return null;
  }
}

/** Step id -> step kind (mirrors the pipeline's added-step derivation). */
export function stepKindOf(id: StepId): StepKind {
  switch (id) {
    case "Build":
      return "Build";
    case "UnitTests":
      return "Test";
    case "UiSmoke":
      return "UiSmoke";
    case "Benchmark":
      return "Telemetry";
    default:
      return "Check"; // Typecheck / Lint / Format
  }
}

const METRIC_NAMES: Record<string, string> = {
  startup_ms: "startup",
  build_ms: "build",
  tests_ms: "tests",
  peak_ram_mb: "RAM",
  peak_cpu_pct: "CPU",
  vram_mb: "VRAM",
};

function metricName(metric: string): string {
  return METRIC_NAMES[metric] ?? metric;
}

function fmtNum(v: number): string {
  return Number.isInteger(v) ? String(v) : v.toFixed(1);
}

/** One card per regression delta (plan: "RAM +12%", "startup -180ms"). */
export function renderCards(container: HTMLElement, deltas: Delta[]): void {
  container.replaceChildren();
  for (const d of deltas) {
    const card = document.createElement("div");
    card.className = "card";
    const head = document.createElement("div");
    head.className = "delta-head";
    if (d.metric.endsWith("_ms")) {
      const diff = Math.round(d.after - d.before);
      const sign = diff >= 0 ? "+" : "-";
      head.textContent = `${metricName(d.metric)} ${sign}${Math.abs(diff)} ms`;
    } else {
      const sign = d.pct >= 0 ? "+" : "";
      head.textContent = `${metricName(d.metric)} ${sign}${d.pct.toFixed(1)}%`;
    }
    const sub = document.createElement("div");
    sub.className = "delta-sub";
    sub.textContent = `${fmtNum(d.before)} → ${fmtNum(d.after)}`;
    card.append(head, sub);
    container.appendChild(card);
  }
}

/** Editable step rows: label + command input + HARD/SOFT badge. */
export function renderStepRows(container: HTMLElement, rows: RowSpec[]): void {
  container.replaceChildren();
  for (const row of rows) {
    const rowEl = document.createElement("div");
    rowEl.className = "step-row";

    const label = document.createElement("span");
    label.className = "step-label";
    label.textContent = row.label;

    const input = document.createElement("input");
    input.type = "text";
    input.className = "step-cmd";
    input.dataset.step = row.id;
    input.value = row.command;
    input.placeholder = "command (space-separated args)";
    input.spellcheck = false;

    const badge = document.createElement("span");
    badge.className = row.gate === "Hard" ? "gate-badge hard" : "gate-badge soft";
    badge.textContent = row.gate === "Hard" ? "HARD" : "SOFT";

    rowEl.append(label, input, badge);
    container.appendChild(rowEl);
  }
}

/** Detected info line: kind + project name. */
export function renderDetected(container: HTMLElement, plan: Plan): void {
  const parts = plan.project_path.split(/[\\/]+/).filter((p) => p.length > 0);
  const name = parts.length > 0 ? parts[parts.length - 1] : plan.project_path;
  container.textContent = `${plan.kind} · ${name}`;
}

/** Error lines per step that produced errors + warning lines. */
export function renderLogs(pre: HTMLElement, steps: StepResult[], warnings: string[]): void {
  const lines: string[] = [];
  for (const s of steps) {
    if (s.errors.length > 0) {
      lines.push(`${chipLabel(s.id)} (${s.status})`);
      for (const e of s.errors) {
        lines.push(`  ${e}`);
      }
    }
  }
  for (const w of warnings) {
    lines.push(`warning: ${w}`);
  }
  pre.textContent = lines.join("\n");
}

export function renderScreenshot(container: HTMLElement, dataUri: string): void {
  container.replaceChildren();
  const img = document.createElement("img");
  img.className = "shot-img";
  img.src = dataUri;
  img.alt = "run screenshot";
  container.appendChild(img);
}

/** Baseline indicator text (plan: "previous run" / "run <id> (pinned)"). */
export function baselineText(rec: RunRecord | null, pinnedRunId: string | null): string {
  if (pinnedRunId !== null) {
    return `Baseline: run ${pinnedRunId} (pinned)`;
  }
  if (rec === null || rec.baseline_used === null) {
    return "No baseline (first run)";
  }
  if (rec.baseline_used === "pinned") {
    // Pinned in an earlier session: the id is not recoverable from the
    // record (Task 12 ruling: no baseline-info command).
    return "Baseline: pinned run";
  }
  return "Baseline: previous run";
}

let toastTimer: number | undefined;

export function showToast(text: string): void {
  const el = document.getElementById("toast");
  if (el === null) {
    return;
  }
  el.textContent = text;
  el.classList.remove("hidden");
  if (toastTimer !== undefined) {
    window.clearTimeout(toastTimer);
  }
  toastTimer = window.setTimeout(() => {
    el.classList.add("hidden");
    toastTimer = undefined;
  }, 4000);
}
