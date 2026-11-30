use std::{sync::Arc, time::Duration};

use axum::body::Bytes;
use db_queries::{gateway_exports::ExportEvent, gateway_requests::RequestScope};
use tokio::{
    sync::OwnedSemaphorePermit,
    time::{Instant, timeout_at},
};

use super::{
    super::{
        archive_blobs::ArchiveStorage, archive_events::{self, ArchiveReader}, catalog::digest,
        response_bytes,
    },
    ndjson::{MAX_BYTES, Prefix, encode_error},
};
use crate::error::{ApiError, ApiResult};

const ARCHIVE_LOOKAHEAD_BUDGET: Duration = Duration::from_secs(1);

pub(super) struct Page {
    pub body: Bytes,
    pub checksum: String,
    pub last_id: Option<String>,
    pub has_more: bool,
}

pub(super) struct Slots {
    pub response: OwnedSemaphorePermit,
    pub archive: Option<(usize, OwnedSemaphorePermit)>,
}

pub(super) async fn encode(
    pool: &db::PgPool,
    storage: Option<&Arc<ArchiveStorage>>,
    scope: RequestScope<'_>,
    events: Vec<ExportEvent>,
    has_more: bool,
    slots: Slots,
) -> ApiResult<Page> {
    let reader = ArchiveReader::Api(pool);
    let (prefix, truncated, slots) = encode_prefix(reader, storage, scope, events, slots)
        .await
        .map_err(|error| match error {
            PrefixError::Source(error) | PrefixError::Encoding(error) => error,
        })?;
    if truncated && prefix.count == 0 {
        return Err(ApiError::Internal("export event exceeds the page byte limit".into()));
    }
    // A verified hot prefix does not need an archive slot during delivery.
    let archive = slots.archive.filter(|(first, _)| prefix.count as usize > *first);
    tokio::task::spawn_blocking(move || {
        let checksum = digest(&prefix.body);
        Page {
            body: response_bytes::from_vec(prefix.body, (slots.response, archive)),
            checksum,
            last_id: prefix.last_id,
            has_more: has_more || truncated,
        }
    })
    .await
    .map_err(|_| encode_error())
}

pub(in crate::gateway_demo) enum PrefixError {
    Source(ApiError),
    Encoding(ApiError),
}

/// Encode a contiguous prefix. Temporary archive faults after the first record
/// leave the next event for the same cursor on an export or manual seal.
pub(in crate::gateway_demo) async fn encode_prefix<Guard: Send + 'static>(
    reader: ArchiveReader<'_>,
    storage: Option<&Arc<ArchiveStorage>>,
    scope: RequestScope<'_>,
    events: Vec<ExportEvent>,
    mut guard: Guard,
) -> Result<(Prefix, bool, Guard), PrefixError> {
    let mut events = events.into_iter().peekable();
    let mut builder = Prefix::default();
    let mut archive_deadline = None;
    while let Some(first) = events.next() {
        if builder.body.len() == MAX_BYTES {
            return Ok((builder, true, guard));
        }
        let archive = first.archive_id.clone();
        let mut partition = vec![first];
        partition.extend(std::iter::from_fn(|| {
            events.next_if(|event| event.archive_id == archive)
        }));
        let hydration = archive_events::hydrate_partition(reader, storage, scope, &mut partition);
        let hydration = if let Some(deadline) = archive_deadline.filter(|_| archive.is_some()) {
            let Ok(result) = timeout_at(deadline, hydration).await else {
                return Ok((builder, true, guard));
            };
            result
        } else {
            hydration.await
        };
        if archive_deadline.is_some()
            && matches!(
                &hydration,
                Err(ApiError::ArchiveRetrievalRequired(_) | ApiError::ServiceUnavailable(_) |
                    ApiError::ExportCapacity)
            )
        {
            return Ok((builder, true, guard));
        }
        hydration.map_err(PrefixError::Source)?;

        // Hold the export slot through CPU work even if the caller disconnects.
        let (next, held_guard, truncated) = tokio::task::spawn_blocking(move || {
            let truncated = builder.append(partition)?;
            Ok::<_, ApiError>((builder, guard, truncated))
        })
        .await
        .map_err(|_| PrefixError::Encoding(encode_error()))?
        .map_err(PrefixError::Encoding)?;
        builder = next;
        guard = held_guard;
        if truncated {
            return Ok((builder, true, guard));
        }
        if archive_deadline.is_none() && builder.last_id.is_some() {
            archive_deadline = Some(Instant::now() + ARCHIVE_LOOKAHEAD_BUDGET);
        }
    }
    Ok((builder, false, guard))
}
