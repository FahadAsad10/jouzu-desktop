import { renderToStaticMarkup } from "react-dom/server";
import { afterEach, describe, expect, it } from "vitest";
import { ApiProvider } from "./api/context";
import type { JouzuApi } from "./api/jouzu-api";
import { setAppViewForTest, type AppView, type ImageProvider, type ToolsView } from "./app-view";
import { imageCardState, ToolsPanel } from "./tools-panel";

const settings = { image: { enabled: true, provider: "", model: "", size: "1K", maxImages: 3 }, reviewTools: ["generate_image"] };
const shisa: ImageProvider = { id: "shisa", label: "Shisa", usable: true, models: [{ id: "gemini-3.1-flash-image", sizes: ["1K", "2K"] }] };
const notInPlan: ImageProvider = { id: "shisa", label: "Shisa", usable: false, code: "not-allowed", reason: "This account's plan does not include image generation.", models: [] };
const chatgpt: ImageProvider = { id: "openai-codex", label: "OpenAI Codex (legacy)", usable: true, models: [{ id: "gpt-image-2", sizes: ["1K"] }] };

function tools(providers: ImageProvider[] | null, state: ToolsView["state"] = "ready", image = settings.image): ToolsView {
  const first = providers?.find(provider => provider.usable);
  return {
    settings: { ...settings, image },
    state,
    report: providers && { usable: !!first, defaults: { provider: first?.id ?? "", model: first?.models[0]?.id ?? "", size: "1K", maxImages: 3 }, providers },
  };
}

function render(view: ToolsView) {
  // The names Model providers lists, from the settings the host read.
  const names = { schemaVersion: 1, profile: null, account: { signedIn: true }, customProviders: [], credentials: [], providers: [{ id: "openai-codex", name: "OpenAI Codex (legacy)" }] };
  setAppViewForTest({ revision: 1, config: { running: null, queued: [], lastResult: {} }, settings: names, tools: view } as unknown as AppView);
  return renderToStaticMarkup(<ApiProvider api={{} as JouzuApi}><ToolsPanel onOpenProviders={() => {}} /></ApiProvider>);
}

afterEach(() => setAppViewForTest(null));

