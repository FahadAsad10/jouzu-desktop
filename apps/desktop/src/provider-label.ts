/**
 * A readable provider name: the one Model providers shows. Catalog providers are keyed as
 * `catalog:<source>:<encoded id>`; the id is what the user picked.
 */
/** The Shisa account's name: its card in Model providers, and its provider everywhere else. */
export const SHISA_NAME = "Shisa.AI";

export function providerLabel(provider?: string, providers?: { id: string; name: string }[]): string {
  if (!provider) return "—";
  if (provider === "shisa") return SHISA_NAME;
  // The name the settings list it under (Settings → Model providers), so a
  // provider has one name everywhere (#286).
  const named = providers?.find(item => item.id === provider)?.name;
  if (named) return named;
  if (!provider.startsWith("catalog:")) return provider;
  const encoded = provider.split(":")[2] || provider.split(":")[1] || provider;
  let id = encoded;
  try { id = decodeURIComponent(encoded); } catch { /* keep the encoded id */ }
  return id.replaceAll("-", " ").replaceAll("_", " ").replace(/\b\w/gu, character => character.toUpperCase());
}
