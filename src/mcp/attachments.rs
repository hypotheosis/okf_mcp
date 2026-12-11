//! The attachment tools (plan Tasks 8, 10, 11 and 14): `attach`, `attach_inline`,
//! `get_attachment`, `move_attachment` and `purge_attachment`. Offered only when `[attachments]` is enabled
//! ([`crate::mcp::OkfServer::new`] drops them otherwise, as it drops
//! `send_feedback` without `[feedback]`).
//!
//! `attach` mints a short-lived upload link for a file the caller holds
//! (the bytes never pass through the model); `attach_inline` stages small text
//! or base64 bytes directly. Both stage in a changeset the caller opened, and
//! nothing is visible until `publish`. `get_attachment` reads an attachment
//! back: a short-lived download link, or the text itself for a small text file.
//! `move_attachment` moves one file to another concept, keeping its bytes.
//! `purge_attachment` deletes a file's bytes for good and tombstones every
//! manifest that named them; it acts at once and is for catalog owners.

use axum::http::request::Parts;
use base64::engine::general_purpose::STANDARD;
use base64::Engine as _;
use bytes::Bytes;
use chrono::SecondsFormat;
use rmcp::handler::server::tool::Extension;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::CallToolResult;
use rmcp::{tool, tool_router, Json};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::attachments::buckets::DownloadMode;
use crate::attachments::download::{blob, captured_text, content_disposition, manifest_bytes};
use crate::attachments::ingest::{self, BucketHandle, Source};
use crate::attachments::manifest::{AttachmentName, AttachmentPath, Digest, Manifest};
use crate::attachments::purge::{self, PurgeArgs, PurgeReport};
use crate::attachments::store::ObjectKey;
use crate::attachments::token::{
    DownloadGrant, Grant, UploadGrant, DOWNLOAD_LIFETIME, UPLOAD_LIFETIME,
};
use crate::error::OkfError;
use crate::mcp::context::{Pinned, ToolContext};
use crate::mcp::{reply, reply_write, OkfServer};
use crate::okf::ops;
use crate::okf::paths::in_files_tree;
use crate::store::audit::AccessKind;
use crate::store::catalogs;
use crate::store::history::content_at;
use crate::store::keys::Access;
use crate::write::{apply, WriteReport};

/// The tools this module registers, which the server drops without `[attachments]`.
pub(crate) const TOOLS: [&str; 5] = [
    "attach",
    "attach_inline",
    "get_attachment",
    "move_attachment",
    "purge_attachment",
];

/// The longest media type a caller may declare, in bytes.
const MAX_MEDIA_TYPE_BYTES: usize = 127;

/// `attach`'s arguments. Doc comments are the parameters' descriptions in the
/// tool's input schema.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
pub struct AttachParams {
    /// The changeset to stage in: the handle `open_changeset` returned.
    pub changeset: String,
    /// The concept the file belongs to, `.md` included, e.g. `/infra/ntp.md`; it must exist in the catalog or the changeset.
    pub concept: String,
    /// The file's name, one path segment, e.g. `diagram.png`. Attaching a name that exists replaces that file.
    pub filename: String,
    /// The media type to record, e.g. `image/png` (default: sniffed from the bytes).
    pub media_type: Option<String>,
}

/// `attach`'s result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct AttachLink {
    /// Where to `PUT` the file's bytes. The link is the credential: do not share or log it.
    pub upload_url: String,
    /// When the link stops working (RFC 3339).
    pub expires_at: String,
    /// The most bytes the upload may carry.
    pub max_bytes: u64,
    /// A shell command that uploads a file with `curl`; replace `FILE` with its path.
    pub command: String,
}

/// `attach_inline`'s arguments.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
pub struct AttachInlineParams {
    /// The changeset to stage in: the handle `open_changeset` returned.
    pub changeset: String,
    /// The concept the file belongs to, `.md` included, e.g. `/infra/ntp.md`; it must exist in the catalog or the changeset.
    pub concept: String,
    /// The file's name, one path segment, e.g. `notes.txt`. Attaching a name that exists replaces that file.
    pub filename: String,
    /// The file's text (UTF-8). Give exactly one of `text` and `base64`.
    pub text: Option<String>,
    /// The file's bytes, base64 (standard alphabet). Give exactly one of `text` and `base64`.
    pub base64: Option<String>,
    /// The media type to record, e.g. `text/markdown` (default: sniffed from the bytes).
    pub media_type: Option<String>,
}

/// `attach_inline`'s result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Attached {
    /// The changeset the attachment is staged in.
    pub changeset: String,
    /// The attachment's `/`-prefixed path, `<concept stem>.files/<filename>`.
    pub path: String,
    /// The bytes' SHA-256, 64 lowercase hex characters.
    pub sha256: String,
    /// The bytes' length.
    pub size: u64,
}

