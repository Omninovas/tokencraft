//! Short-lived, single-use ArtCraft browser sign-in attempts.

use sqlx::{PgPool, Result};

#[derive(sqlx::FromRow)]
pub struct OidcFlow {
  pub verifier: String,
  pub nonce: String,
  pub return_to: String,
  pub initiating_session_id: Option<String>,
}

pub async fn save_flow(pool: &PgPool, state_digest: &[u8], flow: &OidcFlow) -> Result<()> {
  sqlx::query("DELETE FROM public.artcraft_oidc_flows WHERE expires_at <= NOW()")
    .execute(pool)
    .await?;
  sqlx::query(
    "INSERT INTO public.artcraft_oidc_flows
       (state_digest, verifier, nonce, return_to, initiating_session_id, expires_at)
     VALUES ($1, $2, $3, $4, $5, NOW() + INTERVAL '10 minutes')",
  )
  .bind(state_digest)
  .bind(&flow.verifier)
  .bind(&flow.nonce)
  .bind(&flow.return_to)
  .bind(&flow.initiating_session_id)
  .execute(pool)
  .await?;
  Ok(())
}

pub async fn take_flow(pool: &PgPool, state_digest: &[u8]) -> Result<Option<OidcFlow>> {
  sqlx::query_as(
    "DELETE FROM public.artcraft_oidc_flows WHERE state_digest = $1 AND expires_at > NOW()
     RETURNING verifier, nonce, return_to, initiating_session_id",
  )
  .bind(state_digest)
  .fetch_optional(pool)
  .await
}
