# Process Friction Log

Record build, gate, or workflow failures that cost time they should not have (spurious failures, slow or confusing checks, stuck builds). Work around the issue and keep moving; wait for three independent entries of the same failure mode before changing tooling or gates so fixes address root causes rather than one-off symptoms.

## Entries

### 2026-12-23 — Desktop dependency installation uses the pnpm lockfile

- **What happened:** Running `npm ci` in the desktop workspace failed because the workspace pins dependencies in `pnpm-lock.yaml`.
- **Workaround:** Use the merge gate’s `pnpm --dir apps/desktop install --frozen-lockfile` command.

### 2026-12-19 — Standalone desktop checks need a frontend build

- **What happened:** Running desktop Rust Clippy from a clean dispatch checkout caused Tauri's context macro to fail because `apps/desktop/dist` was absent.
- **Workaround:** Use the merge gate's desktop build order, which installs frontend dependencies and builds the application before checking the desktop Rust crate.

### 2026-12-19 — Lead spec edit killed a live planning run

- **What happened:** The lead used `task_update` on `tsk_01a28bba-9118` while its adversarial planning run `grn_01a28bbb-22cc` was live, to apply an answer to the planner's question. The run failed at apply with `apply_refused: the task changed during planning`.
- **Cost:** About 20 minutes of planning plus a full re-plan (`grn_01a28bce-9bdb`).
- **Evidence:** Task comment seq 3 on `tsk_01a28bba-9118`; KB `kb-06225` already documents this failure mode.
- **Workaround:** Answer the planner by message only; amend the spec after the plan lands.

### 2026-12-19 — `cargo deny` red on main from an upstream unmaintained advisory

- **What happened:** RUSTSEC-2026-0374 (`basic-toml` 0.1.10 unmaintained, via `askama` 0.16.1 in `harness` 0.19.0) fails the `deny` step of `gate.sh merge` on `main` itself, so every builder reports an "inherited failure" and reviewers must verify it on the base SHA.
- **Cost:** Extra base-SHA gate runs and review effort on every task in the desktop rollout (`tsk_01a28bd3-05f6`, `tsk_01a28bba-9118`).
- **Evidence:** Builder comments and both review rationales on `tsk_01a28bd3-05f6` (base `a111767b`, `128780b4`).
- **Workaround:** Reviewers accept the inherited failure after verifying it on the base; asked `@talos-lead`, who confirmed askama 0.16.1 is the newest release and the fix (askama#771) is unreleased; added a scoped `RUSTSEC-2026-0374` ignore to `deny.toml` (the same one `harness` carries) to drop when askama releases. The Mac builder never saw it because cargo-deny 0.22+ defaults `unmaintained` to workspace-only (kb-06671).

### 2026-12-19 — A refresh plan can't pass the criteria cap, and the lead can't amend while it runs

- **What happened:** I amended `tsk_01a28fab-8703` to 22 criteria (v0.1.2 pin, link check, start from WIP), then requested a refresh plan. The refresh planner verified everything but `groom_propose` refused at the 20-criterion cap, and a refresh may not change criteria. `task_amend` in turn refused with "planning is in progress for this task; cancel planning first", and the lead has no tool to cancel planning. That is a deadlock until the planner ends its own run.
- **Cost:** One wasted refresh run plus a round trip with the planner; the dispatch was delayed.
- **Evidence:** Planner run `grn_01a2900d-6d3f` message, and the `task_amend` error on 2026-12-19 ~20:50Z.
- **Workaround:** Asked the planner to end its run without a spec, then fold criteria to 20 or fewer and re-plan. `task_amend` doesn't check the cap, so it accepted 22.

### 2026-12-20 — A Vortac rescue commit after submission broke a reviewed land

- **What happened:** after the builder of `tsk_01a293c0-9d99` submitted `69125c2`, a "vortac: rescue" commit (`1a68515`) committed six untracked screenshots under `.shots/` onto the task branch. The land correctly refused because the branch tip no longer matched the reviewed SHA.
- **Cost:** a `rollout_reset_item` and a full rebuild of a reviewed one-line CSS fix, on top of two send-backs caused by a lead criterion requiring real-app screenshots that builders can't take (no GUI session).
- **Evidence:** blocker `blk_01a293f3-2076`, branch `feat/51fdfdd3-…-r2` on origin.
- **Workaround:** reset the item with a note to drop `.shots/`; reported to `@vortac-lead`. Lead lesson: don't require real-app GUI captures from builders.

### 2026-12-22 — The typos check rejects a Unicode escape

- **What happened:** `typos` read the hex digits of the escape for `º` in a Rust char literal as a misspelled word, with or without the leading zeros.
- **Cost:** two failed merge gate runs.
- **Evidence:** `gate: FAILED at step 'typos'` on `crates/voice-core/src/language.rs`.
- **Workaround:** write the character literally (`'º'`).

### 2026-12-23 — Concurrent builds on a busy host break the merge gate

- **What happened:** with a load average near 50, `speech-only-test` failed because `mlx.metallib` was missing from its folder under `~/.mlx/lib`, which every checkout shares (cause not proven). `unix_parent_exit_with_grandchild_holding_pipes_enforces_timeout` then failed twice because the test read the grandchild's pid file before the script had written it.
- **Cost:** three failed merge gate runs.
- **Evidence:** `file INSTALL cannot find ... mlx.metallib`; `read grandchild pid: Os { code: 2, kind: NotFound }` at `crates/voice-engine/src/llm/script_tool.rs:1699`.
- **Workaround:** rerun the gate. The test passed 12 of 12 runs alone on the base commit.

### 2026-12-23 — Advancing a browser clock can render every simulated orb frame

- **What happened:** the caption fade-cancellation test timed out in the full desktop suite. Playwright's timeout snapshot contained both expected phrases. The same test passed in the targeted run with three workers.
- **Workaround:** use Playwright's clock fast-forward for caption timers, which need no intermediate animation frames. This avoids rendering up to 96 software WebGL frames during a 1.61 s clock advance.

### 2026-12-23 — Reviews send work back for a credential that turns up where it never would

- **What happened:** two reviews treated an impossible leak as a missed criterion. For the MCP connection warning (`tsk_01a2a370-2709`), a server whose name equals its own token. For Claude as the main model (`tsk_01a2a43f-f0bd`), Anthropic repeating the API key in an error body, where the real API answers only "invalid x-api-key". Both followed from criteria that said a secret must "never" appear, without saying from where.
- **Cost:** one amended spec for each task, and work for the lead and both builders. Each review also had a valid finding, so neither whole rebuild was wasted. The second builder stopped to ask for a new Talos release.
- **Evidence:** the review of `e1faa43` (criteria 3, 4 and 6) and the review of `75e6a02` (criterion 3).
- **Workaround:** amend the criterion to name the case as one not to handle. When writing a "never shows the secret" criterion, name the places the secret comes from.
