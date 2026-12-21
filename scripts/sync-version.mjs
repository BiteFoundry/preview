#!/usr/bin/env node
// Sync the workspace version from Cargo.toml to all npm/*/package.json manifests
// (including optionalDependencies of the root package) and server.json. Check that
// THIRD_PARTY_NOTICES.md is nonempty and listed in every npm package's files.
//
// Usage:
//   node scripts/sync-version.mjs           # update files in place
//   node scripts/sync-version.mjs --check   # exit 1 if anything is out of date

import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const CHECK = process.argv.includes('--check');

function readText(name) {
  return fs.readFileSync(path.join(ROOT, name), 'utf8').replace(/\r\n/g, '\n');
}

function readCargoVersion() {
  const text = readText('Cargo.toml');
  const section = text.match(/^\[workspace\.package\]([\s\S]*?)(?=^\[|$(?![\s\S]))/m);
  if (!section) {
    throw new Error('could not find [workspace.package] in Cargo.toml');
  }
  const version = section[1].match(/^\s*version\s*=\s*"([^"]+)"\s*$/m);
  if (!version) {
    throw new Error('could not find version in [workspace.package]');
  }
  return version[1];
}

function checkNotices(manifests) {
  const notices = 'THIRD_PARTY_NOTICES.md';
  if (!readText(notices).trim()) {
    throw new Error(`${notices} is empty`);
  }
  for (const { file, data } of manifests) {
    if (path.basename(file) !== 'package.json') continue;
    if (!Array.isArray(data.files) || !data.files.includes(notices)) {
      throw new Error(`${path.relative(ROOT, file)} must list ${notices} in files`);
    }
  }
}

function collectManifests() {
  const npmDir = path.join(ROOT, 'npm');
  const files = fs
    .readdirSync(npmDir, { withFileTypes: true })
    .filter((entry) => entry.isDirectory())
    .map((entry) => path.join(npmDir, entry.name, 'package.json'))
    .filter((file) => fs.existsSync(file))
    .sort();
  const serverJson = path.join(ROOT, 'server.json');
  if (fs.existsSync(serverJson)) files.push(serverJson);
  return files;
}

function main() {
  const version = readCargoVersion();
  if (!/^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$/.test(version)) {
    throw new Error(`Cargo.toml version "${version}" is not a valid semver version`);
  }
  const files = collectManifests();
  if (files.length === 0) {
    throw new Error('no npm/*/package.json manifests found');
  }
  const manifests = files.map((file) => ({ file, data: JSON.parse(fs.readFileSync(file, 'utf8')) }));
  checkNotices(manifests);
  const names = new Set(manifests.map(({ data }) => data.name));

  let changed = 0;
  for (const { file, data } of manifests) {
    const relative = path.relative(ROOT, file);
    for (const dep of Object.keys(data.optionalDependencies ?? {})) {
      if (!names.has(dep)) {
        throw new Error(`${relative} lists optionalDependency "${dep}" but no npm/*/package.json has that name`);
      }
      data.optionalDependencies[dep] = version;
    }
    for (const pkg of data.packages ?? []) {
      if (pkg.registryType === 'npm') pkg.version = version;
    }
    const previous = data.version;
    data.version = version;

    const next = `${JSON.stringify(data, null, 2)}\n`;
    if (fs.readFileSync(file, 'utf8').replace(/\r\n/g, '\n') === next) continue;
    changed += 1;
    if (CHECK) {
      console.error(`[sync-version] out of date: ${relative}`);
    } else {
      fs.writeFileSync(file, next);
      console.log(`[sync-version] ${relative}: ${previous ?? '(none)'} -> ${version}`);
    }
  }

  if (CHECK && changed > 0) {
    console.error(`[sync-version] ${changed} file(s) need updating; run node scripts/sync-version.mjs`);
    process.exitCode = 1;
  } else {
    console.log(`[sync-version] all ${files.length} manifests are at ${version}. All npm packages list THIRD_PARTY_NOTICES.md`);
  }
}

try {
  main();
} catch (error) {
  console.error(`[sync-version] ${error.message}`);
  process.exit(1);
}
