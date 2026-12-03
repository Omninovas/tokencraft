import assert from "node:assert/strict";
import test from "node:test";
import { defaultImageAspectRatio, modelChoices, validAspectRatio } from "../frontend/src/surfaces/requests/modelOptions.ts";

test("image defaults choose square only when the catalog offers it", () => {
  assert.equal(defaultImageAspectRatio(["4:3", "1:1"]), "1:1");
  assert.equal(defaultImageAspectRatio(["2:3", "9:16"]), "2:3");
  assert.equal(defaultImageAspectRatio(["16:9"]), "16:9");
  assert.equal(defaultImageAspectRatio([]), "1:1");
});

test("ratio syntax matches the gateway and accepts valid custom ratios", () => {
  for (const ratio of ["1:1", "7:5", "08:006", "100:100"]) {
    assert.equal(validAspectRatio(ratio), true, ratio);
  }
  for (const ratio of ["", "1:", "1:1:1", "1:1\n", "0:1", "101:1", "0001:1", "-2:1", " 1:1", "1.5:2"]) {
    assert.equal(validAspectRatio(ratio), false, ratio);
  }
});

test("image edit ratios come from the scoped capability and stay out of ordinary model quotes", () => {
  const catalog = { models: [
    { id: "both", image: true, aspect_ratios: ["1:1"], image_edit_aspect_ratios: ["4:3"] },
    { id: "edit-only", image: false, aspect_ratios: [], image_edit_aspect_ratios: ["3:2"] },
    { id: "legacy", image: true, aspect_ratios: ["16:9"] },
  ] };
  assert.deepEqual(modelChoices(catalog).map(([key]) => key), ["both/image", "legacy/image"]);
  assert.deepEqual(modelChoices(catalog, "legacy").map(([key, choice]) => [key, choice.aspectRatios]), [
    ["both/image", ["1:1"]], ["both/image-edit", ["4:3"]], ["edit-only/image-edit", ["3:2"]], ["legacy/image", ["16:9"]],
  ]);
});

test("Playground keeps its single-PNG edit choices and scoped Compare keeps typed image offers", () => {
  const png = { media_types: ["image/png"], min_count: 1, max_count: 1, max_bytes: 2097152 };
  const model = (id, inputs) => ({
    id, image: false, aspect_ratios: [], image_edit_aspect_ratios: ["1:1"],
    capabilities: [{ kind: "image_edit", inputs, output: { formats: ["png"] } }],
  });
  const catalog = { models: [
    model("plain", { source_image: png }),
    model("mask", { source_image: png, mask: png }),
    model("fixed", { source_image: { ...png, dimensions: [{ width: 1024, height: 1024 }] } }),
    model("jpeg", { source_image: { ...png, media_types: ["image/jpeg"] } }),
  ] };
  assert.deepEqual(modelChoices(catalog, "legacy").map(([key, choice]) => [key, choice.imageEdit]), [
    ["plain/image-edit", true],
  ]);
  assert.deepEqual(modelChoices(catalog, "scoped").map(([key]) => key), [
    "plain/image", "mask/image", "fixed/image", "jpeg/image",
  ]);
});

test("image count follows the selected operation and preserves legacy limits", () => {
  const capability = (kind, max_output_count) => ({ kind, max_output_count, output: { formats: ["png"] } });
  const model = (id, capabilities) => ({
    id, image: true, aspect_ratios: ["1:1"], image_edit_aspect_ratios: ["1:1"], capabilities,
  });
  const catalog = { models: [
    model("single", [capability("text_to_image", 1), capability("image_edit", 3)]),
    model("mixed", [capability("text_to_image", 1), capability("text_to_image", undefined)]),
    model("legacy", []),
  ] };
  const limits = Object.fromEntries(modelChoices(catalog, "legacy").map(([key, choice]) => [key, choice.imageCountLimit]));
  assert.equal(limits["single/image"], 1);
  assert.equal(limits["single/image-edit"], 3);
  assert.equal(limits["mixed/image"], 8);
  assert.equal(limits["legacy/image"], 8);
  assert.equal(limits["legacy/image-edit"], 4);
});
