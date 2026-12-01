# Issue 1308: give back the credits 0007 cleared on an A to B to A key

## Added
- Catalog migration `0008_revisions_user_restore_aba.sql`. Migration 0007
  (shipped in v0.36.0, so it is not edited) clears a revision's person by time
  alone, so a key that went user A, B, A before 0004 ran lost A's correct
  credits. 0008 gives a revision's person back when the user who held the key
  at the revision's time (assignee of the last `key.user_assigned` entry at or
  before it) is the user who held it when 0004 ran. It reads the assignee from
  `audit_entries.target_person_id` -> `audit_people.user_id`.
- Erasure: deleting a user nulls `audit_people.user_id` (`forget_person`), so
  an entry naming a forgotten user yields no user id and the revision stays
  null. A user missing from `users` is not credited either.
- It logs `migration 0008 gave back the person of <n> revisions ...` as a
  warning, a count only, when n is not zero.
- Tests (`src/housekeeping/revision_users_restore_tests.rs`): 0007 clears an
  A to B to A key's early revisions (its actual behaviour); 0008 restores only
  those 0004 credited rightly; it leaves an A to B key, a revision with a
  person and a forgotten user alone; both migrations' server notices are
  captured and carry a count only.

## Changed
- `docs/operations.md`: the 0007 section no longer calls the A to B to A loss
  permanent, and describes 0008.

## Notes
- A revision that is null for another reason and meets 0008's conditions is
  credited too; the audit log shows who held its key.
