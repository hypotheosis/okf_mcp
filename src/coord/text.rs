//! Checks on the free text coordination stores: statuses, labels, topics and
//! message bodies, and room names.

use super::MAX_ROOM_NAME_CHARS;
use crate::error::OkfError;
use crate::okf::analysis::secrets::scan_secrets;

/// Refuses text that must not be stored.
///
/// The checks run in this order, cheapest first: a NUL byte (Postgres
/// rejects it, which would be a 500), the length, then the secret scanner
/// under the pseudo-path `coordination/<field>`. No error echoes the input.
///
/// # Arguments
/// * `field` - what the text is (`body`, `status`, `label`, `topic`); named
///   in the refusal.
/// * `text` - the text to check.
/// * `max_chars` - the most characters allowed.
///
/// # Returns
/// `Ok(())` when the text may be stored.
///
/// # Errors
/// * `Refused` for a NUL byte, or for more than `max_chars` characters
///   (naming the field and the limit).
/// * `SecretDetected` when the scanner finds a secret.
#[tracing::instrument(level = "debug", skip_all)]
pub fn check_text(field: &'static str, text: &str, max_chars: usize) -> Result<(), OkfError> {
    if text.contains('\0') {
        return Err(OkfError::Refused {
            reason: format!("{field} must not contain a NUL byte"),
        });
    }
    // `chars().count()` counts characters, not bytes, so a multibyte
    // character is one.
    if text.chars().count() > max_chars {
        return Err(OkfError::Refused {
            reason: format!("{field} must be at most {max_chars} characters"),
        });
    }
    let path = format!("coordination/{field}");
    if let Some(hit) = scan_secrets(&path, text).into_iter().next() {
        return Err(OkfError::SecretDetected {
            path,
            line: hit.line,
            rule: hit.rule,
            message: hit.message,
        });
    }
    Ok(())
}

/// Checks a room name: 1 to 64 characters, each a lowercase ASCII letter, a
/// digit or `-`.
///
/// # Arguments
/// * `name` - the room name.
///
/// # Returns
/// `Ok(())` when the name is valid.
///
/// # Errors
/// `Refused` for an empty, too long or otherwise malformed name (the
/// message states the rule and never echoes the name).
#[tracing::instrument(level = "debug", skip_all)]
pub fn check_room_name(name: &str) -> Result<(), OkfError> {
    // Every allowed character is one ASCII byte, so the byte length is the
    // character count for a valid name, and a longer one is invalid anyway.
    let valid = !name.is_empty()
        && name.len() <= MAX_ROOM_NAME_CHARS
        && name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-');
    if valid {
        return Ok(());
    }
    Err(OkfError::Refused {
        reason: format!(
            "a room name is 1 to {MAX_ROOM_NAME_CHARS} characters: lowercase letters, digits and hyphens"
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn check_text_refuses_nul_overlength_and_secrets_without_echoing_input() {
        check_text("body", "meet at noon", 20).unwrap();
        // The limit counts characters: five two-byte characters fit in 5.
        check_text("body", "\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}", 5).unwrap();

        let nul = check_text("status", "a\0b", 20).unwrap_err();
        assert_eq!(nul.kind(), "Refused");
        assert!(nul.to_string().contains("status"), "{nul}");

        let long = "overlong-text-marker ".repeat(3);
        let over = check_text("topic", &long, 10).unwrap_err();
        assert_eq!(over.kind(), "Refused");
        let shown = over.to_string();
        assert!(shown.contains("topic") && shown.contains("10"), "{shown}");
        assert!(!shown.contains("overlong-text-marker"), "{shown}");

        let secret = "token ghp_0123456789abcdefghijklmnopqrstuvwxyz0123";
        let found = check_text("body", secret, 200).unwrap_err();
        assert_eq!(found.kind(), "SecretDetected");
        let body = found.to_json().to_string();
        assert!(body.contains("coordination/body"), "{body}");
        assert!(!body.contains("ghp_0123456789"), "{body}");
        assert!(!found.to_string().contains("ghp_0123456789"), "{found}");
    }

    #[test]
    fn room_names_are_lowercase_digits_and_hyphens() {
        let longest = "a".repeat(64);
        for good in ["outage-review", "a", "r2-d2", "0", &longest] {
            assert!(check_room_name(good).is_ok(), "{good}");
        }
        let too_long = "a".repeat(65);
        for bad in [
            "",
            "Outage",
            "outage review",
            "outage_review",
            "outage/review",
            "caf\u{e9}",
            "a\nb",
            "a\0b",
            &too_long,
        ] {
            let refused = check_room_name(bad).unwrap_err();
            assert_eq!(refused.kind(), "Refused", "{bad:?}");
        }
    }
}
