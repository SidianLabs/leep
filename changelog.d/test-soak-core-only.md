### The soak harness depends only on leep-core
- **Changed.** `leep-soak` no longer depends on `leep-derive`, `leep-meta`
  or `leep-store`, as the crate rules say (`docs/ARCHITECTURE.md`, section
  3). `leep-history-gen`, which writes straight to the stores, is now
  `cargo run --release -p leep-server --example history_gen`.
