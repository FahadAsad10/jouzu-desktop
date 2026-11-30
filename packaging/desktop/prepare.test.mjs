import test from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';

// The host (control/adapter.rs) embeds prepare.mjs and runs it like control.mjs:
// `node --input-type=module --eval <script> -- <root> <app>`, one JSON request on stdin.
const script = readFileSync(new URL('./prepare.mjs', import.meta.url), 'utf8');

// A stand-in runtime with the modules prepare.mjs loads. Its profile manager writes
// `applied.json` naming the profile, or throws the runtime's conflict error when the
// home holds a `conflict` file.
const runtimeModules = {
  'jouzu/package.json': '{"name":"jouzu","version":"0.0.0"}',
  'jouzu/dist/paths.js': `import { join } from 'node:path';
export const resolveJouzuPaths = ({ homeOverride }) => ({ home: homeOverride, agentDir: join(homeOverride, 'agent'), configDir: homeOverride, stateDir: join(homeOverride, 'state') });`,
  'jouzu/dist/runtime.js': `export const resolveProfileSelection = () => ({ id: 'core', source: 'default', needsFirstRunInput: false });`,
  'jouzu/dist/profiles.js': `export const loadBundledProfile = id => ({ id });`,
  'jouzu/dist/metadata.js': `export const loadMetadata = () => ({ jouzuVersion: '0.2.5' });`,
  'jouzu/dist/profile-manager.js': `import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
export class ProfileConflictError extends Error { constructor(plan) { super('profile plan contains conflicts'); this.name = 'ProfileConflictError'; this.plan = plan; } }
export const formatProfilePlan = plan => 'conflict: ' + plan.targets.join(', ');
export function applyProfile(profile, paths) {
  if (existsSync(join(paths.home, 'conflict'))) throw new ProfileConflictError({ targets: ['skills/x/SKILL.md'] });
  const file = join(paths.stateDir, 'applied.json');
  if (existsSync(file) && JSON.parse(readFileSync(file, 'utf8')).id === profile.id) return { changed: false };
  mkdirSync(paths.stateDir, { recursive: true });
  writeFileSync(file, JSON.stringify(profile));
  return { changed: true };
}`,
  // proper-lockfile's shape: lock() resolves to a release function; a held lock refuses.
  'proper-lockfile/package.json': '{"name":"proper-lockfile","main":"index.js"}',
  'proper-lockfile/index.js': `const { mkdirSync, rmSync } = require('node:fs');
exports.lock = async file => { mkdirSync(file + '.lock'); return async () => rmSync(file + '.lock', { recursive: true, force: true }); };`,
};

function fixture() {
  const root = mkdtempSync(join(tmpdir(), 'jouzu-prepare-'));
  const app = join(root, 'app');
  const home = join(root, 'home');
  for (const [name, source] of Object.entries(runtimeModules)) {
    const file = join(app, 'node_modules', name);
    mkdirSync(dirname(file), { recursive: true });
    writeFileSync(file, source);
  }
  return { root, app, home, settings: join(home, 'agent', 'settings.json'), marker: join(home, 'agent', 'launcher-runtime.json') };
}

function run({ app, home }, request = { shell: 'C:/Git/bin/bash.exe' }) {
  const result = spawnSync(process.execPath, ['--input-type=module', '--eval', script, '--', dirname(app), app], {
    input: `${JSON.stringify(request)}\n`, encoding: 'utf8', windowsHide: true,
    env: { ...process.env, JOUZU_HOME: home, NODE_OPTIONS: '', NODE_PATH: '' },
  });
  assert.doesNotMatch(result.stderr, /ERR_MODULE_NOT_FOUND|at .*:\d+:\d+/);
  return { status: result.status, answer: JSON.parse(result.stdout) };
}

const json = path => JSON.parse(readFileSync(path, 'utf8'));
// Where the system refuses to write a read-only file (Windows, and Unix unless root).
const readOnlyHolds = (() => {
  const dir = mkdtempSync(join(tmpdir(), 'jouzu-ro-'));
  const file = join(dir, 'f');
  writeFileSync(file, 'x');
  chmodSync(file, 0o444);
  let holds = false;
  try { writeFileSync(file, 'y'); } catch { holds = true; }
  chmodSync(file, 0o644);
  rmSync(dir, { recursive: true, force: true });
  return holds;
})();

