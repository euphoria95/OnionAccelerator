# OnionAccelerator

Discover and download files through a pool of SOCKS5 proxies, normally Tor: a download engine
that resumes and proves what it wrote, an open-directory crawler, a lister for huge remote
archives that never downloads them, a persistent index of everything found, and a farm of Tor
instances to run it all on. One file, with nothing to install beside it.

Built for defensive work on services you are authorised to examine. Routing through Tor hides
where you are, not what you do, and does not make an action lawful.

> **Coming from the Python version?** It is now a Rust program with the same flags, modes and
> output. `python3 OnionAccelerator.py ...` and `onionaccelerator ...` become
> `onion-accelerator ...`. Unfinished downloads, crawls, indexes and farms carry over. The
> Python version stays on the branch
> [`python`](https://github.com/euphoria95/OnionAccelerator/tree/python).

## Install

Linux on x86_64 or ARM (aarch64), any distribution:

```bash
base=https://github.com/euphoria95/OnionAccelerator/releases/latest/download
curl -fLO "$base/onion-accelerator-linux-$(uname -m)" -fLO "$base/SHA256SUMS"
sha256sum -c --ignore-missing SHA256SUMS
sudo install -m 755 "onion-accelerator-linux-$(uname -m)" /usr/local/bin/onion-accelerator

onion-accelerator --full-help         # the whole reference, per mode
```

Or build it, with [Rust](https://rustup.rs) and a C compiler: `cargo build --release`, then
`target/release/onion-accelerator`.

You also need SOCKS5 proxies to send traffic through. The easiest is the built-in farm, which
needs no root and only a `tor` binary (`apt install tor`, `dnf install tor`, ...):

```bash
onion-accelerator --farm up --count 8         # eight client-only Tor instances on 127.0.0.1:5000-5007
onion-accelerator --farm status
```

## Five minutes

```bash
# Map an open directory, as it runs, into a searchable index:
onion-accelerator --mode crawl --url http://EXAMPLE.onion/dumps/ --stream &
onion-accelerator --mode index live --stream-url http://127.0.0.1:8787

# What is new since last time, and what touches us:
onion-accelerator --mode index diff --target EXAMPLE.onion
onion-accelerator --mode index hits --min-score 60 --explain

# Download one big file: resumable, verified, over every circuit. Kill it and run it again.
onion-accelerator --mode partial --url http://EXAMPLE.onion/backup.iso

# Read the file tree of a 100 GB archive for a few kilobytes:
onion-accelerator --mode tree --url http://EXAMPLE.onion/backup.7z
```

## Modes

| Mode | What it does | Page |
|---|---|---|
| `multi` | many files at once over shared lanes, in resumable pieces | [multi](docs/modes/multi.md) |
| `partial` | one file at a time, every lane on it | [partial](docs/modes/partial.md) |
| `tree` | list or extract members of a remote archive with HTTP Range requests | [tree](docs/modes/tree.md) |
| `crawl` | walk an open directory across many circuits, write a manifest | [crawl](docs/modes/crawl.md) |
| `index` | keep every listing: scored, searchable, diffable; fetch the hits | [index](docs/modes/index.md) |
| `speedtest` | grade every proxy and check the targets answer | [speedtest](docs/modes/speedtest.md) |
| `--farm` | run, grade and tear down a farm of Tor instances | [farm](docs/farm.md) |

Also: the [download engine](docs/download-engine.md) behind `multi`, `partial` and
`crawl --download`; the [live streaming API](docs/streaming.md) (`--stream`);
[`--external`](docs/external.md) proxies; [usage and examples](docs/usage.md).

## Requirements

- Linux. The released file is static: no Python, library or particular distribution.
- A `tor` binary for `--farm`, or proxies of your own (`--socks host:port,...`).
- Optional: `7z` or `unrar`, to extract compressed RAR members with `--mode tree`.

## Contributing

Pull requests and suggestions are welcome. Open an issue for problems or for questions about
advanced Tor configurations. [Development](docs/development.md) says how the code is laid out
and tested, `CHANGELOG.md` what changed, and [Releasing](docs/RELEASING.md) how a release is made.

## License

MIT. See `LICENSE`.
