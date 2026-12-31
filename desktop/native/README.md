# Native Windows desktop adapter

This directory contains a real Windows desktop device implementing
[`hyperreactor-adapter/1`](../../docs/ADAPTER-PROTOCOL.md). It drives one
configured, visible Win32 window with real `SendInput` keyboard and mouse
events, samples the window's actual title, foreground state, visibility,
client rectangle and DPI, and captures its client area with GDI. It uses no
network, no paid service and no new npm dependency.

The existing [`desktop/adapter.mjs`](../adapter.mjs) remains a pure in-memory
synthetic window and is unchanged. The [`desktop_window`](../../kernel/examples/desktop_window.rs)
example remains a read-only hidden-window observer. This adapter is the
opt-in path that actually exercises visible-window focus, native input
delivery, DPI mapping and cleanup.

## Files

| File | Role |
| --- | --- |
| `adapter.mjs` | Node stdio protocol layer: NDJSON, queueing, cancel/estop/TTL, tri-state receipts, epoch/revision and DTO mapping. Imports cleanly on any OS for the offline tests. |
| `helper.ps1` | Persistent Windows PowerShell 5.1 bootstrap. It loads `helper.cs` once with `Add-Type` and stays alive for the whole adapter session. |
| `helper.cs` | C# P/Invoke helper inside PowerShell: per-monitor DPI awareness v2, window sampling, `SendInput`, GDI capture, helper-owned fixture windows, foreground/geometry monitor thread and final cleanup. |
| `native.test.mjs` | Opt-in real-desktop test, gated by `HRT_TEST_NATIVE_DESKTOP=1`. Without that variable every case is skipped. |

The default offline suite is [`../native.protocol.test.mjs`](../native.protocol.test.mjs).
It uses only an in-memory backend and an injected clock; it never starts
PowerShell, creates a window, moves the pointer or presses a key.

## Architecture

* The Node process speaks `hyperreactor-adapter/1` on stdin/stdout. Only protocol
  messages go to stdout; diagnostics go to `log` messages or stderr.
* The helper runs in one persistent Windows PowerShell 5.1 process per adapter.
  `Add-Type` compiles the C# once; each action is a short private line command
  over a pipe, not a new process.
* The target is chosen once at launch by the adapter process. The HWND and
  process ID stay inside the helper and never appear on the Host wire. The
  wire has a fixed window identity (`window` is `null`/`1`); any other
  `window` value is rejected `wrong_window`. There is no HWND, title, process
  name or selector field on the wire.
* A monitor thread samples the target every 20 ms. Any change to existence,
  visibility, minimized state, foreground, title, client size, client screen
  origin or window DPI lifts every held key/button through `SendInput`,
  increments the scene epoch once and emits a scene event. Every gated input
  command also re-samples before injecting, so a stale epoch is refused even
  if the monitor has not ticked yet.
* `scene.viewport` is `w = ceil(client_width / dpr)`, `h = ceil(client_height
  / dpr)`, `dpr = GetDpiForWindow(hwnd) / 96`. A point in viewport CSS pixels
  maps to device pixel `min(round(css * dpr), client_size - 1)` and then to
  `client_origin + device_pixel` in screen pixels.

## Launch arguments

Exactly one target mode is required. Arguments are fixed at launch; the Host
cannot change them over the wire.

