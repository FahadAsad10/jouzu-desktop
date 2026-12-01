import { describe, it, expect } from "vitest";
import { installationFailureText, locales, messages, resolveLocale, withProviderNames } from "./i18n";
describe("interface languages", () => {
  it("provides every label in every language", () => {
    for (const locale of Object.keys(locales) as (keyof typeof locales)[]) {
      expect(Object.keys(messages[locale]).sort()).toEqual(Object.keys(messages.en).sort());
      expect(Object.values(messages[locale]).every(value => value.trim().length > 0)).toBe(true);
    }
  });
  it("resolves regional language preferences", () => {
    expect(resolveLocale("ja-JP")).toBe("ja");
    expect(resolveLocale("zh-TW")).toBe("zh-Hant");
    expect(resolveLocale("zh-Hant-HK")).toBe("zh-Hant");
    expect(resolveLocale("zh-CN")).toBe("zh-Hans");
    expect(resolveLocale("fr-FR")).toBe("en");
  });
});

describe("installationFailureText (#270)", () => {
  const tooLong = { code: "runtime-install-path-too-long", params: { part: "packages", folder: "C:\\deep", needed: 260, limit: 258, message: "The installation folder's path is too long." } };
  it("words a folder too deep for Windows in each language, with the characters needed and allowed", () => {
    for (const locale of Object.keys(messages) as (keyof typeof messages)[]) {
      const text = installationFailureText(messages[locale], tooLong)!;
      expect(text).toContain("260");
      expect(text).toContain("258");
      expect(text).not.toMatch(/\{\w+\}/u);
    }
    expect(installationFailureText(messages.ja, tooLong)).toContain("パスが長すぎます");
    expect(installationFailureText(messages.en, { ...tooLong, params: { ...tooLong.params, part: "git-bash" } })).toContain("Git Bash needs 260");
  });
  it("names npm's code, operation and file, never its log", () => {
    const npm = { code: "runtime-install-npm-failed", params: { npmCode: "E404", syscall: null, path: null, message: "The runtime packages could not be installed (npm: E404)." } };
    expect(installationFailureText(messages.ja, npm)).toBe("ランタイムのパッケージをインストールできませんでした（npm: E404）。");
  });
  it("keeps the host's reason for any other failure", () => {
    expect(installationFailureText(messages.en, { code: "runtime-install-failed", params: { message: "offline" } })).toBe("offline");
    expect(installationFailureText(messages.en, undefined)).toBeNull();
  });
  it("names Shisa only by the runtime's name, and makes none up before the report", () => {
    expect(withProviderNames(messages.en, "Shisa").signIn).toBe("Sign in to Shisa");
    expect(withProviderNames(messages.en, undefined)).toBe(messages.en);
  });
});
