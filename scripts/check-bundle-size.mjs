// Fails the build when an installer outgrows its budget.
// The budgets are the v0.3.9 installers: NoBorder may get better, not heavier.
import { existsSync, readdirSync, statSync } from "node:fs";
import { join } from "node:path";

const BUDGETS = [
  { bundle: "nsis", extension: ".exe", maxBytes: 4_168_038 },
  { bundle: "dmg", extension: ".dmg", maxBytes: 15_927_282 },
];

// `tauri build` writes to target/release, or target/<triple>/release with --target.
const releaseDirs = [
  join("target", "release"),
  ...readdirSync("target").map((triple) => join("target", triple, "release")),
];

const mb = (bytes) => `${(bytes / 1024 / 1024).toFixed(2)} MB`;
let checked = 0;
let failed = false;

for (const { bundle, extension, maxBytes } of BUDGETS) {
  for (const releaseDir of releaseDirs) {
    const dir = join(releaseDir, "bundle", bundle);
    if (!existsSync(dir)) continue;
    for (const name of readdirSync(dir).filter((n) => n.endsWith(extension))) {
      const { size } = statSync(join(dir, name));
      const over = size > maxBytes;
      console.log(`${over ? "TOO BIG" : "ok     "} ${name}: ${mb(size)} (budget ${mb(maxBytes)})`);
      checked += 1;
      failed ||= over;
    }
  }
}

if (checked === 0) {
  console.error("No installer found under target/**/release/bundle.");
  process.exit(1);
}
process.exit(failed ? 1 : 0);
