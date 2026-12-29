# stepcast

Record a browser session as a local, redacted, step-by-step report: the steps,
screenshots, a replay of the page, network requests and console errors, and a
video of the tab synced with the steps, in one HTML file you open with a click.
Nothing is uploaded.

It works the same whether a person is clicking or an AI agent is driving the
browser (Claude in Chrome, Playwright MCP, or any other tool): stepcast only
records, it never drives.

> Status: early development. Not ready for use yet.

## How it works

```
Chrome tab ──► stepcast extension ──native messaging──► stepcast binary ──► ~/.stepcast/sessions/<id>/
              (captures steps,                          (redacts secrets,      events.jsonl
               network, console,                         stores the session,   replay.jsonl
               screenshots, page                         builds the report)    shots/*.webp
               replay, video)                                                  video.webm
                                                                               report.html
                                         ▲
                     stepcast start / mark / stop (CLI or agent, over a local socket)
```

- **Extension** (`extension/`, JavaScript, Manifest V3): attaches to the tab you
  record, turns clicks and typing into steps, and records the page with
  [rrweb](https://github.com/rrweb-io/rrweb) for the replay.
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
Nightly; on Linux also Dev). On Linux it looks in `$XDG_CONFIG_HOME` (default
`~/.config`), as Chrome does. It does not follow `$CHROME_CONFIG_HOME`, which
Chrome and Chromium read before `$XDG_CONFIG_HOME`: if you set it, register
with `stepcast install --user-data-dir "$CHROME_CONFIG_HOME/google-chrome"` (or
`chromium`, and so on; see below). Chromium installed as a snap or Flatpak is
not supported, as its sandbox keeps it from reading that folder. Run it again
after moving the binary. `stepcast uninstall` removes the registration and keeps
your sessions.

Then load the extension: open `chrome://extensions`, turn on Developer mode,
click "Load unpacked" and choose the `extension/` folder. Do this in every
profile you want to record from. If the extension was loaded before you ran
`stepcast install`, reload it (the reload button on its card). The browser loads
an unpacked extension from that folder each time, so keep the checkout where it
is: if you move or delete it, load the extension again from its new place.

After `cargo install` replaces the binary, a host that is already running keeps
the old code until it is restarted: reload the extension, or restart the browser.

Update the binary and the extension together, from the same checkout. They say
their protocol to each other when they connect, and with a pair that does not
match, `stepcast start`, the MCP `start_recording` and the popup refuse to
record and say which one to update: a mismatched pair would lose most of a
session without a word. A session the popup records with an extension that is
out of date anyway starts with a note that says so, and the host log
(`host.log` in the data folder) has a line for it too.

### Browsers started with `--user-data-dir`

A browser started with `--user-data-dir <DIR>` looks for native hosts in
`<DIR>/NativeMessagingHosts`, not in its usual folder, so `stepcast install`
alone does not reach it. This covers Playwright MCP's persistent profile
(`~/Library/Caches/ms-playwright-mcp/mcp-{channel}-{workspace-hash}` on macOS;
on Linux `$XDG_CACHE_HOME/ms-playwright-mcp/...`, by default `~/.cache/...`; or
the folder you give its `--user-data-dir`), Puppeteer's `userDataDir`, and any
custom profile. DIR is the user data folder itself, which holds a `Local State`
file, not a profile folder inside it such as `DIR/Default`. Register with that
folder once it exists (start the browser once), and load the extension in that
browser too:

```sh
stepcast install --user-data-dir ~/Library/Caches/ms-playwright-mcp/mcp-chrome-1a2b3c
stepcast uninstall --user-data-dir ~/Library/Caches/ms-playwright-mcp/mcp-chrome-1a2b3c
```

A plain `stepcast uninstall` leaves these registrations alone.

Playwright and Puppeteer start Chromium with `--disable-extensions`, which
turns off every extension, stepcast included. Have them leave that flag out.
In Playwright MCP, put this in a config file and start the server with
`--config <file>`:

```json
{
  "browser": {
    "userDataDir": "/path/to/profile",
    "launchOptions": { "ignoreDefaultArgs": ["--disable-extensions"] }
  }
}
```

`launchOptions` is passed to Playwright's launch call, whose `ignoreDefaultArgs`
drops the default flags you list. In Puppeteer, pass `enableExtensions: true`
to `launch` (in older versions, `ignoreDefaultArgs: ["--disable-extensions"]`).

Only one host answers `stepcast start`: the first browser to start one owns
the socket in `~/.stepcast`. If your everyday Chrome also has the extension and
is open, `stepcast start` reaches that browser, not the one the agent drives.
Give the agent's browser its own stepcast folder: set `STEPCAST_HOME` in the
`env` of the Playwright MCP server in your MCP client's config (the browser it
starts, and so the host, inherit it), and run the agent's `stepcast` commands
with the same `STEPCAST_HOME`, for example `STEPCAST_HOME=~/.stepcast-agent
stepcast start`.

## Use

