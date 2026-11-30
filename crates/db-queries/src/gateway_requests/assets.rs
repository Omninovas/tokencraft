use chrono::{DateTime, Utc};
use ids::GatewayAssetId;
use sqlx::{PgConnection, PgExecutor, Postgres, Transaction};

use super::RequestScope;

#[derive(sqlx::FromRow)]
pub struct Asset {
    pub content_type: String,
    pub byte_length: i32,
    pub sha256: String,
    pub image_width: Option<i32>,
    pub image_height: Option<i32>,
    pub expires_at: DateTime<Utc>,
    pub payload: Option<Vec<u8>>,
}

pub async fn read<'e>(
    exec: impl PgExecutor<'e>, scope: RequestScope<'_>, id: &GatewayAssetId, with_payload: bool,
) -> sqlx::Result<Option<Asset>> {
    sqlx::query_as(
        "SELECT content_type, byte_length, sha256, expires_at, image_width, image_height, CASE WHEN $5 THEN payload END AS payload
         FROM gateway_assets
         WHERE id = $1 AND account_id = $2 AND project_id = $3
           AND client_ref IS NOT DISTINCT FROM $4 AND expires_at > statement_timestamp()",
    )
    .bind(id.as_str()).bind(scope.account.as_str()).bind(scope.project.as_str()).bind(scope.client_ref)
    .bind(with_payload).fetch_optional(exec).await
}

pub struct NewAsset<'a> {
    pub scope: RequestScope<'a>,
    pub id: &'a GatewayAssetId,
    pub content_type: &'a str,
    pub byte_length: i32,
    pub sha256: &'a str,
    pub image_dimensions: Option<(i32, i32)>,
    pub payload: &'a [u8],
}

pub async fn save(
    conn: &mut PgConnection, new: NewAsset<'_>,
) -> sqlx::Result<Option<(GatewayAssetId, DateTime<Utc>)>> {
    let scope = new.scope;
    // Serialize the short quota and deduplication check for a project's uploads.
    sqlx::query("SELECT 1 FROM gateway_projects WHERE account_id = $1 AND id = $2 FOR UPDATE")
        .bind(scope.account.as_str()).bind(scope.project.as_str()).fetch_one(&mut *conn).await?;
    let existing: Option<(String, DateTime<Utc>, bool)> = sqlx::query_as(
        "SELECT id, expires_at, image_width IS NULL FROM gateway_assets
         WHERE account_id = $1 AND project_id = $2 AND client_ref IS NOT DISTINCT FROM $3
           AND sha256 = $4 AND byte_length = $5 AND content_type = $6
           AND expires_at > statement_timestamp() + interval '5 minutes'
         ORDER BY expires_at DESC, id LIMIT 1",
    )
    .bind(scope.account.as_str()).bind(scope.project.as_str()).bind(scope.client_ref)
    .bind(new.sha256).bind(new.byte_length).bind(new.content_type).fetch_optional(&mut *conn).await?;
    if let Some((id, expires_at, unknown_dimensions)) = existing {
        let id: GatewayAssetId = id.parse().map_err(|_| sqlx::Error::Protocol("invalid stored asset ID".into()))?;
        if let (true, Some((width, height))) = (unknown_dimensions, new.image_dimensions) {
            sqlx::query("UPDATE gateway_assets SET image_width = $2, image_height = $3 WHERE id = $1")
                .bind(id.as_str()).bind(width).bind(height).execute(&mut *conn).await?;
        }
        return Ok(Some((id, expires_at)));
    }
    let expires_at = sqlx::query_scalar(
        "INSERT INTO gateway_assets (id, account_id, project_id, client_ref, content_type, byte_length, sha256, payload, image_width, image_height, expires_at)
         SELECT $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, statement_timestamp() + interval '1 hour'
         FROM gateway_assets WHERE account_id = $2 AND project_id = $3 AND expires_at > statement_timestamp()
         HAVING count(*) < 32 AND coalesce(sum(byte_length), 0) + $6 <= 134217728
         RETURNING expires_at",
    )
    .bind(new.id.as_str()).bind(scope.account.as_str()).bind(scope.project.as_str()).bind(scope.client_ref)
    .bind(new.content_type).bind(new.byte_length).bind(new.sha256).bind(new.payload)
    .bind(new.image_dimensions.map(|value| value.0)).bind(new.image_dimensions.map(|value| value.1))
    .fetch_optional(conn).await?;
    Ok(expires_at.map(|expires_at| (new.id.clone(), expires_at)))
}

pub async fn purge_expired(tx: &mut Transaction<'_, Postgres>) -> sqlx::Result<()> {
    sqlx::query(
        "WITH expired AS (
            SELECT id FROM gateway_assets WHERE expires_at <= statement_timestamp()
            ORDER BY expires_at, id LIMIT 128 FOR UPDATE SKIP LOCKED
         )
         DELETE FROM gateway_assets a USING expired WHERE a.id = expired.id",
    )
    .execute(&mut **tx).await?;
    Ok(())
}
