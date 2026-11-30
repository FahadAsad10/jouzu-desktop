// Prepares the Jouzu home before the host starts runtimes in it (#268).
//
// The host is the only writer of the shell and npm values in the runtime's settings, which
// the runtime entry script (bootstrap.mjs) used to rewrite at every start. It runs this
// program once, through its configuration queue, before any runtime starts (when it
// starts, and after the runtime installation changed). The settings file is written only
// when one of these values changes, so a read-only file the values already match is left
// as it is, and a runtime start writes nothing to it.
//
// Run like control.mjs: `node --input-type=module --eval <this> -- <root> <app>`, with
// `JOUZU_HOME` set and one JSON request on stdin: `{ "shell": "<bash>" | null }`. It
// writes one JSON line: `{ settings }`, or `{ error, reason }` with exit code 1.
// It imports only Node built-ins and, like bootstrap.mjs did, the installed runtime's
// paths and its lock package by absolute path.
import { existsSync, mkdirSync, readFileSync, renameSync, rmSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { dirname, join } from 'node:path';
import { pathToFileURL } from 'node:url';
import { randomUUID } from 'node:crypto';

const appRoot = process.argv[1]?.endsWith('prepare.mjs') ? process.argv[3] : process.argv[2];
const load = name => import(pathToFileURL(join(appRoot, 'node_modules/jouzu/dist', `${name}.js`)));
// What the system refused on a file: the file and the system's code, never a stack.
const fact = (error, file, named = false) => {
  const where = !named && typeof error?.path === 'string' ? error.path : file;
  const code = typeof error?.code === 'string' ? error.code : (error?.name ?? 'Error');
  const text = `${code}${typeof error?.syscall === 'string' ? ` (${error.syscall})` : ''}`;
  return typeof where === 'string' ? `${where}: ${text}` : text;
};
try {
  const request = JSON.parse(readFileSync(0, 'utf8') || '{}');
  const shell = typeof request.shell === 'string' && request.shell ? request.shell : undefined;
  const { resolveJouzuPaths } = await load('paths');
  const paths = resolveJouzuPaths({ homeOverride: process.env.JOUZU_HOME });

  // The shell and npm this installation carries, in the runtime's settings. The file is
  // the person's: it is written only when one of these values changes, never a value the
  // person set (launcher-runtime.json records which values were written here). A file that
  // cannot be locked, read or written is left as it is, and the answer says why; runtimes
  // still start, with the file as it is.
  const settingsPath = join(paths.agentDir, 'settings.json');
  const markerPath = join(paths.agentDir, 'launcher-runtime.json');
  const npmCommand = [process.execPath, join(dirname(process.execPath), 'node_modules', 'npm', 'bin', 'npm-cli.js')];
  const read = path => existsSync(path) ? JSON.parse(readFileSync(path, 'utf8').replace(/^﻿/, '')) : {};
  const write = (path, data) => {
    const temporary = `${path}.${randomUUID()}.tmp`;
    try {
      writeFileSync(temporary, `${JSON.stringify(data, null, 2)}\n`);
      renameSync(temporary, path);
    } catch (error) {
      rmSync(temporary, { force: true });
      throw error;
    }
  };
  const settings = { status: 'unchanged' };
  mkdirSync(paths.agentDir, { recursive: true });
  const lock = createRequire(join(appRoot, 'node_modules/jouzu/package.json'))('proper-lockfile');
  let release = null;
  try {
    release = await lock.lock(settingsPath, { realpath: false, retries: { retries: 20, minTimeout: 50, maxTimeout: 200 } });
  } catch (error) {
    Object.assign(settings, { status: 'failed', reason: fact(error, settingsPath, true) });
  }
  if (release) {
    try {
      const current = read(settingsPath);
      let previous = {};
      try { previous = read(markerPath); } catch { /* A damaged record is replaced below. */ }
      const before = JSON.stringify(current);
      if (shell && (!current.shellPath || current.shellPath === previous.shellPath)) current.shellPath = shell;
      if (!current.npmCommand || JSON.stringify(current.npmCommand) === JSON.stringify(previous.npmCommand)) current.npmCommand = npmCommand;
      if (JSON.stringify(current) !== before) {
        write(settingsPath, current);
        settings.status = 'written';
      }
      // The record changes only once the settings hold the values it names.
      const marker = { shellPath: shell, npmCommand };
      if (JSON.stringify(previous) !== JSON.stringify(marker)) write(markerPath, marker);
    } catch (error) {
      Object.assign(settings, { status: 'failed', reason: error instanceof SyntaxError ? `${settingsPath}: not JSON` : fact(error, settingsPath, true) });
    } finally {
      await release().catch(() => {});
    }
  }

  console.log(JSON.stringify({ schemaVersion: 1, settings }));
} catch (error) {
  // Only local facts are relayed: the file and the system's code.
  console.log(JSON.stringify({ error: 'Jouzu could not prepare its settings.', reason: fact(error).slice(0, 4000) }));
  process.exitCode = 1;
}
