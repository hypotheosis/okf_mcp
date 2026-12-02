//! The attachment tools (plan Task 8): `attach` and `attach_inline`. Offered
//! only when `[attachments]` is enabled ([`crate::mcp::OkfServer::new`] drops
//! them otherwise, as it drops `send_feedback` without `[feedback]`).
//!
//! `attach` mints a short-lived upload link for a file the caller holds
//! (the bytes never pass through the model); `attach_inline` stages small text
//! or base64 bytes directly. Both stage in a changeset the caller opened, and
//! nothing is visible until `publish`.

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

use crate::attachments::ingest::{self, Source};
use crate::attachments::manifest::{AttachmentName, AttachmentPath};
use crate::attachments::token::{Grant, UploadGrant, UPLOAD_LIFETIME};
use crate::error::OkfError;
use crate::mcp::context::{Pinned, ToolContext};
use crate::mcp::{reply_write, OkfServer};
use crate::okf::paths::in_files_tree;
use crate::store::keys::Access;

/// The tools this module registers, which the server drops without `[attachments]`.
pub(crate) const TOOLS: [&str; 2] = ["attach", "attach_inline"];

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
