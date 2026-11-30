pub(super) mod ndjson;
pub(super) mod page;

use std::{sync::Arc, time::Duration};

use axum::{
    Extension, Json,
    body::Bytes,
    extract::{Path, Query, State},
    http::{
        HeaderMap, HeaderValue, StatusCode,
        header::{CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_TYPE},
    },
};
use chrono::{DateTime, Utc};
use db_queries::{
    gateway_exports::{self, ExportEvent, Snapshot},
    gateway_requests::RequestScope,
};
use ids::GatewayExportId;
use serde::{Deserialize, Serialize};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::{
    RequestErrorResponse,
    access::{self, GatewayCaller, Permission, ScopeQuery, parse_id},
    archive_blobs::ArchiveStorage,
    archive_events,
    handlers::single_header,
    read_capacity::export_read,
    readiness::Readiness,
    requests::valid_idempotency_key,
};
use crate::{
    error::{ApiError, ApiResult},
    state::AppState,
};

pub(crate) const NEXT_AFTER_HEADER: &str = "x-tokencraft-next-after";
pub(crate) const HAS_MORE_HEADER: &str = "x-tokencraft-has-more";
pub(crate) const SHA256_HEADER: &str = "x-tokencraft-content-sha256";
pub(crate) const FEED_AS_OF_HEADER: &str = "x-tokencraft-feed-as-of";
pub(crate) const PUBLICATION_PENDING_HEADER: &str = "x-tokencraft-publication-pending";
pub(crate) const EXPORT_PROJECT_HEADER: &str = "x-tokencraft-project";
pub(crate) const EXPORT_CLIENT_HEADER: &str = "x-tokencraft-client-ref";
pub(crate) const EXPORT_VERSION_HEADER: &str = "x-tokencraft-schema-version";
pub(super) const SCHEMA_VERSION: u8 = 1;
pub(super) const MAX_EXPORTS_IN_FLIGHT: usize = 4;

pub(super) fn spawn_publication(pool: db::PgPool, readiness: Arc<Readiness>) {
    readiness.tasks().spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(500));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        while readiness.work_tick(&mut tick).await {
            if let Err(error) = gateway_exports::publish(&pool, None).await {
                tracing::warn!(
                    sqlstate = ?error.as_database_error().and_then(|error| error.code()),
                    "gateway export publication failed"
                );
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    });
}

#[derive(Clone)]
pub(super) struct Capacity(Arc<Semaphore>);

impl Capacity {
    pub(super) fn new(limit: usize) -> Self {
        Self(Arc::new(Semaphore::new(limit)))
    }

