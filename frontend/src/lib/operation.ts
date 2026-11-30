export type OperationKind = "text_to_image" | "image_edit" | "text_to_video" | "image_to_video"
  | "text_to_audio" | "text_to_mesh" | "chat" | "speech_synthesis" | "transcription" | "embeddings" | "rerank";
export type OutputFormat = "json" | "png" | "jpeg" | "webp" | "mp4" | "webm" | "wav" | "mp3" | "glb";
export type OutputQuality = "low" | "standard" | "high";
export type Dimensions = { width: number; height: number };

export type OutputOptions = {
  format?: OutputFormat;
  quality?: OutputQuality;
  dimensions?: Dimensions;
  style?: string;
};

export function outputSettingsSummary(options?: OutputOptions): string {
  if (!options) return "";
  const { format, quality, style, dimensions } = options;
  return [
    format?.toUpperCase(), quality, style,
    dimensions && `${dimensions.width} × ${dimensions.height} px`,
  ].filter(Boolean).join(" · ");
}

export type AssetRole = "text" | "source_image" | "mask" | "first_frame" | "last_frame"
  | "reference_image" | "reference_audio" | "reference_video" | "document";

export type OperationAsset = {
  kind: AssetRole;
  source: { type: "upload"; id: string } | { type: "artifact"; request_id: string; slot: number };
};

export type OperationInput = {
  kind: OperationKind;
  output?: OutputOptions;
  assets?: OperationAsset[];
};

export type GenerationAsset = {
  id: string;
  content_type: string;
  byte_length: number;
  sha256: string;
  expires_at: string;
};

export type OperationCapability = {
  kind: OperationKind;
  inputs?: Partial<Record<AssetRole, {
    media_types: string[]; min_count: number; max_count: number; max_bytes: number; dimensions?: Dimensions[];
  }>>;
  output: { formats?: OutputFormat[]; qualities?: OutputQuality[]; dimensions?: Dimensions[]; styles?: string[] };
  max_output_count?: number;
  features?: string[];
};

export const operationLabels: Record<OperationKind, string> = {
  text_to_image: "Text to image", image_edit: "Image editing", text_to_video: "Text to video",
  image_to_video: "Image to video", text_to_audio: "Text to audio", text_to_mesh: "Text to 3D",
  chat: "Chat", speech_synthesis: "Speech synthesis", transcription: "Transcription",
  embeddings: "Embeddings", rerank: "Reranking",
};
