# proc-macro-error2 2.0.1, patched

crates.io `proc-macro-error2` 2.0.1 with one change: `src/lib.rs` declares
`pub extern crate proc_macro;` instead of `extern crate proc_macro;`.

Its `__export` module re-exports `proc_macro`, and re-exporting a private
`extern crate` is a future-incompatibility (rust-lang/rust#127909): every build
since Rust 1.100 ends with "the following packages contain code that will be
rejected by a future version of Rust". It reaches this workspace through
teloxide → aquamarine → proc-macro-error2 (teloxide/teloxide#1475), and neither
aquamarine (archived as unmaintained) nor proc-macro-error2 (last release 2024)
is going to ship the fix.

The tests and dev-dependencies are left out; the rest is the published crate.
Delete this directory and its `[patch.crates-io]` line in the root `Cargo.toml`
once nothing in `Cargo.lock` depends on `proc-macro-error2` 2.0.1 any more.
