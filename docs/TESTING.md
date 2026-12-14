# Testing

## Principles

- **Tests check behaviour from outside BuildLoom.** They use:
  - execution logs written by the test commands themselves (target, start/end ns, pid);
  - the real filesystem and `/proc`;
  - an **independent SQLite reader**: a read-only `rusqlite` connection opened by the test process. It never takes BuildLoom's lock, and WAL mode lets it read while a build holds the lock.
- BuildLoom's own reports are never used as the oracle.
- **Logic that would be unsafe or impossible to trigger for real** (unkillable processes, a mount boundary appearing mid-walk, case-insensitive filesystems) is tested through small seams: the `ProcessControl` trait and pure decision functions. Where the real condition can be produced, a real test exists as well.
- **Known-limitation tests** pin behaviour we deliberately do not provide, so that a change to it is noticed.

## Layers

| Layer | Location | Content |
|---|---|---|
| Unit | `src/**` | Path normalization (including proptests), rule template expansion, graph algorithms, pure probe interpretation |
| Manifest validation | `tests/manifest_validation.rs` | At least one failing manifest per rule V1–V12, O1–O4 and AL1/AL2/AL5, plus valid manifests |
| Filesystem contract | `tests/fs_contract.rs` | Real symlinks, hard links, FIFOs and mounts against `fsops`, `statedir` and `preflight` |
| CLI | `tests/cli.rs` | `graph` and `inspect` output, exit codes, diagnostics |
| Supervision model | `src/exec/fake.rs` | The supervisor against a scripted `ProcessControl` with simulated time: call ordering, timeouts, cancellation |
| Execution | `tests/build.rs` | `buildloom build` against real processes: supervision, scheduling, failure policy, interrupts, locking, output checks |
| Coordinator protocol | `src/scheduler/mod.rs` | The coordinator against a gated worker and a fake ledger: write order, completion boundary, failure injection |
| Incremental state, explain | `tests/incremental.rs` | Rebuild decisions, early cutoff, records and outcomes (through the independent reader), the commit protocol, `explain`, `inspect` |
| End-to-end, differential | (added with the example workspace) | Incremental vs. clean builds at the same path; `-j1` vs. `-jN` |

## Regression catalogue

Each case has a stable ID. The ID appears in the name of the test that implements it.

### Process supervision

| ID | Setup | Expected |
|---|---|---|
| PS1 | `sh -c 'sleep 30 & exit 0'` (the background child writes its PID) | `Failed(LingeringProcesses)` within grace + 1 s; that PID is no longer in `/proc`; no record |
| PS2 | `sh -c '(sleep 30; echo late) & echo done'` | No hang; same outcome as PS1; the log contains `done` but not `late` |
| PS3 | The leader exits 0, and a background child writes the declared output 300 ms later | `Failed(LingeringProcesses)`; the output is absent after discard; no record |
| PS4 | 64 MiB written to stdout | Succeeds; the log file matches byte for byte; peak memory (`VmHWM`) stays under a bound; the terminal shows a truncation note |
| PS5 | 4 parallel actions, each writing 2 MiB, with `-j4` | Each action's terminal block is contiguous |
| PS6 | `trap "" TERM; sleep 60`, then SIGINT | Exit 130 within grace + kill margin; the group is gone; no record |
| PS7 | The grandchild ignores SIGTERM and the leader honours it | Same as PS6 |
| PS8 | The action stops itself with SIGSTOP, then SIGINT | Terminated (SIGCONT, then SIGKILL); exit 130 |
| PS9 | An escaped process (`setsid`) holds the pipe | `Failed(OutputPipeHeldOpen)` about 2 s after the drain; no hang |
| PS10 | An escaped process does not hold the pipe | **Known limitation:** the action succeeds |
| PS11 | The leader is killed by SIGSEGV | `Failed(Signal 11)`; outputs discarded |
| PS12 | Cancellation arrives while the group is draining after exit 0 | `Cancelled`; not recorded |
| PS13 | Stop-on-failure: A fails while sibling B is running, and B then succeeds | B is recorded (checked with the independent reader); unstarted nodes are `NotStarted` |
| PS14 | `buildloom build all \| head -1` | No panic; the exit status reflects the build |
| PS15 | Fake `ProcessControl`: lingering members, an ignored SIGTERM, an attempt to reap early | Calls happen in the required order: no reap before the drain; no `killpg` after a reap; SIGCONT follows SIGTERM; SIGKILL comes after the grace period |
| PS16 | Fake `ProcessControl`: neither the leader nor a member dies after SIGKILL | Fails with `Unkillable` after the kill timeout. Every `waitid` call used `WNOHANG`. The leader is never reaped. The supervisor returns |
| PS17 | Fake `ProcessControl`: the pre-seal scan misses a member that a post-seal scan finds | The drain is not declared from the pre-seal scan; the outcome is `Failed(LingeringProcesses)` |
| PS18 | Fake `ProcessControl`: a member disappears between two post-seal scans | The drain is declared only after two consecutive empty scans |

