import { dirname, delimiter, join } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const root = dirname(fileURLToPath(import.meta.url));
const app = join(root, "node_modules", "jouzu");
const cli = join(app, "dist", "cli.js");
const args = process.argv.slice(2);
const { parseJouzuArgs } = await import(pathToFileURL(join(app, "dist", "args.js")));
const { resolveJouzuPaths } = await import(pathToFileURL(join(app, "dist", "paths.js")));
const parsed = parseJouzuArgs(args);
// Desktop passes JOUZU_HOME. Run on its own, the bootstrap uses the same home: `data` beside
// the installation this file is in (<installation>/app/bootstrap.mjs). See #112.
process.env.JOUZU_HOME ||= join(root, "..", "data");
const paths = resolveJouzuPaths({ homeOverride: parsed.options.home });
const node = dirname(process.execPath);
const npm = join(node, "node_modules", "npm", "bin", "npm-cli.js");
const shell = process.env.JOUZU_LAUNCHER_BASH;
process.env.PATH = [node, join(root, "..", "tools"), ...(shell ? [dirname(shell), join(dirname(shell), "..", "cmd"), join(dirname(shell), "..", "usr", "bin")] : []), process.env.PATH || ""].join(delimiter);
process.env.JOUZU_NO_UPDATE = "1";
process.env.PI_SKIP_VERSION_CHECK = "1";
process.env.NODE_USE_SYSTEM_CA = "1";
process.env.NODE_USE_ENV_PROXY = "1";
process.env.npm_execpath = npm;
process.env.npm_node_execpath = process.execPath;
process.env.npm_config_cache = join(paths.cacheDir, "npm");
process.env.npm_config_prefix = join(paths.configDir, "npm");
// The runtime's settings (shell, npm) and its profile are written by the host before it
// starts runtimes (prepare.mjs), never here: a runtime start writes nothing the person or
// another runtime shares, so a read-only settings file cannot stop it (#268) and a runtime
// stopped while it starts leaves no lock behind (#269 #146 #94).
process.argv = [process.execPath, cli, ...args];
await import(pathToFileURL(cli));
