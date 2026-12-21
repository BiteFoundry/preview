#!/usr/bin/env node
// Copy a Cargo release binary into the matching npm platform package.
//
// Usage:
//   node scripts/build-npm.mjs                     # host target
//   node scripts/build-npm.mjs --target <triple>   # one or more targets
//   node scripts/build-npm.mjs --all               # every supported target

import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { DEFAULT_MAX_GLIBC, verifyGlibcBinary } from './verify-glibc.mjs';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

/** Supported Rust targets mapped to npm platform packages. */
export const TARGETS = {
  'x86_64-pc-windows-msvc': {
    package: 'preview-win32-x64',
    source: 'preview.exe',
    binary: 'preview.exe',
  },
  'aarch64-pc-windows-msvc': {
    package: 'preview-win32-arm64',
    source: 'preview.exe',
    binary: 'preview.exe',
  },
  'x86_64-apple-darwin': {
    package: 'preview-darwin-x64',
    source: 'preview',
    binary: 'preview',
  },
  'aarch64-apple-darwin': {
    package: 'preview-darwin-arm64',
    source: 'preview',
    binary: 'preview',
  },
  'x86_64-unknown-linux-gnu': {
    package: 'preview-linux-x64',
    source: 'preview',
    binary: 'preview',
  },
  'aarch64-unknown-linux-gnu': {
    package: 'preview-linux-arm64',
    source: 'preview',
    binary: 'preview',
  },
};

export function normalizeTriple(triple) {
  return triple.trim().replace(/\.\d+\.\d+(?:\.\d+)?$/, '');
}

function parseArgs(argv) {
  const options = {
    targets: [],
    all: false,
    help: false,
    verifyGlibc: false,
    maxGlibc: DEFAULT_MAX_GLIBC,
  };

  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === '--all') {
      options.all = true;
    } else if (arg === '--help' || arg === '-h') {
      options.help = true;
    } else if (arg === '--verify-glibc') {
      options.verifyGlibc = true;
    } else if (arg === '--max-glibc') {
      const value = argv[i + 1];
      if (!value) throw new Error(`${arg} requires a version value`);
      options.maxGlibc = value;
      options.verifyGlibc = true;
      i += 1;
    } else if (arg.startsWith('--max-glibc=')) {
      options.maxGlibc = arg.slice('--max-glibc='.length);
      options.verifyGlibc = true;
    } else if (arg === '--target' || arg === '-t') {
      const value = argv[i + 1];
      if (!value) throw new Error(`${arg} requires a value`);
      options.targets.push(...value.split(',').map(normalizeTriple).filter(Boolean));
      i += 1;
    } else if (arg.startsWith('--target=')) {
      options.targets.push(
        ...arg
          .slice('--target='.length)
          .split(',')
          .map(normalizeTriple)
          .filter(Boolean),
      );
    } else {
      throw new Error(`unknown argument: ${arg}`);
    }
  }

  return options;
}

function hostTriple() {
  try {
    const out = execFileSync('rustc', ['-vV'], { encoding: 'utf8' });
    const match = out.match(/^host:\s*(\S+)$/m);
    if (match) return match[1];
  } catch {
    // rustc is not installed; fall back to the Node platform/arch mapping.
  }

  const fallback = {
    'win32-x64': 'x86_64-pc-windows-msvc',
    'win32-arm64': 'aarch64-pc-windows-msvc',
    'darwin-x64': 'x86_64-apple-darwin',
    'darwin-arm64': 'aarch64-apple-darwin',
    'linux-x64': 'x86_64-unknown-linux-gnu',
    'linux-arm64': 'aarch64-unknown-linux-gnu',
  }[`${process.platform}-${process.arch}`];

  if (!fallback) {
    throw new Error(
      `cannot infer host target for ${process.platform}-${process.arch}; pass --target <triple>`,
    );
  }
  return fallback;
}