| Arguments | Meaning |
| --- | --- |
| `--title "<exact title>"` | Resolve exactly one visible top-level window with that exact ordinal title at startup. Zero or several matches fail with exit code 2. The resolved window is pinned for the session even if its title later changes (the new title is reported and bumps the epoch). |
| `--process <name>` | Resolve exactly one visible top-level window whose owning process has that name (`.exe` optional, case-insensitive) at startup. Multiple visible windows of the process fail. |
| `--owned-fixture` | The helper creates its own helper-owned, uniquely titled fixture window and never targets any other window. Intended for the opt-in native test and manual probing. |
| `--fixture-log <path>` | With `--owned-fixture` only: write private JSONL observations (window events, helper input attempts, cursor, cleanup) to a local file for tests. Not sent on the wire. |
| `--fixture-trigger <path>` | With `--owned-fixture` only: `blur` shows the helper's second helper-owned distractor window and focuses it (real foreground loss); `park` (after `blur`) moves the pointer to the centre of that distractor, which is outside the fixture target, for restore testing. Used only to test focus-loss/restore cleanup without touching any user window. |
| `--fixture-step-delay-ms <0..2000>` | With `--owned-fixture` only: adapter-side pause between drag steps so a test can interrupt a drag deterministically. |

`node desktop/native/adapter.mjs --help` is not implemented; invalid or
missing arguments print usage and exit with code 2. A non-Windows host refuses
to start with code 2. Startup also fails with code 2 if the helper cannot
resolve the target, is ambiguous, or Windows PowerShell 5.1 is missing.

## Protocol capabilities and behavior

`hello` reports `caps.device = "native-win32-desktop"` and:

* `ops`: `click`, `press`, `key_down`, `key_up`, `hold_key`, `hold_button`,
  `move`, `drag`, `scroll`, `focus`.
* Not implemented and not advertised: `dblclick`, `fill`, `hover`,
  `virtual_click`, `candidates`, `eval`. They are refused with
  `unsupported_op`; an `act` for an unadvertised op never touches input.
* `formats`: `jpeg`, `png`; `scales`: `css`, `device`; `events`: `scene`;
  `limits`: `{candidates: 0, eval_matches: 0}`.
* `engine`: `{channel:"win32-native", product:"SendInput + GDI desktop helper", version:"1"}`.

### Actions

* `click` uses one `SendInput` batch that moves to the mapped point and
  presses the button, so concurrent pointer activity cannot separate the
  planned coordinate from the press. `hold_ms` (default 0), `count` (default
  1) and `button` (default `left`) are honored. The receipt is `applied` only
  after every press and release step succeeded.
* `drag` starts with the same atomic move-to-`from`-and-press batch, then moves
  through `clamp(ceil(distance / 16), 1, 24)` CSS-space steps. Before every
  step move and before the final release it re-samples the scene and checks
  the epoch, visibility and foreground. `hold_ms` waits after the destination
  is reached; the wait and every step are interruptible by release, estop and
  focus loss. The last step lands exactly on `at`.
* `move` moves to `at` inside the configured target; the helper re-checks
  that the requested point is inside the target rectangle before injecting.
  With `restore:true` the adapter sends a second, dedicated helper
  `input restore` command (internal action `restore_move`, never reachable
  from the wire) back to the helper-recorded previous screen position. That
  previous pointer may be outside the target window; the restore channel is
  the only path allowed to move outside the target rectangle and still
  requires the target to exist, be visible and be the foreground window, the
  scene epoch to match, and the helper not to be estop-latched. Ordinary
  `move`/`move_down`/`wheel` commands never use the exemption. If the
  previous pointer is unknown or the scene/foreground changed before the
  restore, the receipt is still `applied` and `detail` explains why the
  optional restore was skipped.
* `press` sends key down, waits `hold_ms` and sends key up. `key_down`,
  `hold_key` and `hold_button` keep the input held until `key_up`, `release`
  or `estop`. `key_up` on a key the adapter does not hold is rejected
  `not_pressed`; a second down while held is rejected `already_pressed`.
* `hold_button` presses at the current pointer. If the pointer is not inside
  the configured target's client rectangle, the act is rejected
  `out_of_viewport` before any input; the helper re-checks the pointer and the
  target rectangle at injection time. This prevents a held button from
  clicking a different window under the pointer.
* `scroll` moves to `at` and sends wheel events. `text` is `"dx,dy"` in CSS
  pixels; one 40 CSS-pixel step is one wheel notch (rounded, at least one
  notch for a non-zero delta, capped at 50 notches per axis). Positive `dy`
  scrolls down (`WHEEL`), positive `dx` scrolls right (`HWHEEL`).
