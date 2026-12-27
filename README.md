# Extracted omp Rust crates

This workspace extracts five MIT-licensed Rust crates from
[oh-my-pi](https://github.com/can1357/oh-my-pi) at commit
`a5437f9f4403f4ea4347352bea1a2b22e7a82cd5`: `omp-ast`, `omp-diff`,
`omp-edit`, `omp-vfs`, and `omp-xfs`. They provide syntax-aware search,
diffing, editing, and virtual and search filesystem layers. Crate manifests
live under `crates/ast`, `crates/diff`, `crates/edit`, `crates/vfs`, and
`crates/xfs`; `crates/vendor/grep-searcher` and `crates/vendor/tree-sitter-go`
retain the upstream vendored patches as direct workspace path dependencies.

## Build

Rust 1.99 or newer stable is required (edition 2024, resolver 3). From the
workspace root, run `cargo build -p omp-edit`. A C compiler is required to
build native grammar code; enabling the optional `omp-ast` Wasm feature also
requires CMake.

## Stable substitutions

Upstream depends on the nightly-only `xutf` crate. This extraction replaces it
with stable standard-library operations plus `unicode-width`,
`unicode-normalization`, and `unicode-general-category`, preserving the
original behavior at the existing call sites.

## License

The upstream MIT license, including all copyright notices, is retained
verbatim in [`LICENSE`](LICENSE). The vendored `grep-searcher` and
`tree-sitter-go` copies keep their upstream license files.
