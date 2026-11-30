use chrono::{DateTime, Utc};
use ids::{GatewayBatchId, GatewayRequestId};

mod begin_batch;
mod claim_batch;
mod finish_batch_attempt;
mod get_batch;
mod list_batch_items;
mod record_batch_item;

pub use begin_batch::{BatchIntent, begin_batch};
pub use claim_batch::claim_batch;
pub use finish_batch_attempt::finish_batch_attempt;
pub use get_batch::get_batch;
pub use list_batch_items::list_batch_items;
pub use record_batch_item::record_batch_item;

pub struct Batch {
    pub id: GatewayBatchId,
    pub intent_digest: String,
    pub item_count: i16,
    pub created_at: DateTime<Utc>,
    pub closed_at: Option<DateTime<Utc>>,
}

pub struct BatchItem {
    pub ordinal: i16,
    pub request_id: Option<GatewayRequestId>,
    pub error_code: Option<String>,
    pub status: Option<String>,
}
