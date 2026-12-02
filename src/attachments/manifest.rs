//! The attachment manifest and path rules.
//!
//! An attachment is stored as a document at `<concept stem>.files/<filename>`
//! whose content is a [`Manifest`]: the digest, size and media type of bytes
//! kept in a bucket. The path rules here keep an attachment from ever being
//! mistaken for a concept, and keep every accepted name a single path segment.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use unicode_normalization::UnicodeNormalization;
use uuid::Uuid;

use crate::error::OkfError;
use crate::okf::paths::{basename, dirname, is_concept, normpath};

/// The longest attachment filename, in bytes (a common filesystem limit).
const MAX_NAME_BYTES: usize = 255;
/// The suffix of the directory holding a concept's attachments.
const FILES_SUFFIX: &str = ".files";
/// A filename ending this way would be taken for a concept.
const CONCEPT_SUFFIX: &str = ".md";
/// A filename ending this way is reserved for the tombstones export writes (Task 13).
pub const TOMBSTONE_SUFFIX: &str = ".purged.json";

/// A validated attachment filename: one NFC path segment, 1-255 bytes, no
/// control characters, no `/` or `\`, not `.` or `..`, and not ending in `.md`
/// or `.purged.json`.
// The field is private: the only way to make one is `new`, so a value in hand
// is always valid. Equality compares the normalized text.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AttachmentName(String);

impl AttachmentName {
    /// Checks and normalizes a filename.
    ///
    /// # Arguments
    /// * `name` - the filename as the caller gave it; it is NFC-normalized, so the
    ///   same name typed with composed or decomposed characters is one name.
    ///
    /// # Returns
    /// The validated name.
    ///
    /// # Errors
    /// [`OkfError::InvalidPath`] naming the rule: empty, over 255 bytes, a control
    /// character, `/` or `\`, `.` or `..`, a trailing `.md` (so an attachment is
    /// never mistaken for a concept) or `.purged.json` (reserved for exported
    /// tombstones), or a name the catalog's path rules would change.
    #[tracing::instrument(level = "trace", skip_all)]
    pub fn new(name: &str) -> Result<Self, OkfError> {
        // `nfc()` is an iterator adapter over chars (from the `UnicodeNormalization`
        // trait); `collect` builds the normalized `String`.
        let normalized: String = name.nfc().collect();
        let refuse = |reason: &str| OkfError::InvalidPath {
            path: name.to_string(),
            reason: format!("not an attachment name: {reason}"),
        };
        if normalized.is_empty() {
            return Err(refuse("it is empty"));
        }
        if normalized.len() > MAX_NAME_BYTES {
            return Err(refuse("it is longer than 255 bytes"));
        }
        if normalized.chars().any(char::is_control) {
            return Err(refuse("it has a control character"));
        }
        if normalized.contains(['/', '\\']) {
            return Err(refuse("it has a `/` or `\\`"));
        }
        if normalized == "." || normalized == ".." {
            return Err(refuse("it is `.` or `..`"));
        }
        if normalized.ends_with(CONCEPT_SUFFIX) {
            return Err(refuse("it ends in `.md`, which names a concept"));
        }
        if normalized.ends_with(TOMBSTONE_SUFFIX) {
            return Err(refuse("it ends in `.purged.json`, which is reserved"));
        }
        if normpath(&normalized) != normalized {
            return Err(refuse("the catalog's path rules would change it"));
        }
        Ok(Self(normalized))
    }

    /// The name as text.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one-line accessor")
    )]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for AttachmentName {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "trivial conversion to text")
    )]
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// A SHA-256 digest, written as 64 lowercase hex characters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Digest([u8; 32]);

