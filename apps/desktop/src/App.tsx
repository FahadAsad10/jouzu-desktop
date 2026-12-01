import { ChatWorkspace } from "./chat-workspace";
import { ToolsPanel } from "./tools-panel";
import { CollaborationPanel } from "./collaboration-panel";
import { ArtifactsPanel } from "./artifacts-panel";
import { PageFrame } from "./components/page-frame";
import { ProviderPicker } from "./components/ui/provider-picker";
import { recoveryText } from "./recovery-text";
import { describeError } from "./runtime-errors";
import { NoticeRow } from "./session-alerts-view";
import { hasUpdateNotice, UpdatePreview } from "./update-preview";
import { GitBashSection, type GitBashState } from "./git-bash-section";
import { TerminalSection, type TerminalState } from "./terminal-section";
import { CommandEntrySection } from "./command-entry-section";
import { ComponentSection } from "./components/component-row";
import { ReportSection } from "./report-section";
import { useDesktopUpdate } from "./use-desktop-update";
import { Label } from "./components/ui/label";
import { openUrl } from "@tauri-apps/plugin-opener";
import { ARTIFACT_FIELDS, ARTIFACT_LANGUAGES, RESPONSE_LANGUAGES, artifactPolicyFor, artifactPreset, catalogChangeSummary, type ArtifactLanguage } from "./control-state";
import { cancelConfig, configFailure, configPending, currentAppView, enqueueConfig, installationReady, runRuntimeOperation, heldCatalog as heldCatalogOf, providerName, runConfig, useAppView, useAppViewFailure, type ConfigKind, type ConfigResult } from "./app-view";
import { DetailsPopover } from "./control-result";
import { useApi } from "./api/context";
import type { WarmView } from "./warm-runtime";
import { Switch } from "./components/ui/switch";
import { listen } from "@tauri-apps/api/event";
import jouzuIcon from "./assets/jouzu.svg";
import { useEffect, useMemo, useState, useRef, type ReactNode } from "react";
import { invoke } from "@tauri-apps/api/core";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { Input } from "./components/ui/input";
import { getVersion } from "@tauri-apps/api/app";
import { open, confirm } from "@tauri-apps/plugin-dialog";
import { FolderOpen, Search, X, ArrowUpRight, Settings, Languages, KeyRound, SlidersHorizontal, RefreshCw, LoaderCircle, Minus, Maximize2, Minimize2, Plus, Copy, Check, Wrench, Palette, Globe, Users } from "lucide-react";
import { WebAccessSection, webAccessTitle } from "./web-access-section";
import { Dialog, DialogContent, DialogTitle, DialogDescription, DialogClose } from "./components/ui/dialog";
import { Tabs, TabsList, TabsTrigger, TabsContent } from "./components/ui/tabs";
import { ScrollArea } from "./components/ui/scroll-area";
import { Card, CardHeader, CardTitle, CardContent, CardDescription } from "./components/ui/card";
import { Select, SelectTrigger, SelectValue, SelectContent, SelectItem } from "./components/ui/select";
import { Button } from "./components/ui/button";
import { JouzuLoader } from "./components/ui/jouzu-loader";
import { Progress } from "./components/ui/progress";
import { catalogReview, configFailureText, installationFailureText, messages, locales, resolveLocale, withProviderNames, type Locale } from "./i18n";
import { ChatTextProvider, chatTexts, explain } from "./chat-text";
import { type Workspace } from "./history";
import { parseDiagnostics, type Diagnostics } from "./diagnostics";
import { copyText } from "./secure-context";
interface ShellState { platform: "windows" | "macos" | "linux"; recent: Workspace[]; ready: boolean; bash: boolean; bundled_git: boolean }
interface Components { development: boolean; desktopUpdaterConfigured?: boolean; build?: string; commit?: string }
type Theme = "dark" | "light" | "system";

