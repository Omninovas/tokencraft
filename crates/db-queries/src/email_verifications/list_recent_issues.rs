use ids::UserId;
use sqlx::PgExecutor;

use crate::RecentLinkIssue;

/// Read the newest verification-link issuances while holding the user's identity lock.
pub async fn list_recent_issues<'e, E: PgExecutor<'e>>(
  exec: E,
  user: &UserId,
  recipient: &str,
  limit: i64,
) -> sqlx::Result<Vec<RecentLinkIssue>> {
  sqlx::query_as!(
    RecentLinkIssue,
    r#"SELECT floor(extract(epoch FROM statement_timestamp() - created_at))::bigint AS "age_seconds!",
              (email = $2) AS "same_identity!"
       FROM email_verifications WHERE user_id = $1 ORDER BY created_at DESC LIMIT $3"#,
    user.as_str(),
    recipient,
    limit,
  )
  .fetch_all(exec)
  .await
}