function candidatePaths(triple, binary) {
  const cargoTargetDir = process.env.CARGO_TARGET_DIR
    ? path.resolve(process.env.CARGO_TARGET_DIR)
    : path.join(ROOT, 'target');

  const candidates = [path.join(cargoTargetDir, triple, 'release', binary)];
  if (triple === hostTriple()) {
    candidates.push(path.join(cargoTargetDir, 'release', binary));
  }
  return candidates;
}

function findBinary(triple, source) {
  for (const candidate of candidatePaths(triple, source)) {
    if (fs.existsSync(candidate)) return candidate;
  }
  return null;
}

function copyBinary(source, packageDir, binary) {
  const binDir = path.join(packageDir, 'bin');
  const destination = path.join(binDir, binary);
  fs.mkdirSync(binDir, { recursive: true });
  fs.copyFileSync(source, destination);
  if (!binary.endsWith('.exe')) fs.chmodSync(destination, 0o755);
  return destination;
}

function build(triple, options = {}) {
  const normalized = normalizeTriple(triple);
  const mapping = TARGETS[normalized];
  if (!mapping) {
    throw new Error(
      `unsupported target "${triple}". Supported: ${Object.keys(TARGETS).join(', ')}`,
    );
  }

  const source = findBinary(normalized, mapping.source);
  if (!source) {
    return {
      triple: normalized,
      ok: false,
      reason: `binary not found: ${candidatePaths(normalized, mapping.source).join(' or ')}`,
    };
  }

  if (options.verifyGlibc && normalized.endsWith('-unknown-linux-gnu')) {
    const report = verifyGlibcBinary(source, options.maxGlibc || DEFAULT_MAX_GLIBC);
    if (!report.ok) {
      return {
        triple: normalized,
        ok: false,
        reason:
          `GLIBC version check failed (max allowed: GLIBC_${report.maxAllowed}; ` +
          `found: ${report.offending.map((v) => `GLIBC_${v}`).join(', ')})`,
      };
    }
  }

  const packageDir = path.join(ROOT, 'npm', mapping.package);
  const packageJson = path.join(packageDir, 'package.json');
  if (!fs.existsSync(packageJson)) {
    return { triple: normalized, ok: false, reason: `missing package manifest: ${packageJson}` };
  }

  for (const file of ['LICENSE', 'THIRD_PARTY_NOTICES.md']) {
    fs.copyFileSync(path.join(ROOT, file), path.join(packageDir, file));
  }
  const destination = copyBinary(source, packageDir, mapping.binary);
  return {
    triple: normalized,
    ok: true,
    package: mapping.package,
    source,
    destination,
    bytes: fs.statSync(destination).size,
  };
}

function main() {
  const options = parseArgs(process.argv.slice(2));

  if (options.help) {
    console.log(`Usage: node scripts/build-npm.mjs [--target <triple>]... [--all] [--verify-glibc] [--max-glibc 2.28]

Supported targets:
${Object.keys(TARGETS).map((t) => `  ${t} -> ${TARGETS[t].package}`).join('\n')}`);
    return;
  }

  const targets = options.all
    ? Object.keys(TARGETS)
    : options.targets.length > 0
      ? options.targets
      : [hostTriple()];

  const results = targets.map((triple) => {
    try {
      return build(triple, options);
    } catch (error) {
      return { triple, ok: false, reason: error.message };
    }
  });

  let failed = false;
  for (const result of results) {
    if (result.ok) {
      console.log(
        `[build-npm] ${result.triple} -> npm/${result.package}/bin (${result.bytes} bytes)`,
      );
    } else {
      console.error(`[build-npm] ${result.triple}: ${result.reason}`);
      if (!options.all) failed = true;
    }
  }

  if (failed) process.exitCode = 1;
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  try {
    main();
  } catch (error) {
    console.error(`[build-npm] ${error.message}`);
    process.exit(1);
  }
}
