import type { ComputeTargetAttempt } from "./trace.js";

/** Provider ID declared in the gateway catalog. */
export type Provider = string;

export type OperationKind = "text_to_image" | "image_edit" | "text_to_video" | "image_to_video"
  | "text_to_audio" | "text_to_mesh" | "chat" | "speech_synthesis" | "transcription" | "embeddings" | "rerank";
export type AssetRole = "text" | "source_image" | "mask" | "first_frame" | "last_frame"
  | "reference_image" | "reference_audio" | "reference_video" | "document";
export type OperationFeature = "tool_calls" | "structured_output" | "text_output" | "image_output" | "audio_output";
export type OutputFormat = "json" | "png" | "jpeg" | "webp" | "mp4" | "webm" | "wav" | "mp3" | "glb";
export type OutputQuality = "low" | "standard" | "high";
export type Dimensions = { width: number; height: number };

export interface OutputOptions {
  format?: OutputFormat;
  quality?: OutputQuality;
  dimensions?: Dimensions;
  style?: string;
}

export interface AssetReference {
  kind: AssetRole;
  source: { type: "upload"; id: string } | { type: "artifact"; request_id: string; slot: number };
}

export interface GenerationAsset {
  id: string;
  content_type: string;
  byte_length: number;
  sha256: string;
  expires_at: string;
  image_width?: number;
  image_height?: number;
}

export interface OperationInput {
  kind: OperationKind;
  assets?: AssetReference[];
  output?: OutputOptions;
  features?: OperationFeature[];
}

export interface OperationCapability {
  kind: OperationKind;
  inputs?: Partial<Record<AssetRole, { media_types: string[]; min_count: number; max_count: number; max_bytes: number; dimensions?: Dimensions[] }>>;
  output: { formats?: OutputFormat[]; qualities?: OutputQuality[]; dimensions?: Dimensions[]; styles?: string[] };
  /** Maximum image output count for one request, if declared by the offer. */
  max_output_count?: number;
  features?: OperationFeature[];
}

export type Pricing =
  | { kind: "image"; usd_nanos_per_image: number; aspect_ratios: string[] }
  | { kind: "video"; usd_nanos_per_second: number; durations_seconds: number[]; aspect_ratios: string[]; resolution: string }
  | { kind: "audio"; usd_nanos_per_second: number; durations_seconds: number[]; format: string }
  | { kind: "mesh"; usd_nanos_per_mesh: number; format: string }
  | { kind: "text"; usd_nanos_per_1000_input_tokens: number; usd_nanos_per_1000_output_tokens: number }
  | { kind: "inference"; operation: InferenceOperation; unit: InferenceUnit; usd_nanos_per_unit: number; max_units: number };

export type InferenceOperation = "speech_synthesis" | "transcription" | "embeddings" | "rerank";
export type InferenceUnit = "characters" | "audio_bytes" | "text_bytes" | "documents";

export interface DataHandling {
  processing_regions?: string[];
  retention_seconds?: number;
}

export interface DataRequirements {
  allowed_regions?: string[];
  max_retention_seconds?: number;
}

export interface Offer {
  id: string;
  model: string;
  provider: Provider;
  adapter: "mock" | "openrouter_chat" | "fal_queue" | "kinovi_queue" | "openai_compatible_chat" | "connector_queue";
  upstream_model?: string;
  mock_latency_ms?: number;
  pricing: Pricing;
  data_handling?: DataHandling;
  artcraft_reference?: ArtCraftReference;
  capabilities?: OperationCapability[];
  image_edit?: boolean;
}

/** The public preset used to create a local offer. */
export interface ArtCraftReference {
  offer_id: string;
  revision: string;
  sha256: string;
  public_key_sha256?: string;
}

/** Source and validity window of the reviewed rate applied to a quote. */
export interface RateEvidence {
  source_url: string;
  observed_at: string;
  valid_until: string;
}

export interface Catalog {
  revision: string;
  offers: Offer[];
}

export interface ModelCatalog {
  revision: string;
  models: CatalogModel[];
  /** Provider IDs available to the project. Public catalogs and older gateways omit this list. */
  providers?: Provider[];
}