    pub(super) fn acquire(&self) -> ApiResult<OwnedSemaphorePermit> {
        Arc::clone(&self.0).try_acquire_owned().map_err(|_| ApiError::ExportCapacity)
    }
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
#[schema(as = CreateExportSnapshot)]
pub(super) struct Create {
    account_id: Option<String>,
    project_id: Option<String>,
    client_ref: Option<String>,
    after: Option<String>,
    /// Require a gateway that can recover keyed creation after a lost response.
    #[serde(default)]
    require_creation_receipt: bool,
}

#[derive(Serialize, utoipa::ToSchema)]
#[schema(as = ExportSnapshot)]
pub(super) struct Export {
    id: String,
    project_id: String,
    client_ref: Option<String>,
    after_event_id: Option<String>,
    pending_at_creation: bool,
    created_at: DateTime<Utc>,
    expires_at: DateTime<Utc>,
    format: &'static str,
    schema_version: u8,
}

impl From<Snapshot> for Export {
    fn from(snapshot: Snapshot) -> Self {
        Self {
            id: snapshot.id,
            project_id: snapshot.project_id,
            client_ref: snapshot.client_ref,
            after_event_id: snapshot.after_event_id,
            pending_at_creation: snapshot.pending_at_creation,
            created_at: snapshot.created_at,
            expires_at: snapshot.expires_at,
            format: "ndjson",
            schema_version: SCHEMA_VERSION,
        }
    }
}

#[utoipa::path(
    post, path = "/v1/exports", operation_id = "createExportSnapshot", tag = "native",
    summary = "Create a fixed export snapshot",
    description = "An optional Idempotency-Key binds the effective client and starting cursor within the current project and caller. Repeating the same intent returns the original snapshot and cutoff. An expired keyed snapshot requires a new key.",
    security(("project_api_key" = []), ("session_cookie" = [])),
    params(("Idempotency-Key" = Option<String>, Header, description = "A fresh key of 8 to 128 ASCII letters, numbers or . _ : -.")),
    request_body = Create,
    responses(
        (status = 201, description = "Snapshot created.", body = Export),
        (status = 200, description = "Original snapshot recovered.", body = Export),
        (status = 409, description = "Different creation intent or expired snapshot.", body = crate::error::GatewayError),
        (status = "default", response = RequestErrorResponse),
    )
)]
pub(super) async fn create(
    State(state): State<AppState>,
    Extension(capacity): Extension<Capacity>,
    caller: GatewayCaller,
    headers: HeaderMap,
    Json(input): Json<Create>,
) -> ApiResult<(StatusCode, Json<Export>)> {
    let access = access::resolve(
        &state,
        caller,
        ScopeQuery {
            account_id: input.account_id,
            project_id: input.project_id,
        },
        Permission::ReadExports,
    )
    .await?;
    let scope = access.for_client(input.client_ref.as_deref())?;
    let after = cursor(input.after.as_deref())?;
    let key_digest = match single_header(&headers, "idempotency-key")? {
        Some(key) if valid_idempotency_key(key) => {
            Some(ring::digest::digest(&ring::digest::SHA256, key.as_bytes()))
        }
        Some(_) => return Err(ApiError::BadRequest("invalid Idempotency-Key".into())),
        None if input.require_creation_receipt => {
            return Err(ApiError::BadRequest("Idempotency-Key is required".into()));
        }
        None => None,
    };
    let receipt = key_digest.as_ref().map(|digest| digest.as_ref());
    let _permit = capacity.acquire()?;
    // Existing receipts skip event publication. Read the receipt again under
    // current authority before returning its cursor or expiry.
    let known_receipt = match receipt {
        Some(key) => export_read(&state.pool, async |connection| {
            Ok(gateway_exports::receipt(connection, scope, &access.actor_id, key).await?.is_some())
        }).await?,
        None => false,
    };
    if !known_receipt {
        // Release the publication project's lock before any snapshot waits.
        gateway_exports::publish(&state.pool, Some(scope.project)).await?;
    }
    let mut tx = state.pool.begin_with("BEGIN ISOLATION LEVEL READ COMMITTED").await?;
    access.lock_mutation_subject(&mut tx).await?;
    let created = if known_receipt {
        None
    } else {
        let id = GatewayExportId::generate();
        gateway_exports::create(&mut *tx, scope, &id, &access.actor_id, after, receipt).await?
    };
    access.lock_archive_authority(&mut tx).await?;
    let (status, snapshot) = match created {
        Some(snapshot) => (StatusCode::CREATED, snapshot),
        None => {
            // A concurrent first attempt can win the unique receipt after the initial lookup.
            let snapshot = replay(&mut *tx, scope, &access.actor_id, after, receipt)
                .await?
                .ok_or_else(missing_cursor)?;
            (StatusCode::OK, snapshot)
        }
    };
    tx.commit().await?;
    Ok((status, Json(snapshot.into())))
}