/// Checks a declared media type: `type/subtype`, printable ASCII without
/// spaces, short.
///
/// # Arguments
/// * `media_type` - what the caller declared.
///
/// # Returns
/// The type, unchanged.
///
/// # Errors
/// [`OkfError::Refused`] naming the rule.
#[tracing::instrument(level = "trace", skip_all)]
fn check_media_type(media_type: &str) -> Result<&str, OkfError> {
    let printable = media_type.bytes().all(|byte| byte.is_ascii_graphic());
    let shaped = media_type.split_once('/').is_some_and(|(kind, subtype)| {
        !kind.is_empty() && !subtype.is_empty() && !subtype.contains('/')
    });
    if media_type.len() > MAX_MEDIA_TYPE_BYTES || !printable || !shaped {
        return Err(OkfError::Refused {
            reason: "media_type must look like `type/subtype`, without spaces".to_string(),
        });
    }
    Ok(media_type)
}

/// Resolves an attachment's path and checks its concept exists in the changeset.
///
/// # Arguments
/// * `ctx` - the call's context.
/// * `pinned` - the changeset.
/// * `concept` - the owning concept's path.
/// * `filename` - the attachment's name.
///
/// # Returns
/// The attachment path.
///
/// # Errors
/// [`OkfError::InvalidPath`] for a name that is not one valid segment, a
/// concept path that is not a concept, one inside a `.files` tree (an
/// attachment has no attachments), or one that does not exist;
/// [`OkfError::Busy`] as [`ToolContext::view`].
#[tracing::instrument(level = "debug", skip_all)]
async fn resolve_path(
    ctx: &ToolContext,
    pinned: &Pinned,
    concept: &str,
    filename: &str,
) -> Result<AttachmentPath, OkfError> {
    let name = AttachmentName::new(filename)?;
    let path = AttachmentPath::new(concept, name)?;
    if in_files_tree(path.concept()) {
        return Err(OkfError::InvalidPath {
            path: concept.to_string(),
            reason: "a file inside a `.files` folder cannot have attachments of its own"
                .to_string(),
        });
    }
    let view = ctx.view(&pinned.state, Some(pinned)).await?;
    if view.snapshot().get(path.concept()).is_none() {
        return Err(OkfError::InvalidPath {
            path: concept.to_string(),
            reason: "the concept does not exist in this changeset; create it first".to_string(),
        });
    }
    Ok(path)
}

/// The common start of both tools: the changeset, and a catalog ready for
/// attachments.
///
/// # Arguments
/// * `ctx` - the call's context.
/// * `changeset` - the changeset handle.
///
/// # Returns
/// The pinned changeset.
///
/// # Errors
/// As [`ToolContext::changeset`] for write access; [`OkfError::Refused`] when
/// the catalog is not ready ([`ingest::ensure_ready`]).
#[tracing::instrument(level = "debug", skip_all)]
async fn begin(ctx: &ToolContext, changeset: &str) -> Result<Pinned, OkfError> {
    let pinned = ctx.changeset(changeset, Access::Write).await?;
    let catalog = ingest::catalog_row(ctx.app(), pinned.state.id()).await?;
    ingest::ensure_ready(ctx.app(), &catalog).await?;
    Ok(pinned)
}

/// Mints an upload link for one attachment.
///
/// # Arguments
/// * `ctx` - the call's context.
/// * `params` - the changeset, concept, filename and declared type.
///
/// # Returns
/// The link, its expiry, the size cap and a `curl` command.
///
/// # Errors
/// [`OkfError::Refused`] without a `public_url` (the link could not name this
/// server; use `attach_inline`), for a credential with no user, or a catalog
/// that is not ready; [`OkfError::InvalidPath`] as [`resolve_path`]; as
/// [`ToolContext::changeset`].
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn attach(
    ctx: &ToolContext,
    params: AttachParams,
) -> Result<AttachLink, OkfError> {
    let app = ctx.app();
    let (Some(key), Some(public_url)) = (app.attachment_key(), app.config().public_url.as_deref())
    else {
        return Err(OkfError::Refused {
            reason:
                "upload links need `public_url` in the server's configuration; this server has \
                     none, so use attach_inline for small files"
                    .to_string(),
        });
    };
    let user = ctx
        .principal()
        .user_id
        .clone()
        .ok_or_else(|| OkfError::Refused {
            reason: "attachments are recorded against a user; this credential has none".to_string(),
        })?;
    let AttachParams {
        changeset,
        concept,
        filename,
        media_type,
    } = params;
    if let Some(media_type) = &media_type {
        check_media_type(media_type)?;
    }
    let pinned = begin(ctx, &changeset).await?;
    let path = resolve_path(ctx, &pinned, &concept, &filename).await?;
    let max = app.config().attachments.max_file_size.as_u64();
    let now = app.clock().now();
    let grant = Grant::Upload(UploadGrant {
        user,
        catalog_id: pinned.state.id(),
        changeset_id: pinned.row.id,
        concept: path.concept().to_string(),
        name: path.name().clone(),
        max,
        media_type,
    });
    let token = key.mint(&grant, u64::try_from(now.timestamp()).unwrap_or(0));
    let upload_url = format!(
        "{}/attachments/upload/{token}",
        public_url.trim_end_matches('/')
    );
    let lifetime = chrono::Duration::from_std(UPLOAD_LIFETIME).unwrap_or_default();
    Ok(AttachLink {
        command: format!("curl --fail-with-body --upload-file FILE '{upload_url}'"),
        upload_url,
        expires_at: (now + lifetime).to_rfc3339_opts(SecondsFormat::Secs, true),
        max_bytes: max,
    })
}