impl Digest {
    /// Wraps the 32 bytes of a SHA-256 digest.
    ///
    /// # Arguments
    /// * `bytes` - the digest.
    ///
    /// # Returns
    /// The digest.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one-line constructor")
    )]
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// The 32 digest bytes.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one-line accessor")
    )]
    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Reads 64 lowercase hex characters.
    ///
    /// # Arguments
    /// * `text` - the hex text.
    ///
    /// # Returns
    /// The digest.
    ///
    /// # Errors
    /// [`OkfError::Refused`] when the text is not exactly 64 lowercase hex characters.
    #[tracing::instrument(level = "trace", skip_all)]
    pub fn parse(text: &str) -> Result<Self, OkfError> {
        let refused = || OkfError::Refused {
            reason: "a digest is 64 lowercase hex characters".to_string(),
        };
        let bytes = text.as_bytes();
        if bytes.len() != 64 {
            return Err(refused());
        }
        // One hex digit's value; uppercase is refused so a digest has one spelling.
        let nibble = |digit: u8| match digit {
            b'0'..=b'9' => Some(digit - b'0'),
            b'a'..=b'f' => Some(digit - b'a' + 10),
            _ => None,
        };
        let mut out = [0u8; 32];
        for (index, slot) in out.iter_mut().enumerate() {
            let (high, low) = (nibble(bytes[2 * index]), nibble(bytes[2 * index + 1]));
            let (Some(high), Some(low)) = (high, low) else {
                return Err(refused());
            };
            *slot = high << 4 | low;
        }
        Ok(Self(out))
    }
}

impl std::fmt::Display for Digest {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "trivial conversion to text")
    )]
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0
            .iter()
            .try_for_each(|byte| write!(formatter, "{byte:02x}"))
    }
}

impl Serialize for Digest {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "serde glue")
    )]
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Digest {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "serde glue")
    )]
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // `Cow` borrows the text when the input allows and copies it otherwise.
        let text = <std::borrow::Cow<'de, str>>::deserialize(deserializer)?;
        Self::parse(&text).map_err(serde::de::Error::custom)
    }
}

/// Drops the one leading `/` a client may write before a catalog path.
///
/// # Arguments
/// * `path` - a catalog path, with or without one leading `/`.
///
/// # Returns
/// The path without it, or `None` when another `/` follows (a repeated leading
/// slash is never a catalog path). The one rule `AttachmentPath::new` and
/// `AttachmentPath::parse` share, so they agree on every input.
#[tracing::instrument(level = "trace", skip_all)]
fn catalog_relative(path: &str) -> Option<&str> {
    let relative = path.strip_prefix('/').unwrap_or(path);
    (!relative.starts_with('/')).then_some(relative)
}

/// `<concept stem>.files/<name>` and its owning concept `<concept stem>.md`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AttachmentPath {
    /// The owning concept's path, catalog-relative, no leading `/`.
    concept: String,
    name: AttachmentName,
}

impl AttachmentPath {
    /// The attachment `name` of the concept at `concept_path`.
    ///
    /// # Arguments
    /// * `concept_path` - a concept path ending in `.md` (a leading `/` is dropped).
    /// * `name` - the attachment's filename.
    ///
    /// # Returns
    /// The attachment path.
    ///
    /// # Errors
    /// [`OkfError::InvalidPath`] when `concept_path` is not a normalized concept
    /// path (not `.md`, one of the reserved names such as `index.md`, or it
    /// climbs out of the catalog).
    #[tracing::instrument(level = "trace", skip_all)]
    pub fn new(concept_path: &str, name: AttachmentName) -> Result<Self, OkfError> {
        let concept = catalog_relative(concept_path).unwrap_or("");
        let stem = concept.strip_suffix(CONCEPT_SUFFIX).unwrap_or("");
        let valid = !basename(stem).is_empty()
            && is_concept(concept)
            && normpath(concept) == concept
            && !concept.starts_with("../");
        if !valid {
            return Err(OkfError::InvalidPath {
                path: concept_path.to_string(),
                reason: "attachments belong to a concept: a normalized path ending in `.md`, \
                         with at most one leading `/`, not a reserved file such as index.md"
                    .to_string(),
            });
        }
        Ok(Self {
            concept: concept.to_string(),
            name,
        })
    }

