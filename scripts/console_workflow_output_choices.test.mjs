import assert from "node:assert/strict";
import test from "node:test";
import { outputFieldChoices, outputValues } from "../frontend/src/surfaces/projects/outputDefaultChoices.ts";
import { setStepOutput, workflowOutputProfiles } from "../frontend/src/surfaces/workflows/outputChoices.ts";

const fixed = (value) => ({ source: "fixed", value });
const wire = (step) => ({ source: "step", step });
const png = { media_types: ["image/png"], min_count: 1, max_count: 1, max_bytes: 1024 };
const model = { id: "fixture_video", kind: "video", asset_inputs: [[], ["first_frame"], ["first_frame", "last_frame"]] };
const video = {
  id: "video", title: "Video", kind: "video", model: model.id, max_usd_nanos: 1,
  settings: { aspect_ratio: fixed("16:9"), duration_seconds: fixed(5), resolution: fixed("720p") },
};
const preset = { kind: "video", aspect_ratios: ["16:9"], durations_seconds: [5], resolution: "720p" };
const profile = (kind, styles, inputs, workload = preset) => ({
  capability: { kind, output: { formats: ["mp4"], styles }, inputs },
  workload,
});
const catalog = {
  models: [
    { id: model.id, operation_profiles: {
      text_to_video: [profile("text_to_video", ["ambient"])],
      image_to_video: [
        profile("image_to_video", ["one-frame"], { first_frame: png }),
        profile("image_to_video", ["two-frames"], { first_frame: png, last_frame: png }),
        profile("image_to_video", ["ten-seconds"], { first_frame: png }, { ...preset, durations_seconds: [10] }),
        profile("image_to_video", ["high-res"], { first_frame: png }, { ...preset, resolution: "1080p" }),
        profile("image_to_video", ["portrait"], { first_frame: png }, { ...preset, aspect_ratios: ["9:16"] }),
        profile("image_to_video", ["jpeg-input"], { first_frame: { ...png, media_types: ["image/jpeg"] } }),
      ],
    } },
    { id: "different_model", operation_profiles: {
      text_to_video: [profile("text_to_video", ["different-model-style"])],
    } },
  ],
};

test("video choices use the selected model, exact fixed preset, and connected frame roles", () => {
  const styles = (settings) => outputFieldChoices(
    workflowOutputProfiles({ ...video, settings: { ...video.settings, ...settings } }, model, catalog),
    outputValues(), "style",
  );
  assert.deepEqual(styles({}), ["ambient"]);
  assert.deepEqual(styles({ first_frame: wire("opening") }), ["one-frame"]);
  assert.deepEqual(styles({ first_frame: wire("opening"), last_frame: wire("closing") }), ["two-frames"]);
  assert.deepEqual(styles({ first_frame: wire("opening"), duration_seconds: fixed(10) }), ["ten-seconds"]);
  assert.deepEqual(styles({ last_frame: wire("closing") }), []);
  const runtimeWithoutFrames = { ...model, asset_inputs: [[]] };
  assert.deepEqual(workflowOutputProfiles({ ...video, settings: { first_frame: wire("opening") } }, runtimeWithoutFrames, catalog), []);
  assert.deepEqual(workflowOutputProfiles(video, model, null), []);
});

test("image choices stay inside one input-aware output profile", () => {
  const image = { ...video, kind: "image", model: "edit", settings: { source_image: wire("image"), mask: wire("mask") } };
  const offer = (styles, dimensions) => ({ kind: "image_edit", inputs: { source_image: png, mask: png }, output: { styles, dimensions } });
  const workload = { kind: "image", aspect_ratios: ["1:1"] };
  const scoped = { models: [{ id: "edit", operation_profiles: { image_edit: [
    { capability: offer(["film"], [{ width: 1024, height: 1024 }]), workload },
    { capability: offer(["print"], [{ width: 512, height: 512 }]), workload },
  ] } }] };
  const profiles = workflowOutputProfiles(image, { id: "edit", asset_inputs: [["source_image", "mask"]] }, scoped);
  assert.deepEqual(outputFieldChoices(profiles, outputValues({ style: "film" }), "dimensions"), ["1024x1024"]);
});

test("editing media output writes the typed node override and final clear omits it", () => {
  const styled = setStepOutput(video, "style", "ambient");
  const sized = setStepOutput(styled, "dimensions", "1920x1080");
  assert.deepEqual(sized, { ...video, output: { style: "ambient", dimensions: { width: 1920, height: 1080 } } });
  const inheritedStyle = setStepOutput(sized, "style", "");
  assert.deepEqual(inheritedStyle.output, { dimensions: { width: 1920, height: 1080 } });
  const inherited = setStepOutput(inheritedStyle, "dimensions", "");
  assert.equal(Object.hasOwn(inherited, "output"), false);
  assert.deepEqual(inherited, video);
});

test("branch ports control execution while the condition result is an ordinary Boolean", async () => {
  const { canWire, guardSetting, sourcePort, stepOutput, stepSettings, stepWires } =
    await import("../frontend/src/surfaces/workflows/wiring.ts");
  const condition = { id: "route", kind: "condition", title: "Route", condition: "integer_greater_than", settings: {} };
  const second = { id: "check", kind: "condition", title: "Check", condition: "is_true", settings: {} };
  const image = { id: "render", kind: "image", title: "Render", when: { condition: "route", outcome: false }, settings: {} };
  const select = { id: "chosen", kind: "select", title: "Chosen", select_type: "image", settings: {} };
  const graph = { inputs: {}, nodes: [condition, second, image, select] };
  const [falseBranch] = stepWires(image, guardSetting.name);
  assert.equal(sourcePort(falseBranch), "branch:route:false");
  assert.equal(stepOutput(select), "image");
  assert.deepEqual(stepSettings(condition).map((setting) => setting.kind), ["integer", "integer"]);
  assert.equal(canWire(graph, falseBranch, { step: image, setting: guardSetting }), true);
  assert.equal(canWire(graph, falseBranch, { step: second, setting: stepSettings(second)[0] }), false);
  assert.equal(canWire(graph, wire("route"), { step: second, setting: stepSettings(second)[0] }), true);
  assert.equal(canWire(graph, wire("check"), { step: condition, setting: guardSetting }), true);
  const withCycle = { ...graph, nodes: [condition, { ...second, settings: { left: wire("route") } }, image, select] };
  assert.equal(canWire(withCycle, wire("check"), { step: condition, setting: guardSetting }), false);
  assert.equal(canWire(graph, wire("render"), { step: select, setting: stepSettings(select)[1] }), true);
});
