use ids::{InvitationId, UserId};
use sqlx::PgExecutor;

/// Claim an open invitation for its current recipient in an active organization.
/// Hold the recipient row through membership creation so the email cannot change mid-acceptance.
pub async fn mark_invitation_accepted<'e, E: PgExecutor<'e>>(
  exec: E,
  id: &InvitationId,
  accepted_by: &UserId,
  require_verified_email: bool,
) -> sqlx::Result<u64> {
  let result = sqlx::query!(
    r#"UPDATE invitations
       SET accepted_at = now(), accepted_by_user_id = $2
       WHERE id = $1 AND accepted_at IS NULL AND revoked_at IS NULL AND expires_at > now()
         AND EXISTS (SELECT 1 FROM accounts a WHERE a.id = invitations.account_id
                     AND a.status = 'active' AND a.deleted_at IS NULL FOR SHARE OF a)
         AND EXISTS (
           SELECT 1 FROM users u
           WHERE u.id = $2 AND u.email = invitations.email AND u.deleted_at IS NULL
             AND (NOT $3 OR u.email_verified_at IS NOT NULL)
           FOR SHARE OF u
         )"#,
    id.as_str(),
    accepted_by.as_str(),
    require_verified_email,
  )
  .execute(exec)
  .await?;
  Ok(result.rows_affected())
}
