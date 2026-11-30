use chrono::Utc;
use ids::ApiKeyId;
use sqlx::{Postgres, Transaction};

use crate::gateway_requests::RequestScope;

/// Hold the current account key through a write or receipt replay. The caller holds the active account.
pub async fn lock_gateway_key(
  tx: &mut Transaction<'_, Postgres>,
  scope: RequestScope<'_>,
  key: &ApiKeyId,
) -> sqlx::Result<bool> {
  let expires_at = sqlx::query_scalar!(
    r#"SELECT k.expires_at FROM api_keys k
       WHERE k.id = $1 AND k.account_id = $2 AND k.revoked_at IS NULL
         AND EXISTS (SELECT 1 FROM gateway_projects p WHERE p.account_id = k.account_id
                     AND p.id = $3 AND p.is_default)
       FOR SHARE OF k"#,
    key.as_str(),
    scope.account.as_str(),
    scope.project.as_str(),
  )
  .fetch_optional(&mut **tx)
  .await?;
  Ok(expires_at.is_some_and(|expiry| expiry.is_none_or(|deadline| deadline > Utc::now())))
}
