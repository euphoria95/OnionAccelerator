# Vendored ureq 2.12.1 (patched)

Unmodified upstream ureq 2.12.1 from crates.io, plus these fixes:

- `src/pool.rs`, `src/stream.rs`: `PoolKey::from_parts` takes the agent's proxy, so a
  stream is returned to the pool under the same key `try_get_connection` looks it up by.
  Upstream returned every stream under `proxy: None`, so with a proxy configured no
  connection was ever reused. Regression test: `pool::tests::returned_key_matches_lookup_key_with_proxy`.

- `src/stream.rs`, `src/response.rs`, `src/rtls.rs`: every read waits for the request's
  deadline or the agent's `timeout_read`, whichever is shorter. Upstream ignores
  `timeout_read` once a request has a deadline; clears the socket's timeout when a
  connection goes back to the pool and sets it again only after the next response's head has
  arrived, so a server that falls silent on a reused connection holds the caller for ever;
  and sets it between the reads of a TLS stream only, so a trickled handshake or record
  outlasts any deadline. Connecting is bound by the request's deadline too. Tests:
  `crates/rvtree/tests/timeouts.rs`.
- `src/response.rs`: `Response::all_raw`, a header's values as the bytes sent. `all` leaves out
  a value that is not ASCII.
- `src/stream.rs`: `connect_socks` waits for its connecting thread on the channel the stream
  comes through. Upstream waits on a condition variable without looking first whether the thread
  is done, so a proxy that answered (or refused) before the wait began cost the whole connect
  timeout. Test: `crates/onion-accelerator/tests/socks_connect.rs`.

Wired in by `[patch.crates-io]` in the workspace `Cargo.toml`. Remove both when an
upstream 2.x release carries the fix.

`Cargo.toml` also allows two rustc lints (`unused_parens`, `mismatched_lifetime_syntaxes`)
that newer compilers raise on the unmodified upstream source. The registry's `.cargo-ok`,
`.cargo_vcs_info.json`, `.github/` and `Cargo.lock` were not copied.