export interface CatalogModel {
  id: string;
  image: boolean;
  text: boolean;
  aspect_ratios: string[];
  image_edit_aspect_ratios?: string[];
  video?: VideoCapability[];
  audio?: { durations_seconds: number[]; format: string }[];
  mesh_formats?: string[];
  capabilities?: OperationCapability[];
  /** Workload presets from offers that support the named operation. */
  operation_workloads?: Partial<Record<OperationKind, OperationWorkload[]>>;
  /** Input constraints, outputs, and workload presets supported together by an offer. */
  operation_profiles?: Partial<Record<OperationKind, OperationProfile[]>>;
}

export interface OperationProfile {
  capability: OperationCapability;
  workload: OperationWorkload;
}

export interface VideoCapability {
  durations_seconds: number[];
  aspect_ratios: string[];
  resolution: string;
}

/** The video variant keeps one offer's ratios, durations, and resolution together. */
export type OperationWorkload =
  | { kind: "image"; aspect_ratios: string[] }
  | ({ kind: "video" } & VideoCapability);

export interface ModelListOptions extends CallOptions {
  scope?: "public" | "project";
}

export type Workload =
  | { kind: "image"; count: number; aspect_ratio: string; max_relative_error_bps?: number | null }
  | { kind: "video"; duration_seconds: number; aspect_ratio: string; resolution: string; max_relative_error_bps?: number | null }
  | { kind: "audio"; duration_seconds: number; format: string }
  | { kind: "mesh"; format: string }
  | { kind: "text"; max_input_tokens: number; max_output_tokens: number }
  | { kind: "inference"; operation: InferenceOperation; units: number; results?: number; dimensions?: number };

export interface OfferThresholds {
  min_success_rate_bps?: number;
  max_median_latency_ms?: number;
}

export interface QuoteInput {
  model: string;
  min_quality?: number;
  min_usage_accounts?: number;
  workload: Workload;
  provider?: Provider | null;
  preferred_providers?: Provider[] | null;
  /** Ordered same-model alternatives approved for a scoped native quote. */
  fallback_offer_ids?: string[];
  offer_thresholds?: OfferThresholds;
  max_total_usd_nanos?: number | null;
  data_requirements?: DataRequirements;
  operation?: OperationInput;
}

export type PolicySetting<T = number> = {
  value: T;
  source: "request" | "model_default" | "organization_default" | "project_default"
    | "organization_limit" | "project_limit" | "organization_offer" | "project_offer";
};

export type RouteRanking = "price" | "recent_reliability" | "cost_per_completion";

export interface CostEvidence {
  settled: number;
  settled_usd_nanos: string | null;
}

export interface OfferPerformance {
  samples: number;
  succeeded: number;
  unconfirmed: number;
  median_ms: number | null;
  latency_basis?: "provider_send_to_completion";
  cost?: CostEvidence;
}

export interface PerformanceWindow {
  window_days: number;
  minimum_samples: number;
  maximum_samples: number;
  applied: boolean;
}

export interface Candidate {
  offer_id: string;
  model?: string;
  provider: Provider;
  self_hosted?: boolean;
  output_size?: { width: number; height: number };
  data_handling?: DataHandling;
  artcraft_reference?: ArtCraftReference;
  reason: "eligible" | "provider_excluded" | "provider_policy_excluded"
    | "provider_region_unmet" | "provider_retention_unmet" | "workload_unsupported" | "operation_unsupported"
    | "aspect_ratio_unsupported" | "above_cost_cap" | "price_stale" | "queue_cooling_down" | "provider_credential_unavailable"
    | "insufficient_model_ratings" | "below_model_quality" | "below_model_usage"
    | "insufficient_offer_evidence" | "below_offer_success_rate" | "above_offer_median_latency";
  estimated_usd_nanos: number | null;
  catalog_rate_status?: "unverified" | "verified";
  applied_aspect_ratio: string | null;
  offer_tolerance?: PolicySetting;
  rate_evidence?: RateEvidence;
  preference_rank?: number;
  available_after?: string;
  performance?: OfferPerformance;
  capability?: OperationCapability;
  applied_output?: OutputOptions;
}

export interface ChatOptions {
  temperature?: number;
  top_p?: number;
}

export interface ModelCommunityRating {
  model: string;
  average_rating: number;
  rating_count: number;
}

