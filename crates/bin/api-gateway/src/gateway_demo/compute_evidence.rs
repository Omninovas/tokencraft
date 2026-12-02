use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

pub(super) const DEPLOYMENT_MANIFEST_HEADER: &str = "x-tokencraft-deployment-manifest-sha256";

pub(super) fn valid_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Operator-configured placement recorded at dispatch. Contains no destination or credential.
#[derive(Deserialize, Serialize, utoipa::ToSchema)]
pub(super) struct ComputeSelection {
    pub home_cell: String,
    pub stack: String,
    pub target: String,
    pub cloud: String,
    pub region: String,
    pub zone: String,
    /// Lower numbers have precedence. Ties are distributed by stable request hash.
    pub priority: u8,
    /// Digest of the binding configuration used by the serving worker.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binding_sha256: Option<String>,
    /// Operator-reviewed deployment manifest associated with the target.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deployment_manifest_sha256: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct ComputeAttempt {
    pub selection: ComputeSelection,
    pub started_at: DateTime<Utc>,
    pub result: Option<ComputeResult>,
}

#[derive(Deserialize)]
pub(super) struct ComputeResult {
    #[serde(flatten)]
    pub response: ComputeResponse,
    pub observed_at: DateTime<Utc>,
}

#[derive(Deserialize, Serialize)]
pub(super) struct ComputeResponse {
    pub status: ComputeOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_manifest_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub runtime_manifest_mismatch: bool,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ComputeOutcome {
    ConnectionFailed,
    CapacityRejected,
    ResponseStarted,
    UpstreamError,
    TransportUnconfirmed,
    DeadlineBeforeSend,
}

impl ComputeOutcome {
    pub(super) fn code(self) -> &'static str {
        match self {
            Self::ConnectionFailed => "compute_connection_failed",
            Self::CapacityRejected => "compute_capacity_rejected",
            Self::ResponseStarted => "response_started",
            Self::UpstreamError => "upstream_error",
            Self::TransportUnconfirmed => "transport_unconfirmed",
            Self::DeadlineBeforeSend => "compute_dispatch_deadline",
        }
    }
}