async fn replay<'e>(
    exec: impl sqlx::PgExecutor<'e>,
    scope: RequestScope<'_>,
    actor_id: &str,
    after: Option<&str>,
    receipt: Option<&[u8]>,
) -> ApiResult<Option<Snapshot>> {
    let Some(receipt) = receipt else {
        return Ok(None);
    };
    let Some(record) = gateway_exports::receipt(exec, scope, actor_id, receipt).await? else {
        return Ok(None);
    };
    let snapshot = record.snapshot;
    if snapshot.client_ref.as_deref() != scope.client_ref || snapshot.after_event_id.as_deref() != after {
        return Err(ApiError::Conflict(
            "Idempotency-Key is already bound to a different export intent".into(),
        ));
    }
    if record.expired {
        return Err(ApiError::Conflict(
            "Export snapshot expired. Use a new Idempotency-Key to create another.".into(),
        ));
    }
    Ok(Some(snapshot))
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub(super) struct ListQuery {
    account_id: Option<String>,
    project_id: Option<String>,
    client_ref: Option<String>,
    before: Option<String>,
}

#[derive(Serialize, utoipa::ToSchema)]
#[schema(as = ExportSnapshotPage)]
pub(super) struct ExportPage {
    exports: Vec<Export>,
    next_before: Option<String>,
    creation_receipts: bool,
}

#[utoipa::path(
    get, path = "/v1/exports", operation_id = "listExportSnapshots", tag = "native",
    summary = "List scoped export snapshots and creation receipt support",
    security(("project_api_key" = []), ("session_cookie" = [])),
    params(ListQuery),
    responses((status = 200, body = ExportPage),
              (status = 503, description = "Export metadata is busy. Retry the same page.", body = crate::error::GatewayError,
               headers(("Retry-After" = u8, description = "Seconds to wait before retrying."))),
              (status = "default", response = RequestErrorResponse))
)]
pub(super) async fn list(
    State(state): State<AppState>,
    caller: GatewayCaller,
    Query(input): Query<ListQuery>,
    request_headers: HeaderMap,
) -> ApiResult<Json<ExportPage>> {
    let access = access::resolve(
        &state,
        caller,
        ScopeQuery {
            account_id: input.account_id,
            project_id: input.project_id,
        },
        Permission::ReadExports,
    )
    .await?;
    let scope = access.for_client(input.client_ref.as_deref())?;
    let before = input
        .before
        .as_deref()
        .map(|id| parse_id(id, "before"))
        .transpose()?;
    let mut snapshots = export_read(&state.pool, async |connection| {
        Ok(gateway_exports::snapshots(connection, scope, None, before.as_ref(), 21).await?)
    }).await?;
    confirm_scope(&state, request_headers, scope).await?;
    let next_before = (snapshots.len() > 20).then(|| snapshots[19].id.clone());
    snapshots.truncate(20);
    Ok(Json(ExportPage {
        exports: snapshots.into_iter().map(Into::into).collect(),
        next_before,
        creation_receipts: true,
    }))
}

pub(super) async fn detail(
    State(state): State<AppState>,
    caller: GatewayCaller,
    Query(query): Query<ScopeQuery>,
    Path(raw): Path<String>,
    request_headers: HeaderMap,
) -> ApiResult<Json<Export>> {
    let access = access::resolve(&state, caller, query, Permission::ReadExports).await?;
    let id = parse_id(&raw, "export_id")?;
    let snapshot = export_read(&state.pool, async |connection| {
        scoped_snapshot(connection, access.scope(), &id).await
    }).await?;
    let scope = RequestScope {
        client_ref: snapshot.client_ref.as_deref(),
        ..access.scope()
    };
    confirm_scope(&state, request_headers, scope).await?;
    Ok(Json(snapshot.into()))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DataQuery {
    account_id: Option<String>,
    project_id: Option<String>,
    after: Option<String>,
    limit: Option<u16>,
}

pub(super) async fn data(
    State(state): State<AppState>,
    Extension(storage): Extension<Option<Arc<ArchiveStorage>>>,
    Extension(capacity): Extension<Capacity>,
    caller: GatewayCaller,
    Query(query): Query<DataQuery>,
    Path(raw): Path<String>,
    request_headers: HeaderMap,
) -> ApiResult<(HeaderMap, Bytes)> {
    let access = access::resolve(
        &state,
        caller,
        ScopeQuery {
            account_id: query.account_id,
            project_id: query.project_id,
        },
        Permission::ReadExports,
    )
    .await?;
    let id = parse_id(&raw, "export_id")?;
    let scope = access.scope();
    let after = cursor(query.after.as_deref())?;
    let limit = page_limit(query.limit)?;
    let permit = capacity.acquire()?;
    let (snapshot, events) = export_read(&state.pool, async |connection| {
        let snapshot = scoped_snapshot(&mut *connection, scope, &id).await?;
        let events = gateway_exports::events(connection, scope, &snapshot, after, limit as i64 + 1)
            .await?.ok_or_else(missing_cursor)?;
        Ok((snapshot, events))
    }).await?;
    let scope = RequestScope {
        client_ref: snapshot.client_ref.as_deref(),
        ..scope
    };
    let encoded = encode_page(&state.pool, storage.as_ref(), scope, events, limit, permit).await;
    let current = export_read(&state.pool, async |connection| {
        scoped_snapshot(connection, scope, &id).await
    }).await;
    confirm_scope(&state, request_headers, scope).await?;
    let current = current?;
    if current.expires_at <= chrono::Utc::now()
        || current.client_ref != snapshot.client_ref
        || current.after_seq != snapshot.after_seq || current.through_seq != snapshot.through_seq
    {
        return Err(ApiError::NotFound("export snapshot is unavailable".into()));
    }
    let (mut headers, body) = encoded?;
    headers.insert(
        CONTENT_DISPOSITION,
        HeaderValue::from_str(&format!("attachment; filename=\"tokencraft-{id}.ndjson\""))
            .expect("export IDs are header-safe"),
    );
    Ok((headers, body))
}

#[derive(Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub(super) struct FeedQuery {
    account_id: Option<String>,
    project_id: Option<String>,
    /// Restrict a project-wide credential to one client.
    client_ref: Option<String>,
    /// The last consumed event ID in this scope.
    after: Option<String>,
    /// Defaults to 200 events. Maximum 500.
    limit: Option<u16>,
}