/// Stages small bytes in a changeset.
///
/// # Arguments
/// * `ctx` - the call's context.
/// * `params` - the changeset, concept, filename and exactly one of `text` and `base64`.
///
/// # Returns
/// The staged attachment.
///
/// # Errors
/// [`OkfError::Refused`] unless exactly one of `text` and `base64` is given,
/// for bad base64, or a catalog that is not ready;
/// [`OkfError::AttachmentTooLarge`] past `inline_max`;
/// [`OkfError::SecretDetected`] for text that holds a secret; as
/// [`ingest::stage`] and [`resolve_path`].
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn attach_inline(
    ctx: &ToolContext,
    params: AttachInlineParams,
) -> Result<Attached, OkfError> {
    let AttachInlineParams {
        changeset,
        concept,
        filename,
        text,
        base64,
        media_type,
    } = params;
    let inline_max = ctx.app().config().attachments.inline_max.as_u64();
    let too_large = OkfError::AttachmentTooLarge { max: inline_max };
    let bytes = match (text, base64) {
        (Some(text), None) => {
            if u64::try_from(text.len()).unwrap_or(u64::MAX) > inline_max {
                return Err(too_large);
            }
            Bytes::from(text.into_bytes())
        }
        (None, Some(encoded)) => {
            // Four base64 characters carry three bytes: refuse an encoding too
            // long to fit before allocating for its decoding.
            let longest = inline_max.saturating_add(2) / 3 * 4;
            if u64::try_from(encoded.len()).unwrap_or(u64::MAX) > longest.saturating_add(4) {
                return Err(too_large);
            }
            let decoded = STANDARD
                .decode(encoded.trim())
                .map_err(|_| OkfError::Refused {
                    reason: "base64 is not valid standard base64".to_string(),
                })?;
            if u64::try_from(decoded.len()).unwrap_or(u64::MAX) > inline_max {
                return Err(too_large);
            }
            Bytes::from(decoded)
        }
        _ => {
            return Err(OkfError::Refused {
                reason: "give exactly one of `text` and `base64`".to_string(),
            })
        }
    };
    if let Some(media_type) = &media_type {
        check_media_type(media_type)?;
    }
    let pinned = begin(ctx, &changeset).await?;
    let path = resolve_path(ctx, &pinned, &concept, &filename).await?;
    let staged = Box::pin(ingest::stage(
        ctx,
        &pinned,
        &path,
        Source::Bytes(bytes),
        media_type.as_deref(),
        None,
    ))
    .await?;
    Ok(Attached {
        changeset,
        path: format!("/{}", staged.path),
        sha256: staged.sha256.to_string(),
        size: staged.size,
    })
}

/// `get_attachment`'s arguments.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
pub struct GetAttachmentParams {
    /// The attachment's path, `<concept stem>.files/<filename>`, e.g. `/infra/ntp.files/diagram.png`.
    pub path: String,
    /// The catalog id (the `name` from `list_catalogs`; default: the first selected catalog; when `list_catalogs` shows an empty selection, pass `catalog`).
    pub catalog: Option<String>,
    /// Read the attachment as it was at this revision of its manifest (see `history`). Not with `changeset`.
    pub revision: Option<i32>,
    /// Read through this changeset's drafts (its handle), to fetch a file staged and not yet published. Not with `revision`.
    pub changeset: Option<String>,
    /// Also return the file's text, for a text file of at most the server's inline limit; any other file is refused, and `download_url` fetches it.
    #[serde(default)]
    pub inline: bool,
}

/// `get_attachment`'s result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct AttachmentDownload {
    /// The attachment's `/`-prefixed path.
    pub path: String,
    /// The bytes' SHA-256, 64 lowercase hex characters.
    pub sha256: String,
    /// The bytes' length.
    pub size: u64,
    /// The media type recorded for the file.
    pub media_type: String,
    /// Where to `GET` the bytes. The link is the credential: do not share or log it. Absent only
    /// when `inline` returned the text and the server cannot mint a link (no `public_url`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub download_url: Option<String>,
    /// When the link stops working (RFC 3339), five minutes after the call; absent with no link.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    /// The file's text, with `inline`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// What a manifest says about the bytes behind an attachment path.
struct Described {
    sha256: Digest,
    size: u64,
    media_type: String,
    incarnation: uuid::Uuid,
}

/// Reads an attachment's manifest and refuses a purged one.
///
/// # Arguments
/// * `manifest` - the manifest read from the catalog, a revision or a changeset.
/// * `path` - the attachment's path, for the refusal.
///
/// # Returns
/// The live manifest's fields.
///
/// # Errors
/// [`OkfError::AttachmentPurged`] for a tombstone.
#[tracing::instrument(level = "trace", skip_all)]
fn describe(manifest: Manifest, path: &AttachmentPath) -> Result<Described, OkfError> {
    match manifest {
        Manifest::Live {
            sha256,
            size,
            media_type,
            incarnation,
            ..
        } => Ok(Described {
            sha256,
            size,
            media_type,
            incarnation,
        }),
        Manifest::Purged { .. } => Err(OkfError::AttachmentPurged {
            path: format!("/{}", path.path()),
        }),
    }
}

