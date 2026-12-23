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

## Install (from source)

```sh
cargo install --path .
stepcast install          # registers the native host with Chrome, Edge, Brave, Chromium
```

Then load the extension: open `chrome://extensions`, turn on Developer mode,
click "Load unpacked" and choose the `extension/` folder. Do this in every
profile you want to record from.

## Use

From the extension: click the stepcast icon, then **Record this tab**, and
**Stop and build report** when you're done.

From a terminal or an AI agent:

```sh
stepcast start --match localhost:3000   # record the tab whose URL contains this
stepcast mark "Submitted the signup form"
stepcast stop                           # prints the report path
stepcast open                           # opens the latest report
stepcast list                           # all sessions
```

Sessions are saved in `~/.stepcast/sessions/<id>/` (`report.html`,
`events.jsonl`, `shots/`). Set `STEPCAST_HOME` to use another folder.

## Development

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## License

MIT
