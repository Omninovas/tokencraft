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
  assert.deepEqual(modelChoices(catalog, true).map(([key, choice]) => [key, choice.aspectRatios]), [
    ["both/image", ["1:1"]], ["both/image-edit", ["4:3"]], ["edit-only/image-edit", ["3:2"]], ["legacy/image", ["16:9"]],
  ]);
});
