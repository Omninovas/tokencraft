import assert from "node:assert/strict";
import test from "node:test";
import { modelRatingSummary } from "../frontend/src/surfaces/comparison/modelRating.ts";

test("formats model community ratings on their own ten-point scale", () => {
  const rating = { model: "fixture", average_rating: 8.25, rating_count: 3 };
  assert.equal(modelRatingSummary(rating), "8.25 / 10 · 3 ratings");
  assert.equal(modelRatingSummary({ ...rating, average_rating: 9, rating_count: 1 }), "9.00 / 10 · 1 rating");
});

test("suppresses the community score when the quote has no usable model rating", () => {
  assert.equal(modelRatingSummary(undefined), null);
  assert.equal(modelRatingSummary({ model: "fixture", average_rating: 0, rating_count: 0 }), null);
  assert.equal(modelRatingSummary({ model: "fixture", average_rating: NaN, rating_count: 5 }), null);
  assert.equal(modelRatingSummary({ model: "fixture", average_rating: "8", rating_count: 5 }), null);
});
