# Roadmap

## Phases

| Phase | Scope | Status |
|---|---|---|
| 1. Foundations | Toolchain pin, `path`, `fsops`, `platform` probes, `statedir`, manifest loading and validation, action graph, `preflight` source checks, `graph`/`inspect` commands (definitions only) | Done |
| 2. Execution | `ProcessControl` and supervision, termination, log sink, scheduler without persistence (every selected action runs), tool resolution, effective environment, workspace lock, failure and cancellation policy, output clearing, verification and discard, `build` command | Done |
| 3. Incremental state | Action identity, fingerprints (including the best-effort tool fingerprint), SQLite state and commit protocol, decisions and up-to-date checks, recorded output hashes, mutation detection, `explain`, `--force`/`--force-all`, `-n` | Done |
| 4. Product surface | `clean`, progress reporting, example C/C++ workspace, end-to-end tests | Planned |
| 5. Verification | Differential test suite (incremental vs. clean, `-j1` vs. `-jN`), adversarial test cases, an outside-in test for every invariant | Planned |
| 6. Release | User documentation (manifest reference, guarantees), dependency vendoring check, packaging | Planned |

Each phase's exit criteria are the regression cases assigned to it in [TESTING.md](TESTING.md).

## Phase 4 notes

- **`clean` and `owned_outputs`.** Every output an invalidation commit claims is in `owned_outputs`, including outputs of targets later removed from the manifest; `clean` with no arguments uses it to find them (§14).
- **Progress reporting.** The coordinator already reports reasons and up-to-date notes through `Reporter`; the terminal format is the place to extend.

## Future work

These areas are out of scope for the current guarantees. Each depends on decisions already built into the design (see ARCHITECTURE.md §2.5):

1. **Dynamic dependency discovery.** Compiler depfiles, reconciling discovered dependencies with the graph, generated headers discovered after execution.
2. **Multi-configuration builds.** Debug, release and custom toolchains side by side, with shared generated artifacts and configuration-specific outputs.
3. **Content-addressed artifact cache.** Verified artifact storage, safe restoration, toolchain-aware action identities, reuse across workspaces where portability can be established.
4. **Transactional publication and crash recovery.** Staged multi-output publication, recovery from interrupted processes and corrupted artifacts, crashes between output creation and state publication.
5. **Concurrent builds and storage reclamation.** Independent invocations sharing an artifact store, reader/writer coordination, garbage collection.
6. **Incremental correctness verification at scale.** Randomized dependency mutation, deterministic failure injection, large-graph benchmarks.
