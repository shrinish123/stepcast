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
stepcast install
```

`stepcast install` registers the native host with each Chrome, Chromium, Edge
and Brave it finds (a browser counts once it has been opened at least once), and
prints the files it wrote: one per browser, which covers all of its profiles. It
knows Chrome (stable, Beta, Dev, Canary and Chrome for Testing), Chromium, Edge
(stable; on macOS also Beta, Dev and Canary) and Brave (stable, Beta and
Nightly). On Linux it looks in `$XDG_CONFIG_HOME` (default `~/.config`), as
Chrome does; Chromium installed as a snap or Flatpak is not supported, as its
sandbox keeps it from reading that folder. Run it again after moving the binary.
`stepcast uninstall` removes the registration and keeps your sessions.

Then load the extension: open `chrome://extensions`, turn on Developer mode,
click "Load unpacked" and choose the `extension/` folder. Do this in every
profile you want to record from. If the extension was loaded before you ran
`stepcast install`, reload it (the reload button on its card). The browser loads
an unpacked extension from that folder each time, so keep the checkout where it
is: if you move or delete it, load the extension again from its new place.

After `cargo install` replaces the binary, a host that is already running keeps
the old code until it is restarted: reload the extension, or restart the browser.

### Browsers started with `--user-data-dir`

A browser started with `--user-data-dir <DIR>` looks for native hosts in
`<DIR>/NativeMessagingHosts`, not in its usual folder, so `stepcast install`
alone does not reach it. This covers Playwright MCP's persistent profile
(`~/Library/Caches/ms-playwright-mcp/mcp-{channel}-{workspace-hash}` on macOS,
`~/.cache/ms-playwright-mcp/mcp-{channel}-{workspace-hash}` on Linux, or the
folder you give its `--user-data-dir`), Puppeteer's `userDataDir`, and any
custom profile. Register with that folder once it exists (start the browser
once), and load the extension in that browser too:

```sh
stepcast install --user-data-dir ~/Library/Caches/ms-playwright-mcp/mcp-chrome-1a2b3c
stepcast uninstall --user-data-dir ~/Library/Caches/ms-playwright-mcp/mcp-chrome-1a2b3c
```

A plain `stepcast uninstall` leaves these registrations alone.

## Use

From the extension: click the stepcast icon, then **Record this tab**, and
**Stop and build report** when you're done.

From a terminal or an AI agent, with the browser open:

```sh
stepcast start --match localhost:3000   # record the first tab whose URL contains this
stepcast mark "Submitted the signup form"
stepcast stop                           # prints the report path(s)
stepcast open                           # opens the latest report
stepcast open <session>                 # opens one session's report
stepcast list                           # all sessions, oldest first
stepcast list --json                    # the same, with each report's path
stepcast report <session>               # rebuilds a session's report
stepcast report --force <session>       # builds one for an interrupted session
```

`stepcast open` opens the report in your default app for `.html` files.

`stepcast start` without `--match` records the active tab. It returns once the
extension has started recording (or failed to, with the reason), within about
15 seconds. `stepcast stop` stops every tab being recorded and prints one report
path per line, one per tab, with the newest last. If a tab's recording was
saved but its report could not be built, the reason goes to stderr and the exit
status is 1 (rebuild it later with `stepcast report <session>`).

A session ends when it is stopped, and its report is built then. Until then
`stepcast list` shows it as `(recording or interrupted)`, `list --json` gives
`"complete": false`, and `stepcast report` refuses it: it may still be recording.
A session cut short (the browser quit mid-recording) stays that way; build a
report from what was saved with `stepcast report --force <session>`.

For scripts and agents: `start`, `mark`, `stop`, `open`, `list` and `report`
print only their results (report paths, session names) to stdout; messages and
errors go to stderr, and a failed command exits non-zero (1, or 2 for a
usage error).

Several profiles: each profile with the extension starts its own host, and the
terminal commands reach only one of them, the first to open (in any browser);
when it closes, the next one takes over. Record in the other profiles from their
popup, and stop those recordings there too.

Sessions are saved in `~/.stepcast/sessions/<id>/` (`report.html`,
`events.jsonl`, `shots/`), and the host logs to `~/.stepcast/host.log`.
`STEPCAST_HOME` moves this folder, but the host only sees it if the browser
itself was started with it set; otherwise the CLI and the host look in
different folders, and `stepcast start` says the host is not running. On macOS,
run `launchctl setenv STEPCAST_HOME /path/to/folder` and restart the browser so
apps started from the Dock or Finder get it too.

## Development

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## License

MIT