#[utoipa::path(
    get, path = "/v1/exports/events", operation_id = "pollExportEvents", tag = "native",
    summary = "Poll published export events",
    description = "Read versioned events in publication order without creating a snapshot. Requires exports:read or equivalent session access. Resume using the last consumed cursor within the same scope.",
    security(("project_api_key" = []), ("session_cookie" = [])),
    params(FeedQuery),
    responses(
        (status = 200, description = "Page of newline-delimited JSON events.", body = String, content_type = "application/x-ndjson",
         headers(
            ("X-TokenCraft-Content-Sha256" = String, description = "SHA-256 hex digest of the exact response bytes."),
            ("X-TokenCraft-Next-After" = String, description = "Last event ID. Omitted on an empty page."),
            ("X-TokenCraft-Has-More" = bool, description = "More published events exist after this page."),
            ("X-TokenCraft-Feed-As-Of" = String, description = "UTC timestamp of the observed feed."),
            ("X-TokenCraft-Publication-Pending" = bool, description = "The scope has events awaiting publication."),
            ("X-TokenCraft-Project" = String, description = "Effective project ID."),
            ("X-TokenCraft-Client-Ref" = String, description = "Effective client reference or an empty value for project-wide access."),
            ("X-TokenCraft-Schema-Version" = u8, description = "Event schema version."),
         )),
        (status = 503, description = "Export capacity or storage is temporarily unavailable. Resume with the same cursor.", body = crate::error::GatewayError,
         headers(("Retry-After" = u8, description = "Seconds to wait when the API replica's export slots are busy."))),
        (status = "default", response = super::RequestErrorResponse),
    )
)]
pub(super) async fn feed(
    State(state): State<AppState>,
    Extension(storage): Extension<Option<Arc<ArchiveStorage>>>,
    Extension(capacity): Extension<Capacity>,
    caller: GatewayCaller,
    Query(query): Query<FeedQuery>,
    request_headers: HeaderMap,
) -> ApiResult<(HeaderMap, Bytes)> {
    let access = access::resolve(
        &state,
        caller,
        ScopeQuery {
            account_id: query.account_id,
            project_id: query.project_id,
        },
        Permission::ReadExports,
    )
    .await?;
    let scope = access.for_client(query.client_ref.as_deref())?;
    let after = cursor(query.after.as_deref())?;
    let limit = page_limit(query.limit)?;
    let permit = capacity.acquire()?;
    let page = export_read(&state.pool, async |connection| {
        gateway_exports::feed_page(connection, scope, after, limit as i64 + 1)
            .await?.ok_or_else(|| ApiError::NotFound("event cursor unavailable for this feed".into()))
    }).await?;
    let encoded = encode_page(&state.pool, storage.as_ref(), scope, page.events, limit, permit).await;
    confirm_scope(&state, request_headers, scope).await?;
    let (mut headers, body) = encoded?;
    headers.insert(FEED_AS_OF_HEADER, header_value(&page.as_of.to_rfc3339()));
    headers.insert(
        PUBLICATION_PENDING_HEADER,
        bool_header(page.publication_pending),
    );
    headers.insert(EXPORT_PROJECT_HEADER, header_value(scope.project.as_str()));
    headers.insert(
        EXPORT_CLIENT_HEADER,
        header_value(scope.client_ref.unwrap_or_default()),
    );
    headers.insert(
        EXPORT_VERSION_HEADER,
        header_value(&SCHEMA_VERSION.to_string()),
    );
    Ok((headers, body))
}

