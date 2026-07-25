#!/usr/bin/env node

import { execFileSync } from "node:child_process";
import {
  existsSync,
  lstatSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  rmSync,
  writeFileSync,
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, extname, join, relative, resolve } from "node:path";

const root = resolve(import.meta.dirname, "..");
const args = process.argv.slice(2);
const bundleArg = args.indexOf("--bundle");
const bundlePath = bundleArg >= 0 ? resolve(args[bundleArg + 1] ?? "") : null;
const frontendDistPath = resolve(root, "dist");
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
const bundleProvenanceSegments = [
  "/Contents/Resources/native/hermes/python/",
  "/Contents/Resources/native/hermes/site-packages/",
  "/Contents/Resources/native/hermes/hermes-agent/optional-skills/",
  "/Contents/Resources/native/hermes/hermes-agent/skills/index-cache/",
  "/Contents/Resources/native/hermes/hermes-agent/skills/research/research-paper-writing/templates/",
];
const calendarJune = /\bJune(?:\s+\d{1,2},)?\s+\d{4}\b/g;

function isBundleProvenanceFile(file) {
  const normalized = file.replaceAll("\\", "/");
  return bundleProvenanceSegments.some((segment) => normalized.includes(segment));
}

function stripBundleLegacyIdentifiers(line) {
  let residual = line;
  for (const allowed of bundleLegacyAllowlist) {
    let previous;
    do {
      previous = residual;
      residual = residual.replace(allowed, "");
    } while (residual !== previous);
  }
  return residual;
}

function hasUnallowlistedVisibleJune(line) {
  return visibleJune.test(stripBundleLegacyIdentifiers(line).replace(calendarJune, ""));
}

function bundleFailures(path) {
  const failures = [];
  let caseInsensitiveMatches = 0;
  let excludedProvenanceFiles = 0;
  for (const file of walk(path)) {
    if (isBundleProvenanceFile(file)) {
      excludedProvenanceFiles += 1;
      continue;
    }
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
      if (hasUnallowlistedVisibleJune(line)) {
        failures.push(`${relative(root, file)}:${index + 1}: ${line.trim()}`);
      }
    }
  }
  return { failures, caseInsensitiveMatches, excludedProvenanceFiles };
}

function assertBreakWire() {
  const fixture = '<h1 aria-label="Help improve June">Help improve June</h1>';
  if (!visibleJune.test(fixture)) {
    throw new Error("branding break-wire did not detect the injected user-visible June string");
  }
  const mixedBundleFixture = `os-june ${fixture} co.opensoftware.june`;
  if (!hasUnallowlistedVisibleJune(mixedBundleFixture)) {
    throw new Error(
      "branding break-wire allowed visible June copy because its minified line also contained legacy identifiers",
    );
  }
  const fixtureBundle = mkdtempSync(`${tmpdir()}/company-os-branding-break-wire-`);
  try {
    const companyOsOwnedResource = join(
      fixtureBundle,
      "Contents",
      "Resources",
      "company-os-owned.html",
    );
    mkdirSync(dirname(companyOsOwnedResource), { recursive: true });
    writeFileSync(companyOsOwnedResource, fixture);
    if (bundleFailures(fixtureBundle).failures.length !== 1) {
      throw new Error("branding bundle break-wire did not reject Company OS-owned visible copy");
    }
  } finally {
    rmSync(fixtureBundle, { recursive: true, force: true });
  }
  console.log("branding break-wire: PASS (injected user-visible June copy was rejected)");
  console.log(
    "branding mixed-line break-wire: PASS (legacy identifiers cannot mask visible June copy)",
  );
  console.log("branding bundle break-wire: PASS (Company OS-owned resource was rejected)");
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
  if (!existsSync(frontendDistPath)) {
    console.error(`branding frontend scan: FAIL (frontend dist not found: ${frontendDistPath})`);
    process.exitCode = 1;
  } else {
    const frontend = bundleFailures(frontendDistPath);
    console.log(
      `branding frontend scan: ${frontend.caseInsensitiveMatches} case-insensitive internal/provenance matches inspected`,
    );
    if (frontend.failures.length) {
      console.error("branding frontend scan: FAIL");
      console.error(frontend.failures.join("\n"));
      process.exitCode = 1;
    } else {
      console.log("branding frontend scan: PASS (zero unallowlisted user-visible June strings)");
    }
  }

  if (!existsSync(bundlePath)) {
    console.error(`branding bundle scan: FAIL (bundle not found: ${bundlePath})`);
    process.exitCode = 1;
  } else {
    const bundle = bundleFailures(bundlePath);
    console.log(
      `branding bundle provenance: ${bundle.excludedProvenanceFiles} files excluded by ${bundleProvenanceSegments.length} code-owned dependency path rules`,
    );
    console.log(`branding bundle provenance rules: ${bundleProvenanceSegments.join(", ")}`);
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
