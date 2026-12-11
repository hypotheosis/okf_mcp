//! Who is calling a coordination tool, and what identifies their session
//! (plan decision P2).

use axum::http::request::Parts;

use super::MAX_SESSION_ARG_CHARS;
use crate::auth::Principal;
use crate::error::OkfError;
use crate::mcp::session_digest;

/// Who is calling, and what identifies their session: the explicit `session`
/// argument and/or the digest of the MCP session header.
///
/// The raw `Mcp-Session-Id` is a capability, so only its digest is kept
/// here; this type never holds, prints or stores the raw value.
// `Debug` and `Clone` are derived: every field is already safe to print.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    /// The caller's user id (`users.id`).
    pub user_id: String,
    /// The `session` argument, when the caller gave one (stored as given and
    /// scoped by user, so two users may use the same key).
    pub explicit: Option<String>,
    /// `digest_token("session", <Mcp-Session-Id>)` of the connection, when
    /// the request carried the header.
    pub transport: Option<String>,
}

/// Works out who is calling a coordination tool.
///
/// # Arguments
/// * `principal` - the authenticated credential.
/// * `parts` - the HTTP request's parts, which hold the session header.
/// * `session` - the tool's optional `session` argument.
///
/// # Returns
/// The [`Caller`]: `explicit` from a valid `session` argument, `transport`
/// from the header digest whenever the header is present.
///
/// # Errors
/// * `Forbidden` when the credential has no user (a legacy key).
/// * `Refused` when `session` is not 1 to 128 printable characters (no
///   control characters), or when there is neither a `session` argument nor
///   an MCP session header ("pass `session`: this connection has no MCP
///   session").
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
    let transport = session_digest(Some(parts));
    if session.is_none() && transport.is_none() {
        return Err(OkfError::Refused {
            reason: "pass `session`: this connection has no MCP session".to_string(),
        });
    }
    Ok(Caller {
        user_id,
        explicit: session.map(str::to_string),
        transport,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp::digest_token;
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
        assert_eq!(first.transport, None);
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

    #[test]
    fn caller_without_a_session_or_header_is_refused() {
        let refused = caller(&principal_of(Some("alice")), &parts_with(None), None).unwrap_err();

        assert_eq!(refused.kind(), "Refused");
        assert!(refused.to_string().contains("pass `session`"), "{refused}");
    }

    #[test]
    fn caller_for_a_key_without_a_user_is_forbidden() {
        for (session, header) in [(Some("alice-laptop"), None), (None, Some("raw"))] {
            let refused = caller(&principal_of(None), &parts_with(header), session).unwrap_err();
            assert_eq!(refused.kind(), "Forbidden");
        }
    }
}