describe("the image generation card", () => {
  it("says the provider facts are unavailable, with the reason and Check again, when the runtime reported none", () => {
    const markup = render({ ...tools(null, "unavailable"), reason: "The extension did not load." });
    expect(imageCardState({ ...tools(null, "unavailable") })).toBe("unavailable");
    expect(markup).toContain('data-image-state="unavailable"');
    expect(markup).toContain("Provider details are unavailable");
    expect(markup).toContain("The extension did not load.");
    expect(markup).not.toContain("Checking image providers");
  });

  it("chooses nothing for the user when the saved provider was removed, as the tool does", () => {
    const markup = render(tools([chatgpt], "ready", { ...settings.image, provider: "shisa", model: "gemini-3.1-flash-image" }));
    expect(markup).toContain("Choose a provider");
    expect(markup).not.toMatch(/<option value="openai-codex" selected="">/u);
    expect(markup).not.toContain('aria-label="Model"');
  });

  it("names a provider as Model providers does (#286)", () => {
    const markup = render(tools([shisa, chatgpt]));
    expect(markup).toContain(">OpenAI Codex (legacy)</option>");
    expect(markup).toContain(">Shisa.AI</option>");
  });

  it("keeps showing the last report while the next is checked: nothing flashes", () => {
    const markup = render(tools([shisa], "checking"));
    expect(markup).toContain('data-image-state="usable"');
    expect(markup).not.toContain("Checking image providers");
    expect(markup).not.toContain("data-image-stale");
  });

  it("before the report is loaded: the saved switch, which cannot be used yet, and nothing else", () => {
    const markup = render(tools(null, "checking"));
    expect(markup).toContain('data-image-card="checking"');
    expect(markup).not.toContain("Checking image providers");
    expect(markup).not.toContain("animate-spin");
    expect(markup).toMatch(/aria-checked="true"[^>]*disabled|disabled[^>]*aria-checked="true"/u);
  });

  it("a failed check with an earlier report keeps the report and marks Check again", () => {
    const markup = render({ ...tools([shisa], "unavailable"), reason: "no report" });
    expect(markup).toContain('data-image-state="usable"');
    expect(markup).toContain("data-image-stale");
    expect(markup).toContain('title="no report"');
  });

  it("with no provider added: the switch is off and cannot turn on, and Model providers is offered", () => {
    const markup = render(tools([]));
    expect(markup).toContain('data-image-state="none-added"');
    expect(markup).toMatch(/aria-checked="false"[^>]*disabled|disabled[^>]*aria-checked="false"/u);
    expect(markup).toContain("Open Model providers");
    // No list of providers nobody added.
    expect(markup).not.toContain("OpenRouter");
  });

  it("with providers added that cannot make images: each reason, Check again, and the switch off", () => {
    const markup = render(tools([notInPlan], "ready", { ...settings.image, enabled: true }));
    expect(markup).toContain('data-image-state="none-usable"');
    expect(markup).toContain("Shisa.AI: This account&#x27;s plan does not include image generation.");
    expect(markup).toContain("Check again");
    expect(markup).not.toContain('aria-checked="true"');
  });

  it("with usable providers and none chosen: only the provider, nothing chosen for the user", () => {
    const markup = render(tools([shisa, chatgpt]));
    expect(markup).toContain('data-image-state="usable"');
    expect(markup).toContain('aria-checked="true"');
    expect(markup).toContain('aria-label="Provider"');
    expect(markup).toContain("Choose a provider");
    for (const label of ["Model", "Size", "Per call"]) expect(markup).not.toContain(`aria-label="${label}"`);
  });

  it("once a provider is chosen: its model, size and images per call follow", () => {
    const markup = render(tools([shisa, chatgpt], "ready", { ...settings.image, provider: "shisa" }));
    for (const label of ["Provider", "Model", "Size", "Per call"]) expect(markup).toContain(`aria-label="${label}"`);
    expect(markup).toContain("gemini-3.1-flash-image");
    expect(markup).not.toContain("Choose a provider");
  });

  it("puts the chosen provider's model, size and images per call one level under the provider", () => {
    const markup = render(tools([shisa, chatgpt], "ready", { ...settings.image, provider: "shisa" }));
    const provider = markup.indexOf('aria-label="Provider"');
    const section = markup.indexOf('data-image-provider-settings="shisa"');
    expect(provider).toBeGreaterThan(-1);
    expect(section).toBeGreaterThan(provider);
    const nested = markup.slice(section);
    for (const label of ["Model", "Size", "Per call"]) expect(nested).toContain(`aria-label="${label}"`);
    expect(nested).not.toContain('aria-label="Provider"');
  });

  it("shows no size for a model without a size choice", () => {
    const markup = render(tools([{ ...chatgpt, models: [{ id: "flux", sizes: [] }] }], "ready", { ...settings.image, provider: "openai-codex" }));
    expect(markup).toContain('aria-label="Model"');
    expect(markup).not.toContain('aria-label="Size"');
  });

  it("keeps a chosen provider that cannot make images in place, with its reason, beside usable ones", () => {
    const markup = render(tools([notInPlan, chatgpt], "ready", { ...settings.image, provider: "shisa" }));
    expect(markup).toContain('data-image-state="usable"');
    expect(markup).toContain('role="alert"');
    expect(markup).toContain("Open Model providers");
  });

  it("is one switch titled Image generation; while it is off, nothing else shows", () => {
    const markup = render(tools([shisa], "ready", { ...settings.image, enabled: false, provider: "shisa" }));
    expect(markup).toContain('aria-label="Image generation"');
    expect(markup).not.toContain("Enable image generation");
    expect(markup).not.toContain('aria-label="Provider"');
    expect(markup).not.toContain("Reviewed calls");
  });

  it("is decided by the report alone", () => {
    expect(imageCardState(undefined)).toBe("checking");
    expect(imageCardState(tools(null))).toBe("checking");
    expect(imageCardState(tools([]))).toBe("none-added");
    expect(imageCardState(tools([notInPlan]))).toBe("none-usable");
    expect(imageCardState(tools([notInPlan, chatgpt]))).toBe("usable");
  });
});
