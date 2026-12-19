# Process Friction Log

Record build, gate, or workflow failures that cost time they should not have (spurious failures, slow or confusing checks, stuck builds). Work around the issue and keep moving; wait for three independent entries of the same failure mode before changing tooling or gates so fixes address root causes rather than one-off symptoms.

## Entries

### 2026-12-19 — Lead spec edit killed a live planning run

- **What happened:** The lead used `task_update` on `tsk_01a28bba-9118` while its adversarial planning run `grn_01a28bbb-22cc` was live, to apply an answer to the planner's question. The run failed at apply with `apply_refused: the task changed during planning`.
- **Cost:** About 20 minutes of planning plus a full re-plan (`grn_01a28bce-9bdb`).
- **Evidence:** Task comment seq 3 on `tsk_01a28bba-9118`; KB `kb-06225` already documents this failure mode.
- **Workaround:** Answer the planner by message only; amend the spec after the plan lands.

### 2026-12-19 — `cargo deny` red on main from an upstream unmaintained advisory

- **What happened:** RUSTSEC-2026-0374 (`basic-toml` 0.1.10 unmaintained, via `askama` 0.16.1 in `harness` 0.19.0) fails the `deny` step of `gate.sh merge` on `main` itself, so every builder reports an "inherited failure" and reviewers must verify it on the base SHA.
- **Cost:** Extra base-SHA gate runs and review effort on every task in the desktop rollout (`tsk_01a28bd3-05f6`, `tsk_01a28bba-9118`).
- **Evidence:** Builder comments and both review rationales on `tsk_01a28bd3-05f6` (base `a111767b`, `128780b4`).
- **Workaround:** Reviewers accept the inherited failure after verifying it on the base; asked `@talos-lead`, who confirmed askama 0.16.1 is the newest release and the fix (askama#771) is unreleased; added a scoped `RUSTSEC-2026-0374` ignore to `deny.toml` (the same one `harness` carries) to drop when askama releases. mbp16 never saw it because cargo-deny 0.22+ defaults `unmaintained` to workspace-only (kb-06671).
