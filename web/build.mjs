// Build the ES module, TypeScript declarations and sibling Wasm file in web/pkg.
import { execFileSync } from "node:child_process";
import { copyFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";

const cwd = import.meta.dirname;
const target = "wasm32-unknown-unknown";
// Compile the CPU coverage and compositing loops with WebAssembly SIMD.
process.env.RUSTFLAGS = [process.env.RUSTFLAGS, "-Ctarget-feature=+simd128"].filter(Boolean).join(" ");
const { target_directory: directory, packages } = JSON.parse(
  execFileSync("cargo", ["metadata", "--format-version=1", "--no-deps"], { cwd }),
);
// The workspace also holds the format crates; the module is built from its root package.
const crate = packages.find((p) => p.name === "libfeuillet");

function run(cmd, ...args) {
  execFileSync(cmd, args, { cwd, stdio: "inherit" });
}

// Extra arguments, such as `--features epub,markdown`, go to Cargo.
run("cargo", "build", "--locked", "--release", "--lib", "--target", target, ...process.argv.slice(2));
run("wasm-bindgen", "--target", "web", "--out-dir", "pkg", "--out-name", crate.name,
  join(directory, target, "release", "feuillet.wasm"));

const pkg = {
  name: crate.name,
  version: crate.version,
  license: crate.license,
  type: "module",
  main: "./libfeuillet.js",
  types: "./libfeuillet.d.ts",
};
writeFileSync(join(cwd, "pkg/package.json"), JSON.stringify(pkg, null, 2) + "\n");
for (const file of ["LICENSE-MIT", "LICENSE-APACHE"]) {
  copyFileSync(join(cwd, "..", file), join(cwd, "pkg", file));
}
