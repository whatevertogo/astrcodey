#!/usr/bin/env node
// Post-install script: stage the platform-specific binary alongside bin/astrcode
// without overwriting the Node launcher itself.

const {
  existsSync,
  mkdirSync,
  copyFileSync,
  chmodSync,
  linkSync,
  unlinkSync,
} = require('fs');
const { join } = require('path');

const PLATFORM_MAP = {
  'linux-x64': '@whatevertogo/astrcode-linux-x64',
  'linux-arm64': '@whatevertogo/astrcode-linux-arm64',
  'darwin-x64': '@whatevertogo/astrcode-darwin-x64',
  'darwin-arm64': '@whatevertogo/astrcode-darwin-arm64',
  'win32-x64': '@whatevertogo/astrcode-win32-x64',
  'win32-arm64': '@whatevertogo/astrcode-win32-arm64',
};

const platform = process.platform;
const arch = process.arch;
const key = `${platform}-${arch}`;
const pkg = PLATFORM_MAP[key];

if (!pkg) {
  console.error(`Unsupported platform: ${key}`);
  process.exit(1);
}

const isWindows = platform === 'win32';
let binaryPath;
try {
  const pkgJsonPath = require.resolve(`${pkg}/package.json`);
  const pkgRoot = join(pkgJsonPath, '..');
  binaryPath = join(pkgRoot, isWindows ? 'astrcode.exe' : 'astrcode');
} catch {
  console.error(`Failed to find platform package ${pkg}. Try reinstalling.`);
  process.exit(1);
}

if (!existsSync(binaryPath)) {
  console.error(`Binary not found at ${binaryPath}`);
  process.exit(1);
}

const binDir = join(__dirname, 'bin');
if (!existsSync(binDir)) {
  mkdirSync(binDir, { recursive: true });
}

const dest = join(binDir, isWindows ? 'astrcode.exe' : 'astrcode-bin');
try {
  if (existsSync(dest)) {
    unlinkSync(dest);
  }
  linkSync(binaryPath, dest);
} catch {
  copyFileSync(binaryPath, dest);
}
if (!isWindows) {
  chmodSync(dest, 0o755);
}
