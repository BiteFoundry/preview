#!/usr/bin/env node
'use strict';

const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawn } = require('node:child_process');

const SUPPORTED = [
  'win32-x64',
  'win32-arm64',
  'darwin-x64',
  'darwin-arm64',
  'linux-x64',
  'linux-arm64',
];

function fail(message) {
  process.stderr.write(`preview: ${message}\n`);
  process.exit(1);
}

function formatLinuxGlibcHint() {
  return [
    'Prebuilt Linux binaries target GLIBC >= 2.28 (Ubuntu 20.04+ / Debian 10+ / RHEL 8+).',
    'If you are on an older glibc distribution or Alpine/musl, build from source with Cargo:',
    '  cargo install --git https://github.com/BiteFoundry/preview preview-cli --locked',
    'or clone the repository and run:',
    '  cargo build --release -p preview-cli',
  ].join('\n');
}

const platform = process.platform;
const arch = process.arch;
const platformKey = `${platform}-${arch}`;
const packageName = `@bitefoundry/preview-${platformKey}`;
const binaryName = platform === 'win32' ? 'preview.exe' : 'preview';

let packageDir = null;
try {
  packageDir = path.dirname(require.resolve(`${packageName}/package.json`));
} catch {
  packageDir = null;
}

const binaryPath = packageDir ? path.join(packageDir, 'bin', binaryName) : null;

if (!binaryPath || !fs.existsSync(binaryPath)) {
  const lines = [
    `no prebuilt binary found for ${platformKey}.`,
    '',
    `Expected the optional dependency "${packageName}" to provide:`,
    `  ${binaryPath || `node_modules/${packageName}/bin/${binaryName}`}`,
    '',
    `Supported platforms: ${SUPPORTED.join(', ')}`,
    '',
    'Try one of:',
    '  npm install -g @bitefoundry/preview --include=optional',
    '  npm install @bitefoundry/preview --include=optional',
    '  npx --yes @bitefoundry/preview',
    '',
    'Or build from source with Cargo:',
    '  cargo build --release -p preview-cli',
  ];
  fail(lines.join('\n'));
}

if (platform !== 'win32') {
  try {
    fs.accessSync(binaryPath, fs.constants.X_OK);
  } catch {
    try {
      fs.chmodSync(binaryPath, 0o755);
    } catch {
      // Read-only install; spawn will report EACCES if needed.
    }
  }
}

const child = spawn(binaryPath, process.argv.slice(2), {
  stdio: 'inherit',
  windowsHide: false,
});

child.on('error', (err) => {
  if (
    platform === 'linux' &&
    (err.code === 'ENOENT' || /GLIBC_/i.test(String(err.message || '')))
  ) {
    fail(
      `failed to launch ${binaryPath}: ${err.message}\n\n${formatLinuxGlibcHint()}`,
    );
  }
  fail(`failed to launch ${binaryPath}: ${err.message}`);
});

for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) {
  const handler = () => {
    if (!child.killed) {
      try {
        child.kill(signal);
      } catch {
        // Child already exited.
      }
    }
  };
  try {
    process.on(signal, handler);
  } catch {
    // Signal unsupported on this platform.
  }
}

child.on('exit', (code, signal) => {
  if (signal) {
    const number = os.constants.signals[signal] || 1;
    process.exit(128 + number);
  }
  if (platform === 'linux' && code === 127) {
    process.stderr.write(
      `preview: binary exited with code 127 (missing shared library, dynamic linker, or GLIBC symbol version).\n${formatLinuxGlibcHint()}\n`,
    );
  }
  process.exit(code === null ? 1 : code);
});