Notes on how these are checked:

- PS4 measures the peak RSS of the BuildLoom process with `wait4` (`ru_maxrss`), and requires it to stay under 32 MiB for 64 MiB of output.
- PS6–PS8 send the signal to the BuildLoom process and then check, by scanning `/proc`, that the action's process group is empty.
- PS9 and PS12 also have a scripted counterpart in `src/exec/fake.rs`. PS16 can only be tested there, because a process that survives SIGKILL cannot be created on demand.
- PS13 and the "no record" parts of PS1, PS3 and PS6 use the independent reader.

### Execution and scheduling

| ID | Setup | Expected |
|---|---|---|
| SC1 | Six independent actions that log their start and end to a journal, with `-j2` and then `-j6` | Never more than 2 at once in the first run; 6 at once in the second |
| SC2 | A data edge, and a chain of order edges, with `-j8` | Each action starts only after its predecessors have finished |
| SC3 | A chain of three actions and one independent action whose name sorts first, with `-j1` | The head of the chain starts first (longest chain first) |
| SC4 | `-k`: A fails; B depends on A's output; C is ordered after A; D is independent | D runs; B and C are skipped; exit 1 |
| SC5 | A failing action that writes one output, while a stale copy of another output exists | Both output paths are absent afterwards |
| SC6 | Exit 0 without the output; an output with a second hard link; an output that is a symlink | `OutputNotProduced`, `OutputHardLinked`, `OutputNotRegularFile`. The discard removes the link itself; the symlink's target and the other hard link are untouched |
| SC7 | A directory at an output path | The action fails before it is spawned, and the directory is untouched |
| SC8 | `.buildloom/logs/<action>.log` is a hard link to a workspace file | The build aborts as an infrastructure failure; the other file is unchanged |
| SC9 | The lock is held by another open file description (shared or exclusive), or by a running build | Exit 3, "workspace is busy". The lock file keeps its inode across builds |
| SC10 | A missing source and an unresolvable tool in the same closure | Both are reported; nothing runs; exit 1 |
| SC11 | An action dumps its environment and reads stdin, with an extra variable set in BuildLoom's environment | Only `pass_env`, `[env]` and the target's `env` are present; stdin is empty |
| SC12 | An action runs a tool that another action of the same build produces | The tool is resolved when the action starts, after its producer has run |
| SC13 | A bare command whose `PATH` passes through a workspace directory (empty, relative or absolute entry, or an external entry that is a symlink into the workspace); an absolute `argv[0]` inside the workspace, directly or through a symlink | Refused at pre-flight (`PathEntryInWorkspace`, `ToolInsideWorkspace`); nothing runs. An entry after the match is harmless |
| SC14 | Coordinator with a gated worker: an action's verified success is released after an interrupt was processed, and, separately, before it | After: `Cancelled`, outputs discarded, exit 130. Before: `Succeeded`, and only the sibling still running is cancelled |
| SC15 | An infrastructure failure (`Unkillable`) while a sibling runs with `-k`; a log write error alongside a non-zero exit | The build aborts: the sibling's later success is cancelled and discarded, nothing new starts, exit 1. The log error is reported and aborts even though the command also failed |
| SC16 | `/proc` scanning over a synthetic directory: a vanished entry, an unreadable `stat`, an unparsable `stat`, a missing `/proc` | Only the vanished entry is skipped; the others fail the scan |
| SC17 | `pidfd_open` fails after the spawn (injected) | The returned process is killed and supervised to completion: leader reaped, group empty |

### Filesystem contract

