# BuildLoom architecture

This document describes BuildLoom's design: its execution model, its guarantees and the assumptions behind them, and the invariants the implementation maintains.

- Implementation status is tracked in [ROADMAP.md](ROADMAP.md).
- The test strategy and regression catalogue are in [TESTING.md](TESTING.md).

---

## 1. Overview

BuildLoom executes the build actions declared in a manifest (`buildloom.toml`). It decides which actions need to run by comparing content fingerprints with persisted records of earlier successful executions, and it can explain every one of those decisions.

| Area | Design |
|---|---|
| Manifest | TOML at `<root>/buildloom.toml`: `[targets.<name>]`, strict, versioned, with rule templates |
| Dependencies | Data edges come from declared generated inputs. `after = [...]` gives ordering only and never invalidates |
| Invalidation | Content-based. Rebuilds reach downstream actions only through file contents |
| Action key | BLAKE3 over a canonical, length-prefixed encoding of argv, environment, working directory and declared path sets |
| Tracked state | The action definition plus the contents of its declared workspace inputs. The command's own executable is also fingerprinted, best-effort |
| Outputs | Cleared and verified absent → command runs → each output must be a regular file with link count 1 → hashed → published by the record commit |
| Processes | One process group per action. An action is complete when its leader has exited, its group is sealed and drained, and its output pipe is at EOF |
| Mutation detection | Inputs are observed before spawn and after completion. This is best-effort, not isolation |
| State | SQLite at `.buildloom/state.db`, WAL mode, `synchronous=FULL`, one writer |
| Lock | `flock` on `.buildloom/lock`. A conflicting invocation exits with code 3 immediately |
| Platform | Linux ≥ 5.8, on a local, case-sensitive filesystem |

---

## 2. Guarantees

### 2.1 Tracked state

For an action A, the **tracked state** T(A) consists of exactly:

1. **A's definition.** This covers:
   - the expanded argv;
   - the effective environment: the fixed `[env]`, the per-target `env`, and the current values of the `pass_env` variables;
   - the working directory;
   - the declared path sets;
   - the `stamp` flag (§7.1).
2. **A's declared workspace inputs** (`inputs`, `implicit_inputs`): their contents and executable bits.

**Best-effort tool tracking.** BuildLoom also fingerprints the file that `argv[0]` resolves to (§7.3). When that file changes, the action is rebuilt with reason `ToolChanged`. The tool fingerprint is **not part of T(A)**, so the guarantees do not depend on it. It cannot see:

- files the tool loads or spawns, such as `cc1`, `as`, `ld` and the tool's shared libraries;
- system headers;
- interpreters reached through a shebang;
- programs started by wrapper commands such as `env` or `ccache`.

**Untracked state** (changes are not detected): every file outside the workspace apart from the best-effort tool fingerprint, undeclared workspace files, the kernel, and time.

**After a change to untracked state that affects actions, such as a compiler upgrade, run `buildloom build --force-all` or `buildloom clean`.** `--force-all` forces every action in the requested closure, so early cutoff cannot hide a toolchain change.

User-declared inputs outside the workspace are **rejected**. Full toolchain identity is future work (see the roadmap).

### 2.2 Preconditions

The guarantees in §2.4 assume:

- the filesystem contract FC1–FC4 (§5.1);
- assumptions A1–A5 (§2.3).

BuildLoom detects and reports some violations of these (§5, §9.4, §11). Detection is never a guarantee.

### 2.3 Assumptions

- **A1.** An action's output contents are a deterministic function of T(A) and the untracked environment.
- **A2.** From the workspace, an action reads only its declared inputs.
- **A3.**
  - An action writes only its declared outputs, plus temporary files outside the output roots and `.buildloom`.
  - Its processes stay in their own process group.
  - Its processes do not move other processes into that group (§11.1).
- **A4.** No process other than BuildLoom and the actions it runs modifies the workspace during a BuildLoom operation.
- **A5.** Only one modifying BuildLoom invocation runs per workspace at a time. This is **enforced** by the lock (§13).

### 2.4 Guarantees

- **G1 (Conditional correctness).**
  - Suppose `build T` exits 0, and both of these hold:
    - (a) A1–A4 held during this build, and during every earlier build that produced a record used here;
    - (b) no untracked file affecting an action in T's closure changed since that action's record was written.
  - Then, for every action A in the closure, A's outputs are byte-identical to what executing A now would produce.
  - BuildLoom cannot reliably detect a violation of (b). The remedy is `--force-all` (§2.1).
- **G2 (Every execution has a reported reason).**
  - Every action executed in a build had, when it was evaluated, at least one reason from §9.2, and BuildLoom reports it.
  - This is not an optimality claim. An action can execute even though re-running it changes nothing:
    - its record was removed by an earlier failure, cancellation, infrastructure error, `clean`, or state reset;
    - it is an always-run action;
    - it was forced;
    - its tool fingerprint changed;
    - an input changed in a way that does not affect its output.
  - Early cutoff (G3) stops propagation at the first output that comes out byte-identical.
- **G3 (Early cutoff).**
  - When a consumer is evaluated, it compares the current contents of its generated inputs against its own record.
  - Whether the producer executed in this build is never, by itself, a reason to rebuild.
- **G4 (No false success record).** A record for A exists only if a single execution E of A satisfied all of the following:
  1. E's process-group leader exited with status 0.
  2. E's process group was sealed and drained with no lingering processes, and its output pipe reached EOF (§11).
  3. Every declared output was verified absent before spawn, and present afterwards as a regular file with link count 1.
  4. The best-effort mutation check (§9.4) observed no change to A's inputs.
  5. The record commit succeeded.

  G4 does not claim that E read exactly the recorded input contents. That also requires A4, because the mutation check is best-effort.
