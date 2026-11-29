'use strict';
// The release number lives in version.txt. This script copies it into package.json / package-lock.json
// and into termclaw-rs/Cargo.toml, which the Tauri build uses for the app version and the artifact names.
//
//   node scripts/version.js           sync package.json from version.txt (runs before every build)
//   node scripts/version.js 0.2.0     set a new version (version.txt + package.json + package-lock.json + Cargo.toml)
//   node scripts/version.js --check v0.2.0   exit 1 unless the tag matches version.txt (release workflow)
const fs = require('fs');
const path = require('path');

const root = path.join(__dirname, '..');
const versionFile = path.join(root, 'version.txt');
const SEMVER = /^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/;

function read() {
  const v = fs.readFileSync(versionFile, 'utf8').trim();
  if (!SEMVER.test(v)) throw new Error(`version.txt must look like 1.2.3 (found "${v}")`);
  return v;
}

// Rewrites only the "version" field so the file's formatting stays as it is.
function setJsonVersion(file, v, { lockRoot = false } = {}) {
  const p = path.join(root, file);
  if (!fs.existsSync(p)) return false;
  let text = fs.readFileSync(p, 'utf8');
  const before = text;
  text = text.replace(/("version"\s*:\s*")[^"]*(")/, `$1${v}$2`); // first occurrence = the package itself
  if (lockRoot) text = text.replace(/("packages"\s*:\s*\{\s*""\s*:\s*\{[^}]*?"version"\s*:\s*")[^"]*(")/, `$1${v}$2`);
  if (text !== before) fs.writeFileSync(p, text);
  return text !== before;
}

// The Rust build (termclaw-rs) takes its app version from [workspace.package] in Cargo.toml.
function setCargoVersion(v) {
  const p = path.join(root, 'termclaw-rs', 'Cargo.toml');
  if (!fs.existsSync(p)) return false;
  const before = fs.readFileSync(p, 'utf8');
  const text = before.replace(/(\[workspace\.package\][^\[]*?\nversion\s*=\s*")[^"]*(")/, `$1${v}$2`);
  if (text !== before) fs.writeFileSync(p, text);
  return text !== before;
}

function sync(v) {
  const changed = [setJsonVersion('package.json', v), setJsonVersion('package-lock.json', v, { lockRoot: true }), setCargoVersion(v)];
  const files = ['package.json', 'package-lock.json', 'termclaw-rs/Cargo.toml'].filter((_, i) => changed[i]);
  if (files.length) console.log(`version ${v} written to ${files.join(', ')}`);
}

const [arg, tag] = process.argv.slice(2);
try {
  if (arg === '--check') {
    const v = read();
    const t = String(tag || '').replace(/^refs\/tags\//, '').replace(/^v/, '');
    if (t !== v) { console.error(`Tag ${tag} does not match version.txt (${v}). Set the version with "node scripts/version.js ${t}", commit, then tag.`); process.exit(1); }
    console.log(`tag matches version.txt (${v})`);
  } else if (arg) {
    if (!SEMVER.test(arg)) throw new Error(`Not a version: ${arg} (use 1.2.3)`);
    fs.writeFileSync(versionFile, arg + '\n');
    sync(arg);
    console.log(`version.txt = ${arg}`);
  } else {
    sync(read());
  }
} catch (e) {
  console.error(e.message);
  process.exit(1);
}