    /// Reads an attachment path (plan decision P3).
    ///
    /// # Arguments
    /// * `path` - a catalog path, with or without a leading `/`.
    ///
    /// # Returns
    /// `Some` exactly when the parent directory's basename ends in `.files`, its stem
    /// is non-empty, the final segment is a valid [`AttachmentName`] and the owning
    /// concept path is valid; `None` for every other path.
    #[tracing::instrument(level = "trace", skip_all)]
    pub fn parse(path: &str) -> Option<Self> {
        let path = catalog_relative(path)?;
        let directory = dirname(path);
        let stem_directory = directory.strip_suffix(FILES_SUFFIX)?;
        if basename(stem_directory).is_empty() {
            return None;
        }
        let name = AttachmentName::new(basename(path)).ok()?;
        // A name that normalization changed is a different path: not this attachment's.
        if name.as_str() != basename(path) {
            return None;
        }
        Self::new(&format!("{stem_directory}{CONCEPT_SUFFIX}"), name).ok()
    }

    /// The attachment's catalog path, `<concept stem>.files/<name>`.
    #[tracing::instrument(level = "trace", skip_all)]
    pub fn path(&self) -> String {
        let stem = self
            .concept
            .strip_suffix(CONCEPT_SUFFIX)
            .unwrap_or(&self.concept);
        format!("{stem}{FILES_SUFFIX}/{}", self.name)
    }

    /// The owning concept's path, `<concept stem>.md`.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one-line accessor")
    )]
    pub fn concept(&self) -> &str {
        &self.concept
    }

    /// The attachment's filename.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(uninstrumented_fn, reason = "one-line accessor")
    )]
    pub fn name(&self) -> &AttachmentName {
        &self.name
    }
}

/// An attachment document's content.
///
/// Serialized as JSON with keys in sorted order and no whitespace, so two equal
/// manifests are equal bytes and diff as equal. The fields of each variant are
/// declared in key order for that reason; `manifest_bytes_are_stable` pins it.
// `untagged`: the JSON has no variant tag; serde tries each variant in turn.
// `deny_unknown_fields` makes a stray key fail both variants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Manifest {
    /// Bytes that are stored. `incarnation` names the `attachment_blobs` row the
    /// bytes were staged against; a purge ends it, and a later upload of the same
    /// bytes starts a new one.
    Live {
        /// The bytes' incarnation.
        incarnation: Uuid,
        /// The media type, sniffed at upload.
        media_type: String,
        /// The SHA-256 of the bytes.
        sha256: Digest,
        /// The size in bytes.
        size: u64,
        /// The user who uploaded the bytes (an id, never a name).
        uploaded_by: String,
    },
    /// Bytes an owner or an operator purged: the tombstone keeps what the file was.
    Purged {
        /// The media type the bytes had.
        media_type: String,
        /// Always `true`; checked on deserialize so a live manifest is never
        /// read as a tombstone.
        #[serde(deserialize_with = "must_be_true")]
        purged: bool,
        /// The SHA-256 the bytes had.
        sha256: Digest,
        /// The size the bytes had.
        size: u64,
    },
}

/// Reads a boolean that must be `true`.
///
/// # Errors
/// A serde error when the value is `false`.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(uninstrumented_fn, reason = "serde glue")
)]
fn must_be_true<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    if bool::deserialize(deserializer)? {
        Ok(true)
    } else {
        Err(serde::de::Error::custom("`purged` must be true"))
    }
}

impl Manifest {
    /// The manifest's stable bytes.
    ///
    /// # Returns
    /// Compact JSON with sorted keys.
    ///
    /// # Errors
    /// [`OkfError::Refused`] if serialization fails (it cannot for these fields).
    #[tracing::instrument(level = "trace", skip_all)]
    pub fn to_bytes(&self) -> Result<Vec<u8>, OkfError> {
        serde_json::to_vec(self).map_err(|error| OkfError::Refused {
            reason: format!("manifest does not serialize: {error}"),
        })
    }