* `focus` brings the configured visible target to the foreground; it is the
  only act allowed while the target is in the background. `restore:true`
  returns focus to the previous foreground window best-effort. It never
  targets a different window explicitly; `window` must be absent, null or
  1. On failure to become foreground it is rejected `not_foreground`.
* Keys are the 68 names from the Host key table: `A`-`Z`, `0`-`9`,
  `Backspace`, `Tab`, `Enter`, `Shift`, `Control`, `Alt`, `CapsLock`,
  `Escape`, `Space`, `PageUp`, `PageDown`, `End`, `Home`, `Insert`, `Delete`,
  `Meta`, `ArrowLeft`, `ArrowRight`, `ArrowUp`, `ArrowDown`, `F1`-`F12`.
  They are sent as virtual-key `SendInput` events; Unicode text, `code:<n>`
  names, chords such as `Ctrl+A` and layout/IME translation are not
  implemented. `hold_key` sends one key-down and does not synthesize OS
  auto-repeat.

### Scene, epoch and revision

`scene` replies with `url:"native://window/1"`, the real window `title`,
actual `foreground`/`visible`, `viewport{w,h,dpr}`, and `epoch`/`revision`.
`epoch` and `revision` both start at 1 and equal the helper's monotonically
increasing generation; every observable change (title, foreground,
visibility, minimized, client width/height, client origin, DPI, destruction)
bumps both and emits an `event{kind:"scene"}` after `hello`. A destroyed
target emits a scene event without a viewport and then `estop{reason:"target
destroyed"}`. A hidden/minimized target keeps reporting its geometry (when
available) with `visible:false`, and refuses acts.

### Capture

`capture` returns `frame{w,h,format,bytes}` and `geometry{roi, origin_dev,
scale, dpr, width, height, viewport}`. The helper copies the target's client
area from the screen with GDI `BitBlt`/`CopyFromScreen` and encodes PNG or
JPEG with `System.Drawing`. It requires the target to be visible and in the
foreground; otherwise it fails `capture_failed`. The scene is sampled before
and after capture; any epoch change or helper-side foreground/geometry change
discards the frame with `scene_changed`. `roi` is validated as integer
viewport CSS pixels; `null` means the whole viewport. `scale:"device"`
captures the mapped device-pixel region; `scale:"css"` resamples that region
to `roi.width × roi.height` CSS pixels with high-quality bicubic interpolation
(so CSS-scale pixels are resampled, not a native 1:1 readback). `quality` is
validated 0-100 for both formats. `caret` accepts `initial`/`hide` for wire
compatibility but the native adapter does not hide or alter the OS caret.

### Release, cancel, TTL, estop and tri-state receipts

* `act` requests are queued and executed strictly in arrival order. A queued
  act whose wait exceeds `ttl_ms` is rejected `expired` before touching the
  device.
* `cancel` only withdraws acts that have not started; they receive
  `rejected/cancelled` immediately and `{cancelled:[...]}` lists exactly those
  ids. A running act is never cancelled.
* `release` is not queued behind acts. `keys`/`buttons` are arrays or
  `null`/missing for all held items. Only items whose `SendInput` key-up or
  button-up succeeded are listed in `released`; failed items stay held and
  the reply is an error envelope so a later release can retry. A `release`
  that actually lifts the key/button owned by an in-flight act aborts that
  act's remaining steps; the act returns `uncertain` with code `released`.
* `estop` latches for the rest of the adapter process. Queued acts are
  rejected `estop`, an in-flight act is interrupted immediately (`uncertain`
  if it had already touched the device or a device-effecting helper command
  had already been issued, otherwise `rejected`), and all held keys/buttons
  are lifted through a helper `stop` latch and `SendInput` ups.
  It does not wait for `hold_ms` or for queued acts. `hello`, `scene`,
  `capture` and `release` still work after estop; every later act is
  `rejected/estop`. There is no reset; restart the adapter.
