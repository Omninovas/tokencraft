use std::collections::{BTreeMap, BTreeSet};

use reqwest::{header::CONTENT_TYPE, Method, StatusCode};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::content::{valid_content_type, SHA256_HEADER};
use crate::{valid_id, Error, TokenCraftClient};

/// The model operation the gateway must match when evaluating offers.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum OperationKind {
    TextToImage,
    ImageEdit,
    TextToVideo,
    ImageToVideo,
    TextToAudio,
    TextToMesh,
    Chat,
    SpeechSynthesis,
    Transcription,
    Embeddings,
    Rerank,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum InputKind {
    Text,
    SourceImage,
    Mask,
    FirstFrame,
    LastFrame,
    ReferenceImage,
    ReferenceAudio,
    ReferenceVideo,
    Document,
}

/// Reference existing media without sending the bytes in the generation request.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct AssetReference {
    pub kind: InputKind,
    pub source: AssetSource,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AssetSource {
    Upload { id: String },
    Artifact { request_id: String, slot: i16 },
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum OperationFeature {
    ToolCalls,
    StructuredOutput,
    TextOutput,
    ImageOutput,
    AudioOutput,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OutputFormat {
    Json,
    Png,
    Jpeg,
    Webp,
    Mp4,
    Webm,
    Wav,
    Mp3,
    Glb,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum OutputQuality {
    Low,
    Standard,
    High,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct Dimensions {
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct InputConstraint {
    pub media_types: BTreeSet<String>,
    pub min_count: u8,
    pub max_count: u8,
    pub max_bytes: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dimensions: Vec<Dimensions>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct OutputConstraint {
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub formats: Vec<OutputFormat>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub qualities: Vec<OutputQuality>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dimensions: Vec<Dimensions>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub styles: Vec<String>,
}

/// Requirements and limits for an advertised model operation.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct OperationCapability {
    pub kind: OperationKind,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub inputs: BTreeMap<InputKind, InputConstraint>,
    #[serde(default)]
    pub output: OutputConstraint,
    /// Maximum image output count for one request, if declared by the offer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_count: Option<u8>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub features: BTreeSet<OperationFeature>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
pub struct OutputOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub format: Option<OutputFormat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quality: Option<OutputQuality>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dimensions: Option<Dimensions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
}

impl OutputOptions {
    fn is_empty(&self) -> bool {
        self.format.is_none()
            && self.quality.is_none()
            && self.dimensions.is_none()
            && self.style.is_none()
    }
}

/// Requirements preserved by the gateway in the normalized quote and in every retry.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct OperationInput {
    pub kind: OperationKind,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assets: Vec<AssetReference>,
    #[serde(default, skip_serializing_if = "OutputOptions::is_empty")]
    pub output: OutputOptions,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub features: BTreeSet<OperationFeature>,
}

impl OperationInput {
    pub fn new(kind: OperationKind) -> Self {
        Self {
            kind,
            assets: Vec::new(),
            output: OutputOptions::default(),
            features: BTreeSet::new(),
        }
    }
}

/// Staged input in the project and client scope of the upload key.
#[derive(Clone, Debug, Deserialize)]
pub struct AssetUpload {
    pub id: String,
    pub content_type: String,
    pub byte_length: u64,
    pub sha256: String,
    pub expires_at: String,
    pub image_width: Option<u32>,
    pub image_height: Option<u32>,
}

impl TokenCraftClient {
    /// Upload an asset once and reference its ID in later quotes and submissions.
    ///
    /// Use the same client reference when quoting and submitting the operation.
    pub async fn upload_asset(
        &self,
        content_type: &str,
        bytes: Vec<u8>,
        client_ref: Option<&str>,
    ) -> Result<AssetUpload, Error> {
        if !valid_content_type(content_type) || bytes.is_empty() {
            return Err(Error::InvalidInput(
                "supply a media type and non-empty asset",
            ));
        }
        let byte_length = bytes.len() as u64;
        let checksum = format!("{:x}", Sha256::digest(&bytes));
        let mut request = self
            .request(Method::POST, "v1/assets", true)?
            .header(CONTENT_TYPE, content_type)
            .header(SHA256_HEADER, checksum.as_str())
            .body(bytes);
        if let Some(value) = client_ref {
            request = request.header("X-TokenCraft-Client-Ref", value);
        }
        let response = request
            .send()
            .await
            .map_err(|source| Error::from_http(source, None))?;
        let (response, request_id) = Self::checked_response(response, None).await?;
        let status = response.status();
        let uploaded: AssetUpload = response
            .json()
            .await
            .map_err(|source| Error::from_http(source, request_id.clone()))?;
        if !matches!(status, StatusCode::CREATED | StatusCode::OK)
            || !valid_id(&uploaded.id, "asset_")
            || uploaded.content_type != content_type
            || uploaded.byte_length != byte_length
            || uploaded.sha256 != checksum
        {
            return Err(Error::Gateway {
                status,
                code: "invalid_response".into(),
                message: "the gateway asset receipt did not match the upload".into(),
                request_id,
            });
        }
        Ok(uploaded)
    }
}
