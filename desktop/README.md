# Synthetic desktop window

This [stdio device](../docs/ADAPTER-PROTOCOL.md) owns one in-memory window.
It never reads the screen, calls an OS input API, opens a browser or connects
to a network. The scene URL is a synthetic identity on the reserved `.invalid`
domain. The adapter takes no target URL, process ID or native window handle.

Run `npm run test:desktop` from the repository root with Node.js 24.
The same check runs under `npm test`. To run each part separately with
locked dependencies already available locally, use the following commands.

```sh
node --test desktop/adapter.test.mjs
cargo run --offline --locked --all-features --manifest-path kernel/Cargo.toml --example scoped_desktop
```

The [example](../kernel/examples/scoped_desktop.rs) runs a one-shot program
Trigger three times, each time with a fresh device process. Host refuses an
unsupported click before dispatch. The same program then moves the pointer,
presses and releases Delete, and holds Shift and the left button. In the
first two runs it moves again. The example checks that the originating
round's cleanup never releases Delete a second time.

| Device command | What releases the inputs | Subsequent Host cleanup receipt |
| --- | --- | --- |
| `node desktop/adapter.mjs` | The program round ends | `["key:Shift","button:left"]` |
| `node desktop/adapter.mjs --blur-on-drag` | The synthetic window loses focus during the second move | `[]` |
| `node desktop/adapter.mjs` with the program paused after the button receipt | Host revokes the Trigger's `RUN` right | `["key:Shift","button:left"]` |

The last run waits for both holds to succeed. Host must send the release
before the program resumes. The program then observes cancellation and
returns without dispatching the second move. The example checks that the
round aborted, the program confirmed cancellation, and exactly one release
request matched the cleanup receipt by ticket.

For a stdio launcher pass the Node executable and script path as separate
arguments. Only this fixed example disables the Host's `UnidentifiedTarget`
rule because `HoldButton` uses click policy and the synthetic surface has no
DOM elements. Keep normal policy for other targets.

## Measure release confirmation

Run the first two cases with `--timings` to print one JSON line per device process.

```sh
cargo run --offline --locked --all-features --manifest-path kernel/Cargo.toml --example scoped_desktop -- --timings
```

Each sample pairs one release request and receipt by ticket and checks the
receipt against the program round. The `us` fields use one monotonic clock
starting just before delivery, after scene startup. `release_send` marks entry
to device send. `release_reply` marks the Host's `input.released` callback.
`first_idle` is the first step with no busy program, open round or outstanding
device work apart from cleanup. If `release_pending_at_idle` is true, the
release still needs confirmation. On focus loss the empty receipt can arrive
before idle. `drained` requires both idle and confirmation. These times include
Host polling and observation overhead and exclude teardown.

## Boundaries

- The window has ID 1 and a 640 × 400 CSS viewport at 1.5 device pixels per CSS
  pixel. Its physical origin is (−1024, 80). Moves accept fractional viewport
  coordinates, reject out-of-bounds positions and report the destination in
  synthetic screen pixels. `restore` returns the pointer to its prior position.
- A held move is one step of a drag. The optional blur happens **after** this
  step succeeds. It releases the window's inputs, increments the epoch and
  sends a foreground-false scene event before the move receipt. Input never
  follows another window. Restart the demo to regain focus.
- The adapter advertises `move`, `hold_button`, `hold_key`, `key_down` and
  `key_up`. It accepts left, middle and right buttons and all 68 named keys
  from the [Host key table](../kernel/src/host/device_bridge.rs), including
  `CapsLock`, `Delete` and `F1` through `F12`. Host intent and macro parsing
  trim names and ignore ASCII case. The wire commands and selective releases
  use exact names such as `A` and `PageUp`. Actions reject unknown `code:<n>`
  keys and chords such as `Ctrl+A`.
- Keys track held state only. There is no lock toggling, layout translation,
  object targeting, timed action, atomic drag, capture, candidate listing or
  evaluation.
- Actions are single synchronous transitions. There is no adapter work queue
  for `cancel` to withdraw from. `release` reports only inputs actually lifted.
  `estop` clears held state and blocks further actions until process exit.
  Repeating `hello` cannot unlock the device.

## Read-only Win32 check

This optional check is separate from `npm run test:desktop`. On Windows
with per-monitor DPI awareness v2, run in PowerShell.

```powershell
$node = (Get-Command node.exe).Source
cargo run --offline --locked --all-features --manifest-path kernel/Cargo.toml --example desktop_window -- $node
```

The [fixture](../kernel/examples/desktop_window.rs) starts a stdio device
using the same executable with `--device` and the absolute path to a trusted
`node.exe`. The device creates one hidden, non-activating Win32 window. Each
request samples the creating process and thread, foreground equality,
visibility, client dimensions, screen origin and window DPI. The adapter
checks its last-pixel conversion against Win32's `ClientToScreen` result.
The fixture verifies the inverse with `ScreenToClient`. No window handle or
process ID goes on the wire. The observer rounds CSS dimensions up to
cover the client, then checks positions against the measured physical size.
A one-pixel resize can invalidate the scene even when its CSS size is unchanged.

The observer advertises only `scene` in `caps.ops` because an empty list means
legacy compatibility in Host. Every action is refused, including direct
requests. The fixture never shows a window or requests focus. Its private
observation pipe is separate from Host requests.

The self-check also creates a separate hidden window at (−1024, 80),
resizes it from 961 × 601 to 733 × 411 physical pixels without activating
it, and destroys it. The next observation of the new size advances the
epoch before an old move is rejected. Losing the owner invalidates the
scene even when it was already hidden. The device emits an emergency stop,
answers the pending scene request with `target_detached` and closes.
Sampling occurs on requests. The idle device does no background polling.
Only the local self-check drives the resize and destruction sequence.

The native check measures one DPI.
The Node tests inject multiple DPI values and focus changes, verify that
stale requests fail, and check that held synthetic inputs are released.
They provide no evidence about visible-window focus or native input delivery.