/// The manifest at `path` in what this call reads: the published catalog, or
/// the pinned changeset's drafts.
///
/// # Arguments
/// * `ctx` - the call's context.
/// * `state` - the catalog.
/// * `pinned` - the call's changeset, if any.
/// * `path` - the attachment's path.
///
/// # Returns
/// The manifest.
///
/// # Errors
/// [`OkfError::NotFound`] when there is no attachment at the path;
/// [`OkfError::Refused`] for content that is not a manifest; as
/// [`ToolContext::view`].
#[tracing::instrument(level = "debug", skip_all)]
async fn manifest_in_view(
    ctx: &ToolContext,
    state: &crate::catalog::CatalogState,
    pinned: Option<&Pinned>,
    path: &AttachmentPath,
) -> Result<Manifest, OkfError> {
    ctx.admit(state, AccessKind::Read).await?;
    let db = ctx.app().store_db(state.store()).await?;
    let stored = path.path();
    // A snapshot never holds a manifest, so read the store, with the pinned
    // changeset's staged entries over it.
    let pinned = pinned.filter(|pinned| pinned.state.id() == state.id());
    match manifest_bytes(&db, state.id(), pinned.map(|pinned| pinned.row.id), &stored).await? {
        Some(bytes) => Manifest::from_bytes(&bytes),
        None => Err(OkfError::NotFound {
            path: format!("/{stored}"),
        }),
    }
}

/// The manifest at `path` as of `revision`.
///
/// # Arguments
/// * `ctx` - the call's context.
/// * `state` - the catalog.
/// * `path` - the attachment's path.
/// * `revision` - the manifest's revision number.
///
/// # Returns
/// The manifest.
///
/// # Errors
/// [`OkfError::NotFound`] when the path has no such revision, it deleted the
/// path, or it was written before the catalog was ready (not a manifest);
/// [`OkfError::Refused`] for content that is not a manifest; as
/// [`ToolContext::admit`].
#[tracing::instrument(level = "debug", skip_all)]
async fn manifest_at(
    ctx: &ToolContext,
    state: &crate::catalog::CatalogState,
    path: &AttachmentPath,
    revision: i32,
) -> Result<Manifest, OkfError> {
    // A revision read goes to the store, not through a view, so it admits the read itself.
    ctx.admit(state, AccessKind::Read).await?;
    let stored = path.path();
    let db = ctx.app().store_db(state.store()).await?;
    let missing = || OkfError::NotFound {
        path: format!("/{stored} (revision {revision})"),
    };
    let row = content_at(&db, state.id(), &stored, revision)
        .await?
        .ok_or_else(missing)?;
    // Only a revision the attachment tools wrote is a manifest (plan P9).
    match row.content {
        Some(bytes) if row.attachment_manifest => Manifest::from_bytes(&bytes),
        _ => Err(missing()),
    }
}

/// The text of a captured text attachment, for `inline`.
///
/// # Arguments
/// * `ctx` - the call's context.
/// * `state` - the catalog.
/// * `file` - the attachment as its manifest describes it.
///
/// # Returns
/// The text.
///
/// # Errors
/// [`OkfError::Refused`] saying why the file cannot be returned inline (over
/// `inline_max`, or not captured as text) and pointing to a call without
/// `inline`; [`OkfError::Database`].
#[tracing::instrument(level = "debug", skip_all)]
async fn inline_text(
    ctx: &ToolContext,
    state: &crate::catalog::CatalogState,
    file: &Described,
) -> Result<String, OkfError> {
    let inline_max = ctx.app().config().attachments.inline_max.as_u64();
    let pointer = "call get_attachment without `inline` and fetch its `download_url`";
    if file.size > inline_max {
        return Err(OkfError::Refused {
            reason: format!(
                "the file is {} bytes, over the {inline_max}-byte inline limit; {pointer}",
                file.size
            ),
        });
    }
    let db = ctx.app().store_db(state.store()).await?;
    let text = captured_text(&db, state.id(), &file.sha256)
        .await?
        .ok_or_else(|| OkfError::Refused {
            reason: format!("the file is not text the server captured; {pointer}"),
        })?;
    // Captured text is the file's exact bytes, so a shorter one is the prefix
    // kept for search when the whole text exceeded PostgreSQL's tsvector limit.
    if text.len() as u64 != file.size {
        return Err(OkfError::Refused {
            reason: format!("the server kept only part of this file's text for search; {pointer}"),
        });
    }
    Ok(text)
}

