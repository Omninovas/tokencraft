use super::{Run, Scope};
use ids::{AccountId, GatewayProjectId, WorkflowId, WorkflowRunId};

pub async fn find_run<'e, E: sqlx::PgExecutor<'e>>(
    exec: E,
    scope: Scope<'_>,
    run: &WorkflowRunId,
) -> sqlx::Result<Option<Run>> {
    sqlx::query_as!(Run,
        r#"SELECT id AS "id: WorkflowRunId",
            account_id AS "account_id: AccountId", project_id AS "project_id: GatewayProjectId",
            workflow_id AS "workflow_id: WorkflowId", actor_id, client_ref, status, revision, lease,
            version, draft_revision, graph,
            CASE WHEN status NOT IN ('succeeded','failed','canceled','expired')
                OR updated_at >= statement_timestamp() - interval '7 days' THEN content END AS "content?",
            deadline, created_at
        FROM workflow_runs WHERE account_id = $1 AND project_id = $2 AND workflow_id = $3 AND id = $4"#,
        scope.account.as_str(), scope.project.as_str(), scope.workflow.as_str(), run.as_str()
    )
    .fetch_optional(exec)
    .await
}

/// Confirm an output still belongs to the same retained checkpoint.
pub async fn output_available<'e>(
    exec: impl sqlx::PgExecutor<'e>,
    scope: Scope<'_>,
    run: &WorkflowRunId,
    revision: i64,
    actor: Option<&str>,
) -> sqlx::Result<bool> {
    sqlx::query_scalar!(
        r#"SELECT EXISTS (
            SELECT 1 FROM workflow_runs
            WHERE account_id = $1 AND project_id = $2 AND workflow_id = $3 AND id = $4
              AND status = 'succeeded' AND revision = $5 AND content IS NOT NULL
              AND updated_at >= statement_timestamp() - interval '7 days'
              AND ($6::text IS NULL OR (actor_id = $6 AND version IS NOT NULL))
        ) AS "available!""#,
        scope.account.as_str(), scope.project.as_str(), scope.workflow.as_str(), run.as_str(),
        revision, actor,
    )
    .fetch_one(exec)
    .await
}
