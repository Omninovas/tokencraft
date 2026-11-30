use super::Scope;
use ids::WorkflowRunId;
use sqlx::{Postgres, Transaction};

pub struct CancelRun<'a> {
    pub scope: Scope<'a>,
    pub id: &'a WorkflowRunId,
    pub actor: Option<&'a str>,
}

pub enum CancelOutcome {
    Canceled { client_ref: Option<String> },
    Finished,
    Missing,
}

/// The caller uses a read-committed transaction and keeps it open for child cleanup.
pub async fn cancel_run(
    tx: &mut Transaction<'_, Postgres>,
    args: CancelRun<'_>,
) -> sqlx::Result<CancelOutcome> {
    let changed = sqlx::query_scalar!(
        r#"UPDATE workflow_runs SET status = 'canceled', lease = lease + 1, revision = revision + 1, updated_at = now()
           WHERE account_id = $1 AND project_id = $2 AND workflow_id = $3 AND id = $4
             AND ($5::text IS NULL OR (actor_id = $5 AND version IS NOT NULL))
             AND status IN ('queued','running','reconciling')
           RETURNING COALESCE(client_ref, CASE WHEN version IS NOT NULL THEN actor_id END) AS "client_ref?""#,
        args.scope.account.as_str(), args.scope.project.as_str(), args.scope.workflow.as_str(), args.id.as_str(), args.actor
    )
    .fetch_optional(&mut **tx)
    .await?;
    if let Some(client_ref) = changed {
        return Ok(CancelOutcome::Canceled { client_ref });
    }
    // Read the winner's committed state when another cancel or worker won the row lock.
    let current = sqlx::query!(
        r#"SELECT status, COALESCE(client_ref, CASE WHEN version IS NOT NULL THEN actor_id END) AS "client_ref?"
           FROM workflow_runs
           WHERE account_id = $1 AND project_id = $2 AND workflow_id = $3 AND id = $4
             AND ($5::text IS NULL OR (actor_id = $5 AND version IS NOT NULL))"#,
        args.scope.account.as_str(), args.scope.project.as_str(), args.scope.workflow.as_str(), args.id.as_str(), args.actor
    )
    .fetch_optional(&mut **tx)
    .await?;
    Ok(match current {
        Some(row) if row.status == "canceled" => CancelOutcome::Canceled { client_ref: row.client_ref },
        Some(_) => CancelOutcome::Finished,
        None => CancelOutcome::Missing,
    })
}
