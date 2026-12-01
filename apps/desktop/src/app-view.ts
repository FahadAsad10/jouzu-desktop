/**
 * The host's app-wide snapshot (`AppView`): configuration operations, the
 * current settings, the configuration generation, the runtimes' models for it,
 * the tools and the runtime installation. The host owns all of it and
 * publishes it again whenever any of it changes; this module only follows the
 * snapshot and sends commands. Nothing here polls, queues, retries or keeps a
 * copy of its own.
 */
import { useSyncExternalStore } from "react";
import type { HostClient } from "./api/host-client";
import { eventRouter } from "./event-router";
import { parseControlState, type ControlState, type HeldCatalog } from "./control-state";

export type ConfigKind =
  | "status" | "profile" | "import" | "shisa-login" | "shisa-logout" | "refresh-catalogs"
  | "catalog-accept" | "catalog-reject" | "provider-oauth" | "provider-key" | "provider-remove"
  | "custom-provider" | "custom-provider-remove" | "default-model" | "language" | "environment";

export interface ConfigDevice { url: string; code: string; provider?: string }
export interface ConfigRunning { operationId: string; kind: ConfigKind; startedAt: string; device?: ConfigDevice }
export interface ConfigQueued { operationId: string; kind: ConfigKind; position: number }
export interface ConfigResult {
  operationId: string;
  ok: boolean;
  code: string | null;
  params: Record<string, unknown>;
  text: string | null;
  /** The provider the operation was for; its result belongs to that provider only. */
  provider?: string | null;
  finishedAt: string;
}
/** A model as the runtime lists it. */
export interface RuntimeModel { provider: string; id: string; name: string; [key: string]: unknown }

/**
 * The runtimes' answer for the current configuration. `updating` from a
 * configuration change until a runtime started with it answered: an older list
 * is never shown in its place.
 */
export interface ModelsView {
  generation: number | null;
  state: "updating" | "ready";
  list: RuntimeModel[];
  startModel: RuntimeModel | null;
}

export interface ImageModel { id: string; sizes: string[] }
/** An image provider the user added, as the image tool's report gives it. */
export interface ImageProvider {
  id: string;
  label: string;
  usable: boolean;
  /** Why it cannot make images: a code this window words; `reason` and `detail` are the original text. */
  code?: string;
  reason?: string;
  detail?: string;
  models: ImageModel[];
}
export interface ImageReport {
  usable: boolean;
  defaults: { provider: string; model: string; size: string; maxImages: number };
  providers: ImageProvider[];
}
export interface ImageSettings { enabled: boolean; provider: string; model: string; size: string; maxImages: number }
/** The provider report's state: `checking` from a configuration change until
 *  the report for it arrived; `unavailable`, with the reason, when the runtime
 *  answered without one. */
export type ReportState = "checking" | "ready" | "unavailable";
export interface ToolsView {
  settings: { image: ImageSettings; reviewTools: string[] };
  report: ImageReport | null;
  state: ReportState;
  reason?: string;
}

/** One provider as the runtime describes it, from the provider report. */
export interface ProviderFact {
  id: string;
  name: string;
  oauth: boolean;
  oauthName?: string;
  apiKey: boolean;
  /** The runtime has a credential for it (stored, environment or configuration). */
  configured: boolean;
  /** Where that credential comes from: "stored" is one saved here. */
  source?: string;
  /** "refused": the runtime has one but will not use it. */
  credential: "oauth" | "api_key" | "saved" | "refused" | null;
}
export interface ProvidersView {
  state: ReportState;
  reason?: string;
  list: ProviderFact[];
}

/** The runtime installation as the host reports it (ADR 0029). */
export interface Installation {
  state: "absent" | "installing" | "update-required" | "ready" | "failed";
  /** The operation running, or the one that failed. */
  action?: "install" | "update" | "repair";
  /** While installing: what runs now, with real byte counts for the Node download. */
  step?: "prepare" | "node" | "packages" | "verify" | "tools";
  downloaded?: number;
  total?: number | null;
  tool?: string;
  version?: string | null;
  nodeVersion?: string | null;
  expectedVersion?: string;
  /** `failed`: why. `ready`: why the last operation on it (a tool) failed.
   *  `runtime-install-path-too-long` and `runtime-install-npm-failed` carry
   *  their facts in `params`; every code carries the host's reason in `params.message`. */
  error?: { code: string; params: { message?: string } & Record<string, unknown> };
  /** `ready`: an operation that replaces nothing that runs (installing a tool). */
  operation?: { action: "install" | "update" | "repair"; step?: string; tool?: string };
  /** Windows: the Git Bash and Windows Terminal reports for Settings; `null` elsewhere. */
  tools?: { git: unknown; terminal: unknown } | null;
}

