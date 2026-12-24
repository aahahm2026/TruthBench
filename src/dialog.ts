// Task 13 — native file selection via @tauri-apps/plugin-dialog.
// The dialog is the guaranteed path (adjustment #2): drag & drop cannot
// reliably expose paths in WebView2, so the buttons always work.

import { open } from "@tauri-apps/plugin-dialog";

/** Select a project folder. Returns null when the user cancels. */
export async function pickFolder(): Promise<string | null> {
  return await open({ directory: true });
}

/** Select an executable. Returns null when the user cancels. */
export async function pickExe(): Promise<string | null> {
  return await open({
    filters: [{ name: "Executables", extensions: ["exe"] }],
    multiple: false,
  });
}
