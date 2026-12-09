# Inspect AI benchmark tasks

- [ ] **Run one sandboxed hrns turn.** Add the isolated benchmark environment and hrns adapter under `benchmark/`. Verify that the pinned CLI starts, a native tool call round-trips through the bridge, and a failed CLI process is reported as an error. Depends on confirming the benchmark layout.
- [ ] **Verify parity on one scored task.** Wire the hrns, Codex CLI, and OpenCode agents into the same SWE-bench task. Compare the recorded model settings, starting checkout, sandbox limits, and scorer across all three runs. Depends on the hrns smoke run.
- [ ] **Run the agreed sample set.** Record the run configuration and summarize scores, time, cost, and errors with links to the Inspect logs. Depends on the parity check and agreement on the sample set and budget.
- [ ] **Record the architecture.** Document the benchmark location and its relationship to the hrns runtime in `ARCHITECTURE.md` after the layout is confirmed.
