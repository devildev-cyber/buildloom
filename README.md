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
rules, and executes builds with process supervision. Incremental state (and
with it skipping up-to-date actions), `explain` and `clean` are in progress:
for now `build` runs every action of the requested targets.
See [docs/ROADMAP.md](docs/ROADMAP.md).

| Command | Status |
|---|---|
| `buildloom build [TARGETS…] [-j N] [-k] [-v]` | Available; runs every selected action (no up-to-date checks yet) |
| `buildloom graph [TARGETS…] [--format text\|dot]` | Available |
| `buildloom inspect [TARGET]` | Available (definitions) |
| `buildloom explain`, `clean` | In development |

### How `build` runs actions

- Every source input is checked before anything runs, and every
  `argv[0]` is resolved; all problems are reported together.
- Each action runs in its own process group with a cleared environment
  (only `pass_env`, `[env]` and the target's `env`), stdin from
  `/dev/null`, and the workspace root as working directory.
- Declared outputs are removed before the action starts and must exist as
  regular files when it exits successfully. Outputs of a failed action are
  removed.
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
build succeeded: 2 actions run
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
