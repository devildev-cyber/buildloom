# BuildLoom

BuildLoom runs the build actions of multi-component C/C++ workspaces
incrementally. It works out exactly which actions need to run, and can say
why. It reuses earlier results only when it can show they are still valid.

Builds are described in a declarative manifest, `buildloom.toml`. Each
target lists its command, its input files and its output files. BuildLoom
works out dependencies from those files, and it decides what to rebuild by
comparing file contents, never timestamps. If an upstream action re-runs but
produces byte-identical output, downstream actions are not rebuilt.

## Status

BuildLoom is under active development. It validates manifests in full,
builds the action graph, checks the workspace against its filesystem safety
rules, executes builds with process supervision, and records every
successful action so that later builds run only what changed. `clean` is in
progress. See [docs/ROADMAP.md](docs/ROADMAP.md).

| Command | Status |
|---|---|
| `buildloom build [TARGETS…] [-j N] [-k] [-v] [--force TARGET…] [--force-all] [-n]` | Available |
| `buildloom explain [TARGETS…] [--last]` | Available |
| `buildloom graph [TARGETS…] [--format text\|dot]` | Available |
| `buildloom inspect [TARGET]` | Available |
| `buildloom clean` | In development |

### When an action runs

An action runs when at least one of these holds; `build -v` and `explain`
name every reason that applies:

- it has no record of a previous successful run, or it has no outputs and
  is not stamped (it then runs on every build);
- its definition changed: command, effective environment, declared inputs
  or outputs, or `stamp`;
- the contents or executable bit of an input differ from its record;
- the command found through `PATH` (or named by an absolute path) differs
  from its record. This checks only that one file, not what it loads;
- an output is missing, is not a regular file, has other hard links, or
  differs from its record;
- it was named with `--force`, or `--force-all` was given.

A consumer compares its generated inputs with its own record, not with
whether their producer ran: a producer that regenerates identical bytes
does not make its consumers run. `explain` shows such inputs as *pending*
while their producer will or may still run, together with how the file on
disk compares with the consumer's record.

### How `build` runs actions

- Every source input is checked before anything runs, and every
  `argv[0]` is resolved; all problems are reported together.
- Each action runs in its own process group with a cleared environment
  (only `pass_env`, `[env]` and the target's `env`), stdin from
  `/dev/null`, and the workspace root as working directory.
- Before an action runs, its old record is deleted in a committed
  transaction. Its declared outputs are then removed, and they must exist
  as regular files with a single link when it exits successfully. Inputs
  are hashed again after it exits; if one changed meanwhile, the action
  fails. Outputs of a failed action are removed.
- A new record is committed only after all of that succeeds, and only then
  do dependent actions start. State lives in `.buildloom/state.db`.
- An action fails if any of its processes are still running after the
  command exits; they are terminated (SIGTERM, then SIGKILL after 3 s).
- Output goes to `.buildloom/logs/<target>.log`; the terminal shows up to
  1 MiB per action, one action at a time.
- After the first failure no new actions start (`-k` keeps going with
  actions that do not depend on the failure). Ctrl-C terminates running
  actions; a second Ctrl-C kills them immediately.
- Only one `build` runs per workspace at a time.

Exit codes: 0 success, 1 build failure, 2 configuration or usage error,
3 workspace busy, 130 interrupted (SIGINT), 143 terminated (SIGTERM).

## Requirements

- Linux 5.8 or later, with the workspace on a local, case-sensitive filesystem
- The Rust toolchain pinned in `rust-toolchain.toml` (rustup installs it automatically)

## Example

```toml
[workspace]
manifest_version = 1
output_roots = ["build"]
default = ["all"]
pass_env = ["PATH"]

[rules.cc]
command = ["cc", "-O2", "-Iinclude", "-Ibuild/gen", "-c", "{inputs}", "-o", "{outputs}"]

[targets.gen_ops]
command = ["sh", "tools/gen_ops.sh", "schema/ops.def", "build/gen/ops.h"]
inputs = ["tools/gen_ops.sh", "schema/ops.def"]
outputs = ["build/gen/ops.h"]

[targets.ops_o]
rule = "cc"
inputs = ["src/ops.c"]
implicit_inputs = ["include/core.h", "build/gen/ops.h"]
outputs = ["build/obj/ops.o"]

[targets.all]
alias = ["ops_o"]
```

```console
$ buildloom graph
gen_ops
ops_o
  <- gen_ops  (input build/gen/ops.h)
$ buildloom build -j4
[1/2] ok        gen_ops (0.01s)
[2/2] ok        ops_o (0.12s)
build succeeded: 2 actions run, 0 up to date
$ buildloom build
build succeeded: 0 actions run, 2 up to date
$ echo '# comment' >> schema/ops.def
$ buildloom explain
gen_ops: will run
  because: source changed: schema/ops.def
ops_o: may run
  pending: build/gen/ops.h from gen_ops (currently matches this action's record), which may run first
2 actions: 1 will run, 1 may run
```

## Development

```
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

## Documentation

- [Architecture](docs/ARCHITECTURE.md): design, guarantees, filesystem contract and invariants
- [Testing](docs/TESTING.md): test strategy and the regression catalogue
- [Roadmap](docs/ROADMAP.md)
