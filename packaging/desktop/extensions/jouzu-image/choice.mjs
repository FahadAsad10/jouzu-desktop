// The image choice in effect: what a call uses when it names nothing, and what
// Settings → Tools shows as chosen. One rule, imported by the extension and by
// the desktop's Tools card, so the two cannot disagree. Pure: no I/O, no Node
// imports.
//
// The saved choice (agent/tools.json) is kept as the user left it; this only
// decides what applies now, from the saved choice and the report's image part:
// - provider: the saved one while it is added (listed, usable or not, so its
//   reason has a place); otherwise none. Nothing is chosen for the user: the
//   provider is the first level, and its models and sizes only follow once one
//   is chosen. A saved provider that was removed applies again when it is
//   added back; `savedMissing` says that the saved one is not listed now.
// - model: the saved one when it belongs to that provider and is offered;
//   otherwise the provider's first model.
// - size: the saved one when the model offers it; otherwise the model's first
//   size; none for a model without a size choice.

/**
 * @param {{ provider: string, model: string, size: string }} image saved choices
 * @param {{ providers: Array<{ id: string, usable: boolean, models: Array<{ id: string, sizes: string[] }> }> } | null | undefined} offer
 */
export function effectiveChoice(image, offer) {
  const providers = offer?.providers ?? [];
  const provider = image.provider ? providers.find(entry => entry.id === image.provider) : undefined;
  const models = provider?.models ?? [];
  const model = models.find(entry => entry.id === image.model) ?? models[0];
  const sizes = model?.sizes ?? [];
  const size = sizes.length ? (sizes.includes(image.size) ? image.size : sizes[0]) : null;
  return { provider, model, size, savedMissing: Boolean(image.provider) && !provider };
}
