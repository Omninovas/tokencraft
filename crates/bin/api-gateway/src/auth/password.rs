//! Password hashing — argon2id (accounts.md §2). Hashes are self-describing (the salt and
//! params live inside the encoded string), so verification needs only the stored hash.

use std::sync::LazyLock;

use argon2::password_hash::rand_core::OsRng;
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use argon2::Argon2;
use tokio::sync::Semaphore;

use crate::error::{ApiError, ApiResult};

static PASSWORD_SLOTS: LazyLock<Semaphore> = LazyLock::new(|| {
  let slots = std::thread::available_parallelism().map_or(1, |cpus| cpus.get().saturating_sub(1).clamp(1, 4));
  Semaphore::new(slots)
});

async fn run_password_work<T: Send + 'static>(
  slots: &'static Semaphore,
  work: impl FnOnce() -> ApiResult<T> + Send + 'static,
) -> ApiResult<T> {
  let permit = slots.try_acquire().map_err(|_| ApiError::PasswordCapacity)?;
  tokio::task::spawn_blocking(move || {
    // Blocking tasks can outlive a disconnected client. Release the slot when the work ends.
    let _permit = permit;
    work()
  })
  .await
  .map_err(|error| ApiError::Internal(format!("password worker failed: {error}")))?
}

pub async fn hash_password(plaintext: &str) -> ApiResult<String> {
  let plaintext = plaintext.to_owned();
  run_password_work(&PASSWORD_SLOTS, move || hash_argon2(&plaintext).map_err(ApiError::Internal)).await
}

pub async fn verify_password(plaintext: &str, stored_hash: Option<&str>) -> ApiResult<bool> {
  let plaintext = plaintext.to_owned();
  let stored_hash = stored_hash.map(str::to_owned);
  run_password_work(&PASSWORD_SLOTS, move || {
    if let Some(hash) = stored_hash {
      return Ok(verify_argon2(&plaintext, &hash));
    }
    // A passwordless or unknown account follows the same work and capacity policy.
    Argon2::default()
      .hash_password_into(plaintext.as_bytes(), b"tokencraft-login", &mut [0; 32])
      .map_err(|error| ApiError::Internal(format!("argon2 check failed: {error}")))?;
    Ok(false)
  })
  .await
}

/// Hash a plaintext password with argon2id + a random salt. Returns the PHC-encoded string.
fn hash_argon2(plaintext: &str) -> Result<String, String> {
  let salt = SaltString::generate(&mut OsRng);
  Argon2::default()
    .hash_password(plaintext.as_bytes(), &salt)
    .map(|h| h.to_string())
    .map_err(|e| format!("argon2 hash failed: {e}"))
}

/// Verify a plaintext against a stored argon2 hash. Returns false on any mismatch/parse error
/// (never leaks *why*).
fn verify_argon2(plaintext: &str, stored_hash: &str) -> bool {
  match PasswordHash::new(stored_hash) {
    Ok(parsed) => Argon2::default().verify_password(plaintext.as_bytes(), &parsed).is_ok(),
    Err(_) => false,
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn hash_then_verify_roundtrip() {
    let hash = hash_argon2("correct horse battery staple").unwrap();
    assert!(hash.starts_with("$argon2id$"), "expected argon2id hash, got {hash}");
    assert!(verify_argon2("correct horse battery staple", &hash));
  }

  #[test]
  fn wrong_password_fails() {
    let hash = hash_argon2("s3cret").unwrap();
    assert!(!verify_argon2("wrong", &hash));
  }

  #[test]
  fn garbage_hash_does_not_panic() {
    assert!(!verify_argon2("x", "not-a-real-hash"));
  }

  #[test]
  fn salts_differ_between_hashes() {
    assert_ne!(hash_argon2("same").unwrap(), hash_argon2("same").unwrap());
  }

  #[tokio::test]
  async fn capacity_is_released_only_after_disconnected_work_finishes() {
    use std::{sync::mpsc, time::Duration};
    use tokio::{sync::oneshot, time::timeout};

    static SLOTS: Semaphore = Semaphore::const_new(1);
    let deadline = Duration::from_secs(4);
    let (started, running) = oneshot::channel();
    let (release, hold) = mpsc::channel();
    let request = tokio::spawn(run_password_work(&SLOTS, move || {
      started.send(()).unwrap();
      hold.recv_timeout(deadline).unwrap();
      Ok(())
    }));

    timeout(deadline, running).await.unwrap().unwrap();
    assert!(matches!(run_password_work(&SLOTS, || Ok(())).await, Err(ApiError::PasswordCapacity)));
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    assert!(matches!(run_password_work(&SLOTS, || Ok(())).await, Err(ApiError::PasswordCapacity)));
    release.send(()).unwrap();
    drop(timeout(deadline, SLOTS.acquire()).await.unwrap().unwrap());
    run_password_work(&SLOTS, || Ok(())).await.unwrap();
  }
}
