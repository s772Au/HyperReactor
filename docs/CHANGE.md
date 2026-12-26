# Change-driven local capture (P07 / G-18)

This document specifies the local change watcher added for `source.kind = "frame_change"`. It is
host implementation policy on top of the contract fields generated in [CONTRACT.md](CONTRACT.md); it
does not add a fixed model FPS field. Local sampling happens only while a valid, live frame_change
Trigger exists, and only a `ChangeDecision::Emit` can start a model or program round.

## Contract surface

- `source.kind = "frame_change"` is valid only for `target.kind = llm` or `program`. A pure `macro`
  target is refused (`source.frame_change.target_kind`), as is a missing, zero, or foreign feed.
- `source.frame_change = { feed, settle_ms, max_wait_ms, cooldown_ms, noise_filter }`:
  `feed` is a positive uint referencing this Trigger's own `capture.feeds[*].id`; `settle_ms` defaults
  150 and is 0..=5000; `max_wait_ms` defaults 600 and is 1..=10000; `cooldown_ms` defaults 100 and is
  0..=60000; `noise_filter` is `off | standard | strict`, default `standard`.
- A `frame_change` object on another source kind is refused. `capture.feeds` still uses the existing
  feed/ROI/window schema; there is no second ROI mechanism. The watcher reuses the feed ROI and scale.
- Host-local resource bounds are top-level `capture.change.*` in the host configuration (not Trigger
  leaves and not a model cadence): `enabled` (default true), `sample_ms` (50, 1..=10000), `timeout_ms`
  (500, 1..=60000), `max_watchers` (16, 1..=256), `max_frame_bytes` (8388608: maximum decoded raw RGBA bytes per reply, and also the maximum compressed wire bytes accepted before decode).
  The host loads these settings from the checked file before startup. Omitted fields keep
  their defaults. Invalid budgets fail configuration validation, even when sampling is disabled.
  See [CONFIG.md](CONFIG.md).

## Detector algorithm (implementation policy, versioned)

`kernel/src/change.rs` is pure and has no clock, device or host dependency. Its identity is
`ALGORITHM_NAME = "hr-change-tile-v1"`, `ALGORITHM_VERSION = 1`; every `frame.change` bus event carries
both. The constants below are host policy, not contract guarantees. Changing them requires a version
bump and new evidence.

| noise_filter | RGB max-channel threshold | changed pixels per 16x16 tile | whole-frame changed pixels |
|---|---:|---:|---:|
| off | 1 | 1 | 1 |
| standard | 24 | 4 | 24 |
| strict | 48 | 8 | 96 |

RGB channels are compared against the baseline; alpha is ignored. Pixels below the channel threshold are
noise. A frame is significant only when the whole-frame floor and at least one dirty tile pass. Dirty
tiles are connected (8-neighbour); each connected hot component becomes one pixel-space bounding box.
At most eight boxes are returned; overflow boxes are unioned into the last summary box. This is one
merged `Emit` per Trigger, never one round per hotspot.

`observe(detector, frame, now_us, cursor_mask)` accepts an optional pixel-space cursor rectangle whose
pixels are excluded entirely. The host watcher currently passes `None`; standard/strict area floors
suppress small cursor noise, while off leaves any real change visible. The pure API supports an explicit
mask for a host that knows the pointer geometry.

State machine ([`ChangeDecision`]):

- First observation of an epoch is the baseline (`None`); static observations stay `None`.
- Below-threshold pixels return `Noise` and never start a round. Returning to the baseline cancels a
  pending change (A -> B -> A); short periodic flicker that returns to the baseline never settles and
  never reaches max-wait because its pending state is cancelled on each return.
- A significant changed frame starts `Pending { since, last_change }`. Motion that significantly changes
  again refreshes `last_change` (scroll and animation stay pending). A static observation does not refresh it.
- After `settle_ms` stable microseconds, the first observation past the window emits exactly once with
  `reason = settled, settled = true, forced = false` and the merged boxes, unless cooldown or max-wait applies.
- If significant change continues to `max_wait_ms` from the first change, one `Emit` is forced with
  `reason = max_wait, settled = false, forced = true`. After emission the baseline becomes the emitted
  frame; subsequent static frames are quiet. A continuing animation can start a new pending cycle after
  cooldown; the round itself is never periodic by timer.
