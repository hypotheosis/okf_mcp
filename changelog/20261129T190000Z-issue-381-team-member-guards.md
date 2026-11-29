# Issue #381: Teams drawer membership writes are guarded

## Fixed

- The Teams drawer's role select, Remove and Add member form start their
  writes with `once` and are disabled by `guard`, keyed
  `team:<name>:member:<user>` (role and Remove) and `team:<name>:add`, so a
  double click, or a click in a drawer closed and opened again while the write
  runs, sends one request.
- A refused membership write (demoting the last owner) keeps its reason in
  the drawer (`#team-members-error`), not only in a toast, and the role select
  shows the role it kept.
- A refused display-name save shows its reason under the Display name heading (`#team-name-error`) instead of under Suspension.
- A refused Delete team keeps its reason in the drawer
  (`#team-delete-error`); before, it only toasted.

## Tests

- `a_membership_write_runs_once_and_settles_in_a_reopened_drawer`
- `a_refused_membership_write_and_a_refused_delete_keep_their_reason_in_the_drawer`
- `the_last_owner_is_kept_then_replaced_removed_and_the_team_deleted` also
  checks the reason in the drawer.
