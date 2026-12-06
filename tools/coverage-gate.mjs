#!/usr/bin/env node
// Reads a cargo-llvm-cov JSON export, prints a per-directory line coverage
// table to the log (thinnest directory first, raw counts summed - never
// averaged per-file percentages), and exits non-zero when total line coverage
// is below a floor.
//
// The step summary is scripts/coverage-summary.mjs's: one producer (the
// coverage report), two renderers.
//
// Usage: node tools/coverage-gate.mjs <coverage.json> [floor]
//   floor defaults to 0, which never fails (report mode).

import { readFileSync } from "node:fs";
import { dirname, relative, sep } from "node:path";
import { fileURLToPath } from "node:url";

const repoRoot = dirname(dirname(fileURLToPath(import.meta.url)));

function loadReport(jsonPath) {
  const raw = readFileSync(jsonPath, "utf8");
  const parsed = JSON.parse(raw);
  const report = parsed?.data?.[0];
  if (!report) {
    throw new Error(`no data[0] found in ${jsonPath}`);
  }
  return report;
}

function toRelativeDir(filename) {
  const rel = relative(repoRoot, filename);
  const dir = dirname(rel);
  if (dir === "." || dir === "") {
    return ".";
  }
  return dir.split(sep).join("/");
}

function groupByDirectory(files) {
  const byDir = new Map();
  for (const file of files) {
    const lines = file?.summary?.lines;
    if (!lines) continue;
    const dir = toRelativeDir(file.filename);
    const entry = byDir.get(dir) ?? { covered: 0, count: 0 };
    entry.covered += lines.covered;
    entry.count += lines.count;
    byDir.set(dir, entry);
  }
  return byDir;
}

function pct(covered, count) {
  if (count === 0) return 0;
  return (covered / count) * 100;
}

function formatRow(label, covered, count) {
  const percent = pct(covered, count);
  return `| ${label} | ${covered} | ${count} | ${percent.toFixed(2)}% |`;
}

function buildTable(byDir, total) {
  const rows = [...byDir.entries()]
    .map(([dir, { covered, count }]) => ({ dir, covered, count, percent: pct(covered, count) }))
    .sort((a, b) => a.percent - b.percent);

  const lines = [];
  lines.push("| Directory | Covered | Total | % |");
  lines.push("| --- | --- | --- | --- |");
  for (const row of rows) {
    lines.push(formatRow(row.dir, row.covered, row.count));
  }
  lines.push(formatRow("**Total**", total.covered, total.count));
  return lines.join("\n");
}

function main() {
  const jsonPath = process.argv[2];
  const floorArg = process.argv[3];

  if (!jsonPath) {
    console.error("usage: node tools/coverage-gate.mjs <coverage.json> [floor]");
    process.exit(1);
  }

  const floor = floorArg === undefined ? 0 : Number(floorArg);
  if (Number.isNaN(floor)) {
    console.error(`invalid floor argument: ${floorArg}`);
    process.exit(1);
  }

  const report = loadReport(jsonPath);
  const byDir = groupByDirectory(report.files ?? []);
  const total = {
    covered: report.totals?.lines?.covered ?? 0,
    count: report.totals?.lines?.count ?? 0,
  };
  const totalPercent = pct(total.covered, total.count);

  console.log(buildTable(byDir, total));

  if (totalPercent < floor) {
    console.error(
      `coverage gate failed: total line coverage ${totalPercent.toFixed(2)}% is below floor ${floor}%`,
    );
    process.exit(1);
  }

  process.exit(0);
}

main();
