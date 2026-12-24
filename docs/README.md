# Documentation

The [project README](../README.md) is the short version. These pages are the rest.

## By mode

| Page | Covers |
|---|---|
| [multi](modes/multi.md), [partial](modes/partial.md) | the two download modes; the machinery is in [the download engine](download-engine.md) |
| [tree](modes/tree.md) | listing and extracting members of a remote archive without downloading it |
| [crawl](modes/crawl.md) | walking an open directory across many circuits; listing templates; the manifest |
| [index](modes/index.md) | the persistent index: schema, scoring, diff, selective fetch, export |
| [speedtest](modes/speedtest.md) | grading the proxies |

## By topic

| Page | Covers |
|---|---|
| [usage](usage.md) | flags common to every mode, and examples |
| [download-engine](download-engine.md) | pieces, the journal, resume, validators, slow lanes, the custody record |
| [streaming](streaming.md) | `--stream`: events as NDJSON over loopback; consumers |
| [farm](farm.md) | the Tor farm: the process and systemd backends, control-port health, tuning, the container |
| [external](external.md) | `--external` proxy lists and what they cost you |
| [project-structure](project-structure.md) | where the code is |

## For maintainers

| Page | Covers |
|---|---|
| [RELEASING](RELEASING.md) | cutting a release: the checklist, and what the workflow does |
| [development](development.md) | the crates, the tests, the comparison with the Python version, what was measured |

The same reference is built into the program: `onion-accelerator --full-help [MODE]`.