/// A download URL for the file: a presigned bucket URL, or a link to this
/// server's download route.
///
/// Every link is issued as of `observed_at`, a clock reading the caller took
/// before it read the blob row and found it live, and expires at
/// `observed_at + DOWNLOAD_LIFETIME`, however long the bucket lookup and the
/// signing took (issue #1504). That is what lets a purge's re-upload hold
/// cover every presigned URL without the download taking the digest lock: the
/// blob read saw the row, so its snapshot predates the purge's commit, and
/// `observed_at` precedes that read; the purge's record time
/// (`purge_hold::record`) is taken right before its commit. So every URL
/// expires by that record time plus `DOWNLOAD_LIFETIME` plus the commit's own
/// latency, inside `PURGE_REUPLOAD_HOLD`, whose skew margin absorbs that
/// latency and the clocks' disagreement.
///
/// # Arguments
/// * `ctx` - the call's context.
/// * `catalog` - the catalog's registry row.
/// * `path` - the attachment's path.
/// * `file` - the attachment as its manifest describes it.
/// * `observed_at` - the server clock's reading taken before the blob row was
///   read.
///
/// # Returns
/// The URL and when it expires (`observed_at + DOWNLOAD_LIFETIME`).
///
/// # Errors
/// [`OkfError::AttachmentsUnavailable`] when the bucket cannot be reached;
/// [`OkfError::Refused`] for a proxied download without `public_url`, for
/// a credential with no user (a proxy link is redeemed as a user), or when
/// the link would already have expired by the time it was signed.
#[tracing::instrument(level = "debug", skip_all)]
async fn download_url(
    ctx: &ToolContext,
    catalog: &crate::store::catalogs::CatalogRow,
    path: &AttachmentPath,
    file: &Described,
    observed_at: chrono::DateTime<chrono::Utc>,
) -> Result<(String, chrono::DateTime<chrono::Utc>), OkfError> {
    let app = ctx.app();
    let bucket = BucketHandle::open(app, catalog).await?;
    let row = app.buckets().row(&catalog.bucket).await?;
    let expires_at =
        observed_at + chrono::Duration::from_std(DOWNLOAD_LIFETIME).unwrap_or_default();
    let presigned = match row.download {
        // Access was checked above, when this call resolved the catalog; the
        // bucket redeems the URL without asking this server, so a revocation
        // reaches it only when the URL expires (`DOWNLOAD_LIFETIME`).
        DownloadMode::Presign => {
            let object = ObjectKey::blob(&bucket.prefix, catalog.id, &file.sha256);
            bucket
                .store
                .presign_get(
                    &object,
                    observed_at,
                    DOWNLOAD_LIFETIME,
                    &content_disposition(path.name()),
                )
                .await
                .map_err(|error| error.into_okf(&bucket.name))?
        }
        DownloadMode::Proxy => None,
    };
    if let Some(url) = presigned {
        return issued(app, url.to_string(), expires_at);
    }
    // A proxy bucket, or a backend that cannot presign (the filesystem).
    let (Some(key), Some(public_url)) = (app.attachment_key(), app.config().public_url.as_deref())
    else {
        return Err(OkfError::Refused {
            reason: "download links need `public_url` in the server's configuration; this \
                     server has none; ask its operator to configure `public_url`"
                .to_string(),
        });
    };
    let user = ctx
        .principal()
        .user_id
        .clone()
        .ok_or_else(|| OkfError::Refused {
            reason: "download links are redeemed as a user; this credential has none".to_string(),
        })?;
    let token = key.mint(
        &Grant::Download(DownloadGrant {
            user,
            catalog_id: catalog.id,
            sha256: file.sha256,
            incarnation: file.incarnation,
            name: path.name().clone(),
            media_type: file.media_type.clone(),
        }),
        u64::try_from(observed_at.timestamp()).unwrap_or(0),
    );
    issued(
        app,
        format!(
            "{}/attachments/download/{token}",
            public_url.trim_end_matches('/')
        ),
        expires_at,
    )
}

/// Hands out a link [`download_url`] built, unless it expired while it was
/// being built: one dead on arrival is no use, and asking again reads the
/// blob row afresh.
///
/// # Arguments
/// * `app` - the server, for its clock.
/// * `url` - the link.
/// * `expires_at` - when it stops working.
///
/// # Returns
/// The link and its expiry.
///
/// # Errors
/// [`OkfError::Refused`] when `expires_at` is not after the clock's now.
#[tracing::instrument(level = "debug", skip_all)]
fn issued(
    app: &crate::app::App,
    url: String,
    expires_at: chrono::DateTime<chrono::Utc>,
) -> Result<(String, chrono::DateTime<chrono::Utc>), OkfError> {
    if expires_at <= app.clock().now() {
        return Err(OkfError::Refused {
            reason: "the download link expired before it could be issued; try again".to_string(),
        });
    }
    Ok((url, expires_at))
}