- Emission sets `cooldown_until = now + cooldown_ms`. Changes observed inside cooldown remain one pending
  candidate (latest frame/boxes), are not dropped, and emit as soon as cooldown expires if settle/max-wait
  is satisfied. A cooldown may therefore delay a forced emission but cannot lose it.
- The **first** scene observation after host startup resets the watcher baseline. By itself it
  creates no anchor or startup round. An explicit anchor requested before discovery survives
  this reset. Later epoch/navigation/identity changes arm a fresh-epoch anchor.
- A scene epoch change resets the baseline to the first fresh-epoch frame and clears pending. Old-epoch
  frames are never compared or emitted.
- `anchor(Some(current_frame))` replaces baseline/pending and emits `reason = anchor, forced = true` even
  when pixels are static; it is an explicit one-round exception, not a pixel difference.

## Host watcher and delivery

`kernel/src/host/change_watch.rs` owns the host glue. One watcher is keyed by (feed id, feed ROI, scale):
Triggers sharing that key share one local decoded capture stream, while each subscriber keeps its own
policy and detector. With the `browser-host` codec feature (the real `hr-host` build) local sampling
requests `CaptureRequest` JPEG quality 100 — the shipped browser adapter supports `jpeg`/`png` but not
`raw` — and the host decodes that bounded JPEG to tightly packed RGBA8 before the detector (zune-jpeg;
quality 100 keeps quantization small, but JPEG is still lossy: this is decoded display RGB, not the
bit-exact RGBA8 a raw test device returns; sub-threshold subtle changes near noise limits should be
judged on those decoded pixels). Raw-only builds without `browser-host` keep requesting `raw`. The feed
ROI is converted to CSS through the current scene and the feed scale; the Bridge issues the request. A
watcher has at most one capture in flight, bounded by `capture.change.timeout_ms`. Replies for abandoned/
old tickets are ignored as `stale` (bounded 64-entry forgotten-ticket set). Before decode, decoded
`w*h*4` bytes and compressed wire bytes must each be <= `max_frame_bytes` (nonzero w/h, checked
multiplication), so decode allocation and input are bounded. A reply is rejected (no buffered pixels,
no event) for a stale epoch/generation, a format other than raw RGBA8 or JPEG, wrong raw pixel
length/JPEG decoded length or undecodable JPEG, a reported geometry/ROI that does not fit the requested
feed, or either byte budget over `max_frame_bytes`. A Reporting Device geometry is matched against the
requested region; a device that omits the optional report (RecordingDevice) is labelled with the exact
ROI the watcher requested. No reply is synthesized and no failure is turned into a frame.