export function App() {
  const api = useApi();
  const native = api.capabilities.native;
  const [locale, setLocale] = useState<Locale>(() => resolveLocale(localStorage.getItem("jouzu.ui.language") ?? navigator.language));
  const [theme, setTheme] = useState<Theme>(() => {
    const saved = localStorage.getItem("jouzu.ui.theme");
    return saved === "light" || saved === "system" ? saved : "dark";
  });
  useEffect(() => {
    localStorage.setItem("jouzu.ui.theme", theme);
    const media = window.matchMedia("(prefers-color-scheme: light)");
    const apply = () => {
      const light = theme === "light" || (theme === "system" && media.matches);
      document.documentElement.classList.toggle("light", light);
      document.documentElement.style.colorScheme = light ? "light" : "dark";
    };
    apply();
    if (theme !== "system") return;
    media.addEventListener("change", apply);
    return () => media.removeEventListener("change", apply);
  }, [theme]);
  // Provider names are the runtime's (provider report), never the app's own;
  // before the report there is none (see `providersKnown`).
  const shisaName = providerName(useAppView()?.providers, "shisa");
  const t = useMemo(() => withProviderNames(messages[locale], shisaName), [locale, shisaName]);
  const review = catalogReview[locale];
  const [activePath, setActivePath] = useState<string | null>(null);
  const [newSession, setNewSession] = useState(true);
  const [maximized, setMaximized] = useState(false);
  const [sessionRevision, setSessionRevision] = useState(0);
  const [chatBusy, setChatBusy] = useState(false);
  // The entry session connects behind the same loader the app starts with; after
  // that first connect, a session switch shows the chat's own "Starting session…".
  const [entryBooting, setEntryBooting] = useState(false);
  const [entryWarm, setEntryWarm] = useState<WarmView | null>(null);
  const [bootNow, setBootNow] = useState(() => Date.now());
  const retryEntryWarm = useRef<() => void>(() => {});
  useEffect(() => {
    if (!entryBooting || entryReady.current) return;
    const timer = window.setInterval(() => setBootNow(Date.now()), 1000);
    return () => window.clearInterval(timer);
  }, [entryBooting]);
  const entryReady = useRef(false);
  const [restartPending, setRestartPending] = useState(false);
  // Configuration and its operations are the host's (AppView): this window renders
  // them and sends commands, and keeps no copy or queue of its own.
  const appView = useAppView();
  const setup = appView?.settings ?? null;
  const pending = (...kinds: ConfigKind[]) => configPending(appView, kinds);
  // A request the host refused outright (an invalid field) has no result in the
  // snapshot; it is shown on the same card as a failed result.
  const [refused, setRefused] = useState<Partial<Record<ConfigKind, ConfigResult>>>({});
  const [dismissed, setDismissed] = useState<string | null>(null);
  async function configure(kind: ConfigKind, body: Record<string, unknown> = {}): Promise<boolean> {
    setRefused(current => ({ ...current, [kind]: undefined }));
    try { return (await runConfig(kind, body)).ok; }
    catch (failure) {
      // The host's own reason for refusing the request (a field it does not accept): the original text.
      const text = failure instanceof Error ? failure.message : String(failure);
      setRefused(current => ({ ...current, [kind]: { operationId: `refused-${Date.now()}`, ok: false, code: "config-invalid", params: {}, text, provider: typeof body.provider === "string" ? body.provider : null, finishedAt: new Date().toISOString() } }));
      return false;
    }
  }
  /**
   * The failure of a card's own operations, shown on that card only. A card
   * that shows one provider at a time (`provider`) shows only that provider's.
   */
  const configNotice = (kinds: ConfigKind[], provider?: string) => {
    const failure = kinds
      .flatMap(kind => [configFailure(appView, [kind]), refused[kind]].filter((item): item is ConfigResult => !!item && item.operationId !== dismissed && (provider === undefined || !item.provider || item.provider === provider)).map(result => ({ kind, result })))
      .sort((a, b) => b.result.finishedAt.localeCompare(a.result.finishedAt))[0];
    if (!failure) return null;
    const { kind, result } = failure;
    return <NoticeRow alert={{ id: `config-${result.operationId}`, level: "error", text: configFailureText(t, kind, result.code), details: result.text ?? undefined, actions: [], dismiss: () => setDismissed(result.operationId) }} />;
  };
  /**
   * A card's failure laid over the top of that card (its title), so it appearing
   * or clearing never moves the card's controls or anything below (#147).
   */
  const cardNotice = (kinds: ConfigKind[], provider?: string) => {
    const notice = configNotice(kinds, provider);
    return notice ? <div className="absolute inset-x-3 top-3 z-10 rounded-lg bg-background shadow-lg">{notice}</div> : null;
  };
  // Each card waits only for its own operations; nothing else is disabled.
  const shisaBusy = pending("shisa-login", "shisa-logout", "refresh-catalogs");
  const connectionBusy = pending("provider-key", "provider-remove", "provider-oauth", "custom-provider", "custom-provider-remove", "default-model");
  const environmentBusy = pending("environment");
  const languageBusy = pending("language");
  const catalogRefreshing = pending("refresh-catalogs");
  const catalogDeciding = pending("catalog-accept", "catalog-reject");
  // A held revision waits for the person; nothing is applied until they decide.
  // Escape closes the dialog and keeps it held; the next refresh shows it again.
  const [heldClosed, setHeldClosed] = useState<string | null>(null);
  const heldReport = heldCatalogOf(appView);
  const heldCatalog = heldReport && heldReport.operationId !== heldClosed ? heldReport.held : null;
  const catalogAttempted = useRef(false);

  useEffect(() => { document.documentElement.lang = locale; localStorage.setItem("jouzu.ui.language", locale); }, [locale]);
  const [state, setState] = useState<ShellState | null>(null);
  // An app-level failure is shown where it happened: settings in the settings
  // window (and the setup page), folder actions with the folder list. Never a
  // floating banner; the technical text stays behind Details.
  const [error, setError] = useState<{ place: "settings" | "folders"; text: string; details?: string } | null>(null);
  const fail = (place: "settings" | "folders", failure: unknown) => setError({ place, ...explain(chatTexts[locale], failure, t.error) });
  // Failures nobody can act on (a window button, a copy, an event subscription) go to the log only.
  const quiet = (failure: unknown) => console.warn("[jouzu]", describeError(failure));
  // A settings snapshot this window cannot read is a settings failure, shown there.
  const appViewFailure = useAppViewFailure();
  useEffect(() => { if (appViewFailure) fail("settings", appViewFailure); }, [appViewFailure]);
  const errorNotice = (place: "settings" | "folders") => error?.place === place
    ? <NoticeRow alert={{ id: `app-${place}`, level: "error", text: error.text, details: error.details, actions: [], dismiss: () => setError(null) }} />
    : null;
  /**
   * Settings-wide failures (an action outside any card, or settings that could
   * not be read) in the given frame. The frame is laid over the page, so the
   * failure appearing or clearing never moves what is under it (ui-layer §1, §8).
   */
  const settingsNotices = (frame: string, ...kinds: ConfigKind[]) => {
    // Settings that could not be read come first: every card waits for them,
    // and what failed because of it is not reported beside it. One at a time.
    const notice = (!setup && configFailure(appView, ["status"]) ? configNotice(["status"]) : null)
      ?? (kinds.length ? configNotice(kinds) : null)
      ?? (error?.place === "settings" ? errorNotice("settings") : null);
    return notice ? <div className={`absolute z-10 rounded-lg bg-background shadow-lg ${frame}`}>{notice}</div> : null;
  };
  const [operation, setOperation] = useState<"choosing" | "launching" | "preparing" | "saving" | null>(null);
  const [version, setVersion] = useState<string | null>(null);
  const [diagnostics, setDiagnostics] = useState<Diagnostics | null>(null);
  const [components, setComponents] = useState<Components | null>(null);
  const updater = useDesktopUpdate(components?.desktopUpdaterConfigured === true);
  const [settingsTab,setSettingsTab] = useState("providers");
  // Where a header jump lands in the System list: the row that has something waiting.
  const [updateFocus,setUpdateFocus] = useState<number | null>(null);
  // A machine whose console host draws the interface incorrectly is told so, and the fix is one step away.
  const [repair, setRepair] = useState<{ error: string | null } | null>(null);
  const [sort, setSort] = useState(() => localStorage.getItem("jouzu.folder.sort") ?? "added");
  const [connectionMode, setConnectionMode] = useState<"builtin" | "custom">("builtin");
  const [providerQuery, setProviderQuery] = useState("");
  const [addingConnection, setAddingConnection] = useState(false);
  const [providersRechecking, setProvidersRechecking] = useState(false);
  const [query, setQuery] = useState("");
  // The runtime installation is the host's (ADR 0029): the prepare page and the
  // Settings rows render it, and nothing here keeps a copy.
  const installation = appView?.installation ?? null;
  const runtimeReady = installationReady(appView);
  const installBusy = installation?.state === "installing" || !!installation?.operation;
  const [installAsked, setInstallAsked] = useState<string | null>(null);
  async function runtimeOperation(action: "install" | "update" | "repair") {
    setInstallAsked(null);
    try { await runRuntimeOperation(action); }
    catch (failure) { setInstallAsked(describeError(failure)); }
  }
  // A sign-in waiting for the person, as the host reports the running operation.
  const running = appView?.config.running ?? null;
  const runningDevice = running?.device;
  const device = runningDevice && (!runningDevice.provider || runningDevice.provider === "shisa") ? runningDevice : null;
  const providerDevice = runningDevice?.provider && runningDevice.provider !== "shisa" ? { ...runningDevice, provider: runningDevice.provider } : null;
  const cancelRunning = () => { if (running) void cancelConfig(running.operationId).catch(error => quiet(error)); };
  useEffect(() => {
    if (!native) return;
    let disposed = false;
    const window = getCurrentWindow();
    const sync = () => { void window.isMaximized().then(value => { if (!disposed) setMaximized(value); }).catch(() => {}); };
    sync();
    const unlisten = window.onResized(sync);
    return () => { disposed = true; void unlisten.then(remove => remove()).catch(() => {}); };
  }, []);
  useEffect(() => {
    if (!native) return;
    const unlisten = listen("new-session", () => setNewSession(true));
    return () => { void unlisten.then(remove => remove()).catch(() => {}); };
  }, []);
  const [envRows, setEnvRows] = useState<{name:string;value:string;enabled:boolean}[]>([]);
  const [editingEnv, setEditingEnv] = useState<number | null>(null);
  const [envLoaded, setEnvLoaded] = useState(false);
  async function readEnvironment() {
    try { setEnvRows(await api.settings.environment.read()); setEnvLoaded(true); setEditingEnv(null); }
    catch (error) { fail("settings", error); }
  }
  async function saveEnvironment() {
    if (await configure("environment", { entries: envRows })) setEditingEnv(null);
  }
  const [custom, setCustom] = useState({provider:"",url:"",model:"",edit:false,imageInput:false,contextWindow:32768,maxTokens:4096});
  const [provider, setProvider] = useState("");
  const [token, setToken] = useState("");
  const [settingsOpen, setSettingsOpen] = useState(false);
  // The runtimes' model list for the current configuration (what they can run):
  // the default-model choices, and whether any model is set up at all. The host
  // publishes it with AppView after every configuration change once a runtime
  // started with that change answered; until then it is `updating` and nothing
  // is decided from an older list.
  const modelsView = appView?.models;
  const runtimeModels = modelsView?.state === "ready" ? modelsView.list : null;
  // There is no setup wizard: a missing runtime auto-prepares, and the model
  // page shows only while the runtime reports that it has no model at all.
  const needsSetup = runtimeModels !== null && runtimeModels.length === 0;
  // Whether a model is set up is unknown until the runtimes first answered: a
  // chat shown before that could be sent from with no model at all (#276).
  const modelsAnswered = useRef(false);
  if (runtimeModels !== null) modelsAnswered.current = true;
  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if ((event.ctrlKey || event.metaKey) && event.key === ",") {
        event.preventDefault();
        setSettingsOpen(true);
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, []);
  const [notice, setNotice] = useState<"requested" | "removed" | null>(null);
  const busy = operation !== null;
  // Jouzu's language settings live in its localization.json, shared with Jouzu in a
  // terminal. A file Jouzu refuses to read is never overwritten from here either.
  const language = setup?.language;
  const languageWritable = !!language && language.status !== "invalid" && language.status !== "future";
  const artifactChoice = language ? artifactPreset(language.artifactPolicy.effective) : "default";
  const [firstRunReply, setFirstRunReply] = useState<string | null>(null);
  function chooseLocale(value: Locale) {
    setLocale(value);
    if (language && languageWritable && language.uiLocale.requested !== value) void configure("language", { uiLocale: value });
  }
  // A display language saved on the Jouzu side is the shared choice; "auto" leaves the app's own.
  const savedUiLocale = language?.uiLocale.source === "config" ? language.uiLocale.requested : null;
  useEffect(() => { if (savedUiLocale && savedUiLocale in locales) setLocale(savedUiLocale as Locale); }, [savedUiLocale]);
  const busyRef = useRef(busy);
  busyRef.current = busy;
  const listRef = useRef<HTMLDivElement>(null);
  const [dragging, setDragging] = useState(false);
  async function addFolders(paths: string[]) {
    setOperation("saving"); setError(null);
    try {
      await api.workspaces.add(paths);
      setQuery("");
      await refresh();
      if (paths.length && !activePath) setActivePath(paths[0]);
    }
    catch (error) { fail("folders", error); }
    finally { setOperation(null); }
  }
  useEffect(() => {
    if (!native) return;
    let disposed = false;
    const subscription = getCurrentWindow().onDragDropEvent(event => {
      const payload = event.payload;
      if (payload.type === "leave") { setDragging(false); return; }
      const rect = listRef.current?.getBoundingClientRect();
      const x = payload.position.x / window.devicePixelRatio;
      const y = payload.position.y / window.devicePixelRatio;
      const inside = !!rect && x >= rect.left && x <= rect.right && y >= rect.top && y <= rect.bottom;
      setDragging(inside && payload.type !== "drop");
      if (payload.type === "drop" && inside && !busyRef.current && !settingsOpen) void addFolders(payload.paths);
    });
    subscription.then(unlisten => { if (disposed) unlisten(); }).catch(error => quiet(error));
    return () => { disposed = true; subscription.then(unlisten => unlisten()).catch(() => {}); };
  }, [settingsOpen]);
  // Only a runtime update needs new session processes; configuration changes
  // reach new sessions through the host's warm runtime (live ones wait for G2).
  function requestSessionRestart() {
    if (chatBusy) setRestartPending(true);
    else setSessionRevision(value => value + 1);
  }
  // When the installation becomes ready (a first install, an update, a repair):
  // a first run uses Core, as Jouzu's does: the interface language never
  // selects the Japanese-first profile. A profile already chosen is kept. A
  // runtime update is only visible to fresh session processes.
  const installedOnce = useRef<boolean | null>(null);
  useEffect(() => {
    if (!appView) return;
    const previous = installedOnce.current;
    installedOnce.current = runtimeReady;
    if (previous !== false || !runtimeReady) return;
    requestSessionRestart();
    void (async () => {
      const read = await runConfig("status");
      if (read.ok && currentAppView()?.settings?.profile === null) await configure("profile", { profile: "core" });
    })();
  }, [runtimeReady, appView === null]);
  async function openDeviceUrl(value: string) {
    // Only the two documented sign-in origins may reach the system browser.
    const url = new URL(value);
    const shisa = url.origin === "https://platform.shisa.ai" && url.pathname === "/connect";
    const openai = url.origin === "https://auth.openai.com";
    if ((!shisa && !openai) || url.username || url.password) throw new Error(t.loginUrl);
    await openUrl(url.href);
  }
  function openUpdatePanel() {
    // A waiting update is not a question to re-ask: the header opens the System list on the row that has it.
    // An older Stable offer is not an update and must not claim the header's attention.
    setUpdateFocus(installation?.state === "update-required" ? 0 : updater.version && !updater.downgrade ? 1 : null);
    setSettingsTab("system");
    setSettingsOpen(true);
  }
  const [statusCopied, setStatusCopied] = useState(false);
  async function copyStatusError(text: string) {
    try {
      await copyText(text);
      setStatusCopied(true); setTimeout(() => setStatusCopied(false), 2000);
    } catch (error) { quiet(error); }
  }
  useEffect(() => { if (!notice) return; const timer = setTimeout(() => setNotice(null), 4000); return () => clearTimeout(timer); }, [notice]);
  useEffect(() => { if (!settingsOpen) return; if (!setup && !pending("status")) void enqueueConfig("status").catch(error => quiet(error)); void readEnvironment(); }, [settingsOpen]);
  const workspaceState = (recent: unknown[]): ShellState => ({
    platform: navigator.userAgent.includes("Windows") ? "windows" : navigator.userAgent.includes("Mac") ? "macos" : "linux",
    recent: recent as unknown as Workspace[], ready: true, bash: false, bundled_git: false,
  });
  // The workspace list is host data like everything else; the shell no longer provides it.
  const refresh = async () => setState(workspaceState((await api.workspaces.list()) ?? []));
  const loadComponents = () => invoke<Components>("component_versions")
    .then(setComponents)
    .catch(error => fail("settings", error));
  // Diagnostics are separate from the app state: a missing record must not fail the window.
  const refreshDiagnostics = async () => {
    try { setDiagnostics(parseDiagnostics(await invoke<unknown>("diagnostics"))); }
    catch { setDiagnostics(null); }
  };
  useEffect(() => {
    // One data source: the host API. Native-only work below stays behind the
    // capability flag rather than a second boot path.
    void (async () => {
      try {
        const recent = (await api.workspaces.list()) ?? [];
        const platform = navigator.userAgent.includes("Windows")
          ? "windows"
          : navigator.userAgent.includes("Mac")
            ? "macos"
            : "linux";
        setState({ platform, recent: recent as unknown as Workspace[], ready: true, bash: false, bundled_git: false });
      } catch (error) {
        fail("folders", error);
      }
    })();
    if (api.capabilities.native) {
      void refreshDiagnostics();
      getVersion().then(setVersion).catch(error => fail("settings", error));
      void loadComponents();
    }
  }, []);
  // When the window's code first runs: the gap from host start to here is the webview's.
  useEffect(() => { api.runtime.mark?.("ui.boot"); }, []);
  const initialWorkspaceChosen = useRef(false);
  useEffect(() => {
    if (initialWorkspaceChosen.current || activePath || !state) return;
    const saved = localStorage.getItem("jouzu.chat.workspace");
    const first = state.recent.find(item => item.path === saved)?.path ?? state.recent[0]?.path;
    if (first) { initialWorkspaceChosen.current = true; setActivePath(first); }
  }, [state, activePath]);
  useEffect(() => {
    if (activePath) localStorage.setItem("jouzu.chat.workspace", activePath);
  }, [activePath]);
  // A signed-in account supplies models through Jouzu's published catalog. The runtime's
  // own terminal build refreshes it at startup; in RPC mode it does not (runtime G1), so
  // the desktop asks once per launch and when the person asks. A held revision waits for
  // the person's decision in the catalog dialog.
  async function refreshModelCatalog(force = false) {
    if (catalogAttempted.current && !force) return;
    catalogAttempted.current = true;
    // A held revision shows in the dialog from this refresh's result. Live
    // sessions keep the models they started with until the runtime can reload (G2).
    await configure("refresh-catalogs");
  }
  /** Apply or discard the held revision the dialog is showing. Escape keeps it held. */
  async function decideHeldCatalog(choice: "accept" | "reject") {
    if (!heldCatalog || catalogDeciding) return;
    await configure(choice === "accept" ? "catalog-accept" : "catalog-reject", { revision: heldCatalog.revision, digest: heldCatalog.digest, ...(heldCatalog.sourceId ? { sourceId: heldCatalog.sourceId } : {}) });
  }
  // Once per launch, as above.
  useEffect(() => {
    if (!setup?.account.signedIn) return;
    void refreshModelCatalog();
    // refreshModelCatalog is stable for this purpose and self-gates with catalogAttempted.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [setup?.account.signedIn]);
  useEffect(() => {
    if (restartPending && !chatBusy) { setRestartPending(false); setSessionRevision(value => value + 1); }
  }, [restartPending, chatBusy]);
  async function repairConsole(): Promise<boolean> {
    setRepair({ error: null });
    try { await runRuntimeOperation("install"); setRepair(null); return true; }
    catch (failure) { setRepair({ error: String(failure) }); return false; }
  }
  async function launchTerminal(path: string) {
    if (!state?.ready) return;
    setOperation("launching"); setError(null); setNotice(null);
    try {
      if (needsSetup) return;
      setOperation("launching");
      // The console is drawn by the terminal Jouzu ships: a machine that does not
      // have that copy yet gets it before Jouzu starts, not instead of it.
      const terminal = installation?.tools?.terminal as TerminalState | null | undefined;
      if (terminal && !terminal.bundled && !(await repairConsole())) return;
      await invoke("launch_jouzu", { path });
      setNotice("requested");
      await refresh();
    } catch (error) { fail("folders", error); } finally { setOperation(null); }
  }
  async function chooseFolder() {
    setOperation("choosing"); setError(null);
    try {
      const path = await open({ directory: true, multiple: false, title: t.picker });
      if (typeof path === "string") { await addFolders([path]); setActivePath(path); }
    } catch (error) { fail("folders", error); } finally { setOperation(null); }
  }
  async function forget(workspace: Workspace) {
    setOperation("saving"); setError(null);
    try {
      await api.workspaces.forget(workspace.id);
      const next = state?.recent.find(item => item.id !== workspace.id)?.path ?? null;
      if (activePath === workspace.path) setActivePath(next);
      await refresh();
      setNotice("removed");
    } catch (error) { fail("folders", error); } finally { setOperation(null); }
  }
  const recent = state?.recent.filter(item => item.path.toLocaleLowerCase().includes(query.toLocaleLowerCase())) ?? [];
  if (sort === "name") recent.sort((a,b) => a.path.replaceAll(String.fromCharCode(92), "/").split("/").at(-1)!.localeCompare(b.path.replaceAll(String.fromCharCode(92), "/").split("/").at(-1)!, locale));
  if (sort === "path") recent.sort((a,b) => a.path.localeCompare(b.path, locale));
  const development = components?.development ?? import.meta.env.DEV;
  const inlineProviders = !settingsOpen;
  // Every provider fact here is the runtime's, from the provider report: the
  // same names and states the model picker and the Tools card show.
  const reported = appView?.providers;
  // Until a runtime has reported its providers there is no provider to show and
  // no name to show it by: the page says the report is on its way, or why it is
  // not, and offers Check again (a new configuration generation).
  const providersKnown = !!reported?.list.length;
  const providersWaiting = reported?.state === "unavailable"
    ? <div role="status" data-providers-state="unavailable" className="space-y-3 text-sm text-muted-foreground"><p>{t.providersUnavailable}</p>{reported.reason && <details className="text-[11px]"><summary className="cursor-pointer">{t.details}</summary>{reported.reason}</details>}<Button variant="outline" disabled={providersRechecking} onClick={() => { setProvidersRechecking(true); api.tools.refresh().catch(error => fail("settings", error)).finally(() => setProvidersRechecking(false)); }}>{t.providersCheckAgain}</Button></div>
    : <p role="status" data-providers-state="checking" className="flex items-center gap-2 text-sm text-muted-foreground"><LoaderCircle className="size-4 animate-spin" aria-hidden="true" />{t.providersChecking}</p>;
  const providerInfo = reported?.list.find(item => item.id === provider);
  const providerOauth = connectionMode === "builtin" && !!providerInfo?.oauth;
  const providerSignedIn = providerInfo?.credential === "oauth";
  // A credential saved here (auth.json), which Remove deletes.
  const providerSaved = (id: string) => reported?.list.some(item => item.id === id && item.configured && item.source === "stored") ?? false;
  // What the provider said to the latest reply: a stored sign-in it refused is not "connected".
  // The Shisa.AI sign-in is the credential of every runtime provider the account lists.
  const shisaRefused = setup?.account.signedIn ? (setup.account.providers ?? ["shisa"]).map(id => appView?.providerAuth?.[id]).find(Boolean) : undefined;
  // A connection this app added (or one written in models.json by hand) can be
  // removed with its key. The default model's connection cannot: another default
  // is chosen first, so no runtime starts on a model that is gone (#171).
  const editedConnection = connectionMode === "custom" ? (custom.edit ? custom.provider : "") : provider;
  const removableConnection = editedConnection && setup?.customProviders.some(item => item.id === editedConnection)
    ? { id: editedConnection, isDefault: setup.defaultProvider === editedConnection }
    : null;
  // Shisa is an account, not a provider credential. Its saved key is shown by
  // the Shisa.AI card and must not appear again as a phantom provider row.
  // A connection the user wrote (models.json) is named by the id they gave it
  // until the runtime lists it; it stays here so a broken one can be removed.
  const connectionName = (id: string) => providerName(reported, id) ?? setup?.customProviders.find(item => item.id === id)?.id;
  const otherProviders = setup ? [...new Set([...(reported?.list ?? []).filter(item => providerSaved(item.id)).map(item => item.id), ...setup.customProviders.map(c => c.id)])].filter(id => id !== "shisa") : [];
  const providerBadge = (id: string) => {
    const fact = reported?.list.find(item => item.id === id);
    if (appView?.providerAuth?.[id] || fact?.credential === "refused") return { refused: true, text: t.credentialRefused };
    if (fact?.credential === "oauth") return { refused: false, text: t.credentialSignedIn };
    return { refused: false, text: providerSaved(id) ? t.credentialSaved : t.configuredNoKey };
  };
  const providerApiKey = providerInfo?.apiKey !== false;
  const providerContent = !providersKnown ? providersWaiting : <div className="space-y-4">                  {(inlineProviders || !addingConnection) && <>{shisaName && <Card className={inlineProviders ? "gap-3 rounded-none border-0 bg-transparent p-0 shadow-none" : "border-border gap-4 py-5 shadow-none"}><CardHeader className={inlineProviders ? "px-0" : undefined}><CardTitle>{shisaName}</CardTitle><CardDescription>{device ? t.waitingAuthorization : shisaRefused ? <span className="flex items-center gap-2 text-destructive" data-provider-refused="shisa">{t.shisaRefused}<DetailsPopover details={shisaRefused.text} side="bottom" /></span> : setup?.account.signedIn ? t.shisaConnected : t.shisaHint}</CardDescription></CardHeader><CardContent className={inlineProviders ? "space-y-3 px-0" : "space-y-3"}>{cardNotice(["shisa-login", "shisa-logout", "refresh-catalogs"])}{!device && setup?.account.revocation === "unconfirmed" && <p role="status" className="text-sm text-muted-foreground">{t.signOutUnconfirmed}</p>}{!device && <div className="flex flex-wrap justify-end gap-2">{setup?.account.signedIn && <Button variant="outline" disabled={shisaBusy || !setup} onClick={() => void refreshModelCatalog(true)}><RefreshCw className={catalogRefreshing ? "animate-spin" : undefined} />{t.refreshModels}</Button>}{shisaRefused && <Button disabled={shisaBusy || !setup} onClick={() => void configure("shisa-login")}>{t.signIn}</Button>}<Button variant={shisaRefused ? "outline" : "default"} disabled={shisaBusy || !setup} onClick={() => void configure(setup?.account.signedIn ? "shisa-logout" : "shisa-login")}>{setup?.account.signedIn ? t.signOut : t.signIn}</Button></div>}{device && <div className="space-y-3"><Input readOnly aria-label={t.loginUrl} value={device.url} onFocus={event => event.target.select()} /><Input readOnly aria-label={t.deviceCode} value={device.code} onFocus={event => event.target.select()} /><p className="text-xs text-muted-foreground">{t.loginHint}</p><div className="flex items-center justify-end gap-2"><Button variant="outline" onClick={() => cancelRunning()}>{t.cancel}</Button><Button onClick={async () => { try { const url = new URL(device.url); if (url.origin !== "https://platform.shisa.ai" || url.pathname !== "/connect" || url.username || url.password) throw new Error(t.loginUrl); await openUrl(url.href); } catch (error) { fail("settings", error); } }}><ArrowUpRight />{t.openBrowser}</Button></div></div>}</CardContent></Card>}
                  {!inlineProviders && <>                  <Card className="border-border gap-4 py-5 shadow-none"><CardHeader><CardTitle>{t.connections}</CardTitle></CardHeader><CardContent className="space-y-2">{reported?.state === "unavailable" && <p role="status" data-providers-state="unavailable" className="text-sm text-muted-foreground" title={reported.reason}>{t.providersUnavailable}</p>}{!!setup && otherProviders.length > 5 && <Input aria-label={t.searchProviders} placeholder={t.searchProviders} value={providerQuery} onChange={event => setProviderQuery(event.target.value)} />}{!addingConnection && setup && otherProviders.filter(id => `${id} ${connectionName(id) ?? ""}`.toLowerCase().includes(providerQuery.toLowerCase())).map(id => ({providerId:id})).map(c => <div key={c.providerId} className="flex items-center gap-2"><Button variant="outline" className="h-auto min-w-0 flex-1 justify-between gap-2 py-3" disabled={connectionBusy} onClick={() => { setProvider(c.providerId); setToken(""); const saved = setup?.customProviders.find(p => p.id === c.providerId); setConnectionMode(saved?.editable ? "custom" : "builtin"); setCustom(saved?.editable ? {provider:saved.id,url:saved.url,model:saved.model,edit:true,imageInput:saved.imageInput ?? false,contextWindow:saved.contextWindow ?? 32768,maxTokens:saved.maxTokens ?? 4096} : {provider:"",url:"",model:"",edit:false,imageInput:false,contextWindow:32768,maxTokens:4096}); setAddingConnection(true); }}><span>{connectionName(c.providerId)}</span>{providerBadge(c.providerId).refused ? <span className="text-xs text-destructive" data-provider-refused={c.providerId}>{providerBadge(c.providerId).text}</span> : <span className="text-xs text-muted-foreground">{providerBadge(c.providerId).text}</span>}</Button></div>)}<Button variant="outline" disabled={connectionBusy || !setup} onClick={() => { setProviderQuery(""); setProvider(""); setConnectionMode("builtin"); setCustom({provider:"",url:"",model:"",edit:false,imageInput:false,contextWindow:32768,maxTokens:4096}); setAddingConnection(true); }}><Plus />{t.addConnection}</Button></CardContent></Card></>}</>}
                  {(inlineProviders || addingConnection) && <section className={inlineProviders ? "space-y-3 border-t border-border pt-4" : "space-y-4 rounded-xl border border-border bg-card p-5"}><div className="flex items-center justify-between gap-3"><h3 className="text-sm font-semibold">{inlineProviders ? t.connections : custom.edit ? t.editConnection : t.addConnection}</h3>{!inlineProviders && <Button variant="ghost" disabled={connectionBusy} onClick={() => setAddingConnection(false)}>{t.backConnections}</Button>}</div><div className="space-y-4">
                  {cardNotice(["provider-key", "provider-remove", "provider-oauth", "custom-provider", "custom-provider-remove", "default-model"], connectionMode === "custom" ? custom.provider : provider)}<div className="space-y-2">{!inlineProviders && <Label>{t.service}</Label>}<ProviderPicker value={connectionMode === "custom" ? "__custom__" : provider} disabled={connectionBusy || custom.edit} label={t.service} placeholder={t.chooseService} searchLabel={t.searchProviders} empty={t.noResults} items={[...(reported?.list ?? []).map(item => ({ id: item.id, name: item.name })),{id:"__custom__",name:t.customProvider}]} onChange={value => { setToken(""); if(value === "__custom__") {setConnectionMode("custom");setProvider("");} else {setConnectionMode("builtin");setProvider(value);} }}/></div>

                  {connectionMode === "builtin" && provider &&
                  <div className="space-y-4 border-t border-border pt-4">

                    {provider && <>{providerOauth && <div className="space-y-3 rounded-lg border border-border p-3"><p className="text-sm text-muted-foreground">{providerInfo?.oauthName ?? t.oauthHint}</p>{providerSignedIn ? <div className="flex items-center justify-between gap-2"><span className="text-sm">{t.oauthConnected}</span><Button variant="outline" disabled={connectionBusy} onClick={() => void configure("provider-remove", { provider })}>{t.removeCredential}</Button></div> : <div className="flex justify-end"><Button disabled={connectionBusy} onClick={async () => { await configure("provider-oauth", { provider }); }}>{t.oauthSignIn}</Button></div>}{providerDevice?.provider === provider && <div className="space-y-3"><Input readOnly aria-label={t.loginUrl} value={providerDevice.url} onFocus={event => event.target.select()} />{providerDevice.code && <Input readOnly aria-label={t.deviceCode} value={providerDevice.code} onFocus={event => event.target.select()} />}<p className="text-xs text-muted-foreground">{t.loginHint}</p><div className="flex items-center justify-end gap-2"><Button variant="outline" onClick={() => cancelRunning()}>{t.cancel}</Button><Button onClick={async () => { try { await openDeviceUrl(providerDevice.url); } catch (error) { fail("settings", error); } }}><ArrowUpRight />{t.openBrowser}</Button></div></div>}</div>}{providerApiKey && <><Label>{t.apiKey}</Label><Input type="password" autoComplete="off" aria-label={t.apiKey} placeholder={t.apiKey} value={token} onChange={event => setToken(event.target.value)} /><div className="flex justify-end gap-2"><Button disabled={connectionBusy || !token.trim()} onClick={async () => { if (await configure("provider-key", { provider, token })) { setToken(""); setAddingConnection(false); } }}>{t.save}</Button>{providerSaved(provider) && <Button variant="outline" disabled={connectionBusy} onClick={() => void configure("provider-remove", { provider })}>{t.removeCredential}</Button>}</div></>}
                    <Label>{t.defaultModel}</Label><Select value={setup?.defaultProvider === provider ? setup.defaultModel : ""} onValueChange={model => void configure("default-model", { provider, model })}><SelectTrigger className="w-full" aria-label={t.defaultModel}><SelectValue placeholder={t.defaultModel} /></SelectTrigger><SelectContent>{(runtimeModels ?? []).filter(m => m.provider === provider).map(m => <SelectItem key={m.id} value={m.id}>{m.name}</SelectItem>)}</SelectContent></Select></>}
                  </div>}
                  {connectionMode === "custom" &&<div className="space-y-3 border-t border-border pt-4"><p className="text-sm text-muted-foreground">{t.customHint}</p><Label>{t.providerId}</Label><Input placeholder={t.providerId} aria-label={t.providerId} disabled={custom.edit} value={custom.provider} onChange={event => setCustom({...custom,provider:event.target.value})} /><Label>{t.endpoint}</Label><Input placeholder={t.endpoint} aria-label={t.endpoint} value={custom.url} onChange={event => setCustom({...custom,url:event.target.value})} /><Label>{t.modelId}</Label><Input placeholder={t.modelId} aria-label={t.modelId} value={custom.model} onChange={event => setCustom({...custom,model:event.target.value})} /><div className="flex items-center justify-between gap-3"><Label htmlFor="custom-image-input">{t.imageInput}</Label><Switch id="custom-image-input" checked={custom.imageInput} onCheckedChange={imageInput => setCustom(value=>({...value,imageInput}))} /></div><p className="text-xs text-muted-foreground">{t.imageInputHint}</p><Label>{t.contextWindow}</Label><Input type="number" min={1024} max={2000000} step={1024} aria-label={t.contextWindow} value={custom.contextWindow} onChange={event => setCustom(value=>({...value,contextWindow:Number(event.target.value)}))} /><p className="text-xs text-muted-foreground">{t.contextWindowHint}</p><Label>{t.maxOutput}</Label><Input type="number" min={1} max={custom.contextWindow} step={1} aria-label={t.maxOutput} value={custom.maxTokens} onChange={event => setCustom(value=>({...value,maxTokens:Number(event.target.value)}))} /><p className="text-xs text-muted-foreground">{t.maxOutputHint}</p><Label>{t.apiKey}</Label><Input type="password" autoComplete="off" aria-label={t.apiKey} placeholder={t.apiKey} value={token} onChange={event=>setToken(event.target.value)}/><div className="flex justify-end pt-1"><Button disabled={connectionBusy || !custom.provider || !custom.url || !custom.model} onClick={async () => { if (await configure("custom-provider", custom)) { setCustom(value=>({...value,edit:true})); if (token.trim() && !await configure("provider-key", { provider: custom.provider, token })) return; setToken("");setAddingConnection(false); } }}>{t.save}</Button></div></div>}
                  {removableConnection && <div className="flex items-center justify-end gap-2 border-t border-border pt-4">{removableConnection.isDefault && <span className="text-xs text-muted-foreground">{t.removeConnectionDefault}</span>}<Button variant="outline" className="text-destructive" disabled={connectionBusy || removableConnection.isDefault} onClick={async () => { if (!await confirm(t.removeConnectionConfirm.replace("{name}", removableConnection.id), { title: t.removeConnection, kind: "warning" })) return; if (await configure("custom-provider-remove", { provider: removableConnection.id })) { setToken(""); setAddingConnection(false); } }}>{t.removeConnection}</Button></div>}
                  </div></section>}
</div>;
  // One banner for every first-run screen. `fill` lets the banner take the height
  // that a prepare or loading page would otherwise leave empty. The look is the
  // approved prepare page: cyan wash, one glow, mark and wordmark.
  const onboardingBanner = (title: string, action?: ReactNode, intensity = 0.55, fill = false, pageHeading = false) => <div className={`relative flex ${fill ? "min-h-0 flex-1" : "min-h-56 shrink-0"} items-center justify-center overflow-hidden border-b border-border bg-gradient-to-b from-primary/25 via-primary/5 to-background px-6`}>
    <div className="pointer-events-none absolute -top-32 size-[28rem] rounded-full bg-primary/20 blur-3xl transition-opacity duration-700 animate-[jouzu-glow_9s_ease-in-out_infinite]" style={{ opacity: intensity }} aria-hidden="true" />
    <div className="relative flex flex-col items-center gap-3 text-center">
      <img src={jouzuIcon} alt="" draggable={false} className="size-20 drop-shadow-lg" />
      <p className="text-2xl font-semibold tracking-tight">Jouzu Desktop</p>
      <h1 data-slot={pageHeading ? "page-heading" : undefined} className="text-sm font-normal text-muted-foreground">{title}</h1>
    </div>
    {action && <div className="absolute right-6 top-6">{action}</div>}
  </div>;
  // The first-run pages have no titlebar of their own; without these a loading
  // window cannot be closed.
  const firstRunControls = <div className="fixed right-2 top-2 z-50 flex items-center gap-1">{api.capabilities.native && <>
    <Button variant="ghost" aria-label={t.minimize} title={t.minimize} onClick={() => getCurrentWindow().minimize().catch(error => quiet(error))}><Minus /></Button>
    <Button variant="ghost" aria-label={t.dismiss} title={t.dismiss} onClick={() => getCurrentWindow().close().catch(error => quiet(error))}><X /></Button>
  </>}</div>;
  // The one loading page: its title line says what is happening; a failure shows
  // below it with the detail to copy and a retry.
  // The step the host says the runtime start is at, and when it gives up (#269):
  // a long start is never a silent one.
  const warmStepText = (view: WarmView) => {
    const step = view.step === "prepare" ? t.warmPrepare : view.step === "process" ? t.warmProcess : view.step === "loading" ? t.warmLoading : view.step === "session" ? t.warmSession : "";
    const limit = typeof view.limitMs === "number" && view.limitMs > 0 ? t.warmLimit.replace("{s}", String(Math.round(view.limitMs / 1000))) : "";
    return [step, limit].filter(Boolean).join(" · ") || undefined;
  };
  const loadingScreen = (title: string, failure?: { message: string; detail: string; onRetry: () => void }, detail?: string) => <main className="fixed inset-0 z-40 flex h-screen w-full flex-col overflow-hidden bg-background">
    {firstRunControls}
    {onboardingBanner(title, undefined, 0.7, true)}
    <section aria-label={title} className="flex shrink-0 flex-col items-center gap-4 px-6 pb-14 pt-8">
      <span role="status" aria-live="polite" className="sr-only">{title}</span>
      <Progress value={null} className="w-full max-w-xl" />
      {detail && !failure && <p className="text-center text-sm text-muted-foreground" data-testid="warm-step">{detail}</p>}
      {failure && <div className="flex w-full max-w-xl flex-col items-center gap-3"><p className="text-sm text-muted-foreground" role="alert">{failure.message}</p><div className="flex w-full items-center gap-2 rounded-lg border border-border bg-card py-2 pl-3 pr-1"><code className="select-text min-w-0 flex-1 truncate text-xs text-muted-foreground" title={failure.detail}>{failure.detail}</code><Button variant="ghost" className="shrink-0" aria-label={t.copy} title={t.copy} onClick={() => void copyStatusError(failure.detail)}>{statusCopied ? <Check className="text-primary" /> : <Copy />}</Button></div><Button onClick={failure.onRetry}>{t.retry}</Button></div>}
    </section>
  </main>;
  const connectingScreen = loadingScreen(t.connecting);
  // The prepare page renders the host's installation: its step, its real bytes,
  // and a failure with its reason and Retry. No choices.
  const step = installation?.state === "installing" ? installation.step ?? "" : "";
  const prepareError = installation?.state === "failed" ? installationFailureText(t, installation.error) ?? t.prepareFailed : installAsked;
  const downloaded = installation?.downloaded ?? 0;
  const total = installation?.total ?? null;
  const preparePercent = step === "node" && total ? Math.max(3, (downloaded / total) * 40) : step === "packages" ? 55 : step === "verify" ? 90 : step === "tools" ? 95 : 6;
  const prepareScreen = <main className="flex h-screen w-full flex-col overflow-hidden bg-background">
    {onboardingBanner(t.prepareTitle, undefined, 0.45 + preparePercent / 200, true)}
    <div className="flex shrink-0 justify-center px-6 pb-16 pt-8">
      <div className="w-full max-w-xl space-y-3">
        <div className="flex items-baseline justify-between"><span className="text-sm font-medium">{prepareError ? t.prepareFailed : step === "node" ? t.prepareNode : step === "packages" ? t.preparePackages : step === "verify" ? t.prepareVerify : step === "tools" ? t.prepareTools : t.prepareTitle}</span><span className="text-xs text-muted-foreground">{step === "node" && total ? `${Math.round(downloaded / 1048576)} / ${Math.round(total / 1048576)} MB` : ""}</span></div>
        <Progress value={step === "packages" && !prepareError ? null : preparePercent} className="h-2.5" />
        <div className="flex items-center justify-between gap-3 text-xs text-muted-foreground"><span className="break-all">{prepareError ? prepareError : t.prepareHint}</span>{prepareError && <Button variant="outline" onClick={() => void runtimeOperation(installation?.state === "failed" ? installation.action ?? "install" : "install")}>{t.retry}</Button>}</div>
      </div>
    </div>
  </main>;
  // Settings' interface and reply language controls; both are Jouzu's own settings (localization.json).
  const interfaceLanguageSelect = <Select value={locale} onValueChange={value => chooseLocale(value as Locale)}><SelectTrigger aria-label={t.language} className="w-full"><SelectValue /></SelectTrigger><SelectContent>{Object.entries(locales).map(([key,label]) => <SelectItem key={key} value={key}>{label}</SelectItem>)}</SelectContent></Select>;
  const replyLanguageField = <div className="space-y-2"><Label htmlFor="response-language">{t.responseLanguage}</Label>
                        <Select value={language?.responseLanguage.requested ?? "auto"} disabled={languageBusy || !languageWritable} onValueChange={value => void configure("language", { responseLanguage: value })}><SelectTrigger id="response-language" aria-label={t.responseLanguage} className="w-full"><SelectValue /></SelectTrigger><SelectContent>{RESPONSE_LANGUAGES.map(key => <SelectItem key={key} value={key}>{key === "auto" ? t.responseAuto : locales[key]}</SelectItem>)}</SelectContent></Select>
                        <p className="text-sm leading-relaxed text-muted-foreground">{t.responseLanguageHint}</p></div>;
  // First run asks the languages on their own page before connecting a model, in Jouzu's
  // order: the interface language, then the reply language, which suggests the interface
  // language until it is chosen. Nothing is saved until Continue saves both.
  const firstRunReplyValue = firstRunReply ?? locale;
  const languageSetupScreen = <main className="flex h-screen w-full flex-col overflow-hidden bg-background">
    {firstRunControls}
    {onboardingBanner(t.setupLanguage, undefined, 0.55, false, true)}
    <div className="flex min-h-0 flex-1 justify-center overflow-auto px-6 py-8">
      <div data-slot="page-body" className="onboarding-card relative m-auto w-full max-w-2xl rounded-2xl border border-border bg-card/70 p-6 shadow-[0_28px_70px_-40px_rgba(0,0,0,0.95)] backdrop-blur-sm sm:p-8">
        {settingsNotices("inset-x-6 top-6 sm:inset-x-8 sm:top-8", "language")}
        <p className="mb-6 text-sm leading-relaxed text-muted-foreground">{t.setupLanguageHint}</p>
        <div className="space-y-5">
          <div className="space-y-2"><Label htmlFor="first-run-interface">{t.language}</Label>
            <Select value={locale} disabled={languageBusy} onValueChange={value => setLocale(value as Locale)}><SelectTrigger id="first-run-interface" aria-label={t.language} className="w-full"><SelectValue /></SelectTrigger><SelectContent>{Object.entries(locales).map(([key,label]) => <SelectItem key={key} value={key}>{label}</SelectItem>)}</SelectContent></Select></div>
          <div className="space-y-2"><Label htmlFor="first-run-reply">{t.responseLanguage}</Label>
            <Select value={firstRunReplyValue} disabled={languageBusy} onValueChange={setFirstRunReply}><SelectTrigger id="first-run-reply" aria-label={t.responseLanguage} className="w-full"><SelectValue /></SelectTrigger><SelectContent>{RESPONSE_LANGUAGES.map(key => <SelectItem key={key} value={key}>{key === "auto" ? t.responseAuto : locales[key]}</SelectItem>)}</SelectContent></Select>
            <p className="text-sm leading-relaxed text-muted-foreground">{t.responseLanguageHint}</p></div>
        </div>
        <div className="mt-8 flex justify-end"><Button disabled={languageBusy} onClick={() => void configure("language", { uiLocale: locale, responseLanguage: firstRunReplyValue })}>{t.setupContinue}</Button></div>
      </div>
    </div>
  </main>;
  // Then the one remaining setup page: connecting a model.
  const modelSetupScreen = <main className="flex h-screen w-full flex-col overflow-hidden bg-background">
    {firstRunControls}
    {onboardingBanner(t.setupConnect, undefined, 0.55, false, true)}
    <div className="flex min-h-0 flex-1 justify-center overflow-auto px-6 py-8">
      <div data-slot="page-body" className="onboarding-card relative m-auto w-full max-w-2xl rounded-2xl border border-border bg-card/70 p-6 shadow-[0_28px_70px_-40px_rgba(0,0,0,0.95)] backdrop-blur-sm sm:p-8">
        {settingsNotices("inset-x-6 top-6 sm:inset-x-8 sm:top-8")}
        {providersKnown && <p className="mb-6 text-sm leading-relaxed text-muted-foreground">{t.setupHint}</p>}
        {providerContent}
      </div>
    </div>
  </main>;
  if (!appView && !appViewFailure) return connectingScreen;
  if (installation && installation.state !== "ready") return prepareScreen;
  // Only a first run asks: no saved language settings yet. A file Jouzu cannot read is not a first run.
  if (needsSetup && setup?.language?.status === "absent") return languageSetupScreen;
  if (needsSetup) return modelSetupScreen;
  return <ChatTextProvider value={chatTexts[locale]}><main aria-busy={busy || undefined} className="flex h-screen w-full flex-col overflow-hidden">
    <span role="status" aria-live="polite" className="sr-only">{busy || notice ? (operation === "preparing" ? t.preparing : operation === "launching" ? t.launching : operation === "choosing" ? t.choosing : operation === "saving" ? t.saving : notice ? t[notice] : null) : state && !state.ready ? t.repair : ""}</span>
    <header data-tauri-drag-region className="flex items-center justify-between border-b border-border px-4 py-2">
      <div className="absolute left-0 right-0 top-0 h-3" data-tauri-drag-region />
      <div className="pointer-events-none flex items-center gap-2"><img src={jouzuIcon} alt="" draggable={false} className="size-7" /><h1 className="min-w-16 flex-1 text-sm font-semibold tracking-tight">Jouzu</h1>{import.meta.env.DEV && <span className="rounded border border-amber-500/40 bg-amber-500/10 px-1.5 py-0.5 text-[10px] font-medium text-amber-600">DEV</span>}</div>
      <div className="pointer-events-none flex items-center gap-1 [&>*]:pointer-events-auto"><Dialog modal={false} open={settingsOpen} onOpenChange={value => { if (!value && device) cancelRunning(); if (!value) setUpdateFocus(null); setSettingsOpen(value); }}>
        {/* The dialog must stay open on an outside click and must not let the view behind it be used. A non-modal dialog keeps the background interactive, so shield it. */}
        {settingsOpen && <div aria-hidden="true" data-settings-shield className="fixed inset-0 z-40" onPointerDown={event => event.preventDefault()} onWheel={event => event.preventDefault()} />}
        <DialogContent showCloseButton={false} onInteractOutside={event => event.preventDefault()} onPointerDownOutside={event => event.preventDefault()} className="flex h-[min(560px,85dvh)] max-w-[calc(100%-2rem)] flex-col gap-0 overflow-hidden rounded-2xl border-border p-0 sm:max-w-3xl">
          {/* Over the top of the panel, beside the tabs, so showing or clearing it never moves them (#147). */}
          {settingsNotices("right-3 top-3 left-[calc(9rem+0.75rem)] sm:left-[calc(12rem+0.75rem)]")}
          <DialogDescription className="sr-only">{t.preferences}</DialogDescription>
          <Tabs value={settingsTab} onValueChange={setSettingsTab} orientation="vertical" className="min-h-0 flex-1 gap-0">
            <aside className="w-36 shrink-0 border-r border-border bg-muted/60 p-3 sm:w-48">
              <DialogTitle className="mb-5 flex items-center gap-2 px-2 pt-2 text-sm font-semibold"><Settings className="size-4" />{t.settings}<DialogClose asChild><Button variant="ghost" className="ml-auto size-7 shrink-0 p-0" aria-label={t.dismiss}><X className="size-4" /></Button></DialogClose></DialogTitle>
              <TabsList aria-label={t.settings} className="h-auto w-full items-stretch gap-1 bg-transparent p-0">
                <TabsTrigger value="providers" className="min-h-10 justify-start gap-2 px-3"><KeyRound className="size-4 shrink-0" aria-hidden="true" />{t.providers}</TabsTrigger>
                <TabsTrigger value="tools" className="min-h-10 justify-start gap-2 px-3"><Wrench className="size-4 shrink-0" aria-hidden="true" />{t.toolsTab}</TabsTrigger>
                <TabsTrigger value="collaboration" className="min-h-10 justify-start gap-2 px-3"><Users className="size-4 shrink-0" aria-hidden="true" />{t.collaborationTab}</TabsTrigger>
                <TabsTrigger value="appearance" className="min-h-10 justify-start gap-2 px-3"><Palette className="size-4 shrink-0" aria-hidden="true" />{t.appearance}</TabsTrigger>
                <TabsTrigger value="environment" className="min-h-10 justify-start gap-2 px-3"><SlidersHorizontal className="size-4 shrink-0" aria-hidden="true" />{t.environment}</TabsTrigger><TabsTrigger value="general" className="min-h-10 justify-start gap-2 px-3"><Languages className="size-4 shrink-0" aria-hidden="true" />{t.general}</TabsTrigger>
                {native && <TabsTrigger value="web-access" className="min-h-10 justify-start gap-2 px-3"><Globe className="size-4 shrink-0" aria-hidden="true" />{webAccessTitle(locale)}</TabsTrigger>}
                <TabsTrigger value="system" className="min-h-10 justify-start gap-2 whitespace-normal px-3 text-left"><RefreshCw className="size-4 shrink-0" aria-hidden="true" />{t.system}</TabsTrigger>
              </TabsList>
            </aside>
            <ScrollArea className="min-w-0 flex-1">
              <div className="px-5 pb-6 pt-14 sm:px-6">
                <TabsContent value="providers" className="m-0 space-y-4">
                  {providerContent}
                  
                </TabsContent>
                <TabsContent value="tools" className="m-0 space-y-4"><ToolsPanel onOpenProviders={() => setSettingsTab("providers")} /></TabsContent>
                <TabsContent value="collaboration" className="m-0 space-y-4"><CollaborationPanel /></TabsContent>
                <TabsContent value="environment" className="m-0 space-y-4"><Card className="border-border shadow-none"><CardHeader><CardTitle>{t.environment}</CardTitle><CardDescription>{t.envHint}</CardDescription></CardHeader><CardContent className="space-y-3">{cardNotice(["environment"])}
                  {envRows.map((row,index) => <div key={index} className="space-y-2 rounded-lg border border-border p-3"><div className="flex items-center gap-2">{editingEnv === index ? <Input aria-label={t.variableName} placeholder={t.variableName} value={row.name} disabled={environmentBusy} onChange={event => setEnvRows(rows => rows.map((r,i) => i === index ? {...r,name:event.target.value} : r))} /> : <span className="min-w-0 flex-1 truncate text-sm font-medium" title={row.name}>{row.name}</span>}<Button variant="ghost" disabled={environmentBusy} onClick={() => setEditingEnv(index)}>{t.editValue}</Button><Switch aria-label={t.enabled} checked={row.enabled} disabled={environmentBusy} onCheckedChange={enabled => setEnvRows(rows => rows.map((r,i) => i === index ? {...r,enabled} : r))} /><Button variant="ghost" disabled={environmentBusy} aria-label={t.deleteEntry} onClick={() => { setEnvRows(rows => rows.filter((_,i) => i !== index)); setEditingEnv(null); }}><X /></Button></div>{editingEnv === index && <Input type="password" autoComplete="off" aria-label={t.variableValue} placeholder={t.variableValue} value={row.value} disabled={environmentBusy} onChange={event => setEnvRows(rows => rows.map((r,i) => i === index ? {...r,value:event.target.value} : r))} />}</div>)}
                  <div className="flex gap-2"><Button variant="outline" disabled={!envLoaded || environmentBusy} onClick={() => { setEditingEnv(envRows.length); setEnvRows(rows => [...rows,{name:"",value:"",enabled:true}]); }}><Plus />{t.addEntry}</Button><Button className="ml-auto" disabled={!envLoaded || environmentBusy} onClick={saveEnvironment}>{t.save}</Button></div>
                </CardContent></Card></TabsContent>
                <TabsContent value="appearance" className="m-0 space-y-4">
                  <Card className="border-border shadow-none"><CardHeader><CardTitle>{t.appearance}</CardTitle><CardDescription>{t.appearanceHint}</CardDescription></CardHeader><CardContent>
                    <Select value={theme} onValueChange={value => setTheme(value as Theme)}><SelectTrigger aria-label={t.appearance} className="w-full"><SelectValue /></SelectTrigger><SelectContent><SelectItem value="system">{t.themeSystem}</SelectItem><SelectItem value="dark">{t.themeDark}</SelectItem><SelectItem value="light">{t.themeLight}</SelectItem></SelectContent></Select>
                  </CardContent></Card>
                </TabsContent>
                <TabsContent value="general" className="m-0 space-y-4">
                  <Card className="border-border shadow-none">{cardNotice(["language", "profile"])}<CardHeader><CardTitle>{t.language}</CardTitle><CardDescription>{t.languageHint}</CardDescription></CardHeader><CardContent>
                    {interfaceLanguageSelect}
                    <div className="mt-6 space-y-4 border-t border-border pt-5">
                      {replyLanguageField}
                      <div className="space-y-2"><Label htmlFor="artifact-language">{t.artifactLanguage}</Label>
                        <Select value={artifactChoice} disabled={languageBusy || !languageWritable} onValueChange={value => { if (value !== "custom") void configure("language", { artifactPolicy: artifactPolicyFor(value as "default" | ArtifactLanguage) }); }}><SelectTrigger id="artifact-language" aria-label={t.artifactLanguage} className="w-full"><SelectValue /></SelectTrigger><SelectContent>
                          <SelectItem value="default">{t.artifactDefault}</SelectItem>
                          {ARTIFACT_LANGUAGES.map(key => <SelectItem key={key} value={key}>{key === "preserve" ? t.artifactPreserve : key === "project" ? t.artifactProject : locales[key]}</SelectItem>)}
                          {artifactChoice === "custom" && language && <SelectItem value="custom" disabled>{`${t.artifactCustom} (${ARTIFACT_FIELDS.map(field => `${field}=${language.artifactPolicy.effective[field]}`).join(" ")})`}</SelectItem>}
                        </SelectContent></Select>
                        <p className="text-sm leading-relaxed text-muted-foreground">{t.artifactLanguageHint}</p></div>
                      <p className="text-sm leading-relaxed text-muted-foreground">{language && !languageWritable ? t.languageFileUnreadable : t.languageAppliesNew}</p>
                    </div>
                    <div className="mt-6 space-y-3 border-t border-border pt-5">
                      <div className="flex items-center justify-between gap-4"><Label htmlFor="japanese-first">{t.profile}</Label><Switch id="japanese-first" disabled={pending("profile") || !setup} checked={setup?.profile === "ja"} aria-describedby="japanese-first-description" onCheckedChange={enabled => void configure("profile", { profile: enabled ? "ja" : "core" })} /></div>
                      <p id="japanese-first-description" className="text-sm leading-relaxed text-muted-foreground">{t.profileHint}</p>
                      <p className="text-sm leading-relaxed text-muted-foreground">{t.profileOffHint}</p>
                    </div>
                  </CardContent></Card>

                </TabsContent>
                {native && <TabsContent value="web-access" className="m-0 space-y-4"><WebAccessSection locale={locale} openUrl={async url => { const target = new URL(url); if (target.protocol !== "http:" || target.hostname !== "127.0.0.1" || target.pathname !== "/pair" || target.username || target.password) throw new Error("Unexpected web access link"); await openUrl(target.href); }} confirm={message => confirm(message, { title: webAccessTitle(locale), kind: "warning" })} /></TabsContent>}
                <TabsContent value="system" className="m-0 space-y-4">
                  
                  <UpdatePreview locale={locale} focusIndex={updateFocus} live={{
                    phases:[installation?.state === "installing" ? 'installing' : installation?.state === "failed" ? 'error' : installation?.state === "update-required" ? 'available' : 'idle', updater.phase],
                    downgrade:[false, updater.downgrade],
                    versions:[installation?.version ?? t.unavailable, version ? (components?.commit && components.commit !== 'unknown' ? `${version} · ${components.commit} · ${components.build ?? ''}` : version) : t.unavailable],
                    targets:[installation?.state === "update-required" || (installation?.state === "failed" && installation.action === "update") ? installation.expectedVersion ?? null : null, updater.version],
                    progress:installation?.state === "installing" ? (installation.step === "node" && installation.total ? (installation.downloaded ?? 0) / installation.total * 100 : undefined) : updater.progress,
                    configured:[false,!!components?.desktopUpdaterConfigured],
                    errors:[installation?.state === "failed" ? installationFailureText(t, installation.error) : installAsked, updater.error],
                    notes:['',updater.notes ?? ''],
                    sources:['', ''],
                    channel: updater.channel && components?.desktopUpdaterConfigured ? { value: updater.channel, set: value => void updater.setChannel(value) } : undefined,
                    repair: !installation || installation.state === "ready" || installation.state === "installing" || import.meta.env.DEV ? undefined : { label: recoveryText[locale].action, run: () => { void (async () => {
                      if (!await confirm(recoveryText[locale].description, {title: recoveryText[locale].title, kind: "warning"})) return;
                      await runtimeOperation("repair");
                    })(); } },
                    check:()=>{if(installation?.state === "failed")void runtimeOperation(installation.action ?? "install");void updater.refresh();},
                    install:index=>{if(index===0)void runtimeOperation("update");else void updater.install();}
                  }}/>
                  {state?.platform === "windows" && <div className="rounded-lg border border-border"><GitBashSection locale={locale} state={(installation?.tools?.git ?? null) as GitBashState | null} busy={installBusy} error={installation?.state === "ready" ? installationFailureText(t, installation.error) ?? installAsked : installAsked} install={() => void runtimeOperation("install")} /><TerminalSection locale={locale} state={(installation?.tools?.terminal ?? null) as TerminalState | null} busy={installBusy} error={installation?.state === "ready" ? installationFailureText(t, installation.error) ?? installAsked : installAsked} install={() => void runtimeOperation("install")} /><CommandEntrySection locale={locale} /></div>}
                  {diagnostics !== null && diagnostics.crashes.length > 0 && <Card className="border-border shadow-none">
                    <CardHeader><CardTitle>{t.crashTitle}</CardTitle><CardDescription>{t.crashHint}</CardDescription></CardHeader>
                    <CardContent className="space-y-3">{diagnostics.crashes.map(record => <div key={record.path} className="space-y-1 rounded-lg border border-border p-3">
                      <p className="text-xs text-muted-foreground">{new Date(record.time * 1000).toLocaleString()} | {record.version} | {record.location}</p>
                      <p className="break-words text-sm">{record.message}</p>
                      <div className="flex justify-end"><Button variant="ghost" onClick={async()=>{ try { await invoke("crash_dismiss",{path:record.path}); } finally { await refreshDiagnostics(); } }}>{t.dismiss}</Button></div>
                    </div>)}</CardContent>
                  </Card>}
                  <ReportSection locale={locale} />
                </TabsContent>
              </div>
            </ScrollArea>
          </Tabs>
        </DialogContent>
      </Dialog>
      {api.capabilities.native && <><Button variant="ghost" aria-label={t.minimize} onClick={() => getCurrentWindow().minimize().catch(error => quiet(error))}><Minus /></Button><Button variant="ghost" aria-label={maximized ? "Restore" : "Maximize"} onClick={() => getCurrentWindow().toggleMaximize().catch(error => quiet(error))}>{maximized ? <Minimize2 /> : <Maximize2 />}</Button><Button variant="ghost" aria-label="Hide to tray" title="Hide to tray" onClick={() => getCurrentWindow().close().catch(error => quiet(error))}><X /></Button></>}
      </div>
    </header>
      <Dialog open={repair !== null} onOpenChange={open => { if (!open) setRepair(null); }}>
        <DialogContent className="sm:max-w-sm">
          <DialogTitle>{t.consoleRepairTitle}</DialogTitle>
          <DialogDescription>{t.consoleRepairHint}</DialogDescription>
          <div className="flex items-center gap-3">
            {!repair?.error && <span role="status" className="flex items-center gap-2 text-sm text-muted-foreground"><span className="flex size-4 items-center justify-center"><LoaderCircle className="size-4 animate-spin" aria-hidden="true" /></span>{t.installingUpdate}</span>}
            {repair?.error && <p role="alert" className="text-sm text-destructive">{t.consoleRepairFailed}</p>}
            <div className="ml-auto flex gap-2">{repair?.error && <Button onClick={() => void repairConsole()}>{t.retry}</Button>}</div>
          </div>
        </DialogContent>
      </Dialog>
      {/* A held catalog revision is a decision. The desktop shows its own
          confirmation; it never prints terminal instructions or shells out to the
          runtime's catalog command. Escape or an outside click defers the decision. */}
      <Dialog open={heldCatalog !== null} onOpenChange={open => { if (!open && heldReport) setHeldClosed(heldReport.operationId); }}>
        <DialogContent className="sm:max-w-md">
          <DialogTitle>{review.title}</DialogTitle>
          <DialogDescription>{review.hint}</DialogDescription>
          {heldCatalog && heldCatalog.reasons.length > 0 && <ul className="list-disc space-y-1 pl-5 text-sm text-muted-foreground">
            {heldCatalog.reasons.map(reason => <li key={reason}>{reason}</li>)}
          </ul>}
          {heldCatalog && catalogChangeSummary(heldCatalog.changes) && <p className="text-sm">{catalogChangeSummary(heldCatalog.changes)}</p>}
          {cardNotice(["catalog-accept", "catalog-reject"])}
          <div className="flex justify-end gap-2">
            <Button variant="outline" disabled={catalogDeciding} onClick={() => void decideHeldCatalog("reject")}>{review.reject}</Button>
            <Button disabled={catalogDeciding} onClick={() => void decideHeldCatalog("accept")}>{review.accept}</Button>
          </div>
        </DialogContent>
      </Dialog>
      {((entryBooting && !entryReady.current) || (!modelsAnswered.current && entryWarm?.state !== "failed")) && loadingScreen(
        entryWarm?.state === "starting" && entryWarm.since !== null ? t.warming.replace("{s}", String(Math.max(0, Math.round((bootNow - entryWarm.since) / 1000)))) : t.connecting,
        entryWarm?.state === "failed" ? { message: t.warmingFailed, detail: entryWarm.error ?? "", onRetry: () => retryEntryWarm.current() } : undefined,
        entryWarm?.state === "starting" ? warmStepText(entryWarm) : undefined,
      )}
    {activePath && <div className="flex min-h-0 flex-1">
      <ChatWorkspace
        path={activePath}
        revision={sessionRevision}
        newSession={newSession}
        onStartSession={() => setNewSession(false)}
        onRetry={() => setSessionRevision(value => value + 1)}
        onBusyChange={setChatBusy}
        onBootChange={(booting, warm, retryWarm) => {
          setEntryWarm(warm);
          retryEntryWarm.current = retryWarm;
          setEntryBooting(booting);
          if (!booting && !entryReady.current) requestAnimationFrame(() => api.runtime.mark?.("loading.ready"));
          if (!booting) entryReady.current = true;
        }}
        catalogRefreshing={catalogRefreshing}
        workspaces={state?.recent ?? []}
        onSelect={setActivePath}
        onAddFolder={() => void chooseFolder()}
        onRemove={id => { const workspace = state?.recent.find(item => item.id === id); if (workspace) void forget(workspace); }}
        folderNotice={errorNotice("folders")}

        onSettings={() => setSettingsOpen(true)}
        onUpdate={openUpdatePanel}
        updateAvailable={hasUpdateNotice(installation?.state === "update-required" ? installation.expectedVersion ?? "required" : null, updater.version, updater.downgrade)}
        updateBusy={updater.busy || installBusy}
      />
    </div>}
    {!activePath && <PageFrame title={t.heading} description={t.intro}>
      {error?.place === "folders" && <div className="mx-auto w-full max-w-xl px-6 pt-6">{errorNotice("folders")}</div>}
      <div className="flex min-h-0 flex-1 items-center justify-center gap-2 p-6"><Button onClick={() => void chooseFolder()} disabled={!state || busy}><Plus />{t.addFolder}</Button><Button variant="outline" onClick={() => setSettingsOpen(true)}>{t.settings}</Button></div>
    </PageFrame>}
    </main></ChatTextProvider>;
}
























