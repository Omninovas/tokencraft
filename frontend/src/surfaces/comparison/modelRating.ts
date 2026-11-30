import type { ModelCommunityRating } from "./api";

export function modelRatingSummary(rating?: ModelCommunityRating) {
  if (!rating || !Number.isSafeInteger(rating.rating_count) || rating.rating_count < 1
    || !Number.isFinite(rating.average_rating) || rating.average_rating < 1 || rating.average_rating > 10) return null;
  const count = rating.rating_count.toLocaleString();
  return `${rating.average_rating.toFixed(2)} / 10 · ${count} ${rating.rating_count === 1 ? "rating" : "ratings"}`;
}
