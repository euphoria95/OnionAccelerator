# Project structure

- `crates/`: the code, one crate per part; the table is in [Development](development.md).
- `data/templates/`: listing templates. Adding support for a target is a file there, not a
  change to the crawler: see its [README](../data/templates/README.md).
- `data/packs/`: the index's rule packs. `data/UserAgents.tsv`: the User-Agent strings.
- `tests/`: what the crates' own tests share: saved listing pages, the archive generator, a
  stand-in for `tor`.
- `parity/`: the comparison with the Python version.
- `vendor/`: two dependencies with small patches, each described in its `PATCHED.md`.
- `build-static.sh`: the released files. `Dockerfile`: the farm as a container.
- `contrib/streamhunt.py`: an example consumer of `--stream`: keyword hunting with reconnect and
  gap accounting, in standard-library Python. `--mode index live` is the same idea with a
  database behind it.

What a run reads and writes, in the current directory:

- `URLs.txt`: one URL per line. Optional: `--url` replaces it.
- `UserAgents.tsv`: optional, instead of the built-in list; the first column is the User-Agent.
- `logs/`: one log file per run.
- `downloads/<host>/`: `multi`, and `crawl --download`, which mirrors the remote directories.
- `partials/<host>/`: `partial`. Unfinished files sit here as `<name>.oa-part` beside
  `<name>.oa-state`.
- `crawls/<job_id>/`: a crawl's manifests (`listing.jsonl`, `dirs.jsonl`, `failed.jsonl`,
  `stats.json`, `tree.txt`, `urls.txt`).
