# Releasing

A release is a tag. Pushing `vX.Y.Z` runs `.github/workflows/release.yml`: it checks that the
tag, `crates/onion-accelerator/Cargo.toml` and `CHANGELOG.md` agree, builds both static files,
runs each on its own processor, and leaves a **draft** release. Nothing is public until a person
publishes the draft.

## Before tagging

- [ ] CI is green on `main`.
- [ ] `parity/bare_machine.sh` passes, and a download over real Tor has been tried by hand: CI
      never connects to Tor.
- [ ] `version` in `crates/onion-accelerator/Cargo.toml` is `X.Y.Z`; run `cargo build` so that
      `Cargo.lock` follows.
- [ ] `CHANGELOG.md`: `## [Unreleased]` renamed to `## [X.Y.Z] - YYYY-MM-DD`, a fresh empty
      `## [Unreleased]` above it.
- [ ] Commit as `Release X.Y.Z`.

## Release

```bash
git tag -a vX.Y.Z -m "OnionAccelerator X.Y.Z"
git push origin vX.Y.Z
```

Then download the files from the draft, check `sha256sum -c SHA256SUMS`, run them on a clean
machine of each processor, and publish the draft.

A published file has been downloaded by somebody: fix a bad release with a new version, not by
replacing its files.