export interface AppView {
  revision: number;
  config: { running: ConfigRunning | null; queued: ConfigQueued[]; lastResult: Partial<Record<ConfigKind, ConfigResult>> };
  /** `null` until the host has read the settings once. */
  settings: ControlState | null;
  /** Providers whose latest reply refused the stored key or sign-in, with the provider's words. */
  providerAuth?: Record<string, { refusedAt: string; text: string }>;
  /** Raised by every configuration change. */
  configGeneration?: number;
  models?: ModelsView;
  /** Every provider the runtime has, with one name and one state. */
  providers?: ProvidersView;
  tools?: ToolsView;
  /** `null` (or absent) when the host runs a runtime it was given, which it does not install. */
  installation?: Installation | null;
}

const record = (value: unknown): value is Record<string, unknown> => !!value && typeof value === "object" && !Array.isArray(value);
const text = (value: unknown, fallback = ""): string => (typeof value === "string" ? value : fallback);

function runtimeModel(value: unknown): RuntimeModel | null {
  if (!record(value) || typeof value.provider !== "string" || typeof value.id !== "string") return null;
  return { ...value, provider: value.provider, id: value.id, name: text(value.name, value.id) };
}

export function parseModels(value: unknown): ModelsView | undefined {
  if (!record(value)) return undefined;
  const list = Array.isArray(value.list) ? value.list.map(runtimeModel).filter((model): model is RuntimeModel => !!model) : [];
  return {
    generation: typeof value.generation === "number" ? value.generation : null,
    state: value.state === "ready" ? "ready" : "updating",
    list,
    startModel: runtimeModel(value.startModel),
  };
}

function imageModels(value: unknown): ImageModel[] {
  return Array.isArray(value)
    ? value.flatMap(item => record(item) && typeof item.id === "string"
      ? [{ id: item.id, sizes: Array.isArray(item.sizes) ? item.sizes.filter((size): size is string => typeof size === "string") : [] }]
      : [])
    : [];
}

function reportState(value: unknown): ReportState {
  return value === "ready" || value === "unavailable" ? value : "checking";
}

const CREDENTIALS = ["oauth", "api_key", "saved", "refused"] as const;

export function parseProviders(value: unknown): ProvidersView | undefined {
  if (!record(value)) return undefined;
  const list = Array.isArray(value.list) ? value.list.flatMap(item => record(item) && typeof item.id === "string" ? [{
    id: item.id,
    name: text(item.name, item.id),
    oauth: item.oauth === true,
    ...(typeof item.oauthName === "string" ? { oauthName: item.oauthName } : {}),
    apiKey: item.apiKey === true,
    configured: item.configured === true,
    ...(typeof item.source === "string" ? { source: item.source } : {}),
    credential: (CREDENTIALS as readonly unknown[]).includes(item.credential) ? item.credential as ProviderFact["credential"] : null,
  }] : []) : [];
  return { state: reportState(value.state), ...(typeof value.reason === "string" ? { reason: value.reason } : {}), list };
}

/** The runtime's name for a provider, else its id. */
/** The runtime's name for a provider, from the provider report; none until the report lists it. */
export function providerName(providers: ProvidersView | undefined, id: string | undefined): string | undefined {
  return id ? providers?.list.find(item => item.id === id)?.name : undefined;
}

export function parseTools(value: unknown): ToolsView | undefined {
  if (!record(value) || !record(value.settings)) return undefined;
  const image = record(value.settings.image) ? value.settings.image : {};
  const settings = {
    image: {
      enabled: image.enabled !== false,
      provider: text(image.provider),
      model: text(image.model),
      size: text(image.size, "1K"),
      maxImages: typeof image.maxImages === "number" ? image.maxImages : 3,
    },
    reviewTools: Array.isArray(value.settings.reviewTools) ? value.settings.reviewTools.filter((tool): tool is string => typeof tool === "string") : [],
  };
  let report: ImageReport | null = null;
  if (record(value.report) && Array.isArray(value.report.providers)) {
    const defaults = record(value.report.defaults) ? value.report.defaults : {};
    report = {
      usable: value.report.usable === true,
      defaults: { provider: text(defaults.provider), model: text(defaults.model), size: text(defaults.size, "1K"), maxImages: typeof defaults.maxImages === "number" ? defaults.maxImages : 3 },
      providers: value.report.providers.flatMap(item => record(item) && typeof item.id === "string" ? [{
        id: item.id,
        label: text(item.label, item.id),
        usable: item.usable === true,
        ...(typeof item.code === "string" ? { code: item.code } : {}),
        ...(typeof item.reason === "string" ? { reason: item.reason } : {}),
        ...(typeof item.detail === "string" ? { detail: item.detail } : {}),
        models: imageModels(item.models),
      }] : []),
    };
  }
  return { settings, report, state: reportState(value.state), ...(typeof value.reason === "string" ? { reason: value.reason } : {}) };
}