export interface Quote {
  id: string;
  expires_at?: string;
  catalog_revision: string;
  input: QuoteInput;
  currency: "USD";
  selected_offer_id: string | null;
  pinned_offer_id?: string;
  profile?: "native" | "queue_media" | "chat";
  image_edit?: boolean;
  candidates: Candidate[];
  /** Public community reviews summarized for the quoted model. */
  model_rating?: ModelCommunityRating;
  other_supported_offers?: Candidate[];
  fallback_max_estimated_usd_nanos?: number;
  chat_options?: ChatOptions;
  performance_window?: PerformanceWindow;
  routing?: {
    organization_revision: number;
    data_requirements?: DataRequirements;
    project_revision: number;
    cost_cap: PolicySetting | null;
    aspect_ratio_tolerance: PolicySetting | null;
    provider_limits?: { organization: boolean; project: boolean };
    provider_preference?: PolicySetting<Provider[]>;
    route_ranking?: PolicySetting<RouteRanking>;
    min_quality?: PolicySetting;
    min_usage_accounts?: PolicySetting;
  };
}

export interface CallOptions {
  signal?: AbortSignal;
}

export interface ClientOptions {
  baseUrl: string | URL;
  apiKey?: string;
  timeoutMs?: number;
  /** Total attempts for native submissions and workflow invocations, including the first. Defaults to 1. */
  submitMaxAttempts?: number;
  /**
   * Total attempts for artifact and workflow output downloads, including the first. Defaults to 1.
   * Retries cover interrupted transfers and HTTP 429 or 503 with a valid Retry-After.
   */
  downloadMaxAttempts?: number;
  /** Total attempts for a Usage page, including the first. Defaults to 1.
   * Retries require HTTP 429 or 503 with a valid Retry-After.
   */
  usageMaxAttempts?: number;
  fetch?: typeof fetch;
}

export interface QuoteOptions extends CallOptions {
  scope?: "public" | "project";
  clientRef?: string;
  offerId?: string;
}

export type ProviderAttemptState =
  | "rate_limited" | "queued" | "dispatching" | "acknowledged"
  | "succeeded" | "failed" | "canceled" | "outcome_unconfirmed";

export type ProviderAttempt = {
  offer_id: string;
  provider: Provider | null;
  adapter?: string;
  state: ProviderAttemptState;
  step_id: string;
  requested_model?: string;
  reported_model?: string;
  correlation_id?: string;
  acknowledged_at?: string;
  compute_attempts?: ComputeTargetAttempt[];
};

export type ProviderPath = {
  admitted_offer_id: string | null;
  attempts: ProviderAttempt[];
  downstream?: { status: "reported"; provider: string } | { status: "pending" | "not_disclosed" };
};

export interface RoutePreviewOptions extends CallOptions {
  maxTotalUsdNanos?: number;
  preferredProviders?: Provider[];
}

export interface RoutePreview {
  observed_at: string;
  recorded: Quote;
  current: Quote | null;
  unavailable_reason?: "pinned_offer_unavailable" | "workload_unavailable";
}

export type ChatContentPart =
  | { type: "text"; text: string }
  | { type: "asset"; asset: AssetReference };

export interface ChatMessage {
  role: "system" | "user" | "assistant";
  content: string | ChatContentPart[];
}

export interface SubmitOptions extends CallOptions {
  idempotencyKey: string;
  /** W3C traceparent from the caller's active span. */
  traceparent?: string;
  clientRef?: string;
  appRef?: string;
  webhookSubscriptionId?: string;
  /** Quote the same ordered scoped asset references and use them in user messages. */
  messages?: ChatMessage[];
  imagePrompt?: string;
  videoPrompt?: string;
  audioPrompt?: string;
  meshPrompt?: string;
  chatOptions?: ChatOptions;
}

export type InferenceInput =
  | { type: "speech_synthesis"; text: string; voice: string }
  | { type: "transcription"; audio: AssetReference["source"]; byte_length: number; language?: string }
  | { type: "embeddings"; input: string[]; dimensions?: number }
  | { type: "rerank"; query: string; documents: string[]; top_n?: number };

export interface InferenceRequest {
  model: string;
  input: InferenceInput;
  quote_id?: string;
  pinned_offer_id?: string;
  max_total_usd_nanos?: number;
  preferred_providers?: Provider[];
  data_requirements?: DataRequirements;
}

export type InferenceOptions = Pick<SubmitOptions,
  "idempotencyKey" | "traceparent" | "clientRef" | "appRef" | "webhookSubscriptionId" | "signal">;

export interface InferenceBatch {
  id: string;
  created_at: string;
  item_count: number;
  status: "submitting" | "in_progress" | "completed";
  status_url: string;
  items: Array<{ ordinal: number; request_id: string | null; status: RequestStatus | null; error_code: string | null }>;
}

