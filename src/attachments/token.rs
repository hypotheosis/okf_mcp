//! Signed, stateless, short-lived tokens for attachment transfers (spec
//! Decision 12).
//!
//! A token is `base64url(claims || tag)`: `claims` is compact JSON with a signed
//! `purpose` (`upload` or `download`), the grant's fields and `exp` (Unix
//! seconds), and `tag` is the 32-byte HMAC-SHA256 of `claims`. Claims are parsed
//! only after the tag verifies, so an attacker's bytes never reach the JSON
//! parser. Any replica holding the key verifies any token; rotating the key
//! invalidates every outstanding token.
//!
//! Every failure (malformed, bad tag, wrong purpose, expired) is one
//! [`TokenRejected`], so a caller cannot tell an attacker which check failed.
//! The reason is logged at DEBUG, never the token.

use std::path::Path;
use std::time::Duration;

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use ring::hmac;
use secrecy::{ExposeSecret, SecretSlice};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::manifest::{AttachmentName, Digest};
use crate::error::OkfError;

/// How long an upload token is valid after it is minted.
pub const UPLOAD_LIFETIME: Duration = Duration::from_secs(10 * 60);
/// How long a download token (and a presigned download URL) is valid after it is
/// minted.
pub const DOWNLOAD_LIFETIME: Duration = Duration::from_secs(5 * 60);

/// The shortest signing key accepted, in bytes (the size of the HMAC's SHA-256 block
/// output; shorter keys weaken the tag).
const MIN_KEY_BYTES: usize = 32;
/// The configuration key a short or unreadable key is reported against.
const KEY_CONFIG: &str = "attachments.token_signing_key_file";
/// The length of an HMAC-SHA256 tag.
const TAG_BYTES: usize = 32;

/// The one error every token failure maps to: the token is not valid, and nothing
/// more is said (a caller must not learn which check failed).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("the token is invalid or has expired")]
pub struct TokenRejected;

/// What an upload token lets its holder do: one `PUT` into one changeset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadGrant {
    /// The user the token was minted for (an id, never a name).
    pub user: String,
    /// The registry id of the catalog.
    pub catalog_id: i64,
    /// The changeset the attachment is staged in.
    pub changeset_id: i64,
    /// The path of the owning concept.
    pub concept: String,
    /// The attachment's filename.
    pub name: AttachmentName,
    /// The most bytes the `PUT` may carry.
    pub max: u64,
    /// The media type declared to `attach`, signed in so the stateless `PUT` can
    /// recover it; a request's `Content-Type` is ignored.
    pub media_type: Option<String>,
}

/// What a download token lets its holder do: read one stored object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadGrant {
    /// The user the token was minted for (an id, never a name).
    pub user: String,
    /// The registry id of the catalog.
    pub catalog_id: i64,
    /// The digest of the bytes.
    pub sha256: Digest,
    /// The `attachment_blobs` incarnation the token was minted for; proxy
    /// redemption answers 410 when the row's incarnation differs, so a token
    /// minted before a purge never serves bytes uploaded again afterwards.
    pub incarnation: Uuid,
    /// The filename to offer the client.
    pub name: AttachmentName,
    /// The media type to serve the bytes as.
    pub media_type: String,
}

/// A grant to sign.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Grant {
    /// See [`UploadGrant`].
    Upload(UploadGrant),
    /// See [`DownloadGrant`].
    Download(DownloadGrant),
}

/// The claims as signed. Field order is the JSON key order. `purpose` is the tag
/// of an internally tagged enum, so it is a key of the object, inside the signed
/// bytes.
// serde derive: `tag = "purpose"` writes `{"purpose":"upload",...}`; `rename_all`
// lowercases the variant names.
#[derive(Serialize, Deserialize)]
#[serde(tag = "purpose", rename_all = "lowercase", deny_unknown_fields)]
enum Claims {
    Upload {
        user: String,
        catalog_id: i64,
        changeset_id: i64,
        concept: String,
        name: String,
        max: u64,
        media_type: Option<String>,
        exp: u64,
    },
    Download {
        user: String,
        catalog_id: i64,
        sha256: Digest,
        incarnation: Uuid,
        name: String,
        media_type: String,
        exp: u64,
    },
}

/// The key tokens are signed and verified with.
// `hmac::Key` holds the expanded key; the raw bytes are dropped (and zeroed by
// `SecretSlice`) once it is built. Debug is written by hand so the key can never
// be printed.
#[derive(Clone)]
pub struct SigningKey(hmac::Key);

impl std::fmt::Debug for SigningKey {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "formatting glue")
    )]
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SigningKey(..)")
    }
}

