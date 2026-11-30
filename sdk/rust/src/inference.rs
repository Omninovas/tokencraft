use serde::{Deserialize, Serialize};

use crate::{AssetSource, AudioFile, DataRequirements, Provider};

/// An inference operation submitted through the native connector queue.
#[derive(Clone, Debug, Serialize)]
pub struct InferenceRequest<'a> {
    pub model: &'a str,
    pub input: InferenceInput<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quote_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned_offer_id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_total_usd_nanos: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preferred_providers: Option<&'a [Provider]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data_requirements: Option<&'a DataRequirements>,
}

impl<'a> InferenceRequest<'a> {
    pub fn new(model: &'a str, input: InferenceInput<'a>) -> Self {
        Self {
            model,
            input,
            quote_id: None,
            pinned_offer_id: None,
            max_total_usd_nanos: None,
            preferred_providers: None,
            data_requirements: None,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InferenceInput<'a> {
    SpeechSynthesis {
        text: &'a str,
        voice: &'a str,
    },
    Transcription {
        audio: AssetSource,
        /// The exact byte length from the original upload or artifact receipt.
        byte_length: u32,
        #[serde(skip_serializing_if = "Option::is_none")]
        language: Option<&'a str>,
    },
    Embeddings {
        input: &'a [&'a str],
        #[serde(skip_serializing_if = "Option::is_none")]
        dimensions: Option<u16>,
    },
    Rerank {
        query: &'a str,
        documents: &'a [&'a str],
        #[serde(skip_serializing_if = "Option::is_none")]
        top_n: Option<u16>,
    },
}

pub struct InferenceOptions<'a> {
    pub idempotency_key: &'a str,
    pub client_ref: Option<&'a str>,
    pub webhook_subscription_id: Option<&'a str>,
}

impl<'a> InferenceOptions<'a> {
    pub fn new(idempotency_key: &'a str) -> Self {
        Self {
            idempotency_key,
            client_ref: None,
            webhook_subscription_id: None,
        }
    }
}

#[derive(Clone, Deserialize)]
pub struct InferenceProviderResult {
    pub result: InferenceOutput,
    pub expires_at: String,
}

#[derive(Clone, Deserialize)]
#[serde(untagged)]
pub enum InferenceOutput {
    Speech { audio: AudioFile },
    Structured { inference: InferenceResult },
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InferenceResult {
    Transcription {
        text: String,
    },
    Embeddings {
        #[serde(deserialize_with = "embedding_vectors")]
        embeddings: Vec<Vec<f32>>,
    },
    Rerank {
        ranking: Vec<Ranking>,
    },
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Ranking {
    pub index: u16,
    #[serde(deserialize_with = "ranking_score")]
    pub score: f64,
}

// Tagged responses can buffer decimal tokens as numeric maps when a dependent
// crate enables serde_json arbitrary precision.
fn embedding_vectors<'de, D: serde::Deserializer<'de>>(
    decoder: D,
) -> Result<Vec<Vec<f32>>, D::Error> {
    Vec::<Vec<serde_json::Number>>::deserialize(decoder)?
        .into_iter()
        .map(|row| {
            row.into_iter()
                .map(|number| {
                    number
                        .as_f64()
                        .map(|value| value as f32)
                        .filter(|value| value.is_finite())
                        .ok_or_else(|| serde::de::Error::custom("invalid embedding element"))
                })
                .collect()
        })
        .collect()
}

fn ranking_score<'de, D: serde::Deserializer<'de>>(decoder: D) -> Result<f64, D::Error> {
    serde_json::Number::deserialize(decoder)?
        .as_f64()
        .filter(|value| value.is_finite())
        .ok_or_else(|| serde::de::Error::custom("invalid ranking score"))
}