| ID | Setup | Expected |
|---|---|---|
| FS1 | A source `include/ops.h -> ../build/gen/ops.h` with no producer edge | `SourceAliasesOutputRoot` at pre-flight |
| FS2 | A symlinked ancestor `include/gen -> ../build/gen` | Same as FS1 |
| FS3 | A source symlink is retargeted into `build/` mid-build | The consumer fails at evaluation; no record |
| FS4 | A source symlink pointing outside the workspace | `SourceOutsideWorkspace` |
| FS5 | A dangling source symlink | `SourceMissing` |
| FS6 | A source that is a hard link of a declared output | `SourceHardLinkedToOutput` |
| FS7 | The command creates its output as a hard link to a source | `Failed(OutputHardLinked)`; the source is unchanged |
| FS8 | A second hard link to an output is created after a build | `OutputNotExclusive`, so the action re-runs; the other link keeps its old content |
| FS9 | `.buildloom/x` declared as an input, an output or an output root | Exit 2 |
| FS10 | `.buildloom` itself, or `state.db`/`lock`, is a symlink | Refused; the symlink's target is untouched |
| FS11 | A source symlink resolving into `.buildloom/` | `SourceAliasesStateDir` |
| FS12 | A foreign file in `.buildloom`, then `clean --state` | Known state files are removed; the foreign file **and `lock`** remain, and `lock` keeps the same inode |
| FS13 | An output root, or an ancestor of one, is a symlink | Refused; the target directory is untouched |
| FS14 | Between a build and `clean`, `build/obj` is replaced by a symlink pointing outside | That subtree is refused; outside files are untouched |
| FS15 | A directory exists at an output path | The action fails without spawning; the directory is intact |
| FS16 | A foreign file in `build/` is consumed as an input | Exit 2 (AL2) |
| FS17 | The traversal crosses a mount boundary: (a) a real boundary such as `/` → `/proc`; (b) a real **bind mount** (same `st_dev`, different mount ID), found in `/proc/self/mountinfo` when one exists; (c) a pure decision function given identities with the same device but different mount IDs | Refused in every case |
| FS18 | Case-insensitivity probe results (pure interpretation) plus a real probe on the test filesystem | An insensitive filesystem is refused; the real probe on ext4/tmpfs reports case-sensitive |
| FS19 | A source that is a **FIFO**, opened with no writer present | `SourceNotRegularFile`, returned promptly (the test enforces a timeout); the FIFO is never opened for reading |
| FS20 | A source symlink to `/dev/null` and a source that is a directory | Rejected (`SourceOutsideWorkspace` and `SourceNotRegularFile`) |
| FS21 | Clearing an output path that holds a FIFO, socket or directory | Refused; nothing is removed |
| FS22 | The case-sensitivity probe meets an existing entry (a foreign file, or a symlink to a file outside `.buildloom`) at its candidate name | The entry and its target are untouched; the probe uses the next unique name and still succeeds. If every candidate is taken, the probe fails without removing anything |
| FS23 | `.buildloom/state.db` and `.buildloom/lock` are hard links to a workspace file | Opening either is refused (`HardLinked`), with or without create; the other file's contents are unchanged. A single-link state file is reopened without truncation |
| FS24 | A source on another mount: `proc/version` under root `/`; a regular file inside a same-device bind mount; a workspace symlink that resolves onto another mount | `SourceOnOtherMount` in each case. The bind-mount case is skipped with a `SKIPPED` line if the machine has no such mount |

### Incremental state

| ID | Setup | Expected |
|---|---|---|
| IS1 | A second build with nothing changed | Nothing runs ("0 actions run, 2 up to date"); every outcome is `up_to_date` |
| IS2 | Only the mtimes of sources and of a generated input change | Nothing runs: contents are compared, never timestamps |
| IS3 | A source of the consumer changes | Only the consumer runs, with `SourceChanged` |
| IS4 | A target's command changes | `DefinitionChanged: argv` |
| IS5 | A consumer fails after its generated input changed; the producer's source is then restored, so the generated input is byte-identical to what the consumer was last recorded with | The failure left the consumer without a record (and outcome `failed`), so it runs again with `NoRecord` instead of being cut off |
| IS6 | An action fails on two builds, then succeeds | It runs on every build until it succeeds, then is up to date |
| IS7 | A consumer's record | Explicit input rows for the source and the generated input, the output row, and one `tool` row for `sh` found through `PATH` |
| IS8 | An action runs a tool generated by another action | The tool is an explicit input row with `executable = 1`; there is no `tool` row |
| IS9 | `--force` on the tool's producer, which regenerates identical bytes and mode | The producer runs; its users are skipped |
| IS10 | The tool's source changes | The producer runs, then its users run with `GeneratedInputChanged` |
| IS11 | `chmod 644` on the generated tool | The producer runs (`OutputModified`), restores identical bytes and mode, and its users are skipped |
| IS12 | The producer changes the tool's mode: 755 → 700, then → 600 | The fingerprint's executable bit is unchanged by the first, so users are skipped; the second changes it, so users run (and fail to execute it) |
| IS13 | An output is modified, given a second hard link, deleted, or replaced by a symlink | Only its producer runs, with `OutputModified`, `OutputNotExclusive`, `OutputMissing` or `OutputNotRegularFile` |
| IS14 | A SQLite trigger makes the invalidation transaction fail | The action is never spawned (a marker outside the workspace stays absent); "build aborted", exit 1; the old record and output are intact |
| IS15 | A SQLite trigger makes the record transaction fail | Exit 1, "build aborted"; the new output stays in place without a record; the consumer does not run and keeps its record; after the trigger is dropped, the next build runs both |
| IS16 | `--force` names a target outside the build, or an unknown one | Exit 2 |
| IS17 | `build -n`, with and without `--force` | Prints the `explain` verdicts; nothing runs |
| IS18 | `state.db`, `-wal` and `-shm` after a build and an `explain` | Each is a regular file with a single link |
| IS19 | Coordinator with a fake ledger: a chain A → B; a failing invalidation; a failing record commit; a matching record; a failure with `-k` | Writes happen in protocol order (invalidate A, commit A, then B); a failed invalidation never executes and aborts; a failed record commit holds dependents and aborts; a matching record is `UpToDate` and releases dependents; `failed` and `skipped` outcomes are written |
| IS20 | Coordinator: an evaluation completes after a failure has been processed (stop on failure) | The action does not execute; its outcome is `not_started` |
| IS21 | A stamped action with a record becomes always-run (`stamp = false`, no outputs) | It runs, and its old record is gone afterwards |
| IS22 | A tool reached through a non-UTF-8 directory (via `PATH` or an absolute path); an external tool rewritten after it was hashed | Resolution refuses the first (`NonUtf8Path`). The tool cache re-stats before reusing an observation and hashes the changed tool again |

