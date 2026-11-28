use ids::GatewayRequestId;
use sqlx::{PgConnection, PgExecutor};

use super::{Admission, RequestScope};

#[derive(Clone, Copy)]
pub struct AdmissionKey<'a> {
    pub scope: RequestScope<'a>,
    pub actor_id: &'a str,
    pub idempotency_digest: &'a str,
}

/// Serialize attempts for the same unique admission key across API replicas.
pub async fn lock_admission_key(
    conn: &mut PgConnection,
    key: AdmissionKey<'_>,
) -> sqlx::Result<()> {
    sqlx::query!(
        "SELECT pg_advisory_xact_lock(hashtextextended(
            'gateway_request_admission:' || jsonb_build_array($1::text, $2::text, $3::text, $4::text)::text, 0))",
        key.scope.account.as_str(),
        key.scope.project.as_str(),
        key.actor_id,
        key.idempotency_digest,
    )
    .execute(conn)
    .await?;
    Ok(())
}

pub async fn find_admission<'e, E: PgExecutor<'e>>(
    exec: E,
    key: AdmissionKey<'_>,
) -> sqlx::Result<Option<Admission>> {
    sqlx::query_as!(
        Admission,
        r#"SELECT id AS "id: GatewayRequestId", intent_digest, trace_id
           FROM gateway_requests WHERE account_id = $1 AND project_id = $2 AND actor_id = $3 AND idempotency_digest = $4
             AND ($5::text IS NULL OR client_ref = $5)"#,
        key.scope.account.as_str(), key.scope.project.as_str(), key.actor_id, key.idempotency_digest, key.scope.client_ref,
    ).fetch_optional(exec).await
}
