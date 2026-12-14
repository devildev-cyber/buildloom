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

BuildLoom is under active development. Today it validates manifests in full,
builds the action graph, and checks the workspace against its filesystem
safety rules. Execution, incremental state and `explain` are in progress.
See [docs/ROADMAP.md](docs/ROADMAP.md).

| Command | Status |
|---|---|
| `buildloom graph [TARGETS…] [--format text\|dot]` | Available |
| `buildloom inspect [TARGET]` | Available (definitions) |
| `buildloom build`, `explain`, `clean` | In development |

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
