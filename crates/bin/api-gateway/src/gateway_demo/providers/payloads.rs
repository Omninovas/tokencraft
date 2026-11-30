use anyhow::{ensure, Result};
use db_queries::gateway_requests::{workflow_frames, ClaimedProviderRun};
use ring::hmac;
use serde::{Deserialize, Serialize};

use super::super::capabilities::InputMetadata;
use crate::error::{ApiError, ApiResult};

use super::super::sealed::{decode_key, optional_key_setting, read_keys, SealedKeyRing};

const WRITE_KEY: &str = "TOKENCRAFT_CONTENT_ENCRYPTION_KEY";
const READ_KEYS: &str = "TOKENCRAFT_CONTENT_ENCRYPTION_READ_KEYS";

pub(super) struct ContentEncryption {
    write: [u8; 32],
    read: Vec<[u8; 32]>,
}

impl ContentEncryption {
    pub(super) fn load(identity: &[u8; 32], session_secret: &str) -> Result<Self> {
        let write = optional_key_setting(WRITE_KEY)?;
        let read = optional_key_setting(READ_KEYS)?;
        Self::from_settings(identity, write.as_deref(), read.as_deref(), session_secret)
    }

    fn from_settings(
        identity: &[u8; 32],
        write: Option<&str>,
        read: Option<&str>,
        session_secret: &str,
    ) -> Result<Self> {
        let explicit_write = write.is_some();
        let write = write.map(|value| decode_key(WRITE_KEY, value)).transpose()?.unwrap_or(*identity);
        let read = read_keys(READ_KEYS, &write, read)?;
        let mut session_key = [0; 32];
        if hex::decode_to_slice(session_secret, &mut session_key).is_ok() {
            ensure!((!explicit_write || write != session_key) && !read.contains(&session_key),
                "request content and session keys must be independent");
        }
        Ok(Self { write, read })
    }

    pub(super) fn roots(&self) -> impl Iterator<Item = &[u8; 32]> {
        std::iter::once(&self.write).chain(&self.read)
    }
}

// Versioned marker for dispatch bodies in the existing lease-bound attachment storage.
const STAGED_INPUT_PREFIX: &[u8] = b"\0staged-provider-input-v1:";
const INLINE_REQUEST_BYTES: usize = 48 * 1024;
const SEAL_OVERHEAD: usize = 28;
// Chat and connector JSON each accept 4 MiB on the wire. Leave room for
// normalized float spellings, the result wrapper, and authenticated encryption.
pub(in crate::gateway_demo) const MAX_ENCRYPTED_RESULT_BYTES: usize = 5 * 1024 * 1024;

#[derive(Debug)]
pub(super) enum ResultEncodingError {
    TooLarge,
    Unavailable,
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(in crate::gateway_demo) enum DispatchInputKind {
    Chat,
    ConnectorInference,
}

impl DispatchInputKind {
    fn field(self) -> &'static str {
        match self {
            Self::Chat => "chat-dispatch",
            Self::ConnectorInference => "inference-dispatch",
        }
    }

