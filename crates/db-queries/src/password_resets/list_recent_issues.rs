use ids::UserId;
use sqlx::PgExecutor;

use crate::RecentLinkIssue;

/// Read the newest bound reset-link issuances while holding the user's identity lock.
pub async fn list_recent_issues<'e, E: PgExecutor<'e>>(
  exec: E,
  user: &UserId,
  generation: i64,
  limit: i64,
) -> sqlx::Result<Vec<RecentLinkIssue>> {
  sqlx::query_as!(
    RecentLinkIssue,
    r#"SELECT floor(extract(epoch FROM statement_timestamp() - created_at))::bigint AS "age_seconds!",
              (identity_generation = $2) AS "same_identity!"
       FROM password_resets WHERE user_id = $1 AND identity_generation IS NOT NULL
       ORDER BY created_at DESC LIMIT $3"#,
    user.as_str(),
    generation,
    limit,
  )
  .fetch_all(exec)
  .await
}
