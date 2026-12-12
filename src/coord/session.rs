//! Who is calling a coordination tool, and what identifies them (plan
//! decision P2, as corrected by issue #1618).
//!
//! The coordination identity is the **credential**: each API key or OAuth
//! grant has one default identity per catalog, and an explicit `session`
//! argument names a further identity under the same credential. The MCP
//! session header no longer selects an identity; it only says which
//! connection is calling, so that ordinary tool calls' notices go to the
//! identity that connection last named.

use axum::http::request::Parts;

use super::{MAX_LABEL_CHARS, MAX_SESSION_ARG_CHARS};
use crate::auth::{CredentialKind, Principal};
use crate::error::OkfError;
use crate::mcp::{digest_token, session_digest};

/// The `digest_token` domain of a credential digest. It differs from the
/// `session` domain of a header digest, so the two kinds of key can never be
/// matched with each other.
pub const CREDENTIAL_DOMAIN: &str = "credential";

/// Who is calling, and what identifies their identity and their connection.
///
/// The raw `Mcp-Session-Id` is a capability and the raw key id names a
/// credential, so only their digests are kept here; this type never holds,
/// prints or stores either raw value.
// `Debug` and `Clone` are derived: every field is already safe to print.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    /// The caller's user id (`users.id`).
    pub user_id: String,
    /// The credential's digest ([`credential_digest`]): which API key or
    /// OAuth grant is calling. Every identity belongs to one.
    pub credential: String,
    /// The `session` argument, when the caller gave one (stored as given and
    /// scoped by user and credential).
    pub explicit: Option<String>,
    /// The connection key ([`connection_key`]): the `Mcp-Session-Id` digest,
    /// or, for a stateless request, the credential's digest. It binds the
    /// connection to the identity it last used; it never selects one by
    /// itself. `None` only for a [`Caller`] built outside a request (tests
    /// and store seeds).
    pub transport: Option<String>,
    /// The label a new identity gets when its first call names none: the
    /// OAuth client's name when it is a valid label, else `None` (the store's
    /// default, `agent`).
    pub default_label: Option<String>,
}

/// The digest of a credential: `digest_token("credential", key_id)`.
/// `key_id` is the API key's id, or an OAuth grant's id, which stays the same
/// across token refreshes and reconnects.
///
/// # Arguments
/// * `principal` - the authenticated credential.
///
/// # Returns
/// 16 lower-case hex digits; never the raw key id.
#[tracing::instrument(level = "trace", skip_all)]
pub fn credential_digest(principal: &Principal) -> String {
    digest_by_id(&principal.key_id)
}

/// [`credential_digest`] for a key id read from the account database (the
/// prune and the store cleanup, which have no principal).
///
/// # Arguments
/// * `key_id` - an `api_keys.id`.
///
/// # Returns
/// 16 lower-case hex digits.
#[tracing::instrument(level = "trace", skip_all)]
pub fn digest_by_id(key_id: &str) -> String {
    digest_token(CREDENTIAL_DOMAIN, key_id)
}

/// What identifies "this connection" for the notice binding (issue #1613).
///
/// A client on an MCP version before `2026-07-28` gets a stateful session,
/// and its `Mcp-Session-Id` digest (`digest_token("session", id)`) is the key.
/// A client on `2026-07-28` is served statelessly and sends no such header;
/// its key is then the credential's digest.
///
/// # Arguments
/// * `principal` - the authenticated credential.
/// * `parts` - the HTTP request's parts, `None` for a call that did not
///   arrive over HTTP.
///
/// # Returns
/// 16 lower-case hex digits; never the raw header or the raw key id.
#[tracing::instrument(level = "trace", skip_all)]
pub fn connection_key(principal: &Principal, parts: Option<&Parts>) -> String {
    session_digest(parts).unwrap_or_else(|| credential_digest(principal))
}

/// The label a new identity of this credential gets: an OAuth client's own
/// name (issue #1618, item 5) when it is 1 to 64 characters with no control
/// character, else `None`. An API key has no name on its principal, so it
/// gets none. The name is the client's own text, shown by `who` with every
/// other label under the untrusted-content notice; no secret scan runs on it,
/// since it is not the user's text and this runs on every call.
///
/// # Arguments
/// * `principal` - the authenticated credential.
///
/// # Returns
/// The client's name, or `None`.
#[tracing::instrument(level = "trace", skip_all)]
pub fn default_label(principal: &Principal) -> Option<String> {
    let CredentialKind::OAuth {
        client_name: Some(name),
        ..
    } = &principal.kind
    else {
        return None;
    };
    let name = name.trim();
    let usable = !name.is_empty()
        && name.chars().count() <= MAX_LABEL_CHARS
        && !name.chars().any(char::is_control);
    usable.then(|| name.to_string())
}