/// Reads an attachment back.
///
/// # Arguments
/// * `ctx` - the call's context.
/// * `params` - the path and what to read it through.
///
/// # Returns
/// The attachment's description, a download link and, with `inline`, its text.
///
/// # Errors
/// [`OkfError::InvalidPath`] for a path that is not an attachment path;
/// [`OkfError::Refused`] for `revision` with `changeset`, a catalog that is
/// not ready ([`ingest::ensure_ready`]), `inline` on a file that cannot be
/// returned inline, or a link that cannot be minted;
/// [`OkfError::NotFound`] when the catalog has no such attachment;
/// [`OkfError::AttachmentPurged`] for purged bytes, whether the manifest says
/// so or its blob row is gone or belongs to a later upload of the same bytes;
/// [`OkfError::AttachmentsUnavailable`] when the bucket cannot be reached; as
/// [`ToolContext::report_catalog`] and [`ToolContext::pin`].
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn get_attachment(
    ctx: &ToolContext,
    params: GetAttachmentParams,
) -> Result<AttachmentDownload, OkfError> {
    get_attachment_with(ctx, params, None).await
}

/// [`get_attachment`] with a test seam: with `pause`, the download stops
/// right after its blob check, before it builds its link.
///
/// # Arguments
/// * `ctx` - the call's context.
/// * `params` - the path and what to read it through.
/// * `pause` - `None` in production.
///
/// # Returns
/// As [`get_attachment`].
///
/// # Errors
/// As [`get_attachment`].
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn get_attachment_with(
    ctx: &ToolContext,
    params: GetAttachmentParams,
    pause: Option<&purge::Pause>,
) -> Result<AttachmentDownload, OkfError> {
    if params.revision.is_some() && params.changeset.is_some() {
        return Err(OkfError::Refused {
            reason: "give at most one of `revision` and `changeset`".to_string(),
        });
    }
    let path = AttachmentPath::parse(params.path.trim_start_matches('/')).ok_or_else(|| {
        OkfError::InvalidPath {
            path: params.path.clone(),
            reason: "not an attachment path; expected `<concept stem>.files/<filename>`"
                .to_string(),
        }
    })?;
    let pinned = ctx.pin(params.changeset.as_deref()).await?;
    // Reach, level, unlock and suspension are checked here, before anything is read.
    let state = ctx
        .report_catalog(params.catalog.as_deref(), pinned.as_ref())
        .await?;
    let catalog = ingest::catalog_row(ctx.app(), state.id()).await?;
    ingest::ensure_ready(ctx.app(), &catalog).await?;
    let manifest = match params.revision {
        Some(revision) => manifest_at(ctx, &state, &path, revision).await?,
        None => manifest_in_view(ctx, &state, pinned.as_ref(), &path).await?,
    };
    let file = describe(manifest, &path)?;
    // A live manifest whose blob row is gone, or is a later upload of the same
    // bytes, is a stale copy of a purged attachment (plan Task 9).
    let db = ctx.app().store_db(state.store()).await?;
    // Read before the blob row: every link is issued as of this reading, so it
    // cannot outlive a purge's re-upload hold (`download_url`, issue #1504).
    let observed_at = ctx.app().clock().now();
    let stored = blob(&db, state.id(), &file.sha256).await?;
    if stored.is_none_or(|row| row.incarnation != file.incarnation) {
        return Err(OkfError::AttachmentPurged {
            path: format!("/{}", path.path()),
        });
    }
    if let Some(pause) = pause {
        pause.reached.notify_one();
        pause.resume.notified().await;
    }
    let text = if params.inline {
        Some(inline_text(ctx, &state, &file).await?)
    } else {
        None
    };
    // With the text in hand, a server that cannot mint a link still answers.
    let link = match download_url(ctx, &catalog, &path, &file, observed_at).await {
        Ok(link) => Some(link),
        Err(OkfError::Refused { .. }) if text.is_some() => None,
        Err(error) => return Err(error),
    };
    let (download_url, expires_at) = match link {
        Some((url, expires_at)) => (
            Some(url),
            Some(expires_at.to_rfc3339_opts(SecondsFormat::Secs, true)),
        ),
        None => (None, None),
    };
    Ok(AttachmentDownload {
        path: format!("/{}", path.path()),
        sha256: file.sha256.to_string(),
        size: file.size,
        media_type: file.media_type,
        download_url,
        expires_at,
        text,
    })
}

/// `move_attachment`'s arguments.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
pub struct MoveAttachmentParams {
    /// The changeset to write to: the handle `open_changeset` returned.
    pub changeset: String,
    /// The attachment to move, `<concept stem>.files/<filename>`, e.g. `/infra/ntp.files/diagram.png`.
    pub from: String,
    /// The concept that receives it, `.md` optional, e.g. `/playbooks/ntp`; it must exist in the catalog or the changeset.
    pub to_concept: String,
    /// The name it takes there (default: its own name). Refused if the concept already has a file of that name.
    pub filename: Option<String>,
}

