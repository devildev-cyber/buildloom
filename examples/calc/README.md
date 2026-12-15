# calc: an example workspace

A small C project built with BuildLoom: an arithmetic-expression calculator
whose operator table is generated at build time.

```
schema/ops.def ──genops──► build/gen/ops.h, build/gen/ops_table.c
                    ▲
tools/genops/genops.c (compiled first, then run)

libutil/   static library   build/lib/libutil.a    number scanning and formatting
libcore/   shared library   build/lib/libcore.so   evaluator + generated table; bundles libutil.a
app/       executables      build/bin/calc, build/bin/opsinfo   (rpath $ORIGIN/../lib)
tests/     test programs    build/bin/test_util (static), build/bin/test_core (shared)
           test actions     check_util, check_core, check_calc  (stamped)
```

It needs a C compiler as `cc` and `ar` on `PATH` (GCC and binutils on
Linux).

## Building

From this directory, with `buildloom` on `PATH` (or `cargo run --` from the
repository root with `-C examples/calc`):

```console
$ buildloom build -j8              # libraries and programs (the `all` alias)
$ buildloom build check            # the tests
$ ./build/bin/calc '2 ^ 10' '(1 + 2) * 3'
1024
9
$ ./build/bin/opsinfo
```

Every later build runs only what a change affects:

```console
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
$ buildloom explain --last core_ops_table_o | tail -3
core_ops_table_o: up to date
  build/gen/ops_table.c regenerated identically by gen_ops; skipped
  build/gen/ops.h regenerated identically by gen_ops; skipped
```

`genops` writes nothing but the operator definitions into its outputs, so a
comment or layout change regenerates identical files and stops there.

Things to try:

| Change | What runs |
|---|---|
| A comment in `libcore/include/core.h` | Every file that includes it is recompiled; the objects are identical, so nothing is relinked |
| A code change in `app/opsinfo.c` | `opsinfo_o` and `opsinfo`; a comment alone stops at `opsinfo_o` |
| A code change in `libcore/src/eval.c` | `core_eval_o`, `libcore`, the programs linked against it, `check_core` and `check_calc` |
| A syntax error in any source | That action fails, its dependents are skipped (`-k` continues with the rest); the next build after the fix picks up where it stopped |
| `buildloom build --force gen_ops` | `gen_ops` only: its outputs come out identical |

## How the manifest is organised

- **Rules** (`cc`, `tool`, `archive`, `shared_lib`, `executable`) hold the
  command lines; each target names one and lists its files.
- **Header dependencies** are declared by hand as `implicit_inputs`.
  BuildLoom does not read compiler dependency files.
- **Generated files** are ordinary inputs of their consumers. The generator
  itself, `build/tools/genops`, is an input of `gen_ops`, so a change to
  `genops.c` reruns the generator only if the rebuilt binary differs.
- **Tests** have no outputs and `stamp = true`: a passing test is recorded
  and runs again only when one of its inputs changes. A program linked
  against `libcore.so` loads it at run time, and a library change can leave
  the relinked program byte-identical. That is why `check_core` and
  `check_calc` declare `build/lib/libcore.so` as an input: without it, a
  library change would not rerun them.
- **`PATH`** is passed through, and the effective environment is part of
  every action's definition. Running BuildLoom with a different `PATH`
  reruns everything. To pin it instead, remove `PATH` from `pass_env` and
  set it in `[env]`.

`buildloom clean` removes everything the build produced; `clean --state`
also removes `.buildloom/state.db` and the logs.
