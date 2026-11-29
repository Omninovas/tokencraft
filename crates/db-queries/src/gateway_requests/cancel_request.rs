use ids::GatewayRequestId;
use sqlx::PgExecutor;

use super::RequestScope;

pub async fn cancel_request<'e, E: PgExecutor<'e>>(
    exec: E,
    scope: RequestScope<'_>,
    request: &GatewayRequestId,
) -> sqlx::Result<bool> {
    let changed = sqlx::query(
        "UPDATE gateway_requests r SET canceled_at = clock_timestamp(), chat_submission_pending = false
         WHERE r.account_id = $1 AND r.project_id = $2 AND ($3::text IS NULL OR r.client_ref = $3) AND r.id = $4
           AND gateway_request_can_cancel(r)",
    )
    .bind(scope.account.as_str())
    .bind(scope.project.as_str())
    .bind(scope.client_ref)
    .bind(request.as_str())
    .execute(exec)
    .await?;
    Ok(changed.rows_affected() == 1)
}