* Tri-state: a device-effecting helper command (`move`, `move_down`,
  `button_down`/`button_up`, `key_down`/`key_up`, `wheel`, `focus`) marks the
  act touched **before** it is handed to the helper. Once sent, the command
  may execute even if its reply never arrives: `estop`, `bye`, stdin EOF,
  helper disconnect/exit or a scene/focus abort while such a command is in
  flight is always `uncertain` (never `rejected`), keeps the abort code, and
  its detail states that the helper command was already issued and its
  outcome is uncertain. Press commands claim their key/button before issue so
  receipt cleanup can lift what the helper may have pressed (and helper
  `stop`/shutdown also lifts held input). Only when no device-effecting command
  was issued, or the helper explicitly replied with a pre-injection refusal
  and no earlier step of the act had succeeded, is the receipt `rejected`
  (`started_ns == finished_ns`). `applied` is returned only after every step
  replied success. Any `SendInput` failure, partial batch, helper timeout,
  unexpected helper failure, post-effect refusal, or interruption after a
  device command was issued is `uncertain` (codes include `sendinput_failed`,
  `internal`, `estop`, `epoch_mismatch`, `released`, `target_detached`).
  If the helper explicitly rejects a first press command with
  `sendinput_failed`, the receipt stays `uncertain` but its detail says the
  key/button `was not pressed` (never `was released`), because the helper adds
  a key/button to its held set only after `SendInput` accepted it.
  `applied` means the OS accepted every step and all foreground/epoch gates
  passed; it is not proof that the target application processed the event.
* Drag interruptions return `uncertain` with a detail that names the epoch or
  reason, `after N of M steps`, whether the destination was reached, and
  whether the button was really released or not confirmed released.
* `bye` and stdin EOF interrupt any in-flight/queued work with estop-style
  receipts: an act whose helper input command was already issued is
  `uncertain` with detail `interrupted by adapter shutdown` plus the issued
  command and release result, never `rejected`. Cleanup lifts claimed/held
  inputs before helper shutdown, restores the helper-recorded startup cursor,
  closes helper-owned windows (owned-fixture mode) and exits. `bye` replies
  `{}` after cleanup.

### Additional reason codes used by this adapter

Besides the protocol table codes, receipts may carry `not_foreground`,
`target_hidden`, `target_detached`, `wrong_window`, `already_pressed`,
`released` and `sendinput_failed`. Non-act errors use the standard envelope;
`capture` reports hidden/background targets as `capture_failed` and maps a
helper-side epoch/foreground refusal to `scene_changed`.

## Host configuration example

`device.kind = "stdio"` runs a trusted local executable with arguments passed
one by one. Use absolute local paths (placeholders below) rather than any
private path from a developer machine. The Host keeps `SystemRoot` in the
device environment, which lets the adapter locate Windows PowerShell 5.1 at
`%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe`. The command
must be an `.exe` file on Windows.

Driving a specific, uniquely titled application window:

```json
{
  "device": {
    "kind": "stdio",
    "command": [
      "C:\\Tools\\nodejs\\node.exe",
      "C:\\work\\HyperReactor\\desktop\\native\\adapter.mjs",
      "--title",
      "Exact Unique Window Title"
    ]
  }
}
```

Driving a uniquely named process (or the helper-owned fixture):

```json
{
  "device": {
    "kind": "stdio",
    "command": [
      "C:\\Tools\\nodejs\\node.exe",
      "C:\\work\\HyperReactor\\desktop\\native\\adapter.mjs",
      "--process",
      "my-app.exe"
    ]
  }
}
```

```json
{
  "device": {
    "kind": "stdio",
    "command": [
      "C:\\Tools\\nodejs\\node.exe",
      "C:\\work\\HyperReactor\\desktop\\native\\adapter.mjs",
      "--owned-fixture"
    ]
  }
}
```

