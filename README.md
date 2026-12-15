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

BuildLoom validates manifests, checks the workspace against its filesystem
safety rules, runs builds in parallel under process supervision, records
every successful action, and on later builds runs only what a change
affects. `explain` says why each action would run; `clean` removes what
builds produced. [examples/calc](examples/calc) is a complete C workspace
built with it. See [docs/ROADMAP.md](docs/ROADMAP.md) for what comes next.

## Requirements

- Linux 5.8 or later, with the workspace on a local, case-sensitive filesystem
- The Rust toolchain pinned in `rust-toolchain.toml` (rustup installs it automatically)
- For the example: `cc` and `ar` (GCC and binutils)

## Installing

```console
$ cargo install --path .          # installs `buildloom` into ~/.cargo/bin
```

Or run it from the repository with `cargo run --release -- <command>`. A
source archive made by `scripts/package-source.sh` contains every
dependency and builds offline.

## Quick start

```console
$ cd examples/calc
$ buildloom build -j8                  # default targets: libraries and programs
[1/17] ok        calc_o (0.07s)
…
[17/17] ok        test_core (0.18s)
build succeeded: 17 actions run, 0 up to date in 0.53s
$ buildloom build check                # the tests
…
check_calc: 15 cases, 0 failed
build succeeded: 3 actions run, 15 up to date in 0.06s
$ buildloom build all check
build succeeded: 0 actions run, 20 up to date in 0.01s
$ echo '# a comment' >> schema/ops.def
$ buildloom explain core_ops_o
genops: up to date
gen_ops: will run
  because: source changed: schema/ops.def
core_ops_o: may run
  pending: build/gen/ops.h from gen_ops (currently matches this action's record), which may run first
3 actions: 1 up to date, 1 will run, 1 may run
$ buildloom build all check
[11/20] ok        gen_ops (0.03s)
build succeeded: 1 action run, 19 up to date in 0.05s
```

The generator ran again, produced identical files, and nothing downstream
was rebuilt. [examples/calc/README.md](examples/calc/README.md) walks
through more changes.

## Manifest

```toml
[workspace]
manifest_version = 1
output_roots = ["build"]        # every output lives under one of these
default = ["all"]               # targets built when none are named
pass_env = ["PATH"]             # variables passed through from BuildLoom's environment

[env]                           # fixed variables for every action
LC_ALL = "C"

[rules.cc]                      # {inputs} and {outputs} are replaced by the target's lists
command = ["cc", "-O2", "-Iinclude", "-Ibuild/gen", "-c", "{inputs}", "-o", "{outputs}"]

[targets.gen_ops]               # a target with its own command (no shell, no placeholders)
command = ["build/tools/genops", "schema/ops.def", "build/gen/ops.h"]
inputs = ["build/tools/genops", "schema/ops.def"]
outputs = ["build/gen/ops.h"]

[targets.ops_o]
rule = "cc"
inputs = ["src/ops.c"]                                  # substituted for {inputs}
implicit_inputs = ["include/core.h", "build/gen/ops.h"] # tracked, not substituted
outputs = ["build/obj/ops.o"]

[targets.check_ops]             # no outputs: runs on every build...
command = ["build/bin/test_ops"]
inputs = ["build/bin/test_ops"]
outputs = []
stamp = true                    # ...unless stamped: then only when its inputs change

[targets.all]
alias = ["ops_o"]
```

- Every input that lies under an output root must be the output of exactly
  one target; that is how dependencies are found. `after = ["target"]` adds
  an ordering without a data dependency.
- Header dependencies are not discovered: declare the headers a source
  includes in `implicit_inputs`.
- A program in the workspace is run by its workspace path and must be a
  declared input; commands found through `PATH` must lie outside the
  workspace.

The full rules are in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) §4 and §5.

## Commands

| Command | |
|---|---|
| `build [TARGETS…] [-j N] [-k] [-v] [--force TARGET]… [--force-all] [-n]` | Run what the targets need. `-k` keeps going after a failure, `-v` shows each command and why it runs, `-n` shows what would run |
| `explain [TARGETS…] [--last]` | For each action: up to date, will run (and why), may run (and which generated inputs it waits for), or blocked. `--last` shows what the last build did |
| `graph [TARGETS…] [--format text\|dot]` | The dependency graph |
| `inspect [TARGET]` | A target's definition, its record and its last outcome; without a target, the list of targets |
| `clean [TARGETS…] [--deps] [--state] [-n] [-v]` | Delete outputs and records (all, or those of the targets). `--state` also deletes the state database and logs |

All commands take `-C DIR` to name the workspace root. Exit codes: 0
success, 1 build failure, 2 configuration or usage error, 3 workspace busy,
130 interrupted (SIGINT), 143 terminated (SIGTERM).

## When an action runs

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

Not tracked: files an action reads without declaring them (undeclared
headers, the compiler's own libraries and helpers). After a toolchain
upgrade, run `buildloom build --force-all`.

## How `build` runs actions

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
- Only one `build` or `clean` runs per workspace at a time.

## Development

```
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

The end-to-end tests build `examples/calc` with the host's `cc` and `ar`;
without them they print `SKIPPED:` and pass.

## Documentation

- [Architecture](docs/ARCHITECTURE.md): design, guarantees, filesystem contract and invariants
- [Testing](docs/TESTING.md): test strategy and the regression catalogue
- [Roadmap](docs/ROADMAP.md)
- [Example workspace](examples/calc/README.md)

## License

BuildLoom is released under the [MIT License](LICENSE). Each crate under
`vendor/` in a source archive keeps its own licence.