    /// Reads a manifest.
    ///
    /// # Arguments
    /// * `bytes` - a document's content.
    ///
    /// # Returns
    /// The manifest.
    ///
    /// # Errors
    /// [`OkfError::Refused`] when the bytes are not a manifest: bad JSON, an
    /// unknown field, a missing one, or `purged: false`.
    #[tracing::instrument(level = "trace", skip_all)]
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, OkfError> {
        serde_json::from_slice(bytes).map_err(|error| OkfError::Refused {
            reason: format!("not an attachment manifest: {error}"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn live() -> Manifest {
        Manifest::Live {
            incarnation: Uuid::from_u128(0x1234_5678_9abc_def0_1234_5678_9abc_def0),
            media_type: "image/png".to_string(),
            sha256: Digest::parse(DIGEST).unwrap(),
            size: 42,
            uploaded_by: "alice".to_string(),
        }
    }

    #[hegel::test]
    fn attachment_names_follow_the_rules(tc: hegel::TestCase) {
        use hegel::generators;
        let text: String = tc.draw(generators::text());
        let Ok(name) = AttachmentName::new(&text) else {
            return;
        };

        let normalized = name.as_str();
        assert!(!normalized.is_empty() && normalized.len() <= MAX_NAME_BYTES);
        assert!(!normalized.contains(['/', '\\']));
        assert!(!normalized.chars().any(char::is_control));
        assert!(!normalized.ends_with(".md") && !normalized.ends_with(".purged.json"));
        // Normalizing again changes nothing.
        assert_eq!(AttachmentName::new(normalized).unwrap(), name);
        let path = AttachmentPath::new("notes/topic.md", name.clone()).unwrap();
        assert_eq!(AttachmentPath::parse(&path.path()), Some(path));

        // Whatever concept path is accepted is canonical and round-trips.
        let slashes: usize = tc.draw(generators::integers::<usize>().max_value(3));
        let concept: String = tc.draw(generators::text());
        let concept = format!("{}{concept}", "/".repeat(slashes));
        // `parse` and `new` agree on every input: for one stem and slash prefix,
        // `new` accepts the concept path exactly when `parse` accepts the
        // attachment path built from it, and they yield the same value.
        let stem: String = tc.draw(generators::text());
        let prefix = "/".repeat(slashes);
        let built = AttachmentPath::new(&format!("{prefix}{stem}.md"), name.clone());
        let read = AttachmentPath::parse(&format!("{prefix}{stem}.files/{name}"));
        assert_eq!(built.ok(), read, "{prefix}{stem:?}");

        if let Ok(path) = AttachmentPath::new(&concept, name.clone()) {
            assert!(!path.concept().starts_with('/'));
            assert_eq!(normpath(path.concept()), path.concept());
            assert_eq!(AttachmentPath::parse(&path.path()), Some(path));
        }
    }

    #[test]
    fn repeated_leading_slashes_are_refused() {
        let name = AttachmentName::new("a.png").unwrap();
        for bad in ["//infra/a.md", "///a.md", "//a.md"] {
            assert!(AttachmentPath::new(bad, name.clone()).is_err(), "{bad}");
        }
        for bad in [
            "//infra/a.files/b.png",
            "///a.files/b.png",
            "//a.files/b.png",
        ] {
            assert_eq!(AttachmentPath::parse(bad), None, "{bad}");
        }
        let one = AttachmentPath::new("/infra/a.md", name).unwrap();
        assert_eq!(one.concept(), "infra/a.md");
        assert_eq!(AttachmentPath::parse(&one.path()), Some(one));
    }

    #[test]
    fn md_dot_and_tombstone_suffix_names_are_refused() {
        for bad in [
            "",
            ".",
            "..",
            "notes.md",
            "x.purged.json",
            "a/b",
            "a\\b",
            "tab\there",
            "nul\0",
            &"a".repeat(256),
        ] {
            assert!(AttachmentName::new(bad).is_err(), "{bad:?}");
        }
        for good in [
            "diagram.png",
            ".hidden",
            "a b.txt",
            "notes.md.txt",
            &"a".repeat(255),
        ] {
            assert!(AttachmentName::new(good).is_ok(), "{good:?}");
        }
        // 255 bytes counts bytes, not characters: 128 two-byte characters are 256.
        assert!(AttachmentName::new(&"\u{e9}".repeat(128)).is_err());
    }

    #[test]
    fn names_are_normalized_to_nfc() {
        let decomposed = AttachmentName::new("cafe\u{301}.png").unwrap();
        let composed = AttachmentName::new("caf\u{e9}.png").unwrap();
        assert_eq!(decomposed, composed);
        assert_eq!(decomposed.as_str(), "caf\u{e9}.png");
    }

    #[test]
    fn parse_recognizes_only_files_directories() {
        let name = AttachmentName::new("a.png").unwrap();
        let path = AttachmentPath::new("/infra/time-server.md", name).unwrap();
        assert_eq!(path.path(), "infra/time-server.files/a.png");
        assert_eq!(path.concept(), "infra/time-server.md");
        assert_eq!(AttachmentPath::parse(&path.path()), Some(path.clone()));
        assert_eq!(
            AttachmentPath::parse("/infra/time-server.files/a.png"),
            Some(path)
        );

        for not_attachment in [
            "infra/time-server.md",
            "infra/time-server/a.png",
            "infra/.files/a.png",
            ".files/a.png",
            "a.files",
            "a.files/b.md",
            "a.files/deeper/b.png",
            "a.files/",
            "index.files/a.png",
            "../a.files/b.png",
            "a/../b.files/c.png",
        ] {
            assert_eq!(
                AttachmentPath::parse(not_attachment),
                None,
                "{not_attachment}"
            );
        }
        let name = AttachmentName::new("a.png").unwrap();
        assert!(AttachmentPath::new("infra/readme.txt", name.clone()).is_err());
        assert!(AttachmentPath::new("infra/index.md", name.clone()).is_err());
        assert!(AttachmentPath::new("../x.md", name.clone()).is_err());
        assert!(AttachmentPath::new(".md", name).is_err());
    }

    #[test]
    fn manifest_bytes_are_stable() {
        let bytes = live().to_bytes().unwrap();

        assert_eq!(
            String::from_utf8(bytes.clone()).unwrap(),
            format!(
                "{{\"incarnation\":\"12345678-9abc-def0-1234-56789abcdef0\",\
                 \"media_type\":\"image/png\",\"sha256\":\"{DIGEST}\",\"size\":42,\
                 \"uploaded_by\":\"alice\"}}"
            )
        );
        assert_eq!(Manifest::from_bytes(&bytes).unwrap(), live());
        // Unknown fields and a bad digest are refused.
        let with_extra = String::from_utf8(bytes)
            .unwrap()
            .replace("\"size\"", "\"extra\":1,\"size\"");
        assert!(Manifest::from_bytes(with_extra.as_bytes()).is_err());
        let upper = format!(
            "{{\"purged\":true,\"sha256\":\"{}\",\"size\":1,\"media_type\":\"x\"}}",
            DIGEST.to_uppercase()
        );
        assert!(Manifest::from_bytes(upper.as_bytes()).is_err());
    }

    #[test]
    fn purged_manifest_round_trips() {
        let purged = Manifest::Purged {
            media_type: "text/plain".to_string(),
            purged: true,
            sha256: Digest::parse(DIGEST).unwrap(),
            size: 7,
        };

        let bytes = purged.to_bytes().unwrap();

        assert_eq!(
            String::from_utf8(bytes.clone()).unwrap(),
            format!("{{\"media_type\":\"text/plain\",\"purged\":true,\"sha256\":\"{DIGEST}\",\"size\":7}}")
        );
        assert_eq!(Manifest::from_bytes(&bytes).unwrap(), purged);
        let not_purged = String::from_utf8(bytes).unwrap().replace("true", "false");
        assert!(Manifest::from_bytes(not_purged.as_bytes()).is_err());
        // A live manifest is never read as a tombstone.
        assert!(matches!(
            Manifest::from_bytes(&live().to_bytes().unwrap()).unwrap(),
            Manifest::Live { .. }
        ));
    }

    #[test]
    fn digest_is_64_lowercase_hex() {
        let digest = Digest::parse(DIGEST).unwrap();
        assert_eq!(digest.to_string(), DIGEST);
        assert_eq!(digest.as_bytes()[0], 0x01);
        assert_eq!(Digest::from_bytes(*digest.as_bytes()), digest);
        for bad in [
            "",
            "abc",
            &DIGEST[1..],
            &format!("{DIGEST}0"),
            &"g".repeat(64),
        ] {
            assert!(Digest::parse(bad).is_err(), "{bad}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn uuid_columns_round_trip_through_sqlx() {
        let db = crate::db::test_db().await;
        let id = Uuid::new_v4();

        let back: Uuid = sqlx::query_scalar("SELECT $1::uuid")
            .bind(id)
            .fetch_one(&db.pool)
            .await
            .unwrap();

        assert_eq!(back, id);
    }
}
