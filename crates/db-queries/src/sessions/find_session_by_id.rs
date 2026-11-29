use ids::SessionId;
use sqlx::PgExecutor;

use super::Session;

/// Look up a device by ID, including sessions that have ended.
pub async fn find_session_by_id<'e, E: PgExecutor<'e>>(
  exec: E,
  id: &SessionId,
) -> sqlx::Result<Option<Session>> {
  sqlx::query_as!(
    Session,
    r#"SELECT id AS "id: SessionId", user_id AS "user_id: ids::UserId",
              impersonator_user_id AS "impersonator_user_id?: ids::UserId",
              host(ip) AS "ip?: String", user_agent, device,
              created_via AS "created_via: enums::SessionCreationType",
              created_at, expires_at, revoked_at
       FROM sessions
       WHERE id = $1"#,
    id.as_str(),
  )
  .fetch_optional(exec)
  .await
}