test('the first preparation writes the shell and npm, keeps what the person set, and applies the profile', () => {
  const f = fixture();
  try {
    mkdirSync(dirname(f.settings), { recursive: true });
    writeFileSync(f.settings, JSON.stringify({ theme: 'dark', npmCommand: ['custom-npm'] }));
    const { status, answer } = run(f);
    assert.equal(status, 0);
    assert.deepEqual(answer, { schemaVersion: 1, settings: { status: 'written' }, profile: { id: 'core', status: 'applied' } });
    const settings = json(f.settings);
    assert.equal(settings.theme, 'dark');
    assert.equal(settings.shellPath, 'C:/Git/bin/bash.exe');
    assert.deepEqual(settings.npmCommand, ['custom-npm'], 'a value the person set is kept');
    assert.equal(json(f.marker).shellPath, 'C:/Git/bin/bash.exe');
    assert.ok(!existsSync(`${f.settings}.lock`), 'the lock is released');
  } finally {
    rmSync(f.root, { recursive: true, force: true });
  }
});

test('a prepared home is left as it is: the settings file is not replaced and the profile is not applied again', () => {
  const f = fixture();
  try {
    assert.equal(run(f).status, 0);
    const before = statSync(f.settings);
    chmodSync(f.settings, 0o444);
    const { status, answer } = run(f);
    assert.equal(status, 0);
    assert.deepEqual(answer.settings, { status: 'unchanged' });
    assert.deepEqual(answer.profile, { id: 'core', status: 'unchanged' });
    const after = statSync(f.settings);
    assert.equal(after.mtimeMs, before.mtimeMs);
    assert.equal(after.ino, before.ino, 'the same file, not a replacement');
    assert.equal(after.mode & 0o222, 0, 'still read-only');
    chmodSync(f.settings, 0o644);
  } finally {
    rmSync(f.root, { recursive: true, force: true });
  }
});

test('a read-only settings file that needs a change is reported with its reason, and the profile is still applied', { skip: !readOnlyHolds && 'this system writes read-only files' }, () => {
  const f = fixture();
  try {
    assert.equal(run(f).status, 0);
    const marker = readFileSync(f.marker, 'utf8');
    chmodSync(f.settings, 0o444);
    const { status, answer } = run(f, { shell: 'D:/Git/bin/bash.exe' });
    assert.equal(status, 0);
    assert.equal(answer.settings.status, 'failed');
    assert.match(answer.settings.reason, /settings\.json: E(PERM|ACCES)/);
    assert.equal(answer.profile.status, 'unchanged');
    assert.equal(json(f.settings).shellPath, 'C:/Git/bin/bash.exe', 'the file is left as it is');
    assert.equal(readFileSync(f.marker, 'utf8'), marker, 'the record still names what the file holds');
    chmodSync(f.settings, 0o644);
    assert.equal(run(f, { shell: 'D:/Git/bin/bash.exe' }).answer.settings.status, 'written');
  } finally {
    rmSync(f.root, { recursive: true, force: true });
  }
});

test('a settings file that is not JSON is left alone and named', () => {
  const f = fixture();
  try {
    mkdirSync(dirname(f.settings), { recursive: true });
    writeFileSync(f.settings, '{ not json');
    const { status, answer } = run(f);
    assert.equal(status, 0);
    assert.equal(answer.settings.status, 'failed');
    assert.match(answer.settings.reason, /settings\.json: not JSON/);
    assert.equal(readFileSync(f.settings, 'utf8'), '{ not json');
    assert.ok(!existsSync(f.marker));
  } finally {
    rmSync(f.root, { recursive: true, force: true });
  }
});

test('a profile the runtime refuses is the answer, with the files it names', () => {
  const f = fixture();
  try {
    mkdirSync(f.home, { recursive: true });
    writeFileSync(join(f.home, 'conflict'), '');
    const { status, answer } = run(f);
    assert.equal(status, 1);
    assert.deepEqual(answer, { error: 'Jouzu could not apply its profile.', stage: 'profile', reason: 'conflict: skills/x/SKILL.md' });
  } finally {
    rmSync(f.root, { recursive: true, force: true });
  }
});
