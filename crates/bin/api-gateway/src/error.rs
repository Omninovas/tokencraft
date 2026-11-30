//! The gateway's error type. Every handler/service returns `Result<T, ApiError>`; the
//! `IntoResponse` impl renders a JSON envelope `{ "error": { "code", "message" } }`.

use axum::http::{header::RETRY_AFTER, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;
use utoipa::ToSchema;

#[derive(Serialize, ToSchema)]
pub(crate) struct GatewayError {
  error: GatewayErrorDetail,
}

#[derive(Serialize, ToSchema)]
struct GatewayErrorDetail {
  code: &'static str,
  message: String,
}

pub(crate) const MONTHLY_BUDGET_MESSAGE: &str = "request would exceed the monthly estimated budget";
pub(crate) const PROVIDER_CREDENTIAL_MESSAGE: &str = "save an active provider key for this project or organization";
pub(crate) const ACTIVE_REQUEST_LIMIT_MESSAGE: &str = "active request limit reached. Retry after outstanding work completes";
pub(crate) const SUBMISSION_RATE_MESSAGE: &str = "organization submission rate limit reached";
pub(crate) const ADMISSIONS_PAUSED_MESSAGE: &str = "new requests are temporarily paused for maintenance";

pub(crate) const QUOTE_STALE_MESSAGE: &str = "quote expired or changed; request a fresh comparison";

pub(crate) const EXPORT_CAPACITY_MESSAGE: &str = "event exports are busy; retry shortly";
pub(crate) const ARTIFACT_DOWNLOAD_CAPACITY_MESSAGE: &str = "artifact downloads are busy; retry shortly";
pub(crate) const PASSWORD_CAPACITY_MESSAGE: &str = "password processing is busy; retry shortly";
pub(crate) const IMAGE_CAPACITY_MESSAGE: &str = "image processing is busy; retry this upload";

#[derive(Debug)]
pub enum ApiError {
  BadRequest(String),
  Unauthorized(String),
  Forbidden(String),
  NotFound(String),
  /// A uniqueness/state conflict (e.g. email already in use with a different method).
  Conflict(String),
  ArchiveRetrievalRequired(String),
  QuoteStale,
  BudgetExceeded,
  ManagedCreditsPaused,
  InsufficientCredits,
  ActiveRequestLimit { retry_after_seconds: Option<u8> },
  SubmissionRateLimit(i64),
  TooManyRequests { code: &'static str, message: String, retry_after_seconds: i64 },
  AdmissionsPaused,
  ProviderCredentialUnavailable,
  ExportCapacity,
  UsageCapacity,
  UsageReportTimeout,
  RequestHistoryCapacity,
  RequestHistoryTimeout,
  RoutingEvidenceBusy,
  ModelReviewsBusy,
  ArtifactDownloadCapacity,
  InputAssetCapacity,
  ReceiptRecoveryBusy,
  StatusReadBusy,
  ResultReadBusy,
  ContentReadBusy,
  CancellationBusy,
  ContentMutationBusy,
  PasswordCapacity,
  ImageCapacity,
  DatabaseBusy,
  NotImplemented(String),
  ServiceUnavailable(String),
  DatabaseWait(String),
  Internal(String),
}

impl ApiError {
  pub(crate) fn status(&self) -> StatusCode {
    match self {
      Self::BadRequest(_) => StatusCode::BAD_REQUEST,
      Self::Unauthorized(_) => StatusCode::UNAUTHORIZED,
      Self::Forbidden(_) => StatusCode::FORBIDDEN,
      Self::NotFound(_) => StatusCode::NOT_FOUND,
      Self::Conflict(_) => StatusCode::CONFLICT,
      Self::ArchiveRetrievalRequired(_) => StatusCode::CONFLICT,
      Self::QuoteStale | Self::BudgetExceeded => StatusCode::CONFLICT,
      Self::ManagedCreditsPaused => StatusCode::CONFLICT,
      Self::InsufficientCredits => StatusCode::PAYMENT_REQUIRED,
      Self::ActiveRequestLimit { .. } | Self::SubmissionRateLimit(_)
      | Self::TooManyRequests { .. } => StatusCode::TOO_MANY_REQUESTS,
      Self::ProviderCredentialUnavailable => StatusCode::CONFLICT,
      Self::NotImplemented(_) => StatusCode::NOT_IMPLEMENTED,
      Self::AdmissionsPaused | Self::ExportCapacity | Self::ArtifactDownloadCapacity | Self::InputAssetCapacity
      | Self::ReceiptRecoveryBusy | Self::StatusReadBusy | Self::ResultReadBusy | Self::CancellationBusy
      | Self::ContentMutationBusy | Self::ContentReadBusy
      | Self::PasswordCapacity | Self::ImageCapacity | Self::UsageCapacity | Self::UsageReportTimeout
      | Self::RequestHistoryCapacity | Self::RequestHistoryTimeout | Self::RoutingEvidenceBusy | Self::ModelReviewsBusy
      | Self::DatabaseBusy | Self::ServiceUnavailable(_) => StatusCode::SERVICE_UNAVAILABLE,
      Self::DatabaseWait(_) | Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
    }
  }

  pub(crate) fn code(&self) -> &'static str {
    match self {
      Self::BadRequest(_) => "bad_request",
      Self::Unauthorized(_) => "unauthorized",
      Self::Forbidden(_) => "forbidden",
      Self::NotFound(_) => "not_found",
      Self::Conflict(_) => "conflict",
      Self::ArchiveRetrievalRequired(_) => "archive_retrieval_required",
      Self::QuoteStale => "quote_stale",
      Self::BudgetExceeded => "monthly_budget_exceeded",
      Self::ManagedCreditsPaused => "managed_credits_paused",
      Self::InsufficientCredits => "insufficient_managed_credits",
      Self::ActiveRequestLimit { .. } => "active_request_limit",
      Self::SubmissionRateLimit(_) => "submission_rate_limit",
      Self::TooManyRequests { code, .. } => code,
      Self::AdmissionsPaused => "admissions_paused",
      Self::ProviderCredentialUnavailable => "provider_credential_unavailable",
      Self::ExportCapacity => "export_capacity",
      Self::UsageCapacity => "usage_capacity",
      Self::UsageReportTimeout => "usage_report_timeout",
      Self::RequestHistoryCapacity => "request_history_capacity",
      Self::RequestHistoryTimeout => "request_history_timeout",
      Self::RoutingEvidenceBusy => "routing_evidence_busy",
      Self::ModelReviewsBusy => "model_reviews_busy",
      Self::ArtifactDownloadCapacity => "artifact_download_capacity",
      Self::InputAssetCapacity => "input_asset_capacity",
      Self::ReceiptRecoveryBusy => "receipt_recovery_busy",
      Self::StatusReadBusy => "status_read_busy",
      Self::ResultReadBusy => "result_read_busy",
      Self::ContentReadBusy => "content_read_busy",
      Self::CancellationBusy => "cancellation_busy",
      Self::ContentMutationBusy => "content_mutation_busy",
      Self::PasswordCapacity => "password_capacity",
      Self::ImageCapacity => "image_processing_capacity",
      Self::DatabaseBusy => "database_busy",
      Self::NotImplemented(_) => "not_implemented",
      Self::ServiceUnavailable(_) => "service_unavailable",
      Self::DatabaseWait(_) | Self::Internal(_) => "internal_error",
    }
  }

  pub(crate) fn message(&self) -> &str {
    match self {
      Self::QuoteStale => QUOTE_STALE_MESSAGE,
      Self::BudgetExceeded => MONTHLY_BUDGET_MESSAGE,
      Self::ManagedCreditsPaused => "New runs using TokenCraft credits are paused.",
      Self::InsufficientCredits => "There are insufficient available TokenCraft credits for this run.",
      Self::ActiveRequestLimit { .. } => ACTIVE_REQUEST_LIMIT_MESSAGE,
      Self::SubmissionRateLimit(_) => SUBMISSION_RATE_MESSAGE,
      Self::TooManyRequests { message, .. } => message,
      Self::AdmissionsPaused => ADMISSIONS_PAUSED_MESSAGE,
      Self::ProviderCredentialUnavailable => PROVIDER_CREDENTIAL_MESSAGE,
      Self::ExportCapacity => EXPORT_CAPACITY_MESSAGE,
      Self::UsageCapacity => "usage reports are busy. Retry after 2 seconds.",
      Self::UsageReportTimeout => "usage report timed out. Try a shorter UTC date range.",
      Self::RequestHistoryCapacity => "request history is busy. Retry after 2 seconds.",
      Self::RequestHistoryTimeout => "request history timed out. Try a narrower filter or UTC date range.",
      Self::RoutingEvidenceBusy => "Routing evidence is busy. Try again in 2 seconds.",
      Self::ModelReviewsBusy => "Community reviews are busy. Try again in 2 seconds.",
      Self::ArtifactDownloadCapacity => ARTIFACT_DOWNLOAD_CAPACITY_MESSAGE,
      Self::InputAssetCapacity => "Input asset reads are busy. Retry with the same idempotency key.",
      Self::ReceiptRecoveryBusy => "Receipt recovery is busy. Retry the lookup with the same idempotency key.",
      Self::StatusReadBusy => "Status reads are busy. Retry the same read in 2 seconds.",
      Self::ResultReadBusy => "Result reads are busy. Retry the same read in 2 seconds.",
      Self::ContentReadBusy => "Retained content reads are busy. Retry the same read in 2 seconds.",
      Self::CancellationBusy => "Cancellation is busy. Retry the same cancellation in 2 seconds.",
      Self::ContentMutationBusy => "Content maintenance is busy. Retry the same operation in 2 seconds.",
      Self::PasswordCapacity => PASSWORD_CAPACITY_MESSAGE,
      Self::ImageCapacity => IMAGE_CAPACITY_MESSAGE,
      Self::DatabaseBusy => "Database work is busy. Retry after 2 seconds.",
      Self::BadRequest(m)
      | Self::Unauthorized(m)
      | Self::Forbidden(m)
      | Self::NotFound(m)
      | Self::Conflict(m)
      | Self::ArchiveRetrievalRequired(m)
      | Self::NotImplemented(m)
      | Self::ServiceUnavailable(m)
      | Self::DatabaseWait(m)
      | Self::Internal(m) => m,
    }
  }

  pub(crate) fn retry_after(&self) -> Option<HeaderValue> {
    match self {
      Self::ActiveRequestLimit { retry_after_seconds: Some(seconds) } => {
        HeaderValue::from_str(&seconds.to_string()).ok()
      }
      Self::SubmissionRateLimit(seconds) | Self::TooManyRequests { retry_after_seconds: seconds, .. } => {
        HeaderValue::from_str(&seconds.to_string()).ok()
      }
      Self::AdmissionsPaused => Some(HeaderValue::from_static("5")),
      Self::ExportCapacity | Self::ArtifactDownloadCapacity | Self::InputAssetCapacity | Self::PasswordCapacity
      | Self::ImageCapacity | Self::UsageCapacity | Self::RequestHistoryCapacity
      | Self::RoutingEvidenceBusy | Self::ModelReviewsBusy | Self::ReceiptRecoveryBusy
      | Self::StatusReadBusy | Self::ResultReadBusy | Self::CancellationBusy | Self::ContentMutationBusy
      | Self::ContentReadBusy | Self::DatabaseBusy => {
        Some(HeaderValue::from_static("2"))
      }
      _ => None,
    }
  }
}

impl IntoResponse for ApiError {
  fn into_response(self) -> Response {
    // Never leak internal details to the client; log them instead.
    let public_message = match &self {
      ApiError::DatabaseWait(m) | ApiError::Internal(m) => {
        tracing::error!("internal error: {m}");
        "internal server error".to_string()
      }
      other => other.message().to_string(),
    };
    let body = Json(GatewayError { error: GatewayErrorDetail { code: self.code(), message: public_message } });
    let mut response = (self.status(), body).into_response();
    if let Some(retry_after) = self.retry_after() {
      response.headers_mut().insert(RETRY_AFTER, retry_after);
    }
    response
  }
}

impl From<sqlx::Error> for ApiError {
  fn from(e: sqlx::Error) -> Self {
    let code = e.as_database_error().and_then(|error| error.code());
    let message = format!("db error: {e}");
    if matches!(code.as_deref(), Some("55P03" | "57014")) {
      return ApiError::DatabaseWait(message);
    }
    ApiError::Internal(message)
  }
}

pub type ApiResult<T> = Result<T, ApiError>;
