use ids::AccountId;
use sqlx::PgExecutor;

// Work already admitted still orders execution against later policy changes.
pub async fn lock_for_admission<'e>(
    exec: impl PgExecutor<'e>,
    account: &AccountId,
) -> sqlx::Result<()> {
    sqlx::query_scalar!(
        "SELECT id FROM accounts WHERE id = $1 FOR SHARE",
        account.as_str()
    )
    .fetch_one(exec)
    .await?;
    Ok(())
}

/// Order new admissions against policy and organization status changes.
pub async fn lock_active_for_admission<'e>(
    exec: impl PgExecutor<'e>,
    account: &AccountId,
) -> sqlx::Result<bool> {
    let active = sqlx::query_scalar!(
        "SELECT id FROM accounts WHERE id = $1 AND status = 'active' AND deleted_at IS NULL FOR SHARE",
        account.as_str()
    )
    .fetch_optional(exec)
    .await?;
    Ok(active.is_some())
}
