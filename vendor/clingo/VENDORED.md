# clingo 0.8.0 (clingo-rs), patched

taskr's copy of [`clingo`](https://crates.io/crates/clingo) 0.8.0, taken unchanged from the
`theknarf-experiments/cricket` repository's `vendor/clingo` (which documents the patches below).
Used by `taskr-plan` (behind its `clingo` feature) through
`[patch.crates-io]` in the workspace `Cargo.toml`. It links the vendored `clingo-sys`
(`../clingo-sys`, bundling clingo 5.8.2).

## Changes (cricket's "as_raw patch")

- `GenericControl::as_raw()`: the raw `clingo_control_t*`, still owned by the control. C
  extensions such as clingo-lpx register on the raw control; upstream only offers
  `From<GenericControl> for NonNull`, which consumes (and on drop frees) the control.
- `SymbolicAtoms::lookup(symbol)`: wraps `clingo_symbolic_atoms_find`/`_is_valid`, returning
  `None` for an atom absent from the grounding. cricket uses it to drop unknown
  assumptions; taskr does not need either addition but keeps the copy identical to cricket's.
- Removed: the optional `derive` feature (`clingo-derive`), dev-dependencies, tests and
  examples. `Cargo.toml` sets `publish = false` and allows lints (upstream code).