The fixture log, trigger and step-delay arguments are test-only options for
`--owned-fixture`; do not add them to a production device configuration.

## Testing

Run from the repository root. The offline test is the default:

```sh
node --test desktop/native.protocol.test.mjs
```

PowerShell, opt-in real desktop test (creates and drives only its own
uniquely titled helper windows):

```powershell
$env:HRT_TEST_NATIVE_DESKTOP = '1'
node --test desktop/native/native.test.mjs
```

Without `HRT_TEST_NATIVE_DESKTOP=1` the four native cases are skipped, so the
default run neither creates a window nor sends OS input.

### Exclusive desktop requirement

Run the opt-in native test only on an **idle, exclusive interactive desktop**.
Do not run it concurrently with another native desktop test, another session
of itself, desktop automation (CUA/macro tools), or while a person is actively
using the mouse/keyboard or switching windows. All fixture windows would
otherwise contend for the same foreground and cursor. The test acquires a
temp lock file so overlapping runs of this test fail fast with a clear
message, but it cannot detect other automation or a human user. Independent
review, the lead's focused gate and this work's own first non-exclusive run
all saw native failures caused by concurrent pointer/focus activity (details
in the checkpoint); those failure logs are retained in the review records and
are not hidden. Re-run the suite alone for verification and quote that
exclusive run.

Evidence order in the native test: it first matches the helper's input log
requested screen pixel and the fixture's `WM_MOUSEMOVE`/button/key events,
then checks the actual cursor position as secondary evidence. Only when the
receipt was `applied` (no product failure) and a fresh scene confirms the
owned fixture is still the foreground window is a disturbed evidence attempt
retried (at most 3 attempts). `rejected`/`uncertain` receipts are product
results and are never retried; loss of the foreground fails instead of
injecting into another window.

The native test checks:

* helper-owned window title is unique and it is the foreground window before
  every injection; a simulated live foreign lock owner makes the next session
  fail fast without creating a temp directory or spawning the helper;
* actual window DPI/DPR, client rectangle and CSS viewport, plus PNG/JPEG
  device and CSS captures with geometry and non-uniform pixels;
* real pointer movement and coordinate mapping verified first from the
  helper input log's requested pixel and the fixture's `WM_MOUSEMOVE`, with
  `GetCursorPos` as secondary evidence;
* real left-button click down/up and keyboard `press`, `key_down`/`key_up`,
  `hold_key`/`key_up` delivered to the fixture;
* a real five-step drag delivered as button-down, intermediate moves and
  button-up;
* `move {at, restore:true}` with the previous pointer parked at the helper
  distractor outside the target rectangle: receipt `applied`, helper input log
  has exactly two moves (in-target main move + `restore:true` return move),
  the receipt's restored coordinates equal the helper's restore request
  recorded at act time and that point is outside the target (the earlier park
  snapshot is only setup; external pointer drift is tolerated), and a
  non-restore out-of-viewport wire move is still rejected `out_of_viewport`
  without reaching the helper;
* foreground loss (caused by the helper's own distractor window through the
  private trigger file) lifting held Shift and left button, refusing an act
  while background, and `focus` restoring the fixture;
* focus loss and `estop` in the middle of a 19-step drag returning
  `uncertain` with step count and a truly released button, stopping further
  steps, latching estop and not replaying;
* adapter `bye` exiting cleanly, the helper process disappearing, and cleanup
  asserting cursor restoration, `released=[]`, `failures=0`, helper pid
  equality and that `foregroundRestored` is reported as a boolean. Foreground
  restoration is best-effort: OS foreground-lock/activation policy may refuse
  it, so it is recorded as an advisory log line and never asserted as true.

## Verified on this machine (2026-12-30)

Environment: Windows 11 Pro 10.0.26300, host ARM64 (Snapdragon X Elite),
single monitor; Node.js 24.20.0 (win32 arm64), Windows PowerShell 5.1
5.1.26100.10248 loading `helper.cs` via `Add-Type`, cargo/rustc 1.99.0.
Physical screen 2944 × 1840, helper `monitorCount = 1`, `systemDpi = 192`
(200%), fixture window DPI 192 (dpr 2.0), physical client 880 × 520 ->
CSS viewport 440 × 260.

