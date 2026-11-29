use ids::ApiKeyId;
use sqlx::{Postgres, Transaction};

/// Best-effort, ten-minute usage stamp. Bound database waits and skip a busy key.
pub async fn touch_api_key_last_used(tx: &mut Transaction<'_, Postgres>, id: &ApiKeyId) -> sqlx::Result<bool> {
  sqlx::query(
    "SELECT set_config('lock_timeout', '250ms', true),
            set_config('statement_timeout', '500ms', true)",
  )
  .execute(&mut **tx)
  .await?;
  let result = sqlx::query!(
    r#"WITH eligible AS (
         SELECT k.id FROM api_keys k JOIN accounts a ON a.id = k.account_id
         WHERE k.id = $1 AND k.revoked_at IS NULL
           AND (k.expires_at IS NULL OR k.expires_at > statement_timestamp())
           AND a.status = 'active' AND a.deleted_at IS NULL
           AND (k.last_used_at IS NULL OR k.last_used_at < statement_timestamp() - interval '10 minutes')
         FOR NO KEY UPDATE OF k SKIP LOCKED
       )
       UPDATE api_keys k SET last_used_at = clock_timestamp()
       FROM eligible WHERE k.id = eligible.id"#,
    id.as_str(),
  )
  .execute(&mut **tx)
  .await?;
  Ok(result.rows_affected() > 0)
}