/// Works out who is calling a coordination tool.
///
/// # Arguments
/// * `principal` - the authenticated credential.
/// * `parts` - the HTTP request's parts, which hold the session header.
/// * `session` - the tool's optional `session` argument.
///
/// # Returns
/// The [`Caller`]: `credential` from the principal, `explicit` from a valid
/// `session` argument, `transport` from [`connection_key`] (always set).
///
/// # Errors
/// * `Forbidden` when the credential has no user (a legacy key).
/// * `Refused` when `session` is not 1 to 128 printable characters (no
///   control characters).
#[tracing::instrument(level = "debug", skip_all)]
pub fn caller(
    principal: &Principal,
    parts: &Parts,
    session: Option<&str>,
) -> Result<Caller, OkfError> {
    let user_id = principal
        .user_id
        .clone()
        .ok_or_else(|| OkfError::Forbidden {
            reason: "coordination needs a credential that belongs to a user".to_string(),
        })?;
    if let Some(key) = session {
        let chars = key.chars().count();
        if chars == 0 || chars > MAX_SESSION_ARG_CHARS || key.chars().any(char::is_control) {
            return Err(OkfError::Refused {
                reason: format!(
                    "session must be 1 to {MAX_SESSION_ARG_CHARS} printable characters"
                ),
            });
        }
    }
    Ok(Caller {
        user_id,
        credential: credential_digest(principal),
        explicit: session.map(str::to_string),
        transport: Some(connection_key(principal, Some(parts))),
        default_label: default_label(principal),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::testing::principal_as;
    use crate::selection::SESSION_HEADER;
    use crate::store::keys::Access;

    /// A principal that belongs to `user_id` (`None`: a legacy key).
    fn principal_of(user_id: Option<&str>) -> Principal {
        let mut principal = (*principal_as("k", Access::Read, &[], None)).clone();
        principal.user_id = user_id.map(str::to_string);
        principal
    }

    /// Request parts with an `Mcp-Session-Id` header, or none.
    fn parts_with(header: Option<&str>) -> Parts {
        let mut request = axum::http::Request::builder().uri("/mcp");
        if let Some(value) = header {
            request = request.header(SESSION_HEADER, value);
        }
        request.body(()).expect("a request").into_parts().0
    }

    #[test]
    fn caller_uses_the_session_argument_scoped_to_the_user() {
        let alice = principal_of(Some("alice"));
        let bob = principal_of(Some("bob"));

        let first = caller(&alice, &parts_with(None), Some("alice-laptop")).unwrap();
        let second = caller(&bob, &parts_with(None), Some("alice-laptop")).unwrap();

        assert_eq!(first.explicit.as_deref(), Some("alice-laptop"));
        assert_eq!(first.transport, Some(digest_token(CREDENTIAL_DOMAIN, "k")));
        assert_eq!(first.user_id, "alice");
        assert_eq!(second.explicit, first.explicit);
        assert_ne!(first, second, "the same key under another user differs");
        // Stored as given: spaces and non-ASCII are fine, controls are not.
        let odd = "caf\u{e9} 1";
        assert_eq!(
            caller(&alice, &parts_with(None), Some(odd))
                .unwrap()
                .explicit,
            Some(odd.to_string())
        );
        let long = "x".repeat(MAX_SESSION_ARG_CHARS);
        assert!(caller(&alice, &parts_with(None), Some(&long)).is_ok());
        for bad in [
            "",
            "a\nb",
            "a\0b",
            "\u{7f}",
            &"x".repeat(MAX_SESSION_ARG_CHARS + 1),
        ] {
            let refused = caller(&alice, &parts_with(None), Some(bad)).unwrap_err();
            assert_eq!(refused.kind(), "Refused", "{bad:?}");
        }
    }

    #[test]
    fn caller_digests_the_mcp_session_header_and_never_keeps_it() {
        let raw = "0f3c-raw-session-id";
        let got = caller(&principal_of(Some("alice")), &parts_with(Some(raw)), None).unwrap();

        assert_eq!(got.transport, Some(digest_token("session", raw)));
        assert_eq!(got.explicit, None);
        assert!(!format!("{got:?}").contains(raw), "the raw header leaked");
        // An explicit key and the header together keep both.
        let both = caller(
            &principal_of(Some("alice")),
            &parts_with(Some(raw)),
            Some("alice-laptop"),
        )
        .unwrap();
        assert_eq!(both.explicit.as_deref(), Some("alice-laptop"));
        assert_eq!(both.transport, got.transport);
    }

    /// A principal of user `alice` whose credential is `key_id`.
    fn credential(key_id: &str) -> Principal {
        let mut principal = principal_of(Some("alice"));
        principal.key_id = key_id.to_string();
        principal
    }

    #[test]
    fn a_stateless_caller_is_keyed_by_its_credential() {
        let got = caller(&credential("key-1"), &parts_with(None), None).unwrap();

        assert_eq!(got.explicit, None);
        assert_eq!(
            got.transport,
            Some(digest_token(CREDENTIAL_DOMAIN, "key-1"))
        );
        assert!(
            !format!("{got:?}").contains("key-1"),
            "the raw key id leaked"
        );
    }

    #[test]
    fn the_credential_key_is_stable_per_credential_and_differs_between_them() {
        let stateless = parts_with(None);

        let first = connection_key(&credential("key-1"), Some(&stateless));
        let again = connection_key(&credential("key-1"), None);
        let other = connection_key(&credential("key-2"), Some(&stateless));

        assert_eq!(first, again, "the same credential, the same key");
        assert_ne!(first, other, "another credential, another key");
    }

    #[test]
    fn a_header_digest_wins_over_and_never_equals_the_credential_digest() {
        // The same text as a header and as a key id: the domains keep apart.
        let same = "shared-text";
        let principal = credential(same);

        let with_header = connection_key(&principal, Some(&parts_with(Some(same))));
        let without = connection_key(&principal, Some(&parts_with(None)));

        assert_eq!(with_header, digest_token("session", same));
        assert_eq!(without, digest_token(CREDENTIAL_DOMAIN, same));
        assert_ne!(with_header, without);
        // Two credentials on one header share the header's key: unchanged.
        assert_eq!(
            connection_key(&credential("other"), Some(&parts_with(Some(same)))),
            with_header
        );
    }

    #[test]
    fn a_header_client_is_identified_by_its_credential_not_its_header() {
        // Two connections of one credential (a reconnect): one identity.
        let first = caller(&credential("key-1"), &parts_with(Some("conn-a")), None).unwrap();
        let second = caller(&credential("key-1"), &parts_with(Some("conn-b")), None).unwrap();
        let stateless = caller(&credential("key-1"), &parts_with(None), None).unwrap();
        let other = caller(&credential("key-2"), &parts_with(Some("conn-a")), None).unwrap();

        assert_eq!(first.credential, digest_token(CREDENTIAL_DOMAIN, "key-1"));
        assert_eq!(second.credential, first.credential, "a reconnect keeps it");
        assert_eq!(stateless.credential, first.credential);
        assert_ne!(other.credential, first.credential, "another credential");
        // The header still says which connection is calling.
        assert_ne!(first.transport, second.transport);
        assert_eq!(digest_by_id("key-1"), first.credential);
        assert!(
            !format!("{first:?}").contains("key-1"),
            "the raw key id leaked"
        );
    }

    #[test]
    fn an_oauth_clients_name_is_the_default_label_when_it_is_a_valid_label() {
        let named = |name: Option<&str>| {
            let mut principal = principal_of(Some("alice"));
            principal.kind = CredentialKind::OAuth {
                client_id: None,
                client_name: name.map(str::to_string),
            };
            principal
        };

        assert_eq!(
            default_label(&named(Some(" Claude Code "))).as_deref(),
            Some("Claude Code")
        );
        let long = "x".repeat(MAX_LABEL_CHARS + 1);
        for bad in [
            None,
            Some(""),
            Some("  "),
            Some("a\nb"),
            Some(long.as_str()),
        ] {
            assert_eq!(default_label(&named(bad)), None, "{bad:?}");
        }
        // An API key has no name on its principal.
        assert_eq!(default_label(&principal_of(Some("alice"))), None);
        let got = caller(&named(Some("Codex")), &parts_with(None), None).unwrap();
        assert_eq!(got.default_label.as_deref(), Some("Codex"));
    }

    #[test]
    fn caller_for_a_key_without_a_user_is_forbidden() {
        for (session, header) in [
            (Some("alice-laptop"), None),
            (None, Some("raw")),
            (None, None),
        ] {
            let refused = caller(&principal_of(None), &parts_with(header), session).unwrap_err();
            assert_eq!(refused.kind(), "Forbidden");
        }
    }
}