export interface Receipt {
  id: string;
  project_id: string;
  status_url: string;
}

export type RequestStatus = "queued" | "running" | "succeeded" | "canceled" | "failed" | "awaiting_reconciliation";
export type RequestEventKind = "accepted" | "mock_provider_submitted" | "mock_provider_completed" | "canceled"
  | "provider_submit_started" | "provider_completed" | "provider_failed" | "provider_outcome_unconfirmed"
  | "provider_reconciled";

export interface RequestEvent {
  sequence: number;
  kind: RequestEventKind;
  at: string;
}

export interface RequestEvents {
  id: string;
  events: RequestEvent[];
}

export interface TraceCorrelation {
  trace_id: string;
  admission_span_id: string;
  caller_trace_id?: string;
  caller_span_id?: string;
}

export interface RequestTrace extends RequestEvents {
  correlation?: TraceCorrelation;
  project_id: string;
  client_ref: string | null;
  api_key_ref?: string;
  credential_id?: string;
  app_ref?: string;
  provider?: Provider;
  cost_state?: CostState;
  webhook_subscription_id?: string;
  provider_handle: string | null;
  status: RequestStatus;
  quote: Quote;
  mock_reported_usd_nanos: number | null;
  mock_result:
    | { kind: "image"; count: number; aspect_ratio: string }
    | { kind: "video"; duration_seconds: number; aspect_ratio: string; resolution: string }
    | { kind: "audio"; duration_seconds: number; format: string }
    | { kind: "mesh"; format: string }
    | { kind: "text"; text: string }
    | null;
  upstream?: {
    adapter: string;
    requested_model: string | null;
    reported_model: string | null;
    reported_provider: string | null;
    finish_reason: string | null;
    error_code: string | null;
    result_expires_at: string | null;
    input_tokens: number | null;
    output_tokens: number | null;
    reported_usd_nanos: string | null;
    provider_charge?: { unit: string; quantity: string; observed_at: string };
    accepted_at?: string;
    queue_state?: "in_queue" | "in_progress" | "completed";
    callback_received_at?: string;
    callback_recovered_from?: string;
    callback_reconciled_at?: string;
    credential_version?: number;
    credential_scope?: "organization" | "project";
    stream_started_at?: string;
    stream_detached_at?: string;
  };
  supplier_settlement?: { revision: number; amount_usd_nanos: string; recorded_at: string };
}

export interface ChatResult {
  text: string;
  finish_reason: string | null;
  tool_calls?: Array<{
    id: string;
    type: "function";
    function: { name: string; arguments: string };
  }>;
  images?: Array<{
    type: "image_url";
    image_url: { url: string };
    index?: number;
  }>;
  audio?: { id?: string; data?: string; transcript?: string; expires_at?: number };
}

export interface ProviderResult {
  result: ChatResult;
  expires_at: string;
}

export type InferenceResult =
  | { type: "transcription"; text: string }
  | { type: "embeddings"; embeddings: number[][] }
  | { type: "rerank"; ranking: Array<{ index: number; score: number }> };

export type InferenceProviderResult = AudioProviderResult | {
  result: { inference: InferenceResult };
  expires_at: string;
};

export interface ImageProviderResult {
  result: { images: ImageOutput[] };
  expires_at: string;
}

export interface VideoProviderResult {
  result: { video: VideoOutput };
  expires_at: string;
}

export interface VideoOutput extends ImageOutput {
  duration_ms: number;
  artifact: NonNullable<ImageOutput["artifact"]>;
}

export interface AudioProviderResult {
  result: { audio: AudioOutput };
  expires_at: string;
}

export interface AudioOutput {
  url: string;
  content_type: string;
  duration_ms: number;
  sample_rate_hz: number;
  channels: number;
  artifact: NonNullable<ImageOutput["artifact"]>;
}

export interface MeshProviderResult {
  result: { mesh: MeshOutput };
  expires_at: string;
}

export interface MeshOutput {
  url: string;
  content_type: string;
  mesh_count: number;
  primitive_count: number;
  artifact: NonNullable<ImageOutput["artifact"]>;
}

export interface ArtifactRef {
  slot: number;
  byte_length: number;
  sha256: string;
}

export interface ImageOutput {
  url: string;
  width: number;
  height: number;
  content_type: string;
  artifact?: ArtifactRef;
}

