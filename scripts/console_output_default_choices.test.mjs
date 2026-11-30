import assert from "node:assert/strict";
import test from "node:test";
import {
  outputFieldChoices, outputFieldName, outputValues, readOutputOptions, scopedOutputProfiles,
} from "../frontend/src/surfaces/projects/outputDefaultChoices.ts";

const catalog = {
  models: [
    { id: "image", capabilities: [
      { kind: "text_to_image", output: {
        formats: ["png"], qualities: ["standard"],
        dimensions: [{ width: 1024, height: 1024 }], styles: ["neutral"],
      } },
      { kind: "text_to_image", output: {
        formats: ["png"], qualities: ["high"],
        dimensions: [{ width: 1024, height: 768 }], styles: ["film"],
      } },
      { kind: "image_edit", output: { formats: ["png"] } },
    ] },
    { id: "audio", capabilities: [
      { kind: "speech_synthesis", output: { formats: ["wav"] } },
      { kind: "transcription", output: {} },
    ] },
    { id: "video", capabilities: [
      { kind: "text_to_video", output: { formats: ["mp4"] } },
    ] },
    { id: "legacy" },
  ],
};

test("only scoped declarations contribute output choices for their own operations", () => {
  const profiles = scopedOutputProfiles(catalog);
  const selected = outputValues();

  assert.deepEqual(outputFieldChoices(profiles.get("text_to_image"), selected, "format"), ["png"]);
  assert.deepEqual(outputFieldChoices(profiles.get("speech_synthesis"), selected, "format"), ["wav"]);
  assert.deepEqual(outputFieldChoices(profiles.get("text_to_video"), selected, "format"), ["mp4"]);
  assert.deepEqual(outputFieldChoices(profiles.get("image_edit"), selected, "quality"), []);
  assert.equal(profiles.has("transcription"), false);
  assert.equal(scopedOutputProfiles({ models: [] }).size, 0);
});

test("one offer profile must honor the selected combination and dimensions stay paired", () => {
  const profiles = scopedOutputProfiles(catalog).get("text_to_image");

  assert.deepEqual(outputFieldChoices(profiles, outputValues({ format: "png" }), "dimensions"), ["1024x1024", "1024x768"]);
  const selected = outputValues({ quality: "high", dimensions: { width: 1024, height: 768 } });
  assert.deepEqual(outputFieldChoices(profiles, selected, "style"), ["film"]);
  assert.deepEqual(outputFieldChoices(profiles, selected, "quality"), ["high"]);
});

test("existing choices survive an unavailable catalog and blank fields inherit", () => {
  const kind = "text_to_image";
  const saved = { format: "webp", quality: "low", dimensions: { width: 600, height: 800 }, style: "saved-style" };
  const data = new FormData();
  for (const [field, value] of Object.entries(outputValues(saved))) data.set(outputFieldName(kind, field), value);

  assert.deepEqual(outputFieldChoices([], outputValues(saved), "format"), []);
  assert.deepEqual(readOutputOptions(data, kind), saved);
  for (const field of Object.keys(outputValues())) data.set(outputFieldName(kind, field), "");
  assert.equal(readOutputOptions(data, kind), undefined);
});
