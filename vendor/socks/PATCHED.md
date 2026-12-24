# Vendored socks 0.3.4 (patched)

Unmodified upstream socks 0.3.4 from crates.io (ureq's SOCKS client), plus one change:

- `src/v5.rs`, `read_response`: a reply code outside RFC 1928's 1-8 is reported as
  `0xNN: Unknown error` instead of a bare `unknown error`, which is how PySocks words it.
  Tor's ExtendedErrors replies 0xF0-0xF7 say *why* an onion connection failed
  (descriptor gone, introduction failed, ...); without the code the download modes'
  `explain_error` cannot name them and every dead onion reads like a broken proxy.
  Regression test: `crates/onion-accelerator/tests/downloads.rs`,
  `a_tor_onion_refusal_is_named`.

Wired in by `[patch.crates-io]` in the workspace `Cargo.toml`. The registry's
`.cargo-ok`, `.cargo_vcs_info.json` and `Cargo.lock` were not copied.
