import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

// #278: the installer, uninstaller and updater act on the folder the installation uses, the one
// the app resolves from the LOCALAPPDATA environment variable (managed_paths.rs), recorded at
// installation. A fixed `$LOCALAPPDATA\Shisa.ai\JouzuDesktop` (the shell folder NSIS knows)
// is a second rule for the same folder: an installation started with another LOCALAPPDATA
// was then updated and removed in the wrong place.
const script = readFileSync(fileURLToPath(new URL('./installer.nsi', import.meta.url)), 'utf8');
const hooks = readFileSync(fileURLToPath(new URL('./desktop-installer-hooks.nsh', import.meta.url)), 'utf8');
const code = text => text.split(/\r?\n/).filter(line => !line.trim().startsWith(';')).join('\n');
const block = (text, start, end) => {
  const from = text.indexOf(start);
  assert.notEqual(from, -1, `missing ${start}`);
  const to = text.indexOf(end, from);
  return text.slice(from, to);
};

test('no step names the installation folder by the shell folder', () => {
  for (const [name, text] of [['installer.nsi', code(script)], ['desktop-installer-hooks.nsh', code(hooks)]]) {
    assert.doesNotMatch(text, /\$LOCALAPPDATA\\Shisa\.ai/, name);
  }
});

test('the folder is resolved from the environment, as the app resolves it', () => {
  const resolve = block(script, '!macro JouzuResolveRoot', '!macroend');
  assert.match(resolve, /ReadEnvStr \$JouzuRoot LOCALAPPDATA/);
  assert.match(resolve, /StrCpy \$JouzuRoot "\$JouzuRoot\\Shisa\.ai\\JouzuDesktop"/);
  const app = readFileSync(fileURLToPath(new URL('../../apps/desktop/src-tauri/src/managed_paths.rs', import.meta.url)), 'utf8');
  assert.match(app, /var_os\("LOCALAPPDATA"\)[\s\S]*join\("Shisa\.ai"\)\.join\("JouzuDesktop"\)/);
});

test('setup records the folder and uninstall reads the record first', () => {
  const install = block(script, 'Section Install', 'SectionEnd');
  assert.match(install, /FileOpen \$0 "\$INSTDIR\\\$\{JOUZU_ROOT_RECORD\}" w\s+FileWriteUTF16LE \$0 "\$JouzuRoot"/);
  const onInit = block(script, 'Function .onInit', 'FunctionEnd');
  assert.match(onInit, /!insertmacro JouzuResolveRoot/);
  const unInit = block(script, 'Function un.onInit', 'FunctionEnd');
  assert.match(unInit, /!insertmacro JouzuRecordedRoot/);
  const recorded = block(script, '!macro JouzuRecordedRoot', '!macroend');
  assert.ok(recorded.indexOf('FileReadUTF16LE') < recorded.indexOf('JouzuResolveRoot'), 'the record comes first');
});

test('uninstall removes the installation folder through the recorded root', () => {
  const uninstall = code(block(script, 'Section Uninstall', 'SectionEnd'));
  for (const folder of ['updates', 'data', 'app', 'runtime', 'cache', 'tools', 'logs']) {
    assert.match(uninstall, new RegExp(`RmDir /r "\\\\\\\\\\?\\\\\\$JouzuRoot\\\\${folder}"`), folder);
  }
  assert.match(uninstall, /Delete "\$JouzuRoot\\recent\.json"/);
  // An update keeps the record; only a removal deletes it.
  assert.match(uninstall, /\$\{If\} \$UpdateMode <> 1\s+Delete "\$INSTDIR\\\$\{JOUZU_ROOT_RECORD\}"/);
});
