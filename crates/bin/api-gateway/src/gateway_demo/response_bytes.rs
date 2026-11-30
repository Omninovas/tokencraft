use axum::body::Bytes;

struct BufferedResponse<Guard> {
    body: Vec<u8>,
    _guard: Guard,
}

impl<Guard> AsRef<[u8]> for BufferedResponse<Guard> {
    fn as_ref(&self) -> &[u8] {
        &self.body
    }
}

pub(super) fn from_vec(body: Vec<u8>, guard: impl Send + 'static) -> Bytes {
    // Retain the slot as long as the transport owns any view of the buffer.
    Bytes::from_owner(BufferedResponse { body, _guard: guard })
}
