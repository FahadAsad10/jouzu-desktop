// Image providers that the runtime's own model registry lists (`type: "image"`).
//
// The runtime resolves their credentials and generates through its public
// `generateImages`; this file never reads or stores a credential. Whether such a
// provider is added is the runtime's `configured` (report.mjs): the registry
// lists image models for providers nobody added, so the list alone says nothing
// about the user. The runtime's image call takes no size, so these models offer
// none.
import { coded } from "./errors.mjs";

/** One adapter per runtime image provider, except the ids in `skip`. */
export function runtimeProviders(registry, skip = []) {
  const ids = [...new Set(registry.getModelsOfType("image").map(model => model.provider))].filter(id => !skip.includes(id));
  return ids.map(runtimeProvider);
}

function runtimeProvider(id) {
  return {
    id,
    async credential(registry) {
      return { registry };
    },
    sizes() {
      return [];
    },
    async listModels(credential) {
      const models = credential.registry.getModelsOfType("image", id);
      if (!models.length) throw coded("not-allowed", "No image models are offered.");
      return models.map(model => ({ id: model.id, sizes: [] }));
    },
    async generate(credential, { model, prompt, signal }) {
      const chosen = credential.registry.getModelsOfType("image", id).find(entry => entry.id === model);
      if (!chosen) throw coded("other", `There is no image model ${model}.`);
      let result;
      try {
        result = await credential.registry.generateImages(chosen, { input: [{ type: "text", text: prompt }] }, signal ? { signal } : undefined);
      } catch (error) {
        throw coded("other", "Image generation failed.", String(error?.message ?? error));
      }
      if (result?.stopReason !== "stop") throw coded("other", "Image generation failed.", result?.errorMessage);
      const image = (result.output ?? []).find(block => block.type === "image" && typeof block.data === "string");
      if (!image) throw coded("other", "The answer contained no image.");
      return { data: image.data, mime: image.mimeType ?? "image/png" };
    },
  };
}