- **G5 (Order independence).**
  - Under G1's conditions, neither the set of executed actions nor the final outputs depend on `--jobs` or on scheduling order.
  - Always-run actions are excluded from the "set of executed actions", because they always execute.
- **G6 (Bounded cleanup).** Under FC1–FC4:
  - BuildLoom creates or deletes only paths it owns (§5.7).
  - A deletion removes only the regular file or symlink itself (never a symlink's target), and only empty directories.
  - BuildLoom never acts on a path outside the workspace root, never deletes a source file, never deletes an unknown file in `.buildloom`, and never unlinks the lock file.
  - Every traversal checks FC2 and FC3, and refuses if they are violated. FC4 is assumed.
- **G7 (No surviving processes).**
  - After BuildLoom exits for any non-abrupt reason, no process remains in any action's process group.
  - The one exception is a process that is still in uninterruptible sleep after the kill timeout. BuildLoom reports that case and exits non-zero (§11.4).
  - Processes that leave their process group are outside this guarantee.

These guarantees also hold for failed, stopped and interrupted builds. Records committed before the build ended remain valid.

### 2.5 Not provided

BuildLoom does not currently provide:

- dynamic dependency discovery;
- configuration isolation;
- content-addressed caching or full toolchain identity;
- reuse across workspaces;
- transactional multi-output publication;
- recovery from abrupt crashes (SIGKILL of BuildLoom, power loss, a panic in the middle of the protocol);
- concurrent independent invocations;
- globbing or directory outputs;
- support for tools that update an existing output in place;
- supervision of processes that leave their process group.

Several of these are planned; see [ROADMAP.md](ROADMAP.md).

---

## 3. Terminology

- **Workspace root**: the directory that contains `buildloom.toml`, canonicalized once at startup. Every action runs with the root as its working directory.
- **Output root**: a declared directory under the root, managed by BuildLoom.
- **Source input**: a declared input that is lexically outside every output root.
- **Generated input**: a declared input under an output root. It is always some action's declared output (AL2).
- **Producer**: the action that declares a given output.
- **Data predecessor**: a producer of one of A's inputs.
- **Order predecessor**: an action named in A's `after`.
- **Always-run action**: an action with `outputs = []` and no `stamp = true`.
- **ActionId**: the internal identity of an action. It currently equals the target name. It is a separate type so that build configurations can be added later.
- **Record**: a persisted fact of the form "an execution of key K, with inputs observed as I, produced outputs O and satisfied G4".

---

## 4. Manifest

### 4.1 Example

```toml
[workspace]
manifest_version = 1
output_roots = ["build"]
default = ["all"]
pass_env = ["PATH"]

[env]
LC_ALL = "C"

[rules.cc]
command = ["cc", "-std=c11", "-O2", "-fPIC", "-Wall", "-Werror",
           "-Ilibcore/include", "-Ibuild/gen", "-c", "{inputs}", "-o", "{outputs}"]

[targets.gen_ops]
command = ["build/tools/genops", "schema/ops.def", "build/gen/ops.h", "build/gen/ops_table.c"]
inputs  = ["build/tools/genops", "schema/ops.def"]
outputs = ["build/gen/ops.h", "build/gen/ops_table.c"]

[targets.core_ops_o]
rule = "cc"
inputs = ["libcore/src/ops.c"]
implicit_inputs = ["libcore/include/core.h", "build/gen/ops.h"]
outputs = ["build/obj/core/ops.o"]

[targets.check_core]            # output-less, cached by explicit opt-in
command = ["build/bin/test_core"]
inputs  = ["build/bin/test_core"]
outputs = []
stamp = true

[targets.check_calc]            # output-less, always runs
command = ["sh", "tests/run_calc.sh", "build/bin/calc", "tests/calc_cases.txt"]
inputs  = ["build/bin/calc", "tests/run_calc.sh", "tests/calc_cases.txt"]
outputs = []

[targets.all]
alias = ["calc", "opsinfo", "test_core"]

[targets.check]
alias = ["check_core", "check_calc"]
```

### 4.2 Target fields

| Field | Meaning |
|---|---|
| `command` (argv) **or** `rule` | Exactly one of the two. There is no implicit shell |
| `inputs` | Workspace files. They are fingerprinted, and a rule substitutes them for `{inputs}` |
| `implicit_inputs` | Workspace files. They are fingerprinted but never substituted |
| `outputs` | Workspace files under the output roots. Required for action targets; may be `[]` |
| `stamp` | Only valid with `outputs = []`. If true, the action is recorded and skipped while T(A) is unchanged. By default an output-less action always runs |
| `after` | Order predecessors (targets; aliases expand to their actions). They affect ordering and failure-gating, **never content invalidation** |
| `env` | Additional environment variables for this target |
| `alias` | A group of targets. Cannot be combined with any action field |

### 4.3 Rules

- Rules are expanded when the manifest is loaded. Nothing after loading sees them.
- In a rule's `command`, an argv element that is exactly `{inputs}` or `{outputs}` is replaced by that list.
- Any other `{` or `}` is an error unless it is escaped as `{{` or `}}`. A placeholder inside a longer argument, such as `-o{outputs}`, is rejected.
- A rule's `env` is merged into the target's `env`. A variable defined in both places is an error.
- A target's own `command` is **literal**: no placeholder processing, so `awk '{print}'` works unescaped.

### 4.4 Validation

All validation errors are reported together, and the exit code is 2.

- **V1.** Unknown keys are rejected, and `manifest_version` must be 1. An `external_inputs` key gets a dedicated error message.
- **V2. Names.**
  - Target and rule names match `[A-Za-z0-9_][A-Za-z0-9_.-]*`.
  - Aliases and actions share one namespace.
  - Alias members and `default` entries must exist.
  - Alias cycles are rejected.
- **V3. Commands.**
  - A target has exactly one of `command` and `rule`, and a referenced rule must exist.
  - The expanded argv is non-empty, `argv[0]` is non-empty, and no argument contains NUL.
- **V4. Paths.**
  - Every declared path satisfies §5.2.
  - Absolute paths are rejected everywhere.
  - A path may not appear twice within or across `inputs` and `implicit_inputs`.
- **V5–V7.** The output-root, overlap and aliasing rules in §5.3, §5.5 and §5.6.
- **V8. `argv[0]`.**
  - If `argv[0]` is relative and contains `/`, it must be a valid workspace path declared in `inputs` or `implicit_inputs`.
  - An absolute `argv[0]` is allowed.
  - A bare name is resolved through the action's `PATH` (§7.3).
- **V9.** Every name in `after` must exist.
- **V10.** The combined graph of data and order edges is acyclic. A cycle is reported as a concrete path, with the kind of each edge.
- **V11. Environment.**
  - Variable names match `[A-Za-z_][A-Za-z0-9_]*`, and values contain no NUL.
  - A name may not appear twice in `pass_env`.
  - `[env]`, target `env` (including rule `env`) and `pass_env` may not define the same name.
- **V12.** `stamp = true` requires `outputs = []`.

---

## 5. Filesystem contract and path ownership

### 5.1 The contract

| # | Contract | Checked or assumed |
|---|---|---|
| **FC1** | Linux ≥ 5.8 (`openat2` needs 5.6; `statx` mount IDs need 5.8). The workspace is on a local filesystem with working `flock` and **case-sensitive** names | Kernel version, mount-ID support and case sensitivity are probed at startup; failure exits with code 2 |
| **FC2** | The workspace root, `.buildloom`, every output root, and everything BuildLoom traverses under them are on the **same mount**, not merely the same device. A bind mount of the same filesystem keeps `st_dev` but is a different mount, so it is caught | Enforced by the kernel on every traversal step (`openat2` with `RESOLVE_NO_XDEV`, which rejects every mount crossing, bind mounts included). Final entries examined with `statx` are also compared by mount ID |
| **FC3** | `.buildloom`, its contents, each output root, and each directory between the root and any output are real directories or files, **not symlinks** | Checked at every traversal step (`O_NOFOLLOW`) |
| **FC4** | During a BuildLoom operation, no process other than BuildLoom and its actions creates, renames or deletes entries under the output roots or `.buildloom`, or edits declared inputs | **Assumed.** Some violations are detected best-effort (§5.4, §9.4) |

Source inputs are read-only and may be reached through symlinks, but the file a source resolves to must also be on the root's mount (R6 in §5.4). A bind mount inside the workspace can expose any file, including another action's output, under a path that looks like a plain source; neither the real path nor `st_dev` reveals that, so sources on other mounts are refused.

### 5.2 Lexical normalization

Declared paths are normalized when the manifest is loaded:

- Paths are UTF-8. They are split on `/`, and empty and `.` segments are dropped.
- **Any `..` segment is rejected outright.**
- These are also rejected:
  - an absolute path;
  - a path that normalizes to nothing;
  - NUL or other control characters;
  - `\`;
  - a trailing `/`.
- After normalization, paths are compared byte by byte. Different Unicode normalization forms count as different paths.

### 5.3 Output roots

- Output roots are relative and non-empty, and no two of them overlap or nest.
- An output root may not be the workspace root, `.buildloom` or anything under it, or the manifest path.

### 5.4 Observing source inputs

A source such as `include/ops.h -> ../build/gen/ops.h`, or one under a symlinked directory such as `include/gen -> ../build/gen`, would otherwise let an action read a generated file **without a data edge**. Opening a FIFO for reading would block, and opening a device file can have side effects. Each observation of a source therefore works on **the file actually reached**, without reading it until it has been checked:

1. Open with `openat(root_fd, path, O_PATH | O_CLOEXEC)`, following symlinks. An `O_PATH` open neither blocks nor triggers device side effects.
2. Call `statx(fd, "", AT_EMPTY_PATH)` to get its type, `dev`, `ino`, `nlink` and mount ID. Read `readlink("/proc/self/fd/<n>")` to get the real path of the file reached.
3. Check that file:
   - **R1.** The real path is under the canonical root. Otherwise the error is `SourceOutsideWorkspace`.
   - **R2.** It is not under any output root. Otherwise `SourceAliasesOutputRoot`.
   - **R3.** It is not under `.buildloom`. Otherwise `SourceAliasesStateDir`.
   - **R4.** It is a regular file. FIFOs, sockets, devices and directories give `SourceNotRegularFile`, and none of them is ever opened for reading.
   - **R5.** If `nlink > 1`, its `(dev, ino)` must not equal that of any declared output observed in the same pass. Otherwise `SourceHardLinkedToOutput`.
   - **R6.** Its mount ID equals the root's. Otherwise `SourceOnOtherMount`. This is the source-side counterpart of FC2: it catches bind mounts, which keep `st_dev`.
4. To read the file, reopen `/proc/self/fd/<n>` with `O_RDONLY | O_NONBLOCK | O_NOCTTY | O_CLOEXEC`, and check that `(dev, ino)` is unchanged. The file that was checked is the file that gets hashed, so swapping a symlink in between cannot redirect an observation.

This runs at **pre-flight** for every source in the closure; all violations are reported and nothing executes. It runs again at **every evaluation and post-execution re-observation**, where a violation is an action failure. R1 is also how symlinked sources are kept from acting as external inputs.

**Observing outputs** goes through the no-follow traversal (§5.8):

1. Call `statx(parent_fd, name, AT_SYMLINK_NOFOLLOW)`.
2. Only a regular file is then opened, with `O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_NOCTTY`, and its identity is re-checked.

### 5.5 Output overlap

- **O1.** No path is an output of two actions.
- **O2.** No output is a strict path prefix of another output, within an action or across actions.
- **O3.** Every output is strictly under exactly one output root. It is never the root itself.
- **O4.** No output is under `.buildloom`. This follows from §5.3.

### 5.6 Aliasing

- **AL1.** Within one action, inputs and outputs are disjoint.
- **AL2.** An input at or under an output root must be exactly one action's output, and that action becomes a data predecessor. A file in an output root that nothing produces cannot be consumed.
- **AL3. Symlinks and bind mounts:** R1–R3 and R6.
- **AL4. Hard links.**
  - *Outputs:* every output must have `nlink == 1`, both at verification and at every up-to-date check. A violation gives `OutputHardLinked` at verification and the rebuild reason `OutputNotExclusive` at a check.
  - *Sources:* R5.
  - *Writes:* outputs are cleared with `unlinkat`, which removes only the directory entry. The command then creates a fresh inode, so an old link is never modified.
- **AL5.** No declared input, output or output root may be `.buildloom` or lie under it (V4/V5), and no source may resolve into it (R3).

### 5.7 Ownership

BuildLoom may create or delete only the following:

1. Declared outputs of the current manifest, and only when they are regular files or symlinks.
2. Paths in `owned_outputs` that still lie under a current output root.
3. Directories under output roots that BuildLoom created. These are removed only when empty, bottom-up, and never the output root itself.
4. Inside `.buildloom`:
   - `state.db`, `state.db-wal`, `state.db-shm` and `logs/<action_id>.log`, which may be created and deleted;
   - transient probe files used by the FC1 probe. Each probe name is unique (process ID, a per-process counter and the time) and is created with `O_CREAT | O_EXCL`. If a name is taken, the next candidate is tried, up to a fixed number of attempts; an existing entry is never removed. The probe file is removed only if the entry still has the inode this process created;
   - `lock`, which may be **created but is never unlinked**, including by `clean --state`. If a held lock file were unlinked, another process could create a fresh inode at the same path and lock that one, giving two lock holders.

Anything else in an output root is **foreign**. Foreign files are never deleted, `clean` reports them, and AL2 makes them unconsumable. Foreign entries in `.buildloom` are never deleted either.

**Protecting `.buildloom`:**

- It is created with mode 0700 and must be a real directory on the root's mount (FC2/FC3).
- Known files are opened with `O_NOFOLLOW`. If one is a symlink, BuildLoom refuses with exit code 2 and leaves the symlink's target untouched.
- Every file BuildLoom writes in `.buildloom` (state files, logs, the lock) must be **exclusively owned**: a regular file with `nlink == 1`, owned by the effective user. The check runs on the open descriptor, before anything is truncated or written; files are never opened with `O_TRUNC`. A hard link planted at a state-file name would otherwise turn BuildLoom's writes into writes to another file. SQLite opens the database by path, so the same check is applied to `state.db` and its companion files immediately before and after SQLite opens them.
- Actions cannot declare anything inside it (AL5).

### 5.8 `fsops`

`fsops` is the only module that mutates paths.

- It holds a directory handle for the root.
- It walks paths one component at a time with `openat2(O_DIRECTORY | O_NOFOLLOW)` and `RESOLVE_NO_SYMLINKS | RESOLVE_NO_XDEV | RESOLVE_BENEATH`, so the kernel itself refuses symlinks, mount crossings (bind mounts included) and escapes from the root.
- It compares the mount ID of every final entry it examines with `statx` against the root's mount ID.
- The kernel reports a symlinked directory opened with `O_DIRECTORY | O_NOFOLLOW` as `ENOTDIR`, not `ELOOP`. Errors are therefore classified by examining the entry, so that a symlink is reported as a symlink.
- It creates and removes entries with `mkdirat`/`unlinkat`/`unlinkat(AT_REMOVEDIR)` relative to the final directory handle.
- No mutation ever takes a path string.

---

## 6. Graph

- **Nodes:** actions.
- **Data edges:** from AL2. Multiple files between the same producer and consumer share one edge, which lists all of their paths.
- **Order edges:** from `after`.

Both kinds of edge gate scheduling and failure propagation. **Only data edges carry content**, so order predecessors never appear in content reasons.

The graph is stored as adjacency lists over indices, so that edges can later be added during a build. Cycle detection is an iterative DFS that reports the exact cycle path, in dependency direction (`consumer -[input path]-> producer`). The topological order uses Kahn's algorithm, with ties broken by name so the output is deterministic.

---

## 7. Identity and fingerprinting

### 7.1 Action key

The action key covers the definition only:

```
domain tag "buildloom/action/v1"
argv       ordered strings (expanded; argv[0] as written)
env        sorted (name, value) pairs of the full effective environment
cwd        "."
inputs     sorted (role ∈ {explicit, implicit}, normalized path)
outputs    sorted normalized paths
stamp      bool
```

- Every element is length-prefixed (u64, little-endian), and the key is BLAKE3 over that encoding.
- Golden vectors pin the encoding. Any change to it must change the domain tag.
- The key excludes the target name, the manifest file's hash, input contents and the tool fingerprint. Those are tracked separately so that explanations stay precise.

### 7.2 File fingerprints

A file fingerprint is `{ blake3(content), size, executable_bit }`, computed from a descriptor opened as described in §5.4. Every tracked file in the closure is hashed on every build; BuildLoom never trusts mtimes to skip hashing.

### 7.3 Tools: resolution and best-effort fingerprint

- **Workspace tools** (for example `build/tools/genops`) are declared inputs and are tracked like any other input.
- **Resolution.** A bare `argv[0]` is looked up in the action's effective `PATH` with `execvp` semantics: the first match that is an executable regular file wins. An absolute `argv[0]` is used as written. If either fails at pre-flight, the result is `ToolNotFound`.
- **Only declared inputs run from the workspace.** A tool found through `PATH` or named by an absolute path must lie outside the workspace, both as written and after resolving symlinks (`ToolInsideWorkspace`). A `PATH` search may not pass through the workspace either: an empty or relative entry (relative to the action's working directory, the root), or an absolute entry under the root, that comes before the match is refused (`PathEntryInWorkspace`). Otherwise a generated file could be executed without a data edge to its producer, or a search could find a different file once a build has generated one. Workspace tools are named by their workspace path and declared as inputs (V8).
- **Spawning.** BuildLoom spawns the **resolved path** and sets `arg0` to the original `argv[0]`.
- **Fingerprint.**
  - The resolved path is canonicalized (`/usr/bin/cc → … → x86_64-linux-gnu-gcc-13`), and the target file is hashed.
  - The result is recorded with role `tool`, as a (canonical path, hash) pair.
  - If the content differs from the record, the reason is `ToolChanged`.
  - Each canonical path is hashed once per build.
- **Why this is best-effort.** It only sees the one file. It does not see the file's transitive dependencies, wrappers, interpreters, or a swap between hashing and `exec` (re-observation after the run catches that only on a best-effort basis). Hence the `--force-all` rule in §2.1.

---

## 8. Output lifecycle

```
              up to date ──────────────────────────────────────────────► LIVE (untouched; hash + nlink verified)
             /
OBSERVED ───<
             \  must run
              └► [invalidation commit] ─► CLEARED ─► RUNNING ─► COMPLETE ─► VERIFIED ─► [record commit] ─► LIVE
                                             │          │           │           │
                                             └──────────┴───────────┴───────────┴─ failure / cancellation ─► DISCARDED
```

| State | What happens |
|---|---|
| **OBSERVED** | No-follow `statx` (§5.4). P may be absent, a regular file (which is hashed and has its `nlink` checked), or some other type |
| **CLEARED** | After the invalidation commit, a regular file or symlink at P is `unlinkat`'d. A **directory or any other file type** at P fails the action without spawning it, and nothing is deleted recursively. P must then be verified absent. Parent directories are created through `fsops` |
| **RUNNING** | The action's processes may create P |
| **COMPLETE** | The process supervision of §11.3 has finished |
| **VERIFIED** | After exit 0, P must exist as a regular file with `nlink == 1`. Because P was absent at spawn, FC4 implies that this execution created it. Otherwise the action fails with `OutputNotProduced`, `OutputNotRegularFile` or `OutputHardLinked` |
| **LIVE** | The record commit has succeeded, and consumers become eligible |
| **DISCARDED** | Every declared output that is a regular file or symlink is `unlinkat`'d. Anything else at an output path is left in place and reported |

---

## 9. Decisions and explanations

### 9.1 When an action is evaluated

An action is evaluated only after every predecessor, data or order, has reached a final successful state in this build. That means `UpToDate`, or `Succeeded` with its record committed.

### 9.2 Build-time reasons

Reasons are computed by a pure function, and all of them are collected.

| Class | Reason |
|---|---|
| Record | `NoRecord`, `AlwaysRun`, `Forced` |
| Definition | `DefinitionChanged { diff }` |
| Source input | `SourceChanged { path }` |
| Generated input | `GeneratedInputChanged { path, producer }` |
| Tool (best-effort) | `ToolChanged { argv0, old, new }` |
| Output | `OutputMissing`, `OutputNotRegularFile`, `OutputModified`, `OutputNotExclusive` |

An action is `UpToDate` if and only if there are no reasons.

Some situations are action failures or pre-flight errors rather than reasons:

- a missing or aliased source;
- a generated input that has vanished, which can only happen under an FC4 or A3 violation (`GeneratedInputVanished`).

### 9.3 Executing vs. changing

A consumer compares the current contents of its generated inputs with **its own record**. A producer that re-runs and produces identical bytes does not invalidate it (G3).

### 9.4 Best-effort mutation detection

- **Mechanism.**
  - At evaluation, BuildLoom observes every declared input: its hash, plus `dev`, `ino`, `size`, `mtime_ns` and `ctime_ns`, through the descriptors of §5.4. It observes the tool fingerprint the same way.
  - After COMPLETE it observes everything again. If anything differs, the action fails with `InputMutationDetected`, and nothing is recorded.
  - The record holds the observation taken before execution.
- **What it detects:** any change still visible when BuildLoom re-observes:
  - a content change;
  - a replace-by-rename;
  - a write followed by reverting the content, because ctime changes on every write.
- **What it cannot detect:**
  - which bytes the action actually read;
  - a change and revert that coarse timestamps hide;
  - untracked files;
  - two actions reading different versions of a shared input. The next build reconciles that case.
- **Status:** diagnostic only. G1 relies on A4, not on this check.

### 9.5 `explain`

`explain` evaluates the closure in topological order without executing anything. Each action gets one verdict:

| Verdict | Meaning |
|---|---|
| `UpToDate` | No reasons and nothing pending |
| `WillRun { reasons }` | At least one definite reason, from any of the following: <ul><li>record, definition or tool</li><li>a source change</li><li>the action's own outputs</li><li>a generated input whose producer is `UpToDate` and whose contents differ from this action's record</li></ul> |
| `MayRun { pending }` | No definite reason, but at least one pending generated input |
| `Blocked { problems }` | The action has a pre-flight problem of its own |
| `BlockedUpstream { via }` | A data or order predecessor is blocked |

A generated input is **pending** when its producer is `WillRun` or `MayRun`. It is reported with its current on-disk state compared with this action's record: `matches`, `differs` or `missing`.

**Order predecessors never create pending inputs.** If an order predecessor will run, the consumer only gets the note "waits for X (order-only)".

When definite reasons and pending inputs coexist, the verdict is `WillRun`, with the pending inputs listed as notes.

`explain --last` reports the actual outcomes of the last build, for example "regenerated identically by `<producer>`; skipped".

---

## 10. Persistent state

### 10.1 Schema

`.buildloom/state.db` uses WAL mode with `synchronous=FULL`, and its schema version is checked through `user_version`. On a version mismatch, BuildLoom refuses to run (exit 2) and suggests `clean --state`, which removes the database without reading it.

```sql
records(action_id TEXT PRIMARY KEY, action_key BLOB NOT NULL, definition TEXT NOT NULL,
        finished_at INTEGER NOT NULL, duration_ms INTEGER NOT NULL)
record_files(action_id TEXT NOT NULL REFERENCES records ON DELETE CASCADE,
             role TEXT NOT NULL CHECK (role IN ('explicit','implicit','tool','output')),
             path TEXT NOT NULL, hash BLOB NOT NULL, size INTEGER NOT NULL, executable INTEGER NOT NULL,
             PRIMARY KEY (action_id, role, path))
owned_outputs(path TEXT PRIMARY KEY, action_id TEXT NOT NULL)
last_build(action_id TEXT PRIMARY KEY, outcome TEXT NOT NULL, reasons TEXT NOT NULL,
           exit_status INTEGER, signal INTEGER)
```

### 10.2 Commit protocol for an action A that must run

The coordinator is the only writer.

| Step | Operation | On error |
|---|---|---|
| 1 | Decide `MustRun` | — |
| 2 | **Invalidation transaction:** delete A's record, upsert A's outputs into `owned_outputs`, and set `last_build(A, 'started')`. **COMMIT, durably, before step 3** | Infrastructure failure: A is not spawned and the build aborts |
| 3 | Clear outputs (§8) | `OutputClearFailed`; A is not spawned |
| 4 | Spawn (§11.2) | `SpawnFailed` |
| 5 | Supervise until COMPLETE (§11.3) | Lingering processes or a held pipe cause a failure |
| 6 | If cancellation began while A was running, A is `Cancelled` | Discard outputs |
| 7 | If the leader's status is non-zero, or it was killed by a signal, A is `Failed` | Discard outputs |
| 8 | Verify outputs (§8) | Discard outputs |
| 9 | Re-observe inputs, tool and R1–R6 (§9.4) | Discard outputs |
| 10 | **Record transaction** (stamped and output-producing actions only): insert the record and set `last_build(A, 'succeeded')`. **COMMIT** | Infrastructure failure: the outputs are left unrecorded and the build aborts |
| 11 | A is `Succeeded`, and its consumers become eligible | — |

Always-run actions skip the record insertion in step 10. Step 2 deletes the record for them too: an action that was stamped under an earlier definition may still have one.

---

## 11. Process supervision

### 11.1 Contract

- An action's processes are its **process-group leader** (spawned with `process_group(0)`) and every process in that group.
- A process that leaves the group, or that moves other processes into it, violates A3.
- `stdin` is `/dev/null`. `stdout` and `stderr` share one pipe, which only this action receives.
- All of BuildLoom's descriptors are `O_CLOEXEC`.

### 11.2 Pre-flight and spawn

**Pre-flight** covers the whole requested closure:

- every source must exist and pass R1–R6;
- every argv[0] must resolve (§7.3).

If anything fails, everything is reported, nothing runs, and the exit code is 1.

**Spawning:**

- The resolved tool is spawned with `arg0` preserved, a cleared environment (`env_clear()`) plus the effective environment, and the workspace root as working directory.
- Everything that can fail is prepared before the spawn: the pipe, its non-blocking read end, the log file.
- Immediately after spawn, BuildLoom calls `pidfd_open(pid)`. There is no race, because BuildLoom is the parent and has not yet waited.
- If `pidfd_open` fails, the child is not abandoned. BuildLoom kills its group with SIGKILL and supervises it to completion through `waitid` on the PID (which stays reserved, since the leader is not reaped before the drain), polling instead of waiting on the pidfd. The action then fails as an infrastructure failure.

### 11.3 Supervision

One supervision loop runs per running action. **No call in the loop blocks without a timeout:**

- `poll` waits on the pipe, the pidfd and a cancel eventfd, with a timeout;
- every `waitid` uses `WNOHANG`.

1. **Output.** BuildLoom reads the pipe whenever it is readable, whatever the process state.
   - Output is streamed to `.buildloom/logs/<action_id>.log`.
   - At most 1 MiB per action is kept in memory for the terminal.
2. **Leader exit.** When the pidfd becomes readable, `waitid(P_PIDFD, …, WEXITED | WNOWAIT | WNOHANG)` reads the exit status **without reaping**. The leader stays a zombie, so its PID, and with it the group ID, cannot be reused. Every later `killpg` is therefore safe.
3. **Seal and drain.**
   - A `/proc` scan for live group members serves **only to classify the outcome**. A process that exits during the scan makes its `stat` read fail with `ENOENT` or `ESRCH`, and is skipped. Any other read error, or a `stat` line that cannot be parsed, fails the scan: a failed scan never counts as empty, so it can only delay the drain until the kill timeout. It is never proof that the group has drained: `/proc` enumeration is not atomic, so a process that forks and exits during the scan can be missed.
   - If the scan finds members, BuildLoom runs the termination sequence (§11.4), which ends with SIGKILL.
   - If the scan finds no members, BuildLoom still **seals** the group with `killpg(pgid, SIGKILL)`.
   - After the seal, the membership can only shrink. A fork with a pending group-wide SIGKILL fails, and under A3 nothing else joins the group.
   - The drain is established only by repeated scans **after the seal**, until **two consecutive scans** find no live member.
   - If any post-seal scan finds a member that the pre-seal scan missed, the outcome is still `Failed(LingeringProcesses)`.
4. **Pipe EOF.** Once the group has drained, BuildLoom reads until EOF, with a deadline of 2 s. If the deadline passes, a process that escaped the group is holding the pipe: BuildLoom closes its read end, and the outcome is `Failed(OutputPipeHeldOpen)`.
5. **Reap.** `waitid(P_PIDFD, …, WEXITED | WNOHANG)`. The leader is already a zombie at this point, so this returns immediately.
6. **COMPLETE.**

### 11.4 Termination sequence

The termination sequence handles lingering processes, cancellation and infrastructure aborts:

1. `killpg(SIGTERM)`, then `killpg(SIGCONT)` so that stopped processes can act on the SIGTERM.
2. Wait up to 3 s (the grace period) for the leader to exit and the group to drain, using pidfd `poll` with a timeout and `/proc` scans, and draining the pipe all the while.
3. `killpg(SIGKILL)`. This is the seal.
4. Wait up to 10 s (the kill timeout) for the leader to exit and for two consecutive empty post-seal scans.
5. **If the kill timeout expires**, for example because a process is in uninterruptible sleep:
   - BuildLoom does **not** call a blocking `waitid` and does not reap a leader that has not exited. It closes the pipe's read end and stops signalling the group.
   - It reports `Unkillable { pids }` and aborts the build with the infrastructure-failure rules.
   - After BuildLoom exits, the kernel reparents the leader to init. This is the only case that falls outside G7, and it is reported.

A second user interrupt skips step 2.

The ordering rules are:

- never reap before the drain;
- never send `killpg` after a reap;
- never make a blocking `waitid`;
- a drain is established only after the seal.

They sit behind a `ProcessControl` trait and are unit-tested with a scripted fake.

### 11.5 Coordinator

- The coordinator owns the graph state, the database, the decisions and the commit protocol.
- Workers (`--jobs N`, default `available_parallelism`) run `Evaluate` and `Execute` tasks. Each running task has its own thread, so at most `jobs` supervision loops run at once.
- Ready actions start in order of the longest chain of actions that depends on them (ties by name), so long critical paths start early.
- Task completions and interrupts arrive on **one channel**, so the coordinator handles them in the order they happened. A dedicated thread turns SIGINT and SIGTERM into channel messages; the coordinator then signals every supervisor through a cancellation eventfd (and a second one for a forced cancellation).
- An action's output is shown on the terminal as one block when it finishes, so the output of parallel actions never interleaves.
- BuildLoom's own terminal output ignores `EPIPE`.
- At startup, SIGCHLD is reset to its default disposition. An inherited `SIG_IGN` would make the kernel reap children automatically, freeing the leader's PID while its group may still be signalled.

---

## 12. Failure and cancellation

### 12.1 Categories

| Category | Examples | Record of A | Outputs of A | Running siblings | Downstream | Exit code |
|---|---|---|---|---|---|---|
| Configuration | Manifest error, FC1 probe failure, a symlinked `.buildloom` | untouched | untouched | — | — | 2 |
| Busy | The lock is held | untouched | untouched | — | — | 3 |
| Pre-flight | Missing or aliased source, unresolvable tool | untouched | untouched | — | — | 1 |
| Action failure | Non-zero exit, signal, spawn or clear failure, lingering processes, held pipe, output checks, mutation, mid-build alias, vanished generated input | none | discarded | finish; recorded if they succeed | `Skipped(DependencyFailed)`, for both data and order successors | 1 |
| Infrastructure | Database commit failure, I/O error in `.buildloom` (including a log write error, whatever the command's own outcome), a failed supervision call (`poll`, `waitid`, a `/proc` scan, `kill`), failed `pidfd_open`, `Unkillable` | none | untouched, or left unrecorded | terminated, not recorded | not started | 1 |
| Interrupted | SIGINT or SIGTERM | none for actions that were running | discarded for those | terminated | not started | 130 / 143 |

### 12.2 Stop vs. keep going

- **Default:** after the first action failure, nothing new is queued. Actions that are already running complete normally and are recorded if they succeed. An action whose evaluation completes after the failure was processed is not executed (`NotStarted`); nothing is written for it but its outcome.
- **`--keep-going`:** everything that is not downstream of a failure continues.

### 12.3 Cancellation

1. A signal moves the coordinator into `Cancelling`. Completion messages that arrived earlier are processed normally.
2. Every action that is still running is `Cancelled`, whatever its eventual exit status, and goes through the termination sequence.
   - **The completion boundary is owned by the coordinator.** An action's outcome is decided when the coordinator processes its completion message, not when the worker finishes. A worker that verified its outputs reports a *pending* success; if cancellation took effect before the coordinator processes that message, the action is `Cancelled` and its outputs are discarded. The record commit happens only on this path, after the check, so a record can never be written for an action that was still pending completion when cancellation began.
   - An infrastructure abort takes effect the same way: running siblings are cancelled, and their later completions are treated as above.
3. The outputs of cancelled actions are discarded once each of them reaches COMPLETE (or `Unkillable`).
4. The exit code is 130 or 143. The interrupt code takes precedence.

---

## 13. Workspace lock

- **The file.** `.buildloom/lock` is opened with `O_NOFOLLOW | O_CLOEXEC`. BuildLoom takes `flock(LOCK_NB)` and holds it for its whole lifetime. The file is never unlinked (§5.7).
- **Lock modes.**
  - `build` and `clean` take it exclusively.
  - `explain` and `inspect`, when they read state, take it shared.
  - `graph` and definition-only `inspect` do not take it.
- **Conflicts.** A conflicting invocation exits with code 3 ("workspace is busy").
- **One state directory per workspace.** The manifest must be at `<root>/buildloom.toml`, and `-C DIR` selects the root.

---

## 14. `clean`

- `clean <targets…>` deletes the outputs and records of those targets (aliases expand to their actions); `--deps` adds every dependency of the targets.
- `clean` with no arguments deletes:
  - every declared output;
  - every `owned_outputs` path under a current output root (outputs of targets that have since been removed from the manifest);
  - every record and the whole `last_build` table.
- **Order.** Records are deleted first, in one committed transaction; files afterwards. An interrupted `clean` therefore leaves actions without records, which the next build runs again. Deleted paths are then removed from `owned_outputs`.
- Empty directories above deleted paths are removed bottom-up, never an output root itself (§5.7).
- Anything else under the output roots is **foreign**: a full `clean` lists it and leaves it in place. An output path holding a directory or other non-file is left in place too; `clean` then exits with 1.
- `clean --state` (whole workspace only) also removes `state.db`, its WAL and SHM files, and the `logs/<action>.log` files, then `logs/` if it is empty. It closes its own connection first, and it does not remove `lock`.
- `clean` takes the lock exclusively and runs the FC1 checks; `clean -n` takes it shared, deletes nothing, creates nothing, and lists what it would delete.
- Every deletion goes through `fsops` or `statedir`.

---

## 15. CLI

```
buildloom [-C DIR] build   [TARGETS…] [-j N] [-k|--keep-going] [--force TARGET]… [--force-all] [-v] [-n]
buildloom [-C DIR] explain [TARGETS…] [--last]
buildloom [-C DIR] graph   [TARGETS…] [--format text|dot]
buildloom [-C DIR] inspect [TARGET]
buildloom [-C DIR] clean   [TARGETS…] [--deps] [--state] [-n] [-v]
```

- `build -n` prints the `explain` verdicts for the build's closure, taking `--force` and `--force-all` into account, and runs nothing.
- `--force TARGET` may be repeated, and accepts actions and aliases; each must be part of the build's closure (exit 2 otherwise).

Exit codes: 0 success, 1 build failure, 2 configuration or usage error, 3 busy, 130 SIGINT, 143 SIGTERM.

---

## 16. Invariants

| # | Invariant |
|---|---|
| I1 | Content invalidation travels only through data edges and file contents. Neither "a predecessor executed" nor an order edge ever produces a content reason |
| I2 | An action is evaluated only after all of its predecessors are final-success in this build |
| I3 | If a record of A exists, then one execution of A satisfied items 1–5 of G4. I3 states what was **checked**, not what the action read |
| I4 | A's invalidation commit is durable before A is spawned. While A has processes running, A has no record |
| I5 | A is skipped as up to date if and only if all of the following hold: <ul><li>a record exists, with an equal key;</li><li>the input hashes and the tool fingerprint are equal;</li><li>every output is a regular file with `nlink == 1` and its recorded hash.</li></ul> |
| I6 | Outputs are unique and prefix-free, and lie outside `.buildloom`. An action's inputs and outputs are disjoint. The graph is acyclic |
| I7 | Every source file **reached** lies inside the root, on the root's mount, and outside the output roots and `.buildloom`, is a regular file, and shares no inode with an observed output. Every input under an output root has exactly one producer, and that producer is a data predecessor |
| I8 | Every path mutation goes through `fsops`, using a no-follow traversal that stays on one mount, and touches only owned paths. Every file written in `.buildloom` has a single link and is owned by the effective user. The lock file is never unlinked |
| I9 | At most `jobs` tasks run concurrently |
| I10 | Decisions depend only on the definition, the record and the observations |
| I11 | An action reaches COMPLETE only after: <ul><li>its leader has exited;</li><li>its group has been sealed and found empty by two consecutive post-seal scans;</li><li>its pipe has reached EOF or its deadline.</li></ul>Its leader is reaped only after the drain. `killpg` never follows a reap. No supervision call blocks without a bound |
| I12 | Each workspace has at most one exclusive lock holder |
| I13 | Golden vectors pin the action-key encoding |

---

## 17. Code layout

```
src/
  main.rs            CLI; maps error categories to exit codes
  lib.rs
  path.rs            WorkspacePath and lexical rules
  fsops.rs           root handle, no-follow traversal on one mount, clear/unlink/mkdir, source and output observation
  platform.rs        FC1 probes (kernel version, mount-ID support, case sensitivity)
  statedir.rs        .buildloom handling: creation, known files, logs, exclusive-ownership checks
  lock.rs            workspace flock
  manifest/          raw (serde) → desugar (rules) → validate → model
  graph.rs           action graph, closure, cycle paths, topological order
  project.rs         loading a workspace: manifest + graph, aggregated diagnostics
  preflight.rs       source checks over a closure
  exec/              one action: tool resolution, environment, spawn, ProcessControl, supervision, log sink, cancellation
  identity.rs        action definition and key (golden vectors)
  fingerprint.rs     file fingerprints, generated-file and tool observation
  decide.rs          rebuild reasons (pure)
  state.rs           state.db: schema, exclusive-ownership checks around the SQLite open, transactions
  scheduler/         build plan, evaluate/execute tasks (output lifecycle, mutation check), coordinator and commit protocol
  build.rs           the build command: lock, platform checks, pre-flight, signals, terminal output
  explain.rs         explain verdicts, explain --last, the state part of inspect
  clean.rs           the clean command
  render.rs          graph and inspect output
examples/calc/       example C workspace: code generation, static and shared libraries, executables, stamped tests
```

Layering:

- `path`, `manifest`, `graph`, `identity` and `decide` are pure.
- `fsops` is the only module that mutates paths.
- `exec` knows nothing about records.
- Only `scheduler` combines them.
