#!/usr/bin/env node

import { execFileSync } from "node:child_process";
import { existsSync, lstatSync, readFileSync, readdirSync } from "node:fs";
import { extname, join, relative, resolve } from "node:path";

const root = resolve(import.meta.dirname, "..");
const args = process.argv.slice(2);
const bundleArg = args.indexOf("--bundle");
const bundlePath = bundleArg >= 0 ? resolve(args[bundleArg + 1] ?? "") : null;
const breakWire = args.includes("--break-wire");

const scannedExtensions = new Set([
  ".css",
  ".html",
  ".json",
  ".mjs",
  ".plist",
  ".py",
  ".rs",
  ".sh",
  ".svg",
  ".swift",
  ".toml",
  ".ts",
  ".tsx",
]);
const sourceRoots = ["src", "src-tauri", "scripts", "june-api/crates"];
const ignoredSegments = ["/node_modules/", "/target/", "/dist/", "/vendor/", "/.git/"];
const legacyAnnotation = "BRANDING_LEGACY_COMPAT";
const testFixtureAnnotation = "BRANDING_TEST_FIXTURE";
const brandingGatePath = "scripts/check-company-os-branding.mjs";
const visibleJune = /(^|[^A-Za-z0-9_-])June(?=$|[^A-Za-z0-9_-])/;
const anyJune = /june/i;

function trackedFiles() {
  return execFileSync("git", ["ls-files"], { cwd: root, encoding: "utf8" })
    .split("\n")
    .filter(Boolean)
    .filter(
      (path) =>
        sourceRoots.some((sourceRoot) => path.startsWith(`${sourceRoot}/`)) ||
        (!path.includes("/") && extname(path) === ".html"),
    )
    .filter((path) => scannedExtensions.has(extname(path)))
    .filter((path) => !ignoredSegments.some((segment) => `/${path}/`.includes(segment)));
}

function sourceFailures() {
  const failures = [];
  let caseInsensitiveMatches = 0;
  for (const path of trackedFiles()) {
    const lines = readFileSync(join(root, path), "utf8").split(/\r?\n/);
    lines.forEach((line, index) => {
      if (anyJune.test(line)) caseInsensitiveMatches += 1;
      const explicitlyLegacy = lines
        .slice(Math.max(0, index - 3), index + 1)
        .some((candidate) => candidate.includes(legacyAnnotation));
      const explicitlyTestFixture = lines
        .slice(Math.max(0, index - 3), index + 1)
        .some((candidate) => candidate.includes(testFixtureAnnotation));
      // This file contains the intentionally forbidden break-wire fixture and
      // diagnostic copy. It proves the matcher rejects that copy below; it is
      // not a product source or packaged resource.
      if (
        path !== brandingGatePath &&
        visibleJune.test(line) &&
        !explicitlyLegacy &&
        !explicitlyTestFixture
      ) {
        failures.push(`${path}:${index + 1}: ${line.trim()}`);
      }
    });
  }
  return { failures, caseInsensitiveMatches };
}

function walk(path) {
  if (!existsSync(path)) return [];
  const stat = lstatSync(path);
  if (!stat.isDirectory()) return [path];
  return readdirSync(path).flatMap((entry) => walk(join(path, entry)));
}

const bundleLegacyAllowlist = [
  /co\.opensoftware\.june/i,
  /os-june/i,
  /osjune/i,
  /june[_:.-]/i,
  /[_:.-]june/i,
  /JUNE_[A-Z0-9_]+/,
  /\bJune (System Audio|Dictation Helper)\b/,
  /\[\/?June project context\]/,
];

function bundleFailures(path) {
  const failures = [];
  let caseInsensitiveMatches = 0;
  for (const file of walk(path)) {
    let text;
    try {
      const bytes = readFileSync(file);
      text = bytes.includes(0)
        ? execFileSync("strings", ["-a", file], { encoding: "utf8", maxBuffer: 64 * 1024 * 1024 })
        : bytes.toString("utf8");
    } catch {
      continue;
    }
    for (const [index, line] of text.split(/\r?\n/).entries()) {
      if (!anyJune.test(line)) continue;
      caseInsensitiveMatches += 1;
      if (
        visibleJune.test(line) &&
        !bundleLegacyAllowlist.some((allowed) => allowed.test(line))
      ) {
        failures.push(`${relative(root, file)}:${index + 1}: ${line.trim()}`);
      }
    }
  }
  return { failures, caseInsensitiveMatches };
}

function assertBreakWire() {
  const fixture = '<h1 aria-label="Help improve June">Help improve June</h1>';
  if (!visibleJune.test(fixture)) {
    throw new Error("branding break-wire did not detect the injected user-visible June string");
  }
  console.log("branding break-wire: PASS (injected user-visible June copy was rejected)");
}

if (breakWire) assertBreakWire();

const source = sourceFailures();
console.log(
  `branding source scan: ${source.caseInsensitiveMatches} case-insensitive internal/provenance matches inspected`,
);
if (source.failures.length) {
  console.error("branding source scan: FAIL");
  console.error(source.failures.join("\n"));
  process.exitCode = 1;
} else {
  console.log("branding source scan: PASS (zero unallowlisted user-visible June strings)");
}

if (bundlePath) {
  if (!existsSync(bundlePath)) {
    console.error(`branding bundle scan: FAIL (bundle not found: ${bundlePath})`);
    process.exitCode = 1;
  } else {
    const bundle = bundleFailures(bundlePath);
    console.log(
      `branding bundle scan: ${bundle.caseInsensitiveMatches} case-insensitive internal/provenance matches inspected`,
    );
    if (bundle.failures.length) {
      console.error("branding bundle scan: FAIL");
      console.error(bundle.failures.join("\n"));
      process.exitCode = 1;
    } else {
      console.log("branding bundle scan: PASS (zero unallowlisted user-visible June strings)");
    }
  }
}