### Explain

| ID | Setup | `explain` | Build |
|---|---|---|---|
| EX1 | A source is deleted | Its consumer action is `Blocked(SourceMissing)`; downstream actions are `BlockedUpstream` | Pre-flight exit 1 |
| EX2 | A generated input is deleted | Producer `WillRun(OutputMissing)`; consumer `MayRun` (missing) | Producer runs; consumer is skipped |
| EX3 | A generated input is edited by hand | Producer `WillRun(OutputModified)`; consumer `MayRun` (differs) | Consumer is skipped once the producer restores the file |
| EX4 | A comment-only edit to the generator's source | Consumer `MayRun` (matches) | Consumer is skipped |
| EX5 | A semantic edit to the generator's source | Consumer `MayRun` | Consumer runs with `GeneratedInputChanged` |
| EX6 | The previous build stopped before the consumer ran | Producer `UpToDate`; consumer `WillRun(GeneratedInputChanged)` | Consumer runs |
| EX7 | An order predecessor will run | Consumer `UpToDate`, with an order-only note | Only the predecessor runs |
| EX8 | An order predecessor fails | — | Consumer `Skipped`; its record is untouched |
| EX9 | An own source change plus a pending generated input | `WillRun`, with a pending note | Runs |
| EX10 | An always-run and a stamped action, with nothing changed | `WillRun(AlwaysRun)` and `UpToDate` respectively | Only the always-run action runs |
| EX11 | No `.buildloom` yet | Every action `WillRun(NoRecord)`; a generated input of a producer that will run is listed as pending (missing); nothing is created | — |
| EX12 | `inspect TARGET` after a build | Shows the record (key, inputs, outputs with short hashes) and the last outcome | — |

### Guarantees and protocol

| ID | Setup | Expected |
|---|---|---|
| GQ1 | A fake `cc` script in a test-local `PATH` | Changing the script's content triggers a re-run with `ToolChanged` (best-effort detection). Changing a file the script reads triggers no re-run (**known limitation**). `--force-all` re-runs every action in the closure |
| GQ2 | The value of `PATH` changes | Re-run with `DefinitionChanged(env PATH)` |
| RA1 | An action blocks on a barrier; the independent SQLite reader queries the database | That action has no record and `last_build = 'started'`; the record appears after the action is released |
| RA2 | `buildloom inspect` runs while RA1 is blocked | Exit 3 |
| RA3 | BuildLoom is SIGKILLed while an action is blocked | The action has no record afterwards |
| MD1 | An action modifies its own declared input | `InputMutationDetected` |
| MD2 | An action modifies and then restores an input | Detected (ctime). This tests the best-effort mechanism; it is not a guarantee |
| OL1 | `stamp = true` with outputs declared | Exit 2 |
| OL2 | A stamped action fails | No record; it runs on the next build |

## Running

```
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

Some filesystem tests depend on the host:

- **FS17(b)** and **FS24** (bind-mount case) need an existing same-device mount, found in `/proc/self/mountinfo`.

The process tests in `tests/build.rs` take about six seconds, mostly spent in the grace and pipe deadlines they exercise.

If the host cannot provide the condition, the test prints a `SKIPPED:` line to stderr explaining why. Rust's test harness has no "skipped" status, so run with `-- --nocapture` to see these lines.