impl SigningKey {
    /// Reads the signing key from a file.
    ///
    /// # Arguments
    /// * `path` - the file named by `attachments.token_signing_key_file`; its whole
    ///   content is the key.
    ///
    /// # Returns
    /// The key.
    ///
    /// # Errors
    /// [`OkfError::Io`] when the file cannot be read; [`OkfError::Refused`] when it
    /// holds fewer than 32 bytes, naming the config key and suggesting
    /// `openssl rand 32`.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn load(path: &Path) -> Result<Self, OkfError> {
        let bytes = std::fs::read(path).map_err(|source| OkfError::Io {
            path: path.display().to_string(),
            source,
        })?;
        Self::from_bytes(SecretSlice::from(bytes))
    }

    /// Builds a key from bytes already in memory.
    ///
    /// # Arguments
    /// * `bytes` - the key material; it is zeroed when dropped.
    ///
    /// # Returns
    /// The key.
    ///
    /// # Errors
    /// [`OkfError::Refused`] when there are fewer than 32 bytes.
    #[tracing::instrument(level = "trace", skip_all)]
    pub fn from_bytes(bytes: SecretSlice<u8>) -> Result<Self, OkfError> {
        let secret = bytes.expose_secret();
        if secret.len() < MIN_KEY_BYTES {
            return Err(OkfError::Refused {
                reason: format!(
                    "{KEY_CONFIG} must hold at least {MIN_KEY_BYTES} bytes; \
                     make one with `openssl rand 32 > <file>`"
                ),
            });
        }
        Ok(Self(hmac::Key::new(hmac::HMAC_SHA256, secret)))
    }

    /// Signs a grant into a token valid from `now` for its purpose's lifetime.
    ///
    /// # Arguments
    /// * `grant` - what the token allows.
    /// * `now` - the current time, in Unix seconds.
    ///
    /// # Returns
    /// The token: URL-safe base64 without padding.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn mint(&self, grant: &Grant, now: u64) -> String {
        let claims = match grant {
            Grant::Upload(g) => Claims::Upload {
                user: g.user.clone(),
                catalog_id: g.catalog_id,
                changeset_id: g.changeset_id,
                concept: g.concept.clone(),
                name: g.name.as_str().to_string(),
                max: g.max,
                media_type: g.media_type.clone(),
                exp: now.saturating_add(UPLOAD_LIFETIME.as_secs()),
            },
            Grant::Download(g) => Claims::Download {
                user: g.user.clone(),
                catalog_id: g.catalog_id,
                sha256: g.sha256,
                incarnation: g.incarnation,
                name: g.name.as_str().to_string(),
                media_type: g.media_type.clone(),
                exp: now.saturating_add(DOWNLOAD_LIFETIME.as_secs()),
            },
        };
        // Serializing owned strings and numbers cannot fail.
        let mut signed = serde_json::to_vec(&claims).expect("claims serialize to JSON");
        let tag = hmac::sign(&self.0, &signed);
        signed.extend_from_slice(tag.as_ref());
        URL_SAFE_NO_PAD.encode(signed)
    }

    /// Verifies an upload token.
    ///
    /// # Arguments
    /// * `token` - the token as presented.
    /// * `now` - the current time, in Unix seconds; the token is invalid from its
    ///   `exp` on.
    ///
    /// # Returns
    /// The grant the token carries.
    ///
    /// # Errors
    /// [`TokenRejected`] for any failure; the reason is logged at DEBUG.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn verify_upload(&self, token: &str, now: u64) -> Result<UploadGrant, TokenRejected> {
        match self.verified_claims(token, now)? {
            Claims::Upload {
                user,
                catalog_id,
                changeset_id,
                concept,
                name,
                max,
                media_type,
                ..
            } => Ok(UploadGrant {
                user,
                catalog_id,
                changeset_id,
                concept,
                name: signed_name(&name)?,
                max,
                media_type,
            }),
            Claims::Download { .. } => Err(reject("wrong purpose")),
        }
    }

    /// Verifies a download token.
    ///
    /// # Arguments
    /// * `token` - the token as presented.
    /// * `now` - the current time, in Unix seconds; the token is invalid from its
    ///   `exp` on.
    ///
    /// # Returns
    /// The grant the token carries.
    ///
    /// # Errors
    /// [`TokenRejected`] for any failure; the reason is logged at DEBUG.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn verify_download(&self, token: &str, now: u64) -> Result<DownloadGrant, TokenRejected> {
        match self.verified_claims(token, now)? {
            Claims::Download {
                user,
                catalog_id,
                sha256,
                incarnation,
                name,
                media_type,
                ..
            } => Ok(DownloadGrant {
                user,
                catalog_id,
                sha256,
                incarnation,
                name: signed_name(&name)?,
                media_type,
            }),
            Claims::Upload { .. } => Err(reject("wrong purpose")),
        }
    }

    /// Checks the tag, then parses the claims and checks the expiry.
    #[tracing::instrument(level = "trace", skip_all)]
    fn verified_claims(&self, token: &str, now: u64) -> Result<Claims, TokenRejected> {
        let raw = URL_SAFE_NO_PAD
            .decode(token)
            .map_err(|_| reject("not base64"))?;
        let split = raw
            .len()
            .checked_sub(TAG_BYTES)
            .ok_or_else(|| reject("too short"))?;
        let (claims_bytes, tag) = raw.split_at(split);
        // `hmac::verify` compares in constant time.
        hmac::verify(&self.0, claims_bytes, tag).map_err(|_| reject("bad tag"))?;
        let claims: Claims =
            serde_json::from_slice(claims_bytes).map_err(|_| reject("unreadable claims"))?;
        let exp = match &claims {
            Claims::Upload { exp, .. } | Claims::Download { exp, .. } => *exp,
        };
        if now >= exp {
            return Err(reject("expired"));
        }
        Ok(claims)
    }
}

