# ikernel host test fixes

From `runtime/ikernel`, run `cargo test`, `cargo fmt --all --check` and `cargo clippy`.

- The two Wi-Fi control fixtures serialize changes to the shared socket override, connection and cache. The
  socket-path test checks scratch path resolution without replacing the kernel's process-wide shared memory path.
  Both Wi-Fi tests passed in the parallel host suite.