/** Read a snapshot. Settings this window cannot read leave `settings` empty and
 *  are reported in `settingsError`; the operations stay readable either way. */
export function parseAppView(value: unknown): AppView & { settingsError: Error | null } {
  if (!record(value) || typeof value.revision !== "number" || !record(value.config)) throw new Error("The host sent an incompatible app snapshot.");
  const config = value.config;
  const running = record(config.running) ? config.running as unknown as ConfigRunning : null;
  const queued = Array.isArray(config.queued) ? config.queued as ConfigQueued[] : [];
  const lastResult = record(config.lastResult) ? config.lastResult as AppView["config"]["lastResult"] : {};
  let settings: ControlState | null = null;
  let settingsError: Error | null = null;
  try { settings = value.settings == null ? null : parseControlState(value.settings); }
  catch (error) { settingsError = error instanceof Error ? error : new Error(String(error)); }
  const providerAuth: AppView["providerAuth"] = {};
  if (record(value.providerAuth)) {
    for (const [id, entry] of Object.entries(value.providerAuth)) {
      if (record(entry) && typeof entry.text === "string") providerAuth[id] = { refusedAt: typeof entry.refusedAt === "string" ? entry.refusedAt : "", text: entry.text };
    }
  }
  const installation = record(value.installation) && typeof value.installation.state === "string"
    ? value.installation as unknown as Installation
    : null;
  const models = parseModels(value.models);
  const tools = parseTools(value.tools);
  const providers = parseProviders(value.providers);
  return {
    revision: value.revision,
    config: { running, queued, lastResult },
    settings,
    settingsError,
    providerAuth,
    ...(typeof value.configGeneration === "number" ? { configGeneration: value.configGeneration } : {}),
    ...(models ? { models } : {}),
    ...(providers ? { providers } : {}),
    ...(tools ? { tools } : {}),
    installation,
  };
}

type Listener = () => void;
let client: HostClient | undefined;
let view: AppView | null = null;
/** A snapshot this window cannot read: an incompatible host. Never silent. */
let failure: Error | null = null;
const listeners = new Set<Listener>();

function notify(): void {
  for (const listener of listeners) listener();
}

function receive(value: unknown): void {
  let parsed: ReturnType<typeof parseAppView>;
  try { parsed = parseAppView(value); }
  catch (error) { failure = error instanceof Error ? error : new Error(String(error)); notify(); return; }
  if (view && parsed.revision <= view.revision) return;
  const { settingsError, ...next } = parsed;
  view = next;
  failure = settingsError;
  notify();
}

async function load(): Promise<void> {
  if (!client) return;
  let value: unknown;
  // An unreachable host is the connection's concern; the stream reconnects.
  try { value = await client.appView(); } catch (error) { console.warn("[jouzu] app snapshot", error); return; }
  receive(value);
}

/** Called once by the app shell with the host-backed client. */
export function configureAppView(host: HostClient): void {
  client = host;
  // A full snapshot rides on every change; after a gap the stream says resync.
  eventRouter.subscribe(event => {
    if (event.event === "app.updated") receive(event.data);
    else if (event.event === "resync") void load();
  });
  void load();
}

/** The snapshot as it is now, outside React. */
export function currentAppView(): AppView | null {
  return view;
}

/** Why the last snapshot could not be read, or `null`. */
export function useAppViewFailure(): Error | null {
  return useSyncExternalStore(
    listener => { listeners.add(listener); return () => { listeners.delete(listener); }; },
    () => failure,
    () => failure,
  );
}

export function useAppView(): AppView | null {
  return useSyncExternalStore(
    listener => { listeners.add(listener); return () => { listeners.delete(listener); }; },
    () => view,
    () => view,
  );
}

function host(): HostClient {
  if (!client) throw new Error("The app snapshot is not configured.");
  return client;
}

/** Queue one operation. Resolves with its id once the host accepted it. */
export function enqueueConfig(kind: ConfigKind, body: Record<string, unknown> = {}): Promise<string> {
  return host().configEnqueue(kind, body).then(accepted => accepted.operationId);
}

