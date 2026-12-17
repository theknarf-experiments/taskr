# clingo-sys 0.7.2, rebuilt to bundle clingo 5.8.2

taskr's copy of [`clingo-sys`](https://crates.io/crates/clingo-sys) 0.7.2 (which bundles clingo
5.6.2), used through `[patch.crates-io]` in the workspace `Cargo.toml` so that `clingo` 0.8.0
links clingo **5.8.2**. Taken unchanged from the `theknarf-experiments/cricket` repository's
`vendor/clingo-sys` (where 5.8.2 matches cricket's clingo-wasm build), so both projects build the
same solver. The
package version stays `0.7.2` because `clingo` 0.8.0 pins `clingo-sys = "=0.7.2"`.

## Sources

- `clingo/`: clingo tag `v5.8.2`, commit `a99ffb2a58293c68b28fcc283a1d1c9ccad900fe`
  (clasp and libpotassco are in-tree in 5.8.2, no submodules). Produced by `./update-clingo.sh`,
  which prunes what the build never configures: apps, tests, examples, docs, Python/Lua, the
  catch2 test framework and third-party test/doc trees.
- `lib.rs`, `README.md`, `LICENSE.md`: unchanged from the crate.

## Changes

- `build.rs` (rewritten): uses Xcode's `clang`/`clang++` (`xcrun --find`) for Apple targets unless `CC`/`CXX` say otherwise (mise's emsdk puts a target-less `clang` on `PATH`); always a static Release build of `clingo/` with
  `CMAKE_DISABLE_FIND_PACKAGE_BISON=ON` and `CMAKE_DISABLE_FIND_PACKAGE_RE2C=ON` (use the
  checked-in parsers), `CMAKE_POLICY_VERSION_MINIMUM=3.5`, apps/tests/examples off; links `c++` on
  every Apple target (macOS, iOS, tvOS, visionOS) and `stdc++` elsewhere. It hashes the source tree,
  the CMake definitions, the compilers, the `cmake` binary and `CMAKE_GENERATOR`, and wipes
  CMake's cache and install tree in `OUT_DIR` when the hash changes. CMake comes from the mise pin
  (`cmake = "3.31.7"` in taskr's `mise.toml`), and mise's `CMAKE_GENERATOR=Ninja` makes it build with the pinned `ninja`.
- `bindings.rs`: patched by hand from the 0.7.2 bindgen output against a preprocessed diff of
  `clingo.h` 5.6.2 → 5.8.2 (no bindgen/libclang needed):
  - version constants 5.8.2;
  - theory sequence types renumbered (`set = 1`, `list = 2`), both the plain and the `ast_` enum;
  - `clingo_backend_theory_atom{,_with_guard}` take the new trailing `atom_id` out-parameter;
  - `clingo_ast_type_comment = 45`, `clingo_ast_attribute_comment_type = 44`;
  - appended: undo mode, comment type, consequence and backend-type enums;
    `clingo_propagate_init_{set,get}_undo_mode`, `clingo_model_is_consequence`,
    `clingo_model_priority`, `clingo_solve_handle_last`, `clingo_control_load_aspif`,
    `clingo_control_remove_minimize`, `clingo_control_update_project`,
    `clingo_control_register_backend`.
- `Cargo.toml`: `publish = false`, lints allowed (upstream code), `static-linking` kept as a no-op.
