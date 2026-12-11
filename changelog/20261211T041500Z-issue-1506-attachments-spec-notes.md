# Issue 1506: the attachments spec notes where the code differs

The attachments design spec (`docs/superpowers/specs/2026-12-01-okf-attachments-design.md`)
still described Decisions 11, 18, 19, 23 and 26 as designed before the
implementation. The code, and the plan's "Corrected" notes, differ from them.

Decision: docs only. The CLI commands, the purge endpoint and the error types
have shipped, and renaming them would break users. Each original decision text
is unchanged. Under each of the five, a dated "Changed during implementation
(2026-12-10)" note (Decision 19: "Known limit", tracked in #1490) states what
the code does now, with the files and the plan note, issue or PR it comes from.
Decision 23's note also records the re-upload hold after a purge (issue #1504,
PR #1552). The spec header gains one sentence that points to the five notes.

Every statement in the notes was checked against the code on main at 49c453ba.

- `docs/superpowers/specs/2026-12-01-okf-attachments-design.md`: the five notes
  and the header sentence.