/// Moves one attachment to another concept.
///
/// # Arguments
/// * `ctx` - the call's context.
/// * `params` - the changeset, the attachment, its new concept and name.
///
/// # Returns
/// The write's report: the old path (a deletion), the new one, and every file
/// whose links changed.
///
/// # Errors
/// [`OkfError::Refused`] in a catalog that is not ready for attachments
/// ([`ingest::ensure_ready`]), as [`ops::move_attachment`]; as
/// [`ToolContext::changeset`] and [`apply`].
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn move_attachment(
    ctx: &ToolContext,
    params: MoveAttachmentParams,
) -> Result<WriteReport, OkfError> {
    let MoveAttachmentParams {
        changeset,
        from,
        to_concept,
        filename,
    } = params;
    // The readiness check `attach` runs, before anything is staged (plan P9).
    begin(ctx, &changeset).await?;
    apply(ctx, &changeset, None, move |ws, _| {
        ops::move_attachment(ws, &from, &to_concept, filename.as_deref())
    })
    .await
}

/// `purge_attachment`'s arguments.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, JsonSchema)]
pub struct PurgeAttachmentParams {
    /// The catalog (default: the first selected one).
    pub catalog: Option<String>,
    /// The attachment's path, `<concept stem>.files/<filename>`, e.g. `/infra/ntp.files/diagram.png`. It must name `sha256` in its current text or its history.
    pub path: String,
    /// The SHA-256 of the bytes to purge, 64 hex characters (`get_attachment` and `history` show it).
    pub sha256: String,
}

/// Purges one attachment's bytes from a catalog, for good.
///
/// # Arguments
/// * `ctx` - the call's context.
/// * `params` - the catalog, the attachment's path and the bytes' digest.
///
/// # Returns
/// The purge's report: every path and revision that became a tombstone.
///
/// # Errors
/// [`OkfError::InvalidPath`] for a path that is not an attachment path;
/// [`OkfError::Refused`] for a digest that is not 64 hex characters;
/// [`OkfError::Forbidden`] below `write` access, or for a caller whose user
/// does not own the catalog's owner team (checked again under lock inside the
/// purge); [`OkfError::NotFound`] when no manifest of the path names the
/// digest; [`OkfError::AttachmentsUnavailable`] when the bucket cannot be
/// reached (nothing changes: run it again); as [`ToolContext::one`] and
/// [`purge::purge_in_catalog`].
#[tracing::instrument(level = "debug", skip_all)]
pub(crate) async fn purge_attachment(
    ctx: &ToolContext,
    params: PurgeAttachmentParams,
) -> Result<PurgeReport, OkfError> {
    let digest = Digest::parse(&params.sha256)?;
    let path = AttachmentPath::parse(params.path.trim_start_matches('/')).ok_or_else(|| {
        OkfError::InvalidPath {
            path: params.path.clone(),
            reason: "not an attachment path; expected `<concept stem>.files/<filename>`"
                .to_string(),
        }
    })?;
    let state = ctx.one(params.catalog.as_deref()).await?;
    ctx.require(Access::Write, &state).await?;
    // An owner purge is the owner's own act: the same gates as a write.
    ctx.admit(&state, AccessKind::Write).await?;
    let app = ctx.app();
    let catalog = ingest::catalog_row(app, state.id()).await?;
    let not_owner = || OkfError::Forbidden {
        reason: format!(
            "only an owner of the team that owns catalog {:?} may purge an attachment",
            catalog.name
        ),
    };
    // Who may ask is decided before anything about the catalog's files is
    // revealed; the purge checks again under the membership lock.
    let user = ctx.principal().user_id.clone().ok_or_else(not_owner)?;
    {
        let mut conn = app.accounts().executor().acquire().await?;
        catalogs::lock_owner(&mut conn, &catalog.name, &user, not_owner).await?;
    }
    let db = app.store_db(state.store()).await?;
    if !purge::path_names_digest(db.executor(), state.id(), &path.path(), &digest).await? {
        return Err(OkfError::NotFound {
            path: format!("/{}", path.path()),
        });
    }
    let actor = ctx.audit_actor();
    let args = PurgeArgs {
        actor: &actor,
        reason: None,
        owner: Some(&user),
        receipt: None,
    };
    Box::pin(purge::purge_in_catalog(app, &catalog, &digest, &args)).await
}