export interface WaitOptions extends CallOptions {
  timeoutMs?: number;
  pollIntervalMs?: number;
}

interface ScopedListOptions extends CallOptions {
  clientRef?: string;
  after?: string;
}

export type CostState = "estimated" | "mock_reported" | "provider_reported" | "supplier_settled";

export type RequestDiagnostic = "warnings" | "failed_or_warning";

export interface ListOptions extends ScopedListOptions {
  /** Stable service principal or account API key. */
  apiKeyRef?: string;
  /** Exact credential that originally admitted the request. */
  credentialId?: string;
  /** Only requests without API key attribution. */
  apiKeyUnattributed?: boolean;
  /** Exact gateway or caller trace ID. */
  traceId?: string;
  appRef?: string;
  /** Only requests without an application reference. */
  appUnattributed?: boolean;
  /** Only requests without a client reference. */
  clientUnattributed?: boolean;
  model?: string;
  /** Match the stored model ID exactly, including when it has a catalog alias. */
  exactModel?: boolean;
  provider?: Provider;
  status?: RequestStatus;
  costState?: CostState;
  diagnostic?: RequestDiagnostic;
  /** Inclusive UTC date in YYYY-MM-DD format. */
  from?: string;
  /** Exclusive UTC date in YYYY-MM-DD format. */
  to?: string;
}

export interface RequestPage {
  requests: RequestTrace[];
  next_after: string | null;
  diagnostic?: RequestDiagnostic;
}

export type UsageGroup = "provider" | "model" | "client" | "app" | "api_key" | "day";

export interface UsageOptions extends ScopedListOptions {
  appRef?: string;
  /** Stable service principal or legacy account API key. */
  apiKeyRef?: string;
  /** Exact credential that originally admitted a request. */
  credentialId?: string;
  /** Maximum groups in a page. The gateway defaults to 50 and accepts 1 to 92. */
  limit?: number;
  from?: string;
  to?: string;
  groupBy?: UsageGroup;
  model?: string;
  provider?: Provider;
}

export interface UsageMetrics {
  requests: number;
  succeeded: number;
  canceled: number;
  failed: number;
  awaiting_reconciliation: number;
  in_progress: number;
  provider_requests: number;
  completed_outputs: number;
  estimated_usd_nanos: string;
  in_progress_estimated_usd_nanos: string;
  mock_reported_usd_nanos: string;
  provider_reported_usd_nanos: string | null;
  provider_reports_missing_cost: number;
  provider_charges?: ProviderChargeTotal[];
  supplier_settled_usd_nanos?: string | null;
  supplier_settled_requests?: number;
  provider_input_tokens: number | null;
  provider_output_tokens: number | null;
  avg_success_latency_ms: number | null;
}

export interface ProviderChargeTotal {
  provider: Provider;
  unit: string;
  quantity: string;
  observations: number;
}

export interface UsageReport {
  project_id: string;
  window: { from: string; to: string };
  as_of: string;
  source: "mock_provider" | "provider" | "mixed";
  currency: "USD";
  group_by: UsageGroup;
  client_ref: string | null;
  app_ref?: string;
  api_key_ref?: string;
  credential_id?: string;
  provider: Provider | null;
  model: string | null;
  totals: UsageMetrics;
  groups: (UsageMetrics & { key: string | null; key_label?: string })[];
  next_after: string | null;
}

export interface WebhookEvent {
  id: string;
  schema_version: 1;
  type: "request.succeeded" | "request.canceled" | "request.failed";
  occurred_at: string;
  sequence: number;
  data: Record<string, unknown> & {
    request_id: string;
    project_id: string;
    status: "succeeded" | "canceled" | "failed";
    fetch_url: string;
    client_ref?: string | null;
  };
}

export type WorkflowWebhookStatus = "succeeded" | "failed" | "canceled" | "expired";

export interface WorkflowWebhookEvent {
  id: string;
  schema_version: 1;
  type: `workflow.run.${WorkflowWebhookStatus}`;
  occurred_at: string;
  sequence: number;
  data: {
    run_id: string;
    workflow_id: string;
    project_id: string;
    workflow_version: number;
    status: WorkflowWebhookStatus;
    fetch_url: string;
    /** The customer reference supplied when the published run was invoked. */
    client_ref?: string | null;
  };
}

export interface VerifyWebhookOptions {
  now?: number;
  toleranceSeconds?: number;
}