    fn max_encrypted_bytes(self) -> usize {
        match self {
            // The initial chat body may be 1 MiB. Resolved scoped media adds
            // up to another 1 MiB of base64, with room for JSON serialization.
            Self::Chat => 3 * 1024 * 1024,
            Self::ConnectorInference =>
                super::super::plugin_inference::MAX_AUDIO_INPUT.div_ceil(3) * 4 + 4096,
        }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct StagedDispatch {
    kind: DispatchInputKind,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    verified_inputs: Vec<InputMetadata>,
}

pub(in crate::gateway_demo) struct DispatchPayload {
    pub inline: Vec<u8>,
    pub staged: Option<Vec<u8>>,
}

pub struct Payloads {
    encryption_key: SealedKeyRing,
    intent_key: hmac::Key,
    pub(in crate::gateway_demo) media: SealedKeyRing,
}

impl Payloads {
    pub(super) fn new(identity: &[u8; 32], content: &ContentEncryption) -> Self {
        let root_key = hmac::Key::new(hmac::HMAC_SHA256, identity);
        let intent = hmac::sign(&root_key, b"tokencraft/dispatch-intent/hmac/v1");
        Self {
            encryption_key: SealedKeyRing::new(
                &content.write, &content.read, b"tokencraft/dispatch-payload/aes256/v1",
            ),
            intent_key: hmac::Key::new(hmac::HMAC_SHA256, intent.as_ref()),
            media: SealedKeyRing::new(
                &content.write, &content.read, b"tokencraft/artifact-body/aes256/v1",
            ),
        }
    }

    pub(in crate::gateway_demo) fn seal_dispatch(
        &self,
        id: &str,
        kind: DispatchInputKind,
        body: Vec<u8>,
        verified_inputs: Vec<InputMetadata>,
    ) -> ApiResult<DispatchPayload> {
        let size = body.len().saturating_add(SEAL_OVERHEAD);
        let encryption_error = || ApiError::Internal("could not seal provider payload".into());
        if size <= INLINE_REQUEST_BYTES && verified_inputs.is_empty() {
            return Ok(DispatchPayload {
                inline: self.seal(id, "input", body).ok_or_else(encryption_error)?,
                staged: None,
            });
        }
        if size > kind.max_encrypted_bytes() {
            return Err(ApiError::BadRequest("input exceeds the provider dispatch payload limit".into()));
        }
        let mut marker = STAGED_INPUT_PREFIX.to_vec();
        serde_json::to_writer(&mut marker, &StagedDispatch { kind, verified_inputs })
            .map_err(|_| ApiError::Internal("could not encode staged dispatch metadata".into()))?;
        Ok(DispatchPayload {
            inline: self.seal(id, "input", marker).ok_or_else(encryption_error)?,
            staged: Some(self.seal(id, kind.field(), body).ok_or_else(encryption_error)?),
        })
    }

    pub(super) fn staged_input_metadata(bytes: &[u8]) -> Option<Vec<InputMetadata>> {
        let bytes = bytes.strip_prefix(STAGED_INPUT_PREFIX)?;
        let marker: StagedDispatch = serde_json::from_slice(bytes).ok()?;
        Some(marker.verified_inputs)
    }

    pub(super) async fn open_dispatch(
        &self,
        pool: &db::PgPool,
        run: &ClaimedProviderRun,
        kind: DispatchInputKind,
    ) -> sqlx::Result<Option<Vec<u8>>> {
        let id = &run.request_id;
        let Some(inline) = self.open(id, "input", &run.request_payload) else {
            return Ok(None);
        };
        let Some(marker) = inline.strip_prefix(STAGED_INPUT_PREFIX) else {
            return Ok(Some(inline));
        };
        if !serde_json::from_slice::<StagedDispatch>(marker).is_ok_and(|marker| marker.kind == kind) {
            return Ok(None);
        }
        let staged = workflow_frames::read_for_submit(pool, id, run.lease, kind.max_encrypted_bytes() as i32).await?;
        Ok(staged.and_then(|ciphertext| self.open(id, kind.field(), &ciphertext)))
    }

    pub(super) fn seal_result(
        &self,
        id: &str,
        result: &impl Serialize,
    ) -> Result<Vec<u8>, ResultEncodingError> {
        let bytes = serde_json::to_vec(result).map_err(|_| ResultEncodingError::Unavailable)?;
        if bytes.len() > MAX_ENCRYPTED_RESULT_BYTES - SEAL_OVERHEAD {
            return Err(ResultEncodingError::TooLarge);
        }
        self.seal(id, "result", bytes).ok_or(ResultEncodingError::Unavailable)
    }

    pub(in crate::gateway_demo) fn open_result(&self, id: &str, payload: &[u8]) -> Option<Vec<u8>> {
        if payload.len() > MAX_ENCRYPTED_RESULT_BYTES {
            return None;
        }
        self.open(id, "result", payload)
    }

    pub fn fingerprint(&self, bytes: &[u8]) -> String {
        hex::encode(hmac::sign(&self.intent_key, bytes).as_ref())
    }

    pub fn seal(&self, request_id: &str, field: &str, bytes: Vec<u8>) -> Option<Vec<u8>> {
        self.encryption_key
            .seal(&format!("{request_id}/{field}"), bytes)
    }

    pub fn open(&self, request_id: &str, field: &str, bytes: &[u8]) -> Option<Vec<u8>> {
        self.encryption_key
            .open(&format!("{request_id}/{field}"), bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn configured(identity: &[u8; 32], write: Option<&str>, read: Option<&str>) -> Payloads {
        Payloads::new(identity, &ContentEncryption::from_settings(identity, write, read, "").unwrap())
    }

    #[test]
    fn encrypted_payload_is_bound_to_its_request_and_purpose() {
        let payloads = configured(&[42; 32], None, None);
        let encrypted = payloads
            .seal("req_a", "input", b"example".to_vec())
            .unwrap();
        assert_eq!(
            payloads.open("req_a", "input", &encrypted).unwrap(),
            b"example"
        );
        assert!(payloads.open("req_b", "input", &encrypted).is_none());
        assert!(payloads.open("req_a", "result", &encrypted).is_none());
        assert!(configured(&[43; 32], None, None)
            .open("req_a", "input", &encrypted)
            .is_none());
    }

    #[test]
    fn result_envelope_accepts_its_exact_limit_and_rejects_an_extra_byte() {
        let payloads = configured(&[42; 32], None, None);
        let mut text = "a".repeat(MAX_ENCRYPTED_RESULT_BYTES - SEAL_OVERHEAD - 2);
        let sealed = payloads.seal_result("req_a", &text).unwrap();
        assert_eq!(sealed.len(), MAX_ENCRYPTED_RESULT_BYTES);
        assert_eq!(payloads.open_result("req_a", &sealed).unwrap().len(), text.len() + 2);

        text.push('a');
        assert!(matches!(
            payloads.seal_result("req_a", &text),
            Err(ResultEncodingError::TooLarge)
        ));
    }

    #[test]
    fn rotation_reads_each_generation_and_keeps_the_intent_fingerprint() {
        let identity = [42; 32];
        let legacy = hex::encode(identity);
        let next = "b7".repeat(32);
        let original = configured(&identity, None, None);
        let staged = configured(&identity, None, Some(&next));
        let rotated = configured(&identity, Some(&next), Some(&legacy));
        let current = configured(&identity, Some(&next), None);
        let before = original.seal("req_a", "input", b"before".to_vec()).unwrap();
        let after = rotated.seal("req_a", "input", b"after".to_vec()).unwrap();
        let old_media = original.media.seal("req_a/0", vec![1]).unwrap();
        let new_media = rotated.media.seal("req_a/0", vec![2]).unwrap();

        for overlap in [&staged, &rotated] {
            assert_eq!(overlap.open("req_a", "input", &before).unwrap(), b"before");
            assert_eq!(overlap.open("req_a", "input", &after).unwrap(), b"after");
            assert_eq!(overlap.media.open("req_a/0", &old_media).unwrap(), [1]);
            assert_eq!(overlap.media.open("req_a/0", &new_media).unwrap(), [2]);
            assert!(overlap.open("req_b", "input", &after).is_none());
            assert!(overlap.media.open("req_a/1", &old_media).is_none());
            assert_eq!(overlap.fingerprint(b"intent"), original.fingerprint(b"intent"));
        }
        assert!(original.open("req_a", "input", &after).is_none());
        assert!(current.media.open("req_a/0", &old_media).is_none());
        assert_eq!(current.open("req_a", "input", &after).unwrap(), b"after");
    }

    #[test]
    fn rejects_malformed_content_keys_and_reuse_of_the_session_key() {
        let identity = [42; 32];
        let session = "c8".repeat(32);
        assert!(ContentEncryption::from_settings(&identity, Some("invalid"), None, &session).is_err());
        assert!(ContentEncryption::from_settings(&identity, Some(&session), None, &session).is_err());
        assert!(ContentEncryption::from_settings(&identity, None, Some(&session), &session).is_err());
    }
}
