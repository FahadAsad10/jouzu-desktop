import type { ProvidersView } from "./app-view";

/**
 * A provider's name: the runtime's, from the provider report. Until the report
 * arrived, a catalog provider (`catalog:<source>:<encoded id>`) shows the id the
 * user picked, any other provider its id.
 */
export function providerLabel(provider?: string, providers?: ProvidersView): string {
  if (!provider) return "—";
  const named = providers?.list.find(item => item.id === provider)?.name;
  if (named) return named;
  if (!provider.startsWith("catalog:")) return provider;
  const encoded = provider.split(":")[2] || provider.split(":")[1] || provider;
  let id = encoded;
  try { id = decodeURIComponent(encoded); } catch { /* keep the encoded id */ }
  return id.replaceAll("-", " ").replaceAll("_", " ").replace(/\b\w/gu, character => character.toUpperCase());
}
