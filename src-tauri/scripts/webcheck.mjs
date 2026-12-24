// webcheck.mjs — Playwright web smoke checker (TruthBench Task 10).
//
// Usage:  node webcheck.mjs <entry.html> <out.png> <result.json>
//
// Loads <entry.html> in headless Chromium, records console errors and
// failed requests, checks whether the page rendered blank, screenshots it,
// and writes a JSON result to <result.json> (also echoed to stdout).
//
// Exit codes: 0 = check ran; 2 = playwright not installed.

import { writeFileSync } from "node:fs";
import { pathToFileURL } from "node:url";

const [entry, outPng, jsonOut] = process.argv.slice(2);

if (!entry || !outPng || !jsonOut) {
  process.stderr.write("usage: node webcheck.mjs <entry> <out_png> <json_out>\n");
  process.exit(2);
}

// Emit the result JSON to stdout AND persist it to jsonOut (belt-and-braces:
// web_smoke reads jsonOut, which is more reliable than scraping stdout).
function emit(obj) {
  const line = JSON.stringify(obj);
  process.stdout.write(line + "\n");
  try {
    writeFileSync(jsonOut, line);
  } catch {
    // jsonOut is best-effort; stdout still carries the result.
  }
}

// Dynamic import: fail fast (exit 2) when playwright is absent.
let chromium;
try {
  ({ chromium } = await import("playwright"));
} catch {
  emit({ error: "playwright not found" });
  process.exit(2);
}

let browser;
try {
  browser = await chromium.launch({ headless: true });
  const page = await browser.newPage();

  const consoleErrors = [];
  const failedRequests = [];
  page.on("console", (msg) => {
    if (msg.type() === "error") consoleErrors.push(msg.text());
  });
  page.on("requestfailed", (req) => {
    failedRequests.push(req.url());
  });

  // file:// URL so absolute paths with spaces/Unicode survive (pathToFileURL).
  await page.goto(pathToFileURL(entry).href);

  // Blank check exactly as the plan pins it.
  const blank = await page.evaluate(
    () => document.body.innerText.trim().length === 0
  );

  await page.screenshot({ path: outPng });

  emit({
    consoleErrors,
    failedRequests,
    blank,
    screenshot: outPng,
  });

  await browser.close();
  process.exit(0);
} catch (err) {
  // Any runtime failure (launch, goto, evaluate, screenshot) => error JSON.
  emit({ error: String((err && err.message) || err) });
  process.exit(1);
}
