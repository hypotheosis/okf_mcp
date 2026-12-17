# Maintenance prompt: report only findings worth a person's time

## Added
- Test `investigator_prompt_asks_only_for_findings_worth_reporting`.

## Changed
- The maintenance runner's prompt (`INSTRUCTIONS` in `src/investigator/collect.rs`) gains three
  sentences, before the excerpt rules: report only what could mislead a reader or should be
  corrected, merged or linked; an empty findings list is the right answer for most short notes;
  never report a statement only because nothing else in the evidence confirms it.

## Notes
- Why: on a staging catalog of short personal notes, most findings were single-source facts called
  `unverifiable_claim`, or `generated` timestamps called outdated.
- Evaluated with deepseek-4.1-flash at low effort, 18 synthetic packets, 5 calls each per prompt.
  Replies without findings where nothing was worth reporting: 25 of 25, from 0 of 25. Known
  problems found: 68 of 70, from 64 of 70, too close to call an improvement. It has not been run
  on real documents.
- More work items will now end with no findings. The proposal and submission checks already accept
  that; no schema, setting or limit changes.
