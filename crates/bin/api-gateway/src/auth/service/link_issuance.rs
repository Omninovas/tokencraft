use db_queries::RecentLinkIssue;

const HOURLY_LIMIT: usize = 5;
pub(super) const RECENT_ISSUE_LIMIT: i64 = HOURLY_LIMIT as i64;
const COOLDOWN_SECONDS: i64 = 60;
const HOUR_SECONDS: i64 = 3_600;

/// The lookup returns newest first and each age is rounded down by PostgreSQL.
pub(super) fn retry_after(recent: &[RecentLinkIssue]) -> Option<i64> {
  let cooldown = recent.iter().find(|issue| issue.same_identity)
    .map_or(0, |issue| COOLDOWN_SECONDS - issue.age_seconds.max(0));
  let hourly = recent.get(HOURLY_LIMIT - 1)
    .map_or(0, |issue| HOUR_SECONDS - issue.age_seconds.max(0));
  let delay = cooldown.max(hourly);
  (delay > 0).then_some(delay)
}
