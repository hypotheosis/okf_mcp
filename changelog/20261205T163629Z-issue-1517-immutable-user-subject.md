# Immutable authenticated user subject

## Added

- MCP `whoami` and the account response expose an opaque, stable `user_id` for the authenticated user.

## Changed

- `whoami.user` is documented as the account name; unowned credentials report a null subject.
- Account responses reject a name lookup that resolves to a different account incarnation.
- Own-profile display-name updates check the authenticated user ID under the target row lock before writing.

## Notes

- Credential rotation preserves the subject. Deleting and recreating an account creates a new subject, even if its name is reused.
