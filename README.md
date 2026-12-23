# stepcast

Record a browser session as a local, redacted, step-by-step report: the steps,
screenshots, network requests and console errors, in one HTML file you open with
a click. Nothing is uploaded.

It works the same whether a person is clicking or an AI agent is driving the
browser (Claude in Chrome, Playwright MCP, or any other tool): stepcast only
records, it never drives.

> Status: early development. Not ready for use yet.

## How it works

```
Chrome tab ──► stepcast extension ──native messaging──► stepcast binary ──► ~/.stepcast/sessions/<id>/
              (captures steps,                          (redacts secrets,      events.jsonl
               network, console,                         stores the session,   shots/*.jpg
               screenshots)                              builds the report)    report.html
                                         ▲
                     stepcast start / mark / stop (CLI or agent, over a local socket)
```

- **Extension** (`extension/`, JavaScript, Manifest V3): attaches to the tab you
  record and turns clicks and typing into steps.
- **Binary** (`src/`, Rust): the native messaging host. It redacts secrets
  (auth headers, cookies, password and token fields, tokens in URLs and console
  text) before anything is written to disk, then builds the report.

## Development

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## License

MIT