/**
 * Queue one operation and resolve with its result once the snapshot reports it.
 * A refused request (invalid body, full queue) rejects at once.
 */
export async function runConfig(kind: ConfigKind, body: Record<string, unknown> = {}): Promise<ConfigResult> {
  const operationId = await enqueueConfig(kind, body);
  return new Promise(resolve => {
    const check = () => {
      if (!view) return false;
      const result = view.config.lastResult[kind];
      const { running, queued } = view.config;
      const waiting = running?.operationId === operationId || queued.some(item => item.operationId === operationId);
      // Its own result, or (when snapshots were skipped and a later operation of
      // the same kind already replaced it) the newer result, which is the state now.
      if (result?.operationId !== operationId && (waiting || !result)) return false;
      listeners.delete(onChange);
      resolve(result!);
      return true;
    };
    const onChange = () => { check(); };
    listeners.add(onChange);
    check();
  });
}

/** Whether the runtime can run: installed, or given to the host. */
export function installationReady(current: AppView | null): boolean {
  return !!current && (!current.installation || current.installation.state === "ready");
}

/** Ask the host to install, update or repair the runtime. Resolves once the
 *  snapshot reports it `ready`; rejects with the host's reason when it failed. */
export async function runRuntimeOperation(action: "install" | "update" | "repair"): Promise<void> {
  // The host publishes the operation's start before it answers: a snapshot
  // newer than this one is about this operation or a later one.
  const before = view?.revision ?? -1;
  await host().runtimeOperation(action);
  return new Promise((resolve, reject) => {
    const check = () => {
      if (!view) return;
      const installation = view.installation;
      if (!installation) { listeners.delete(onChange); resolve(); return; }
      if (view.revision <= before || installation.state === "installing" || installation.operation) return;
      listeners.delete(onChange);
      if (installation.state === "ready" && !installation.error) resolve();
      else reject(new Error(installation.error?.params.message ?? "The installation did not finish."));
    };
    const onChange = () => { check(); };
    listeners.add(onChange);
    check();
  });
}

export function cancelConfig(operationId: string): Promise<void> {
  return host().configCancel(operationId);
}

/** Whether an operation of one of these kinds is running or waiting. */
export function configPending(current: AppView | null, kinds: readonly ConfigKind[]): boolean {
  if (!current) return false;
  const { running, queued } = current.config;
  return (!!running && kinds.includes(running.kind)) || queued.some(item => kinds.includes(item.kind));
}

/** The newest failed result among these kinds, for the card that owns them. A
 *  cancelled operation is not a failure. */
export function configFailure(current: AppView | null, kinds: readonly ConfigKind[]): ConfigResult | null {
  if (!current) return null;
  let latest: ConfigResult | null = null;
  for (const kind of kinds) {
    const result = current.config.lastResult[kind];
    if (!result || result.ok || result.code === "config-cancelled") continue;
    if (!latest || result.finishedAt > latest.finishedAt) latest = result;
  }
  return latest;
}

/**
 * A catalog revision held for the person's decision: the outcome a refresh (or a
 * sign-in, which refreshes) reported, unless a later decision settled it. The
 * operation id tells one report from the next.
 */
export function heldCatalog(current: AppView | null): { held: HeldCatalog; operationId: string } | null {
  if (!current) return null;
  const { lastResult } = current.config;
  const reports = (["refresh-catalogs", "shisa-login"] as const)
    .map(kind => lastResult[kind])
    .filter((result): result is ConfigResult => !!result?.ok && record(result.params?.catalog));
  const report = reports.sort((a, b) => b.finishedAt.localeCompare(a.finishedAt))[0];
  if (!report) return null;
  const held = (report.params.catalog as Record<string, unknown>).held;
  if (!record(held) || typeof held.revision !== "string" || typeof held.digest !== "string" || !Array.isArray(held.reasons)) return null;
  const decided = (["catalog-accept", "catalog-reject"] as const)
    .map(kind => lastResult[kind])
    .some(result => !!result?.ok && result.finishedAt > report.finishedAt);
  if (decided) return null;
  return { held: { sourceId: typeof held.sourceId === "string" ? held.sourceId : "", revision: held.revision, digest: held.digest, reasons: held.reasons.map(String), changes: held.changes ?? null }, operationId: report.operationId };
}

/** Test seam: replace the snapshot as if the host had sent it. */
export function setAppViewForTest(next: AppView | null): void {
  view = next;
  failure = null;
  notify();
}

/** Test seam: deliver a raw snapshot as the host would. */
export function receiveAppViewForTest(value: unknown): void {
  receive(value);
}