// The attachment tools; `OkfServer::tools` joins `attachments_router()` with the rest.
#[tool_router(router = attachments_router, vis = "pub(crate)")]
impl OkfServer {
    /// The `attach` tool.
    #[tool(
        title = "Attach File",
        description = "Attach a file to a saved note. Returns a short-lived upload link for the file, \
                       staged in the changeset `changeset` names (open one with open_changeset); \
                       the concept `concept` must exist there. Upload with the returned `command` \
                       (curl) from a shell that can reach this server: some sandboxes block \
                       outbound network access, and then the upload cannot run there, so use \
                       attach_inline for small text. The bytes never pass through you. The file \
                       appears at <concept stem>.files/<filename> once you `publish`; attaching \
                       a name that exists replaces that file. Write access.",
        annotations(
            title = "Attach File",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn attach(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<AttachParams>,
    ) -> Result<Json<AttachLink>, CallToolResult> {
        let ctx = self.context(&parts)?;
        reply_write(attach(&ctx, params).await)
    }

    /// The `attach_inline` tool.
    #[tool(
        title = "Attach Small Text",
        description = "Attach small text to a note. Stage a small file (text or base64 bytes, up to \
                       the server's inline limit) as an attachment of a concept, in the \
                       changeset `changeset` names (open one with open_changeset). Give exactly \
                       one of `text` and `base64`. For anything larger, or a file you hold on \
                       disk, use attach. The file appears at <concept stem>.files/<filename> \
                       once you `publish`; attaching a name that exists replaces that file. \
                       Write access.",
        annotations(
            title = "Attach Small Text",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn attach_inline(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<AttachInlineParams>,
    ) -> Result<Json<Attached>, CallToolResult> {
        let ctx = self.context(&parts)?;
        reply_write(attach_inline(&ctx, params).await)
    }

    /// The `get_attachment` tool.
    #[tool(
        title = "Get Attachment",
        description = "Read a file attached to a note. Returns its size, media type and sha256 and a \
                       short-lived `download_url` (valid for five minutes; fetch it with curl or any \
                       HTTP client). With `inline: true` it also returns the file's text, for a text \
                       file of at most the server's inline limit; any other file is refused with the \
                       reason, and `download_url` fetches it; a server with no `public_url` returns that text without a \
                       link. Without `catalog`, the first selected \
                       catalog answers. With `revision` (a revision of the attachment's path from \
                       history), the file as it was then; with `changeset` (a handle from \
                       open_changeset), a file staged there and not yet published. A file whose bytes \
                       were purged is refused as purged. A catalog that has not been prepared for \
                       attachments refuses, naming what to move. Downloads are served either by this \
                       server, which checks again when the link is used that you can still read \
                       the catalog, or straight from the storage bucket, which cannot: there, access \
                       you lose stays usable through links already issued until they expire, at \
                       most five minutes. Read access.",
        annotations(
            title = "Get Attachment",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn get_attachment(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<GetAttachmentParams>,
    ) -> Result<Json<AttachmentDownload>, CallToolResult> {
        let ctx = self.context(&parts)?;
        reply(get_attachment(&ctx, params).await)
    }

    /// The `move_attachment` tool.
    #[tool(
        title = "Move Attachment",
        description = "Move a file to another note. Move one attached file to another concept's \
                       .files folder in the changeset `changeset` names (open one with \
                       open_changeset), keeping its bytes (nothing is copied or uploaded) and \
                       rewriting every link to it. `from` is the file's path, \
                       <concept stem>.files/<filename>; `to_concept` must exist; `filename` \
                       renames it (default: its own name). Refused when the concept already has a \
                       file of that name: a move never replaces one. To move a concept with its \
                       files, use move_concept. Publish replays the index.md and log.md edits \
                       onto newer text; any other file it changed conflicts if someone changed it \
                       meanwhile. Write access.",
        annotations(
            title = "Move Attachment",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn move_attachment(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<MoveAttachmentParams>,
    ) -> Result<Json<WriteReport>, CallToolResult> {
        let ctx = self.context(&parts)?;
        reply_write(move_attachment(&ctx, params).await)
    }
    /// The `purge_attachment` tool.
    #[tool(
        title = "Purge Attachment",
        description = "Erase an attached file for good. Deletes the bytes of one attached file and \
                       rewrites every version of every note's manifest that named them, in the \
                       published text and its history and in changesets still open, into a purged \
                       marker that keeps the file's name, size and type. It acts at once and is \
                       recorded in the catalog's audit log; there is no changeset and no undo, and \
                       reverting to an older version restores the marker, never the bytes. `path` \
                       is the file's path, <concept stem>.files/<filename>, and `sha256` the digest \
                       of its bytes (get_attachment shows it): the digest must be one the path has \
                       held. Every file with the same bytes in the catalog is purged with it. Only \
                       an owner of the team that owns the catalog may purge. An upload of the same \
                       bytes that had already read them when the purge committed must be started \
                       again; one still being sent becomes a new upload of those bytes, which a \
                       second purge would remove. If it fails because the file store is \
                       unreachable, nothing changed: run it again. If a failure interrupts it \
                       after the bytes were deleted, files still pointing at them answer 404 until \
                       you run the same purge again, which is safe to repeat. Write access, and \
                       owner of the catalog's team.",
        annotations(
            title = "Purge Attachment",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = false
        )
    )]
    async fn purge_attachment(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(params): Parameters<PurgeAttachmentParams>,
    ) -> Result<Json<PurgeReport>, CallToolResult> {
        let ctx = self.context(&parts)?;
        reply(purge_attachment(&ctx, params).await)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::attachments::testing::fixture;
    use crate::config::Config;
    use crate::mcp::testing::app_with;
    use crate::mcp::OkfServer;

    #[tokio::test(flavor = "multi_thread")]
    async fn tools_are_hidden_when_disabled() {
        let off = app_with(&[("pg", &[])], Config::default()).await;
        let on = fixture(|_| {}).await;

        let off_server = OkfServer::new(Arc::clone(&off.app));
        let on_server = OkfServer::new(Arc::clone(&on.test.app));

        for tool in TOOLS {
            assert!(!off_server.tool_router.has_route(tool), "{tool}");
            assert!(on_server.tool_router.has_route(tool), "{tool}");
        }
    }
}
