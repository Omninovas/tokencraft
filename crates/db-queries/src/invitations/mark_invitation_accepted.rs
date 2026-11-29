use ids::{InvitationId, UserId};
use sqlx::PgExecutor;

/// Atomically claim an invitation: set `accepted_at`/`accepted_by_user_id` only if still open
/// and the organization is active. Zero rows means the invitation is unavailable.
pub async fn mark_invitation_accepted<'e, E: PgExecutor<'e>>(
  exec: E,
  id: &InvitationId,
  accepted_by: &UserId,
) -> sqlx::Result<u64> {
  let result = sqlx::query!(
    r#"UPDATE invitations
       SET accepted_at = now(), accepted_by_user_id = $2
       WHERE id = $1 AND accepted_at IS NULL AND revoked_at IS NULL AND expires_at > now()
         AND EXISTS (SELECT 1 FROM accounts a WHERE a.id = invitations.account_id
                     AND a.status = 'active' AND a.deleted_at IS NULL)"#,
    id.as_str(),
    accepted_by.as_str(),
  )
  .execute(exec)
  .await?;
  Ok(result.rows_affected())
}
