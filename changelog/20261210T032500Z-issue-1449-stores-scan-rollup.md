# Issue 1449: CLM-2726 roll-up verdict is current

Date: see the file name (UTC).

CLM-2726 ("Issue #1031 is delivered: the admin UI has a Stores page ...") was
left at `not_enough_info` on 2026-11-28 because one child, CLM-2736 (a UI
check that no credential value appears "in any page"), covered only the
Stores list state. CLM-2736 was retired on 2026-12-01 (issue #1301): its
unscoped "any page" wording could not be verified, and it was replaced by
CLM-3871 and CLM-3872, which scope the credential scan to every console page
that renders store-derived data (Stores, Catalogs list and detail drawer,
Audit log). Both are `supported`.

This change re-audits CLM-2726 against its active children. All 18 active
children (CLM-2727 to CLM-2735, CLM-2737, CLM-2738, CLM-2740, CLM-2742,
CLM-2744, CLM-2745, CLM-2747, CLM-3871, CLM-3872) are `supported`, so a new
`supported` verdict is recorded for CLM-2726 in `claims.json`.

Files changed: `claims.json` (the re-audit verdict and its evidence, plus one
claim about this change) and this changelog entry. No source, test, workflow
or doc file changed, so the issue's suggested test extension (refused-add and
add-success scans in the Stores journeys) is not needed: CLM-3871/3872
already cover it.