* `node --test desktop/native.protocol.test.mjs`: 25/25 passed (in-memory
  backend only; the original 19 cases + 4 deterministic in-flight
  estop/bye/EOF/disconnect regression cases + 1 restore-channel/bounds case +
  1 stale-generation reply case for held/cursor).
* `HRT_TEST_NATIVE_DESKTOP=1 node --test desktop/native/native.test.mjs`
  (exclusive idle desktop, after the tri-state, R2 and R3 robustness fixes):
  4/4 passed, all mapping attempts=1 and no retry needed; test 2 exercises the
  outside-target `move restore:true` path using act-time helper records and
  test 1 verifies lock fail-fast leaves no temp directory. Key output is kept in
  [`docs/checkpoints/2026-12-30-native-desktop.md`](../../docs/checkpoints/2026-12-30-native-desktop.md).
* Independent review found a severe tri-state race (estop/bye while a helper
  input command was in flight reported `rejected` although the helper had
  pressed the key/button). It is fixed here, the reviewer's two repro
  scripts now report `uncertain` with an empty held set, and the 4 new
  regression cases cover every op path. Earlier concurrent native runs
  (reviewer 2 pass/2 fail and 3 pass/1 fail; lead gate while concurrent; this
  work's own first non-exclusive run 3 pass/1 fail) are retained in review
  records and disclosed in the checkpoint, not hidden; the post-fix
  exclusive rerun is 4/4. The lead's focused gate also saw 2/4 pass while
  concurrent with review.
* Independent review round 2 (R2) failed only because a new medium regression
  (M2): the L8 helper target-rectangle check on `move` also blocked the
  `move restore:true` return when the previous pointer was outside the target
  (common case). Fixed with the dedicated `input restore`/`restore_move`
  channel described above; the reviewer's move-restore probe now shows
  `applied` with `pointer restored to ...` and two helper input entries (main
  move + `restore:true`). R2 also reported a temp-directory leak on lock
  fail-fast (fixed: temp dir is created only after the lock is acquired and
  start failures remove it), misleading `was released` wording after a first
  `sendinput_failed` press (fixed: detail says `was not pressed`), and stale
  held rollback (fixed: both `rawCall`/`backendStep` replies and
  `applySnapshot` snapshots with a generation older than the current epoch
  are ignored and no longer touch held/cursor).
* Independent review round 3 (R3) passed. It noted two environment-sensitive
  native assertions (hard `foregroundRestored=true` despite best-effort
  contract; exact parked-point equality although a concurrent pointer can
  drift the act-time previous position) and the partial R4 fix. Final
  robustness changes: cleanup foreground restoration is advisory only;
  restore assertions compare the receipt's restored coordinates to the
  helper restore request recorded at act time (outside the target);
  `rawCall`/`backendStep` now also skip state sync from older-generation
  replies; checkpoint typo fixed. Offline suite is 25/25.
* `cargo check --locked --all-features --all-targets --manifest-path kernel/Cargo.toml`
  with the shared target directory: exit 0 (no Rust files changed by this
  work; pre-existing warnings only).
* `git diff --check`: clean.

## Not verified on this machine / known limits

* Multi-monitor and mixed-DPI layouts: only one monitor at one DPI (192) was
  available. The code maps absolute pointer input through the virtual
  desktop and uses per-monitor DPI awareness v2, but multi-monitor mixed
  scaling and moving a window across monitors with different DPI are untested.
* Keyboard layouts and IME: only US-style virtual-key delivery for the test
  keys A/B/Shift was exercised. Non-US layouts, dead keys, IME composition,
  Unicode text, AltGr and keyboard auto-repeat are untested/unsupported.
* UIPI/elevated foreground targets: SendInput into a higher-integrity
  (elevated) foreground window is not tested and can be blocked by Windows.
  The secure desktop, lock screen and some remote/headless sessions are out
  of scope; GDI capture may fail or be black there and is reported as
  `capture_failed`.
* External `--title` / `--process` target modes are implemented but the
  automated native test only drives the helper-owned fixture window. No
  third-party/user window was driven in this verification.
* `capture` caret hiding is not performed; topmost windows overlapping the
  target's client area can appear in the screen-copied pixels; CSS-scale
  captures are resampled, not pixel-exact; wheel scrolling is quantized to
  40 CSS-pixel notches.
* No touch/pen input, no multi-pointer, no Unicode text injection, no
  `dblclick`/`fill`/`hover`/`virtual_click`, no candidates/eval.
* Real native runs exercised `move`, `move restore:true` with an
  outside-target previous pointer, left `click`, a five-step `drag`,
  `press`/`key_down`/`key_up`/`hold_key`/`hold_button` with A/B/Shift, lock
  fail-fast, and focus loss/estop interruption. `scroll`/wheel, right/middle
  buttons, `focus restore:true`, and dynamic DPI/geometry/title/hide/destroy
  invalidation are covered by in-memory protocol tests but were not exercised
  against the real OS in this verification. Whether Add-Type/PowerShell can
  briefly flash a console is also unverified (`windowsHide:true` hides the
  PowerShell process window).
* Foreground restoration at adapter exit is implemented only for
  `--owned-fixture` mode; `--title`/`--process` sessions restore the startup
  cursor but do not change/restore another window's foreground on exit.
* Target matching happens once at launch; a title change keeps the pinned
  HWND. A process with more than one visible top-level window is ambiguous
  and refused.

## Residual risks

* There is an unavoidable small race between the helper's last foreground
  check and the `SendInput` call: another application or the user can change
  the foreground inside that window. Checks run inside the helper's input
  lock immediately before each input batch, and click/drag presses combine
  motion and button-down in one `SendInput` batch, but this is not an OS
  guarantee. The helper never retargets to the new foreground window; the
  next check refuses further steps and the scene epoch is invalidated.
* The native test must be run exclusively on an idle interactive desktop;
  it is not safe to run concurrently with another native test or desktop
  automation. Concurrent pointer/focus activity can make evidence
  collection flaky even though the adapter only injects while its own
  fixture is foreground and the pointer/requested pixel is inside it; if
  another window takes the foreground the act is rejected or interrupted
  rather than retargeted. The temp lock only detects overlapping runs of this
  test.
* Windows can silently discard `SendInput` in some cases (for example UIPI).
  The helper treats a `SendInput` failure as `uncertain`; if the OS accepts
  the call but never delivers it, `applied` still only means acceptance by
  `SendInput`, not observed application behavior.
* The helper's main loop handles commands synchronously: a large `capture`
  (GDI copy plus PNG/JPEG encode) can delay the helper's processing of a
  following `stop`/`release` command. The adapter itself aborts acts and
  queues a helper `stop` immediately, but actual key/button ups wait for the
  helper's current command to return. Native tests do not combine a long
  capture with held input and estop.
* If the helper process crashes or is force-killed by the Host job, no
  process remains to send key-ups or restore the cursor; the adapter emits
  `estop` and reports uncertain receipts, and the helper's normal stdin-EOF
  cleanup only runs when it exits cleanly. The helper startup wait is bounded
  to 30 seconds.
* Cursor restoration and best-effort foreground restoration run at shutdown,
  but a concurrently moving user pointer may move again immediately after.
* Helper state changes are detected by 20 ms polling plus pre-input samples;
  focus loss during an idle hold is lifted within one poll interval (about
  20–40 ms) rather than instantly.
* The helper requires an interactive, unlocked desktop session and Windows
  PowerShell 5.1 with `Add-Type`/`System.Windows.Forms`/`System.Drawing`.
