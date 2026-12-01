// The image report: which of the providers the user added can make images now,
// their models and sizes, and the defaults. It is for Settings → Tools and this
// extension only. The provider list, names and sign-in state everywhere else
// come from the configuration program (`setup.providers`, `credentials`).
//
// agent/jouzu-desktop/providers.json
//   { schema, generation, computedAt,
//     image: { usable, defaults: { provider, model, size, maxImages },
//              providers: [{ id, label, usable, code?, reason?, detail?, models: [{ id, sizes }] }] } }
//
// Owners: whether a provider is added, and its credential, are the runtime's,
// read through the registry pi gives extensions (`ctx.modelRegistry`); which
// providers can make images, their models and sizes are the image adapters'
// (providers/*.mjs). `generation` is the host's configuration generation the
// runtime was started under: the report is computed once per generation, and a
// write-back after a refused generation holds for that generation only.
//
// `providerFacts` is read only to decide the image entries, and is not written.
// Its `credential` is what the runtime holds for an added provider: "oauth" or
// "api_key", "saved" when the type cannot be told, "refused" when the runtime
// has one but will not use it (a saved key for a sign-in-only provider, #289),
// null when nothing is added.
import { mkdir, readFile, rename, writeFile } from "node:fs/promises";
import { join } from "node:path";
import { codeOf } from "./providers/errors.mjs";

export const SCHEMA = 3;
export const DEFAULT_SIZE = "1K";
export const DEFAULT_MAX_IMAGES = 3;
/** Refusals that hold until the sign-in, the credit or the plan changes. */
export const LASTING = ["sign-in-refused", "no-credit", "not-allowed"];

export function reportPath(agentDir) {
  return join(agentDir, "jouzu-desktop", "providers.json");
}

/**
 * Whether generation `a` comes after `b`. A generation is `<host start>-<n>`;
 * one host start's generations only grow, and a report from another host start
 * is never newer than the current one (that host is gone).
 */
export function isNewer(a, b) {
  const parse = value => {
    const match = /^([0-9a-f]+)-(\d+)$/.exec(String(value ?? ""));
    return match ? { boot: match[1], n: Number(match[2]) } : null;
  };
  const left = parse(a);
  const right = parse(b);
  return Boolean(left && right && left.boot === right.boot && left.n > right.n);
}

export async function readReport(agentDir) {
  try {
    const value = JSON.parse(await readFile(reportPath(agentDir), "utf8"));
    return value?.schema === SCHEMA && value.image && Array.isArray(value.image.providers) ? value : null;
  } catch {
    return null;
  }
}

/** Written through a temporary file and a rename, so a reader never sees half a report. */
export async function writeReport(agentDir, report) {
  const path = reportPath(agentDir);
  await mkdir(join(agentDir, "jouzu-desktop"), { recursive: true });
  const temporary = `${path}.${process.pid}.${Date.now()}.tmp`;
  await writeFile(temporary, `${JSON.stringify(report, null, 2)}\n`);
  await rename(temporary, path);
  return report;
}

/** What the runtime holds for an added provider (see the header). */
async function credentialOf(registry, provider, models) {
  let resolved = null;
  try {
    resolved = await registry.getProviderAuth(provider.id);
  } catch {
    resolved = null;
  }
  if (!resolved) return "refused";
  const model = models.find(entry => entry.provider === provider.id);
  if (model) return registry.isUsingOAuth(model) ? "oauth" : "api_key";
  if (provider.oauth && !provider.apiKey) return "oauth";
  if (provider.apiKey && !provider.oauth) return "api_key";
  return "saved";
}

/**
 * Every provider the runtime has, as far as the image entries need it: the
 * providers of its models and the ones extensions registered. A provider with no model at all is not listed:
 * nothing could use it.
 */
export async function providerFacts(registry) {
  const models = registry.getAll();
  const ids = [...new Set([...models.map(model => model.provider), ...registry.getRegisteredProviderIds()])];
  const facts = await Promise.all(ids.map(async id => {
    const provider = registry.getProvider(id);
    const auth = provider?.auth ?? {};
    const status = registry.getProviderAuthStatus(id) ?? { configured: false };
    const entry = {
      id,
      name: provider?.name ?? id,
      oauth: Boolean(auth.oauth),
      ...(auth.oauth?.name ? { oauthName: auth.oauth.name } : {}),
      apiKey: Boolean(auth.apiKey),
      configured: Boolean(status.configured),
      ...(status.configured && status.source ? { source: status.source } : {}),
      credential: null,
    };
    if (entry.configured) entry.credential = await credentialOf(registry, entry, models);
    return entry;
  }));
  return facts.sort((left, right) => left.id.localeCompare(right.id));
}

function unusable(entry, error) {
  return {
    id: entry.id,
    label: entry.label,
    usable: false,
    code: codeOf(error),
    reason: String(error?.message ?? error),
    ...(error?.detail ? { detail: String(error.detail) } : {}),
    models: [],
  };
}

function offer(providers) {
  const first = providers.find(provider => provider.usable);
  return {
    usable: Boolean(first),
    defaults: { provider: first?.id ?? "", model: first?.models[0]?.id ?? "", size: DEFAULT_SIZE, maxImages: DEFAULT_MAX_IMAGES },
    providers,
  };
}

/**
 * Which added providers can make images. Added is the runtime's `configured`;
 * an added provider whose credential the runtime will not use is listed as
 * `sign-in-refused`, never left out, so its reason has a place.
 */
export async function imageOffer(registry, adapters, facts) {
  const entries = await Promise.all(adapters.map(async adapter => {
    const fact = facts.find(entry => entry.id === adapter.id);
    if (!fact?.configured) return null;
    const entry = { id: adapter.id, label: fact.name };
    const refused = Object.assign(new Error("The saved sign-in or key is not accepted. Sign in again or replace it."), { code: "sign-in-refused" });
    if (fact.credential === "refused") return unusable(entry, refused);
    let credential;
    try {
      credential = await adapter.credential(registry);
    } catch {
      credential = undefined;
    }
    if (!credential) return unusable(entry, refused);
    try {
      const models = await adapter.listModels(credential);
      if (!models.length) return unusable(entry, Object.assign(new Error("No image models are offered."), { code: "not-allowed" }));
      return { ...entry, usable: true, models };
    } catch (error) {
      return unusable(entry, error);
    }
  }));
  return offer(entries.filter(Boolean));
}

export async function computeReport(registry, adapters, { generation } = {}) {
  return {
    schema: SCHEMA,
    generation: generation ?? null,
    computedAt: new Date().toISOString(),
    image: await imageOffer(registry, adapters, await providerFacts(registry)),
  };
}

/**
 * A generation was refused for a lasting reason: the provider is not offered
 * again in this generation. Returns the report written, or null.
 */
export async function writeBack(agentDir, providerId, error) {
  if (!LASTING.includes(codeOf(error))) return null;
  const current = await readReport(agentDir);
  if (!current) return null;
  const providers = current.image.providers.map(entry => (entry.id === providerId ? unusable(entry, error) : entry));
  return writeReport(agentDir, { ...current, computedAt: new Date().toISOString(), image: offer(providers) });
}