/// Re-validates a signed filename (it was valid when minted, so this only fails
/// for a token minted by another version with different rules).
#[tracing::instrument(level = "trace", skip_all)]
fn signed_name(name: &str) -> Result<AttachmentName, TokenRejected> {
    AttachmentName::new(name).map_err(|_| reject("invalid name"))
}

/// Logs why a token was rejected (a fixed phrase, never the token) and returns the
/// one error.
#[tracing::instrument(level = "trace", skip_all)]
fn reject(reason: &'static str) -> TokenRejected {
    tracing::debug!(reason, "attachment token rejected");
    TokenRejected
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::subscriber::capture::Capture;
    use hegel::generators;

    const NOW: u64 = 1_800_000_000;

    fn key(byte: u8) -> SigningKey {
        SigningKey::from_bytes(SecretSlice::from(vec![byte; 32])).expect("32 bytes")
    }

    fn upload(media_type: Option<String>) -> UploadGrant {
        UploadGrant {
            user: "alice".to_string(),
            catalog_id: 7,
            changeset_id: 42,
            concept: "notes/topic.md".to_string(),
            name: AttachmentName::new("diagram.png").expect("name"),
            max: 1024,
            media_type,
        }
    }

    fn download() -> DownloadGrant {
        DownloadGrant {
            user: "alice".to_string(),
            catalog_id: 7,
            sha256: Digest::from_bytes([9; 32]),
            incarnation: Uuid::from_u128(5),
            name: AttachmentName::new("diagram.png").expect("name"),
            media_type: "image/png".to_string(),
        }
    }

    #[hegel::test]
    fn tokens_round_trip_before_expiry(tc: hegel::TestCase) {
        let signing = key(1);
        let offset: u64 =
            tc.draw(generators::integers::<u64>().max_value(UPLOAD_LIFETIME.as_secs() - 1));
        let down_offset: u64 =
            tc.draw(generators::integers::<u64>().max_value(DOWNLOAD_LIFETIME.as_secs() - 1));
        let mut up = upload(None);
        up.user = tc.draw(generators::text());
        up.concept = tc.draw(generators::text());
        up.catalog_id = tc.draw(generators::integers::<i64>());
        up.changeset_id = tc.draw(generators::integers::<i64>());
        up.max = tc.draw(generators::integers::<u64>());
        for media_type in [None, Some(tc.draw(generators::text()))] {
            up.media_type = media_type;
            let token = signing.mint(&Grant::Upload(up.clone()), NOW);
            assert_eq!(signing.verify_upload(&token, NOW + offset), Ok(up.clone()));
        }

        let mut down = download();
        down.user = tc.draw(generators::text());
        down.media_type = tc.draw(generators::text());
        down.sha256 = Digest::from_bytes(std::array::from_fn(|i| i as u8 ^ down.user.len() as u8));
        let token = signing.mint(&Grant::Download(down.clone()), NOW);
        assert_eq!(signing.verify_download(&token, NOW + down_offset), Ok(down));
    }

    #[hegel::test]
    fn any_byte_change_is_rejected(tc: hegel::TestCase) {
        let signing = key(1);
        let grant = if tc.draw(generators::booleans()) {
            Grant::Upload(upload(Some("text/plain".to_string())))
        } else {
            Grant::Download(download())
        };
        let token = signing.mint(&grant, NOW);
        let mut raw = URL_SAFE_NO_PAD.decode(&token).expect("token decodes");
        let index = tc.draw(generators::integers::<usize>().max_value(raw.len() - 1));
        let flip: u8 = tc.draw(generators::integers::<u8>().min_value(1));
        raw[index] ^= flip;
        let forged = URL_SAFE_NO_PAD.encode(raw);
        assert_eq!(signing.verify_upload(&forged, NOW), Err(TokenRejected));
        assert_eq!(signing.verify_download(&forged, NOW), Err(TokenRejected));
        // Truncation and extension fail too.
        for cut in [&token[..token.len() - 1], &format!("{token}A")] {
            assert_eq!(signing.verify_upload(cut, NOW), Err(TokenRejected));
            assert_eq!(signing.verify_download(cut, NOW), Err(TokenRejected));
        }
    }

    #[hegel::test]
    fn rejected_from_expiry_on(tc: hegel::TestCase) {
        let signing = key(1);
        let late: u64 = tc.draw(generators::integers::<u64>().max_value(1 << 40));
        let up = signing.mint(&Grant::Upload(upload(None)), NOW);
        let down = signing.mint(&Grant::Download(download()), NOW);

        let last_up = NOW + UPLOAD_LIFETIME.as_secs();
        assert!(signing.verify_upload(&up, last_up - 1).is_ok());
        assert_eq!(
            signing.verify_upload(&up, last_up + late),
            Err(TokenRejected)
        );
        let last_down = NOW + DOWNLOAD_LIFETIME.as_secs();
        assert!(signing.verify_download(&down, last_down - 1).is_ok());
        assert_eq!(
            signing.verify_download(&down, last_down + late),
            Err(TokenRejected)
        );
    }

    #[test]
    fn wrong_purpose_is_rejected() {
        let signing = key(1);
        let up = signing.mint(&Grant::Upload(upload(None)), NOW);
        let down = signing.mint(&Grant::Download(download()), NOW);
        assert_eq!(signing.verify_download(&up, NOW), Err(TokenRejected));
        assert_eq!(signing.verify_upload(&down, NOW), Err(TokenRejected));
        assert!(signing.verify_upload(&up, NOW).is_ok());
        assert!(signing.verify_download(&down, NOW).is_ok());
    }

    #[test]
    fn foreign_key_is_rejected() {
        let token = key(1).mint(&Grant::Upload(upload(None)), NOW);
        assert_eq!(key(2).verify_upload(&token, NOW), Err(TokenRejected));
        assert!(key(1).verify_upload(&token, NOW).is_ok());
    }

    #[test]
    fn short_keys_are_refused() {
        for len in [0, 1, 31] {
            let error =
                SigningKey::from_bytes(SecretSlice::from(vec![7u8; len])).expect_err("short key");
            let text = error.to_string();
            assert!(
                text.contains("attachments.token_signing_key_file"),
                "{text}"
            );
            assert!(text.contains("openssl rand 32"), "{text}");
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let short = dir.path().join("short.key");
        std::fs::write(&short, [1u8; 31]).expect("write");
        assert!(matches!(
            SigningKey::load(&short),
            Err(OkfError::Refused { .. })
        ));
        let good = dir.path().join("good.key");
        std::fs::write(&good, [1u8; 32]).expect("write");
        let loaded = SigningKey::load(&good).expect("32 bytes load");
        let token = loaded.mint(&Grant::Upload(upload(None)), NOW);
        assert!(key(1).verify_upload(&token, NOW).is_ok());
        assert!(matches!(
            SigningKey::load(&dir.path().join("missing.key")),
            Err(OkfError::Io { .. })
        ));
    }

    #[test]
    fn rejection_never_logs_the_token() {
        let signing = key(1);
        let up = signing.mint(&Grant::Upload(upload(None)), NOW);
        let down = signing.mint(&Grant::Download(download()), NOW);
        let mut raw = URL_SAFE_NO_PAD.decode(&up).expect("decodes");
        raw[3] ^= 1;
        let forged = URL_SAFE_NO_PAD.encode(raw);
        let other = key(2).mint(&Grant::Upload(upload(None)), NOW);

        let capture = Capture::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(capture.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .finish();
        let guard = crate::test_tracing::set_default(subscriber);
        let attempts = [
            (&up, NOW + UPLOAD_LIFETIME.as_secs()),
            (&forged, NOW),
            (&other, NOW),
            (&down, NOW),
        ];
        for (token, at) in attempts {
            assert!(signing.verify_upload(token, at).is_err());
        }
        assert!(signing.verify_download("not a token", NOW).is_err());
        drop(guard);

        let logged = capture.text();
        assert!(
            logged.contains("rejected"),
            "events were captured: {logged}"
        );
        for token in [&up, &down, &forged, &other] {
            assert!(!logged.contains(token.as_str()), "{logged}");
        }
    }
}