pub(super) async fn confirm_scope(
    state: &AppState,
    headers: HeaderMap,
    scope: RequestScope<'_>,
) -> ApiResult<()> {
    export_read(&state.pool, async |connection| {
        access::ReadRecheck { state, headers }.confirm_export(connection, scope).await
    }).await
}

fn page_limit(limit: Option<u16>) -> ApiResult<usize> {
    let limit = usize::from(limit.unwrap_or(200));
    if !(1..=500).contains(&limit) {
        return Err(ApiError::BadRequest("limit must be 1 to 500".into()));
    }
    Ok(limit)
}

fn header_value(value: &str) -> HeaderValue {
    HeaderValue::from_str(value).expect("validated export metadata is header-safe")
}

fn bool_header(value: bool) -> HeaderValue {
    HeaderValue::from_static(if value { "true" } else { "false" })
}

async fn encode_page(
    pool: &db::PgPool,
    storage: Option<&Arc<ArchiveStorage>>,
    scope: RequestScope<'_>,
    mut events: Vec<ExportEvent>,
    limit: usize,
    permit: OwnedSemaphorePermit,
) -> ApiResult<(HeaderMap, Bytes)> {
    let mut has_more = archive_events::limit_page(&mut events, limit);
    let mut slots = page::Slots { response: permit, archive: None };
    if let Some((storage, first_archive)) = storage.zip(events.iter().position(|event| event.archive_id.is_some())) {
        match storage.try_export_page_slot() {
            Some(archive) => slots.archive = Some((first_archive, archive)),
            None if first_archive > 0 => {
                // Return only the contiguous hot prefix. The next cursor still starts at the archive.
                has_more = true;
                events.truncate(first_archive);
            }
            None => return Err(ApiError::ExportCapacity),
        }
    }
    let page = page::encode(pool, storage, scope, events, has_more, slots).await?;
    let mut headers = HeaderMap::new();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/x-ndjson"),
    );
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(HAS_MORE_HEADER, bool_header(page.has_more));
    if let Some(last_id) = page.last_id {
        headers.insert(NEXT_AFTER_HEADER, header_value(&last_id));
    }
    headers.insert(SHA256_HEADER, header_value(&page.checksum));
    Ok((headers, page.body))
}

pub(super) async fn scoped_snapshot<'e>(
    exec: impl sqlx::PgExecutor<'e>,
    scope: RequestScope<'_>,
    id: &GatewayExportId,
) -> ApiResult<Snapshot> {
    gateway_exports::snapshots(exec, scope, Some(id), None, 1)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| ApiError::NotFound("export unavailable or expired".into()))
}

pub(super) fn cursor(after: Option<&str>) -> ApiResult<Option<&str>> {
    if after.is_some_and(|cursor| {
        !cursor
            .strip_prefix("evt_")
            .is_some_and(|hex| hex.len() == 32 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
    }) {
        return Err(ApiError::BadRequest("invalid event cursor".into()));
    }
    Ok(after)
}

fn missing_cursor() -> ApiError {
    ApiError::NotFound("event cursor unavailable for this export".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::response_bytes;

    #[test]
    fn response_bytes_retain_the_export_slot_until_the_last_view_is_released() {
        let capacity = Capacity::new(1);
        let bytes = response_bytes::from_vec(b"event".to_vec(), capacity.acquire().unwrap());
        let slice = bytes.slice(..1);
        drop(bytes);
        assert!(matches!(capacity.acquire(), Err(ApiError::ExportCapacity)));
        drop(slice);
        assert!(capacity.acquire().is_ok());
    }
}
