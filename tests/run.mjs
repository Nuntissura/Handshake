// Runs the checks in tests/<crate_name>/. See README.md.
import { spawnSync } from "node:child_process";
import { existsSync, readdirSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = dirname(fileURLToPath(import.meta.url));
const wanted = process.argv.slice(2);
const present = readdirSync(root, { withFileTypes: true })
  .filter((entry) => entry.isDirectory() && existsSync(join(root, entry.name, "Cargo.toml")))
  .map((entry) => entry.name)
  .sort();

const unknown = wanted.filter((name) => !present.includes(name));
if (unknown.length > 0) {
  console.error(`No checks for: ${unknown.join(", ")}`);
  process.exit(1);
}
if (present.length === 0) {
  console.log("There are no checks yet.");
  process.exit(0);
}

// What is already set wins. The build folder is the one of the worktrees, found from this file.
const artifacts =
  process.env.HANDSHAKE_ARTIFACTS_ROOT ?? join(dirname(dirname(root)), "Handshake_Artifacts");
const env = {
  RUSTUP_TOOLCHAIN: "1.97.1-x86_64-pc-windows-msvc",
  CARGO_INCREMENTAL: "0",
  CARGO_PROFILE_DEV_DEBUG: "0",
  CARGO_TARGET_DIR: join(artifacts, "handshake-cargo-target", "checks"),
  ...process.env,
};

const failed = [];
for (const name of wanted.length > 0 ? wanted : present) {
  console.log(`Checks of ${name}`);
  const run = spawnSync("cargo", ["test", "--locked", "--no-fail-fast", "--manifest-path", join(root, name, "Cargo.toml")], {
    cwd: dirname(root),
    env,
    stdio: "inherit",
    windowsHide: true,
  });
  if (run.status !== 0) failed.push(name);
}
if (failed.length > 0) {
  console.error(`Failed: ${failed.join(", ")}`);
  process.exit(1);
}
console.log("All checks passed.");