From the extension: click the stepcast icon, then **Record this tab**, and
**Stop and build report** when you're done. **Record a video of the tab** is on
by default there and remembered; see [Video](#video).

From a terminal or an AI agent, with the browser open:

```sh
stepcast start --match localhost:3000   # record the first tab whose URL contains this
stepcast start --video                  # the active tab, with a video of it
stepcast start --no-redact              # redaction off: every value as the page had it
stepcast mark "Submitted the signup form"
stepcast stop                           # prints the report path(s)
stepcast stop --title "Checkout fails" --description "Pay does nothing"   # heads the report
stepcast open                           # opens the latest report
stepcast open <session>                 # opens one session's report
stepcast open --print                   # prints the latest report's path, opens nothing
stepcast list                           # all sessions, oldest first
stepcast list --json                    # the same, with each report's path
stepcast report <session>               # builds or rebuilds a session's report
stepcast report --force <session>       # builds one for a session that never ended
stepcast report --no-video <session>    # writes report-no-video.html, a copy without the video
stepcast report --embed-video <session> # rebuilds it as one file, video inside, whatever its size
```

`stepcast open` opens the report in your default app for `.html` files, and
prints its path.

Each `stepcast start` records one more tab. The popup does not: its Start
button stays off while any tab is being recorded.

The popup's Stop has an optional title and description beside it, and
`stepcast stop` takes them as `--title` and `--description` (the MCP tool as
`title` and `description`). The report shows the title as its heading, in
place of the page's, and the description under it as plain text; both are
redacted as the recording is, then cut to 200 and 4,000 characters. A
`stepcast stop` newer than the running host (Chrome not restarted since an
update) warns that the host did not save them.

`stepcast start` without `--match` records the active tab. It returns once the
extension has started recording (or failed to, with the reason), within about
15 seconds. `stepcast stop` stops every tab being recorded and prints one report
path per line, one per tab, with the newest last. It waits for the reports to
be built, which for a long recording can take up to about 150 seconds (it gives
up after 165), so give it a long enough timeout when an agent runs it (an
agent's shell command often times out after two minutes). If it timed out,
`stepcast list --json` shows afterwards which reports were built. If a tab's
recording has no report (the report could not be built, the browser closed
before it was, or the session could not be saved), one line per session goes
to stderr, naming the session, its folder and the reason, and the exit status
is 1; build the report later with `stepcast report <session>`. The other
tabs' report paths are still printed on stdout. So is a tab that did not stop
in time when another did: its line says it is still recording. With nothing
recorded, `stepcast stop` takes 3 seconds to say so, in case the extension is
just starting a tab.

A session ends when it is stopped, and its report is built then. It also ends
when the browser closes or the extension is reloaded mid-recording: the host
saves it, but has no time to build the report, so `stepcast list` shows it as
`(no report: ...)` and `list --json` gives `"complete": true, "report": null`;
build the report with `stepcast report <session>`.

While a session is being recorded, `stepcast list` shows it as
`(recording or interrupted)`, `list --json` gives `"complete": false`, and
`stepcast report` refuses it. A session stays that way only if its host was
killed or crashed before it could save it; build a report from what was saved
with `stepcast report --force <session>`.

For scripts and agents: `start`, `mark`, `stop`, `open`, `list` and `report`
print only their results (report paths, session names) to stdout; messages and
errors go to stderr, and a failed command exits non-zero (1, or 2 for a
usage error).

Several profiles: each profile with the extension starts its own host, and the
terminal commands reach only one of them, the first to open (in any browser);
when it closes, the next one takes over. Record in the other profiles from their
popup, and stop those recordings there too.

Sessions are saved in `~/.stepcast/sessions/<id>/` (`report.html`,
`events.jsonl`, `replay.jsonl`, `shots/`, and `video.webm` when a video was
recorded), and the host logs to `~/.stepcast/host.log`.
The report is created readable by you alone (mode 0600): to serve it, or to
let another account on the machine read it, copy it or `chmod` it.
`STEPCAST_HOME` moves this folder, but the host only sees it if the browser
itself was started with it set; otherwise the CLI and the host look in
different folders, and `stepcast start` says the host is not running. On macOS,
run `launchctl setenv STEPCAST_HOME /path/to/folder` and restart the browser so
apps started from the Dock or Finder get it too.

A change of the tab's page that no click, input or submit caused is a step of
its own, titled by what it did: "Opened /projects/123" (an address typed, or a
page the app moved to by itself, with `history.pushState` or a new `#hash`),
"Went back to /projects", "Went forward to /projects/123", "Reloaded
/projects". The step listener in the page reports each change through the
Navigation API, so this works with Chrome's debugger and without it. A change
within 3 seconds of a click, input or submit whose screenshot is still waiting
(or within a second of one, whatever its screenshot does) is that step's
result, and not a second step; so is a change the page makes while typing is
not reported yet (search as you type that keeps the query in the address). A
redirect while a page-change step waits for its screenshot (a page put in
place of it, or one opened within a second of it) is folded into it, which
then names where it ended up and lists the addresses it passed ("via
/callback"); a page opened later is a step of its own, even while the one
before still waits. An address only replaced (`history.replaceState`, an app
keeping its filters in the address) is no step, and neither is a `#hash` that
changes again within 2 seconds of the last change (a page keeping its scroll
position in the address), unless it names a route of a hash router (`#/…`). Only the browser's own events count: a page script
cannot make up a page change. Its address goes through the same redaction as
any other. Page changes that are no step still show in the report as "Opened
page" rows.

After each step, stepcast waits for the page to settle before it takes the
step's screenshot: no request in flight for half a second (connections that
stay open, such as WebSockets, server-sent events, media streams and beacons,
are not waited for, nor are requests of frames from another origin, such as
ads, or requests other than a new page on its way that started more than a
second before the step), no change in view for 300 ms, finite animations
finished, and a frame painted. A page still busy after 3 seconds is taken
anyway; a click that opens a new page waits for that page rather than show the
old one, and gives it 3 seconds of its own, within 10 seconds of the click. A
new page that has been on its way for 10 seconds stops counting, so a server
that never answers does not hold up later steps. A step that comes before the
last one's page settled takes that screenshot at once, so every step has its
own (a click and the submit it causes share one). The report says how long each
screenshot waited ("settled after 1.2s", or "page still busy after 3.0s
(network)"), and so do `get_screenshot` and `get_steps`.

Screenshots are WebP (JPEG where the browser cannot encode WebP; sessions
recorded by an older stepcast have JPEGs). A screenshot taken after a step
that looks exactly like the one before it, such as after a click that changed
nothing on the page, is not saved again: the report says "Screenshot
unchanged" and links to the earlier one. The first and last screenshots and
those taken for a note are always saved. A report holds 12 MiB of
screenshots: a longer session's report shows the first, the last and the notes'
ones before the others, which are spread evenly over the session, and says how
many it left out. All of them stay in `shots/`.

The report's **Network** and **Console** panes beside the player work like
the browser's devtools: requests with their headers, payload, response body
(with the debugger: documents, fetch and XHR calls, small images and every
failed request, up to 256 KiB each), timing, Copy as cURL and a HAR download;
console messages with their source, stack and the objects they logged. Only
the rows in sight are in the page, so a session of thousands of requests opens
as fast as a short one; the browser's own find in page therefore does not see
the rest. Use the pane's search box instead: it covers every request's URL,
headers and bodies, and every console message.

Redaction is best-effort. It catches common secrets (passwords, PINs and
one-time codes, auth headers and cookies, API keys and tokens, card numbers)
and Indian identifiers (Aadhaar, PAN, UPI PINs, bank account numbers), but it
works by names and patterns and cannot know every format. Review a report
before you share it. Screenshots and the video are pictures of the page and are
not redacted. In screenshots a form field shows its text only when its
step would show it: a secret field (a password, a card number, a one-time
code: the fields whose steps say `[redacted]`) never does, and for the others
the extension asks the stepcast app, just before each capture, which of their
values it would mask in a step, through the same redaction. Just for the
moment of each capture, a stylesheet that only the extension can add (not
part of the page, and gone right after) draws the text of those fields
transparent, selected text included, and hides the value of such selects. So
a search box with "blue mug" shows what was searched, and a date picker its
date, while a field holding what a step would print as `[redacted]` stays
covered. A field the app did not answer about in time, one with a very long
value, and a read-only field (a clock, a live total) stay covered too. A
screenshot under which a field changed or a frame loaded a new page is taken
once more, with that field covered; if it happens again, the screenshot is
skipped, and so is one where the page copied the covering's mark onto a field
of its own. A screenshot is skipped
(the report says so) when the page does not take that stylesheet in time, and
without the debugger also when the tab does not paint with it (a hidden
window). It cannot reach fields inside web components (shadow roots) or rich
editors, and the video is not covered (its frames from the moment of a
screenshot show the secret fields blank).

In a GraphQL request, a variable passed to an argument with a secret's name
(`login(password: $p)`) is masked in `variables`, and so is its default in the
query. Under an argument named for signing in (`auth`, `credentials`) every
variable is masked, harmless ones too: `signIn(auth: {provider: $p,
redirectTo: $r})` hides both values.

### Custom logs

A page can add its own lines to a recording, with no library to load. It posts
a message to its own window:

```js
// A line in the Console pane, tagged "Custom".
window.postMessage({ stepcast: 'log', message: 'Cart loaded', data: { items: 3 } }, '*');

// A named event: in the Console pane, and among the steps, tagged "Page event".
window.postMessage({ stepcast: 'event', name: 'checkout started', data: { plan: 'pro' } }, '*');
```

Nothing is sent anywhere unless the tab is being recorded. `postMessage` copies
what is posted at once, whether or not anything listens, and stepcast reads that
copy later, so posting runs none of the page's code differently and the
`postMessage` call takes no longer while recording. The page's own `message`
listeners receive these too.

**A page can still notice it is being recorded by timing.** While recording,
every posted message is read on the page's own thread to see whether it is for
stepcast, so after posting a very large one (megabytes) the page's later work
is delayed by the time that takes.

- What a page posts while it loads, after a navigation or a reload during the
  recording, is heard. A tab that was already open when its recording started
  is heard from then on, and there a `message` listener of the page's that
  calls `stopImmediatePropagation()` keeps messages from stepcast: reload the
  page once to get ahead of it.
- While any tab is recorded, stepcast's listener is in the new documents of
  other tabs too; it reads nothing there and lets go of what it heard at once.
- A message posted just as the page is left may be lost.
- Posted messages are read about a second later. A `ReadableStream` or
  `TransformStream` transferred to the page's own window can be received only
  once: **a listener of the page's that reads such a message more than a second
  after it arrives gets `null` while the tab is recorded**, which also tells it
  that it is.
- They are redacted as console messages are, before anything is cut.
- A string `data` is taken as it is, anything else as JSON. A message or name
  that is not a string shows as `[message is not a string]`.
- `data` other than a string must be what `JSON.stringify` can write. `postMessage` itself throws
  for what cannot be copied, such as a function.
- The report shows 500 characters of a message or name. One over 16,000, or
  `data` over 3,000 characters, is left out whole.
- A frame inside the page can post to its own window; its entries say which
  origin they came from.
- A recording keeps 1,000 entries, of which frames inside the page get 100
  each and 300 in all, and warns in the console past that.
- Messages posted before the recording started are not kept, and web workers
  cannot send them.

Identical steps in a row, such as the same button clicked five times, show as
one step with "+4 more (steps 2–5)", which opens them. Steps are identical
when they did the same to the same element on the same page address, no more
than 10 seconds apart, so a step that changed the address (the next page of a
list, with `pushState` or a full load) is not folded;
tick boxes, radio buttons, and typed values that were hidden or cut are never
folded. The "Copy for agent" brief says "1–5. … (5 times)".

### Redaction off

For a test account, when whoever reads the report may see everything, a
recording can be made with redaction off: turn off "Hide secrets" in the
popup (for that recording only: the popup never stores it, so it is on again
for the next one), run `stepcast start
--no-redact`, or pass `redact: false` to the MCP `start_recording` tool.
Nothing is masked then: steps, the replay, screenshots, requests (headers,
cookies, bodies), URLs and titles are saved as the page had them, without any
redaction work. The report says "Secrets are not hidden in this report", the
session's `meta.json` has `"redacted": false`, and the MCP `get_summary` says
so too. The replay is still rebuilt from the parts it knows, which keeps the
page's scripts and event handlers out of the report.

Requests for `data:` and `blob:` URLs, whose address is the content itself, and
requests to or from other extensions' pages are not recorded.

### Pages where Chrome refuses the debugger

stepcast records through Chrome's debugger. Chrome refuses it on a page that
holds a frame of another extension, and cuts it off the moment such a frame
appears: password managers (1Password, LastPass, Bitwarden) put one into pages
with a password field, and Grammarly, Loom and others do the same. stepcast
then keeps recording without the debugger rather than failing or stopping, and
tries to attach it again: a second after it was cut off, after each new page
loads, and, for a tab that is not the one showing in its window, before each
screenshot (a password manager's menu may have closed meanwhile). Attempts
Chrome refuses show nothing and are not counted; once Chrome has let the
debugger in three times and cut it off again, stepcast stops asking, as each
time shows and hides Chrome's debugging banner, which resizes the page. Any
other refusal on a page that can be scripted (another debugger already
attached, say) is handled the same way; a page that cannot be scripted at all,
such as `chrome://` pages, still cannot be recorded. The recording only ends
when you stop it, close the tab, or cancel Chrome's debugging banner.

Without the debugger:

- **Network:** from `chrome.webRequest`: URL, method, status, request and
  response headers, request bodies up to 64 KiB, the server's address, timing,
  redirects and why a request failed, but **no response bodies**, and Chrome
  leaves out the Cookie, Referer,
  Origin, Accept-Language and Accept-Encoding request headers and the
  Set-Cookie response header. `fetch` and `XMLHttpRequest` both show as XHR.
  Requests a service worker makes are not seen; the tab's icon request is.
- **Console:** console calls and uncaught errors come from a small script in
  the page, which wraps the console methods. It misses calls made before it is
  injected (once the page has loaded) and through console methods the page
  replaces later, the browser's own messages (blocked requests, security
  warnings), the stacks of `console.log` calls (errors, warnings and traces
  have theirs), and what objects inside a logged one hold; DevTools shows the script as
  the caller meanwhile. It is removed when the recording ends or the debugger
  is back.
- **Screenshots:** from `chrome.tabs.captureVisibleTab`, which captures only
  the tab its window is showing, at most twice a second: a screenshot of a tab
  in the background is skipped (unless Chrome lets the debugger in again for
  it), and the report says how many were skipped and why. **An agent's tab is
  usually in the background** (Claude in Chrome, for one, works in a tab of its
  own group while you look at another), so a recording an agent starts on such
  a page may have no screenshots at all; the steps, network, console and the
  page replay are still recorded, and a click on a step in the report plays the
  replay from that moment. `stepcast start` prints this as a `Limited:` line,
  and the MCP `start_recording` tool returns it in `limits`, before the work
  begins.
- **Steps, page changes and the replay:** recorded as usual (page changes
  from `chrome.tabs.onUpdated`; a page a service worker serves shows as a
  change within the page; page-change steps come from the page itself, as
  with the debugger). Step screenshots still wait for the page to
  settle, on the requests `chrome.webRequest` sees.
- **Video:** tab capture (recordings started from the popup) goes on. The
  screencast (recordings an agent starts) needs the debugger: when the
  debugger is cut off the video holds its last picture, and goes on once
  stepcast gets the debugger back; if it is not back within a minute the
  video stops there, and the report says why. A screencast does not start
  without the debugger (`stepcast start` says so).

The report says which stretch was recorded without the debugger and why, and
the MCP `get_summary` tool lists those stretches as `debugger_free`.

Two things to know about this mode. Chrome's debugging banner is not shown
while the debugger is away, so the popup is the only sign that the tab is
still recorded (and cancelling the banner, which ends a recording, is not
possible then: stop it from the popup or with `stepcast stop`). And
screenshots now show what other extensions draw in the page, such as a
password manager's inline menu with saved logins, which the field covering
cannot reach.

Other tools' overlays are in screenshots in any mode: they are part of the tab
Chrome captures. Claude in Chrome's "Claude is working" badge, for one, shows in
the screenshots of a tab it drives, and a password manager's inline button or
menu in a field shows too.

For agents that drive the browser through the debugger themselves, such as
Claude in Chrome: Chrome applies the same rule to them. While a password
manager's inline menu is open on a field (its frame is in the page), Chrome
refuses them the debugger ("Cannot access a chrome-extension:// URL of
different extension"), so they cannot click, type, take screenshots or run
scripts in that tab until the menu closes or the tab goes to another page.
Navigating the tab needs no debugger, so it is the way out; stepcast keeps
recording meanwhile. To avoid it, use a browser profile without a password
manager for agent work, or turn off its inline menu on the site being tested.

### Extension permissions

`debugger` (record the tab), `nativeMessaging` (talk to the stepcast app),
`scripting` (the step listener, the console script without the debugger, and
the field covering for screenshots), `offscreen` and `tabCapture` (video),
`storage`, `webNavigation` (how the recorded tab reached each page: typed in
the address bar, a link, a form, a bookmark, a redirect, a reload, back or
forward), `webRequest` (network requests without the debugger; only observed,
never blocked or changed, and only for a tab being recorded without it), and
access to all sites (`<all_urls>`: record any tab, and capture it without the
debugger).

## Video

A recording can include a video of the tab, which the report plays beside the
steps: click a step (or its time) to see that moment, and the step on screen is
marked while the video plays.

**The video is not redacted.** It shows everything that was on screen, including
anything the page itself displays (a password field shows dots, but a token
printed on the page is in the video). So:

- From the popup, video is on by default, with a toggle and that note under it;
  the toggle is remembered.
- From the CLI or an agent, video is off unless asked for: `stepcast start
  --video`, or `video: true` on the MCP `start_recording` tool.
- `stepcast report --no-video <session>` writes `report-no-video.html`, a copy
  of the report without the video, for sharing; it keeps the page replay, which
  shows the page's text (see [Replay](#replay)). `report.html` keeps its video,
  and `video.webm` stays in the session folder. A session with no
  `report.html` yet gets that too. (Before this, `--no-video`
  rebuilt `report.html` itself; `stepcast report <session>` puts the video
  back.)

How the tab is filmed:

- **Tab capture** (`chrome.tabCapture`) when the recording was started from the
  popup: the tab as Chrome renders it, up to 15 frames a second. Chrome allows it
  only on a tab where you invoked the extension, which opening the popup does.
  It goes on across navigations, and Chrome shows its usual "this tab is being
  shared" indicator while it runs. No sound is recorded.
- **Screencast** frames (the DevTools Protocol's `Page.startScreencast`) when an
  agent started the recording through the CLI or MCP, as tab capture refuses a
  tab nobody invoked the extension on: a frame each time the page changes, at
  most 5 a second. Chrome sends no screencast frames for a tab that is not the
  one showing in its window (or whose window is minimised), which is where an
  agent's tab usually is, so for such a tab the extension asks for frames
  itself through the debugger: 2 a second while the picture changes and for 3
  seconds after each step or new page, and less often, down to one every 2
  seconds, while it stays the same. (A video that still gets no first frame
  within 5 seconds does not start; the report says why.) The screencast
  and those frames come through the debugger, so the video stops on [pages
  where Chrome refuses it](#pages-where-chrome-refuses-the-debugger), and does
  not come back with the debugger.

Either way the extension encodes WebM (VP8, or VP9 where Chrome has no VP8
encoder) at most 1,280 × 800 pixels and 1 Mbit/s, in an offscreen document, and
streams it to the host a second at a time; the host appends it to `video.webm`
as it comes, so a recording cut short keeps the video up to its last second.
A video has its own size limit of 256 MiB (at least half an hour even at the
1 Mbit/s cap, usually far more): past it the video stops, the rest of the
session is still recorded, and the report says where the video stops.

Measured with headless Chrome for Testing recording an article page (1,440 ×
753 pixels at a device scale of 2) with one click, typing or scroll a second, so
a step and its screenshot every few seconds. These figures were measured with
VP9; the VP8 video now used comes out about a fifth to a third larger. A video
took about 1.3 to 2.2 MB a minute:

| Session | `video.webm` | Screenshots (WebP) | `report.html` |
|---|---|---|---|
| 1 min 45 s | 2.2 MB | 32, 1.9 MB | 6.2 MB, video inside |
| 5 min 20 s | 10.4 MB | 146, 8.8 MB | 26.4 MB, video inside |
| 15 min 20 s | 34.2 MB | 425, 25.9 MB | 17.7 MB, video beside it, 207 screenshots shown; 63.4 MB with `--embed-video` |

A quieter page takes less, as only what changes on screen costs bytes. A report
that its embedded video takes past 25 MB, the attachment limit of email and
GitHub, says so: share a copy made with `--no-video` (12.5 MB for the 5-minute
session above).

The report plays a video of up to 32 MiB from inside itself, so it stays one
file. A larger video plays from `video.webm` beside `report.html`: keep the two
together (the report says so if the video is missing), or build one file with
`stepcast report --embed-video <session>`.

## Replay

The report plays back what the page did between screenshots: a replay of the
page recorded with rrweb, which writes down the page's DOM and its changes, not
pixels. Press Play or drag the position bar; click a step (or its time) to play
from just before it. The step the replay is at is marked as it plays. The
replay and the video open at the first meaningful moment rather than at 0,
which often shows a page still loading: once the page first came in and
rested (the first burst of elements added or removed, such as a spinner
turning into the app, within the first 10 seconds, that the page then left
alone for 1.5 seconds, or by the 10 seconds when it never rests), and never
after the first step. A page
that keeps changing, such as a carousel, opens after its first change that
rested. Without a replay, the network decides: once the requests in
flight at the start were quiet for half a second. A page that showed nothing
new opens at 0. Dragging the position bar back still reaches 0. A
recording always has a replay, with or without a video, except of pages Chrome
does not let extensions script (`chrome://` pages, the Web Store).

With both, the report shows one at a time beside the steps, the video first,
with a switch above them: the video shows the tab as it was on screen, and the
replay is one click away (its tab, or `?media=replay` in the address). A step
shows its moment in both, and switching shows the other at the moment the
first was at. Without a video the replay opens first. The replay is redacted
(below); the video is not. `report-no-video.html` keeps the replay.

### Inspect elements

The replay is the page's DOM, so its elements can be inspected. Press Inspect
under the replay, or I: the element under the pointer is outlined with its box
model (content, padding, border and margin) and labelled with its tag, id,
classes and size. Click to pin it: the replay pauses and the Inspect pane
opens beside it, with:

- where the element is: its ancestors, and a tree around it (its parent, its
  siblings and its children, opened as you go); click a node to inspect it;
- its tag and every attribute, and its text;
- its computed styles, the main ones first (display, position, size, margin,
  padding, font, color, background, z-index, visibility, opacity, overflow),
  then all of them with a filter;
- the CSS rules that match it, with the stylesheet each came from;
- its box model, in the page's CSS pixels;
- what assistive technology reads: role, accessible name, whether it can
  take the focus or is disabled, and its `aria-*` attributes;
- buttons to copy a CSS selector (short and unique on the page), an XPath, a
  Playwright locator (`getByTestId`, `getByRole` or `getByText` when that
  finds it alone, else the CSS selector) and its HTML.

Selecting a node in the tree outlines it in the replay; Esc unpins it, and Esc
again turns Inspect off. The pinned element follows the replay: seek, and it
is found again at the new moment, or the pane says it is not on the page then.
Turned off, the inspector does nothing at all, so playback costs the same.

The replay lays the page out at the size it was recorded at and only scales it
down to fit, so media queries, `vw` and percentages resolve as they did. Its
styles come from the stylesheets recorded with it. When one did not come (see
Limits below), the pane says which, on the elements it could have styled, and
names a web font that did not come, with the font the text falls back to. For
the element a step acted on, the page's own computed style and box were
recorded with the step: at that step the pane shows them and marks any value
where the replay differs.

What was masked stays masked: attributes, text and HTML show the masked
values as recorded, and a selector or locator is never built from a masked
value or from inside an element marked `data-stepcast-mask` (it falls back to
the element's tag and place).

What it keeps out:

- Secret fields are masked; other typed values appear as in the step list.
  What is typed into a field that looks secret is masked in the page, before
  it leaves it, and masked again by the host: password fields (also once one
  is shown as text), card fields, one-time codes (one box per digit, or a
  short numeric "code"), fields whose name, id, placeholder, label or
  `autocomplete` say password, token, secret, key, PIN, CVV, seed, wallet,
  recovery phrase and the like (`userPassword`, `authtoken` and
  `two_factor_code` included), fields styled to show dots, fields inside a
  marked element (below), hidden fields and file pickers. Their steps say
  `[redacted]`. What is typed into any other field (a search box, an email)
  is shown in the replay as its step shows it, after the same redaction of
  secrets by shape: tokens and keys, and card numbers that pass the Luhn
  check and start as a card network's do, also with an expiry or a CVV
  next to them. Whether a checkbox or radio button is checked is recorded.
- A show-password button that swaps the field for a new text field is
  followed when the new field has the old one's name or id, or is put where
  the old one was within a second of its removal; a swap that moves the
  field elsewhere and renames it is not. A field put in that place in that
  second may be masked though it is not secret.
- A value that a page script writes into a field, or that the page was served
  with (a search box filled from the address, a prefilled name), can appear
  in the replay, as other page text does. A value the page keeps in step
  with each keystroke (as React does with the `value` attribute) is masked
  until the field's change event, so the replay never shows a value one
  letter at a time. In rich text editors a word that starts as a known token
  does (`sk_live_`, `ghp_`, `xoxb-`, `AKIA…`, `eyJ…`) is masked from its
  first letters on.
- What the redaction by shape does not catch in an ordinary field: a short
  password or a six-digit code typed into a field that does not look secret,
  a card number run into other digits with no space (`411111111111111112/27`)
  or longer than 19 digits, and a seed phrase with no label saying so. Mark
  such fields `data-stepcast-mask`.
- Screenshots still hide every field's value, secret or not.
- Rich text editors (`contenteditable`, as in Notion, Confluence or Jira) are
  recorded as page text, so a document app replays its content readably. Their
  text goes through the host's redaction as all page text does (below), which
  catches secrets by name and shape, not private prose.
- Mark elements in your app to keep them out: page text inside an element
  with a `data-stepcast-mask` attribute (any value, at any depth) is replaced
  by stars, and an element with a `data-stepcast-block` attribute is recorded
  as an empty box of its size. Mark an editor `data-stepcast-mask` to mask
  what is written in it: its text is masked in the replay, and what is typed
  in it is `[redacted]` in the step list. So is what is typed in a field
  inside a marked element or in an editor that holds a marked part (a
  mention chip), and a `<select>` holding a marked option; marked text never
  names a step's element (a button whose text holds a marked part is named
  by its other attributes). The host masks text under `data-stepcast-mask`
  again itself, from the moment the attribute appears (text recorded before
  stays as it was), and keeps it masked if the attribute is taken away, until
  the page's next full snapshot. In the replay the attribute masks text, not
  attributes: a placeholder, a `title` or a button's label (`<input
  type="submit" value>`) inside a marked element is still recorded; use
  `data-stepcast-block` for those. It does not change the
  screenshots either, which show the page as it was on screen. The step list
  cannot see a mark around a frame from another origin, nor a marked part
  inside a component's own shadow root. A mark inside a component's shadow
  root does not cover content slotted into it (`<slot>`), in the replay or
  the step list: mark the slotted elements or the component itself.
- Images inside an element marked `data-stepcast-mask` are kept out like its
  text: the `src`, `srcset` and `poster` of the elements in it, an SVG
  `<image>`'s address and the `url(…)`s in their `style` are not recorded,
  and their files are never read, also in frames and stylesheets inside the
  marked element. An image a stylesheet rule gives is kept only if an
  element outside masked parts of the page shows it.
- Scripts, comments, event handlers, `javascript:` links and `<meta>`
  contents are not recorded, nor the addresses of `<link>` elements other
  than stylesheets (`preconnect`, `dns-prefetch`), so opening a report never
  reaches out to the recorded site.
- The host runs the page's text and attributes through the same redaction as
  the rest (URLs, `data-*` attributes by name, tokens by shape, and secrets
  seen elsewhere in the session), and drops any part of an rrweb event it does
  not know. It cannot know which plain text on a page is private (a name, an
  address, an account balance), so the replay shows the page's text as the
  page showed it, as the screenshots do.

Limits:

- The report loads nothing from the network: the images, web fonts and
  stylesheets the page showed come with the replay, as data. stepcast never
  asks a server for anything itself: it copies the responses the page
  received while it recorded with Chrome's debugger (images the page
  displays, images its CSS shows on elements outside masked parts, web fonts
  in use, and the `@font-face` rules of stylesheets from other origins such as
  Google Fonts). What
  the page had loaded before recording started is not there, so the first
  page shows empty boxes for those images and its text in another font; the
  report's Info pane says so. Without the debugger the replay gets none of these. An
  image whose address holds a secret (a signed URL) is left out. An asset
  takes at most 1 MB, and a session's at most 8 MB of the replay's 64 MB.
  Not included either: images loaded by another origin's stylesheet, and SVG
  sprites in a file of their own (`<use href="icons.svg#…">`). Reports of
  sessions recorded before this show empty boxes for images.
- What comes with the replay is cut to what draws the page. Images keep only
  the parts of their format that draw them: no EXIF, XMP, comments, text,
  thumbnails or colour profiles, so a wide-gamut photo may show its colours a
  little off; an EXIF rotation is written back alone. SVG files keep only
  plain drawing elements. AVIF and ICO images are left out. Web fonts come as
  the page loaded them (they are public files). A stylesheet from another
  origin, such as a CDN library, keeps only its `@font-face` rules, written
  out again from their font name, sources, weight, style, stretch, display
  and unicode range, and only for a font family the page's own CSS uses
  (in `font-family`, `font` or a custom property). Its other rules are not
  embedded, so a CDN library's styling is missing from the replay, and so are
  fonts only those rules use, such as icon fonts (their icons show as blank
  boxes or letters). A font inside such a stylesheet (a `data:` URL) is kept
  only if it is one. The page's own stylesheets come with the replay as the
  page's CSS.
- The recorder runs in the extension's own world, apart from the page's
  scripts, so it changes nothing the page sees. Stylesheet rules that page
  scripts insert (CSS-in-JS libraries do) are picked up by checking the page's
  stylesheets every two seconds, when their number of top-level rules
  changes; a rule replaced in place, rules inside `@media` blocks, and
  constructed stylesheets (`adoptedStyleSheets`) changed later are not.
- Frames from other origins, canvases and video content are not recorded.
- A replay keeps up to 64 MB a session (an hour or so of a busy page), and a
  report embeds up to 32 MB of it compressed; past either, the report says so
  and `replay.jsonl` in the session folder has what was kept.

## Use with AI agents (MCP)

`stepcast mcp` is an MCP server in the same binary. It talks MCP over stdin
and stdout, which is how Claude Code, Cursor and Codex run local MCP servers.
It serves the current MCP revision (2026-07-28) and the earlier ones that start
with `initialize`. Install stepcast and the extension first (see above).

Claude Code:

```sh
claude mcp add stepcast -- stepcast mcp
```

Cursor (`~/.cursor/mcp.json`, or `.cursor/mcp.json` in a project):

```json
{
  "mcpServers": {
    "stepcast": { "command": "stepcast", "args": ["mcp"] }
  }
}
```

Codex (`~/.codex/config.toml`):

```toml
[mcp_servers.stepcast]
command = "stepcast"
args = ["mcp"]
# Codex gives a tool 60 seconds by default; stop_recording can take up to
# about 3 minutes on a very large session.
tool_timeout_sec = 200
```

If the client cannot find `stepcast` on its `PATH`, give the full path (often
`~/.cargo/bin/stepcast`).

Most calls return at once. `start_recording` waits up to about 15 seconds for
the extension, and `stop_recording` waits for the reports to be built:
seconds usually, up to about 3 minutes for a very large session. Claude Code
has no lower limit unless `MCP_TOOL_TIMEOUT` is set (and moves a call that runs
past two minutes to a background task). Cursor documents no setting for this.
If a client gives up on `stop_recording`, the recording still stops and the
reports are still built: read them with `list_sessions` and `get_summary`.

Tools:

| Tool | What it does |
|---|---|
| `start_recording` | Starts recording the tab whose URL contains `match`, or the active tab; `video: true` adds a video of it (not redacted, off by default); `redact: false` records with redaction off (on by default) |
| `add_note` | Adds a note to the step list (`stepcast mark`) |
| `stop_recording` | Stops, builds the reports, returns their paths, the sessions saved without one (name, folder and reason), and each session's counts |
| `list_sessions` | Saved sessions, newest first, with start time, URL, title, report and whether each is complete |
| `get_summary` | Title, URL, duration, where it was recorded (`environment`: browser and version, OS and version, viewport, screen, pixel ratio, zoom, language, time zone, connection, page at the start and end, local start and end times), counts, end reason, what was dropped or not kept, whether the report has a replay, the video (file, how it was filmed, when it starts, how long), the stretches recorded without the debugger and why (`debugger_free`), screenshots skipped and why, first failed requests and console errors |
| `get_steps` | Clicks, inputs, submits, page-change steps (`navigate`: open, back, forward, reload), notes, navigations and the page's own named events (`event`), with a suggested Playwright locator. Steps carry `step`, their number in the report, and the first of identical steps in a row says how many there are (`repeats`) |
| `get_network` | Requests, filtered by `failed_only`, `url_contains`, `resource_type`, `method` |
| `get_request` | One request: headers, request body, status, timing (headers and body are kept for a session's first 2,000 failed and 2,000 other requests; very long headers are cut to keep the result small, and `export_har` has them in full) |
| `get_console` | Console messages, from a lowest `level` up |
| `export_har` | Writes `session.har` (HAR 1.2) into the session folder |
| `get_screenshot` | A screenshot as an image (WebP; JPEG in older sessions), by `index` or by `step` (the number in the report) |
| `get_element` | One element of the page replay at a moment (`t_ms`, or a `step`), found by a CSS `selector` (tags, ids, classes, attributes, `:nth-child`, `:nth-of-type`, combinators): its tag, attributes, text, typed value, XPath and accessibility basics (role, name, focusable, disabled, `aria-*`). With `step` and no selector, the element the step acted on, with the computed style and box the live page had then. Other computed styles and layout need a browser: the report's Inspect pane has them |

The reading tools take an optional `session` (a name from `list_sessions`; by
default the most recently started session) and page long results with `limit`
and `offset`. A typical agent flow:

1. `start_recording` with `match: "localhost:3000"`.
2. Do the work with the agent's own browser tool (stepcast only records).
3. `add_note` at key moments, such as "Submitted the signup form".
4. `stop_recording`.
5. `get_summary`, then `get_network` with `failed_only: true` or `get_console`
   with `level: "error"`, and `get_request` for the details.
6. Fix the code, and record again to check.

Everything the tools return was redacted when it was recorded. Text from the
page (titles, element names, console messages, headers) is still untrusted: the
tool descriptions tell the agent to treat it as data, not instructions. No tool
runs anything in the page.

## Development

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cd extension && npm ci && npm run lint && npm test
```

To work on the report's look, set `STEPCAST_TEMPLATES=$PWD/templates`:
`cargo run -- report <session>` then reads the scripts, styles and font from
there (an installed, older `stepcast` would ignore the variable), and
`cargo run -- report <session> --watch` rebuilds the report on every change.
The markup, `templates/report.html`, is compiled in: after editing it run the
command again, which takes about 5 seconds to build.

After you update an unpacked build of the extension (a `git pull`, or your own
change), open `chrome://extensions` and click Reload on stepcast. Chrome keeps
running the background service worker it registered for an unpacked extension,
across browser restarts, until the extension is reloaded or its manifest
version changes, while it reads the page scripts and the manifest from disk
afresh. The two then disagree, and a recording keeps little more than its first
and last screenshots.

stepcast checks for this, but the first update to a version with the checks
needs one Reload (or a browser restart) before they can work: until then the
old service worker and the old host already running go on, and neither has
them. From then on the host refuses `stepcast start` for an extension whose
hello is of another protocol; before each start, the service worker reads
`PROTOCOL` from `src/messages.js` on disk and refuses to record if it differs
from its own; and it stops recording when a page script or the offscreen
document of another protocol talks to it. `stepcast start` and the popup say
what to update. An extension older than the checks still records from its
popup, as that start does not go through the host, but the report of such a
recording starts with a note that says why it may be thin.

`PROTOCOL` in `src/protocol.rs` versions every message between the extension
and the host, and between the page scripts or the offscreen document and the
service worker. Raise it by one when any of them changes, in `src/protocol.rs`,
`extension/src/messages.js`, `extension/content/*.js` and the hellos in
`tests/fixtures/extension-protocol.json`; the tests fail until every copy
agrees. A change to that fixture fails one test until you look at whether the
protocol should be raised, but the fixture holds only the messages between the
extension and the host: for a change to a message between the page scripts or
the offscreen document and the service worker, nothing reminds you, so raise
`PROTOCOL` by hand. Bump the extension's `version` in
`extension/manifest.json` with it, so that Chrome registers the new worker
even where nobody clicks Reload.

rrweb is pinned to one exact version in `extension/package.json`, and its
built files are kept in `extension/vendor/rrweb` (the recorder) and
`templates/vendor/rrweb` (the replayer), with their licences. To update it,
change both pins, run `npm install` and `npm run vendor:rrweb` in
`extension/`, and review the diff; the extension's tests fail while the
copies differ from the pinned packages.

The report embeds one font, a small subset of Material Symbols Outlined
(Apache License 2.0), so it looks the same offline and loads nothing; its text
is in the system's sans-serif. The font is kept in `templates/vendor/fonts`
with its licence; `templates/vendor/fonts/build.sh` rebuilds it from a pinned
source and lists the icons by codepoint.

## License

MIT for stepcast's own code. The fonts and rrweb in `templates/vendor` and
`extension/vendor` keep their own licences, kept beside them.