Decoded RGBA8 frames (from raw replies or bounded JPEG) enter the bounded PreRoll timeline/shared frame
table through `store_watcher_frame`; they are not published to the global latest FrameStore. The `Event::FrameChange { feed, frame_seq, captured_us,
reason, bboxes, settled, forced }` is **directed** to the actual emitter: the watcher's pending item keeps
its `Handle` and subscriber configuration version. The host checks the version before each delivery
attempt, then calls the crate-private `Kernel::deliver_frame_change_to(target, event, ...)`.
Generic `Kernel::deliver(Event::FrameChange)` never broadcasts by numeric feed id (feed ids are local to
each Trigger's `capture.feeds`), and no user-visible event field can name another target. The directed
method re-checks the live generation, FrameChange source, matching own feed id and current
`VIEW`+`CAPTURE` rights; the firing branch also re-checks those rights before admission/charge. It then
goes through the ordinary admission, RPM/ring, permission, round and encoder path; a returned turn must
belong to that target. `deliver_live` encodes the latest authorized watcher frame for the round's own feed
as `PreparedBlock`; a missing/too-old/foreign frame degrades through the existing Missing/Stale path
rather than fabricating input. No fixed-rate timer is created for a FrameChange Trigger, and PreRoll does
not run a second live capture stream for it.

A `frame.change` observation event (diagnostic bus data) carries feed, frame_seq, captured_us, epoch,
reason, settled, forced, bboxes, algorithm and algorithm_version. Exactly one such `Emit` is queued per
subscriber per decision, so multi-hotspot pixel change produces one round summary and never wakes a
different Trigger on the same feed/ROI/scale. Silent model completion on a FrameChange round leaves the
instance Running (no automatic Grace confirmation for the same frame), while explicit renewal/Effects
continue under normal lifecycle rules. An `Event::FrameChange` accepted by the kernel charges its normal
fire/admission; retries for a temporarily capped/admission-refused subscriber keep one coalesced pending
event per Trigger instead of an unbounded queue. Ineligible, paused, revoked, expired, exhausted or stopped
subscribers drop queued events. Shared-watcher subscribers keep independent policy, detector, baseline, ROI,
cooldown and fire accounting; a replay/retry targets only the original emitter.

Within a batch of new directed changes the host offers higher `schedule.priority` first. Ties keep
queue order. New arrivals go behind already queued decisions. Replacing the sample for a waiting
subscriber keeps its position, so a busy producer cannot take every released slot from its peer.
This does not displace a running request. A queued refusal emits `admission.wait`
with the elapsed wait. A concurrency wait is retried on a lane release. A full model pool waits
for its actual refund or a new usable burst allowance. A reservation projection alone cannot
prove that deadline, so such a refusal remains eligible for retry. A new sample coalesced into
the same revision retains its wait. Before dispatch the host still checks the original
subscriber, revision and live permissions, and the kernel still decides admission.

Both normal and fallback `frame.change` observations carry `config_version`. A queued decision belongs
to that revision, even when an edit reuses the same feed number. If a delivery attempt sees a newer
effective revision, the host emits `change.event_discarded` with reason `config_changed`, feed,
frame_seq, config_version and current_version. It starts no round and charges no fire. This applies to
all revision changes, including edits outside the detector. A new observation under the current
revision can still fire. Coalescing within the queue continues to keep only the newest decision.

### Reading the triggering sample in a local program

A trusted `Body::Thread` entry can call `ProgramCtx::change_frame()` to inspect the exact RGBA
sample behind the directed decision. Match its `sequence` to `frame_seq` on the observation.
The Host binds a weak reference at observation time. Queuing a decision or a round does not
keep the pixel buffer alive. If the sample is gone, the method returns `None`. An entry can
skip that observation or signal that it needs a fresh one.

Each read requires the active invocation, live RUN, VIEW and CAPTURE rights, the original
configuration revision and scene generation, and an unexpired Trigger. The feed must use
device scale, a latest window and a format list including raw. The sample must match the
physical region exactly, fit both byte limits, and be fresh under the window and Trigger
validity limits. The method returns `None` if any check fails. A caller that already holds an
Arc keeps those bytes after revocation. Sending a signal with the sequence grants no access.

Ordinary captures continue to supply `latest_frame()`. Watcher samples remain in the
bounded media timeline and never replace the program publisher. A program that needs
the triggering pixels should use `change_frame()`. Delegated call frames still use
`received_frame()`. Managed workers have no new interface.

### Permissions, lifecycle and anchors

- A watcher subscriber exists only while its Trigger is live, not stopped, status is Running/PendingGrace/
  InGrace, has both `VIEW` and `CAPTURE`, its config is a valid frame_change source and its own feed exists.
  Sync runs on `Host::register`, before sampling and again at the drive tail; removing a subscriber
  discards its detector/baseline/pending; an empty watcher cancels its in-flight ticket and drops its frame
  buffer. Lost VIEW/CAPTURE, pause, stop, expiry, exhaustion, config replacement and
  `capture.change.enabled=false` therefore cause no further capture or dispatch. A Trigger not satisfying
  these conditions never creates a watcher. Dynamic `tg new/copy/reincarnate` FrameChange children receive
  their own intrinsic `VIEW|CAPTURE` bits from `instance_rights` (still independently revocable); model/
  runner/effects-created Triggers are reconciled and sampled in the same drive tail. `next_wake_us` also
  offers a bounded immediate wake for an uncovered eligible live FrameChange subscriber only when the
  cap-aware `would_admit` holds: an existing same-key watcher will survive pruning (append/update uses no
  new watcher slot), or after stale-subscriber pruning fewer than `capture.change.max_watchers` watcher
  keys remain so a new slot can be created. Permanently capped distinct-key subscribers never force
  `now+1ms`; existing watcher sample/timeout timers remain the only wakes. A slot freed by stop/revoke/
  pause/expiry is therefore picked up by the waiting capped key on the normal bounded pass without a
  spin. `watchers_capped` counts distinct active capped episodes keyed by (Trigger Handle, config version,
  watcher key): repeated register/early/tail sync passes do not inflate it; admission or leaving the
  active desired set ends the episode. A real-clock `Host::run` regression covers dynamic `tg new base`
  frame_change creation and automatic settled firing.
- `Host::estop` clears every watcher, pending capture and queued FrameChange event. Scene epoch/revision
  changes (`on_scene_changed`) cancel pending captures, clear all private baselines/candidates and queued
  events, and arm a fresh-epoch anchor. No old-epoch frame can be delivered to the new epoch.
- Device replies can arrive before the next scheduler pass. At receipt the Host checks the
  capture deadline, scene and each subscriber's live handle, expiry, permissions and revision.
  The same checks govern failed captures that might use a baseline. Revoked subscribers emit
  no new `frame.change` observation. A live peer can still use a shared reply. With no live
  subscriber the watcher skips decoding and storage. At or past the deadline the reply is
  stale. A later timely capture can still satisfy a pending anchor.
- Anchors: trusted `user_input` `click | pointerdown | dblclick | doubleclick | keydown | text | input |
  type` events arm one anchor capture/round; hover, move, scroll and wheel do not. A later scene change
  (after the first observation) arms a fresh-epoch anchor. An anchor whose capture fails can still
  use the latest current-epoch baseline. With no usable frame it emits nothing.
- Set `capture.change.voice_query_anchor` to `true` to have the Host call
  `note_change_anchor(now)` when a trusted local [voice Query](VOICE.md) starts its admitted round.
  The default is `false`. A queued Query waits for dispatch. Rejected, duplicate and redirected
  pending Queries do not request captures. Each live subscriber needs its own VIEW and CAPTURE
  and pays its usual dispatch cost. Watchers receive only the ordinary anchor signal. They can
  observe its timing but receive no transcript, utterance ID or voice authority.
  Multiple requests before a sample can coalesce. A current-epoch capture already in flight
  can supply the frame, so the image need not postdate the Query.

## Evidence and limits

`kernel/tests/change_watch.rs` drives the formal Host + RecordingDevice + ScriptedTransport: the original
9 single-Trigger cases plus r2 regressions for shared-watcher policy/ROI isolation (different ROI keys and
distinct ROI frames), a Standard subscriber not woken/charged by an Off emitter, revoked-VIEW isolation,
two emitters each exactly one round/fire, direct register wake without a step, real-clock `Host::run` with
dynamic `tg new base` frame_change sampling and settled firing, model-`tg` pause/resume/stop watcher
drop/resume, CAPTURE revocation/expiry/stop/estop, lifecycle-disabled, malformed format/size/ROI replies,
late-ticket timeout/Stale, anchor with no usable frame never fabricated, Program target frame_change,
cooldown merge, scene epoch reset and slow-in-flight capped deferred-event retry. r3 adds cap formal
regressions: `max_watchers=1` with two distinct keys keeps the uncapped watcher sampling at its normal
50ms deadline (`next_wake` >=10ms, no 1ms spin) and `watchers_capped` at exactly one across repeated
sync/tail passes; default cap 16 with 17 distinct keys admits 16 and caps exactly one; releasing a slot
by stop or VIEW revoke lets the capped key take over, drops the old watcher and does not re-inflate or
spin; multiple same-key subscribers consume no additional slot even at cap 1 and each gets one directed
round. `kernel/src/change.rs`
unit tests cover the pure state machine (static, noise/area, cursor mask, settle, max-wait, A->B->A,
scroll, cooldown, multi-hotspot, epoch, anchor, three noise tiers).

The shared-frame admission tests cover one occupied model slot, high-priority dispatch after
release, sustained shared contention, coalescing under a full RPM budget, the exact refund instant,
a new burst and VIEW revocation.
The reserved voice lane is for external voice owners.

Run `npm run test:browser -- wave2_p07_real_chrome` with local Chrome for two real adapter
cases. Both use a loopback model. One changes the page and handles a click. The second paints
only canvas pixels and checks the two settled changes without a scene revision.
The `watcher_reply` tests use a held device response and a manual clock to exercise revocation,
edits, expiry, timeout and a shared peer on the exact polling boundary.

In the original management scenario, model
`tg delete` of a derived Trigger was denied by the contract permission store (watcher drop is covered by
VIEW/CAPTURE revoke, expiry, stop, `tg stop`, estop; deletion management itself is outside this slice).
An anchor with no usable frame emits no synthetic event; the Host logs `change.frame_rejected` rather than
a separate FrameMissing bus event, and no frame/round is fabricated. These remain open for independent
review and follow-up; existing weak tests were not removed or relaxed.
