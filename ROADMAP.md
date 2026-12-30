# Roadmap

[中文方向与验收](docs/checkpoints/2026-12-29-trigger-directions.md) · [Design principles](docs/PHILOSOPHY.md) · [Testing guide](docs/TESTING.md)

**Give each Trigger the same lifecycle across sensors, models and devices.** A user should be able to choose a browser, replace a remote vision call with a local detector or install a long-running agent without giving up cancellation, permissions or receipts. This is an early alpha. The [public baseline](docs/BASELINE.md) describes the initial release. The checks below distinguish existing paths from proposed work.

## One scenario for contributors

Run a watcher on changing frames alongside an ordered task. Let the watcher use a local program and publish an event. Edit the watcher, revoke an output grant while work waits, then interrupt it at higher priority. Check what the next request actually contains, which effects reached the device and how cancellation settled. Old results must not overwrite the edit or replay an action. The ordered task must keep making progress.

Start with the [watcher regression](kernel/tests/change_watch.rs). Reuse its expectations as devices and models change. First exercise new inputs and actions in isolated fixtures. Independent isolation checks are still required before running untrusted code.

## Build the interfaces first

| Area | What can be exercised now | Next contribution and acceptance check |
| --- | --- | --- |
| Browser | Choose `device.channel`, `device.viewport` and `device.device_scale_factor` in the [host configuration](docs/CONFIG.md). The [Ring 2 check](docs/TESTING.md) reports the requested channel and the product and version that launched. Chrome and Edge both use the Chromium adapter. | Bring a second engine through the same fixture. Report unsupported operations before dispatch. Compare scene invalidation, coordinates and action receipts across implementations. |
| Desktop | The [stdio device](desktop/README.md) exercises pointer and keyboard actions, refusals and releases in memory. A separate [Windows check](kernel/examples/desktop_window.rs) observes a hidden window it owns. | Verify native input separately. Test focus changes, display scaling, interrupted drags and emergency release in a controlled window. Check that held input cannot spill into a new window. |
| Screen and image APIs | [Active vision](docs/ACTIVE-VISION.md) can change the next request. There are [nine image encodings](docs/ENCODINGS.md), a capture budget and [model routes](docs/TRANSPORT.md). | Vary the frame window, rate, region, encoding and image count at runtime. Check the actual payload and its cost after an edit, including the case where a route can only accept text. Keep provider-specific encoding behind the transport interface. |
| Audio and video | A [local WAV exercise](docs/AUDIO-FORMAL-REQUEST.md) stages audio into a scripted request. [Voice tests](kernel/tests/voice_control.rs) check queued transcripts when the recipient changes. Temporal images represent motion for image-capable models. | Deliver timestamped streaming speech recognition and adaptive image sequences first. Test interruption, partial transcripts, stale frames, consent and bounded queues. Track native audio and video support per endpoint. |
| Local specialists | [Programs](kernel/src/host/program.rs) and [models](kernel/src/transport/mod.rs) are Trigger targets. A [program can read frames](kernel/tests/w7_program_frames.rs) and [signal a short-horizon motion estimate](kernel/examples/motion_sensor/main.rs) to a second Trigger. | Compare forecasts with fresh measurements on real workloads. Connect a local OCR or object detector to a downstream Trigger. Verify provenance, revocation, cancellation and late results. Compare task success, latency, CPU, memory and remote token use. Apply this pattern to speech, vision, external memory and specialist engines such as a Go player. |

**DeepSeek check.** The [official preset](kernel/src/transport/request.rs) selects the Responses endpoint. The [HTTP fixture](kernel/tests/http_image_delivery.rs) records serialized `input_image` parts offline with a substituted endpoint. The [provider's vision guide](https://api-docs.deepseek.com/guides/vision/) documents this format for `deepseek-flash`. Keep a separate result for a live model and account. Real-provider tests require explicit authorization and a spending limit. Contributions need no paid calls.

## Compose agents on the same runtime

Run `npm run test:infra` from the repository root with the [test prerequisites](docs/TESTING.md). It exercises the three examples below and the [Trigger integration tests](kernel/tests/trigger_wiring.rs). Check that an ordered program receives its own receipts while a streaming Supervisor occupies the only model slot. When a program Trigger switches to a model, verify the prompt on its first model turn. Compare [rewind after restart](kernel/tests/trigger_wiring/rewind.rs) with uninterrupted execution.

- **Long tasks and real-time work.** The [composable harness](kernel/examples/composable_harness.rs) processes messages during a scripted draft with or without Ring 1 and Ring 2 reactions. The application rolls back a partial installation on a slot conflict. Its `unload_both_reactions_while_drafting` test removes both reactions while the draft continues. Next, make SuperAgent and SkyDive-style layers independently installable across applications. Check competing subscriptions, grants and priority before starting work.
- **Context and handoffs.** The [offline comparison](kernel/examples/compare_context_policies.rs) evaluates append-only history, a fixed summary and streaming incremental context editing (SICE). Check the saved [CachePoint](kernel/src/prompt.rs), the actual next input and the edit receipt. Short edits can cost more bytes than keeping the old messages. Measure provider reuse separately using actual receipts. Extend the [durable handoff tests](kernel/tests/notice_tests/handoff.rs) to bounded delegation across agents.
- **Harness experiments for recursive self-improvement (RSI).** The [program trial](kernel/examples/evaluate_program_routes.rs) compares pinned programs on synthetic held-out cases and confirms rollback through the same Trigger. Next, evaluate generated Trigger, program and model choices over multiple rounds with independent tasks and explicit cost budgets.
- **Research tracks.** Start with the [synthetic motion and sound judge](research/duplex/README.md). It exercises a learned policy and a direct algorithm through the same Trigger and recording device. Compare a small family of full-duplex audiovisual decision models, roughly 1B to 8B parameters, against the speech-to-text and image baseline. Measure interruption and wrong actions alongside latency. For embodied tasks, begin with simulated sensors and actuators, explicit units, deadlines, stop behavior and acknowledgements. Training and hardware deployment each require their own evaluation.

## Portability and performance

Share fixtures across Windows and Linux, x86 and Arm. Report the exact target, enabled features and observed failure. Add RISC-V and other systems as runners become available. Keep a portable user-space path. Consider moving work into the OS only after profiling a concrete bottleneck and comparing privilege, isolation, recovery and maintenance costs.

Keep the keyless example, cold browser start, nonzero host clocks, slow capture and delayed navigation reproducible. Preserve stale-scene refusals. **Eight repeated images are a regression workload.** The controlled research target remains P99 below 1 ms including serialization and completion. Report dynamic input, cache misses, cleanup and archive costs separately.

Compare light and heavy tasks on matched arrivals, including sustained load. Report completed and rejected work by class, longest wait, frame age, cancellation, CPU, memory, P50/P95/P99/P99.9, maxima and failures. Use 10,000 observations per configuration, five runs and a longer stability run before making a performance claim. Record the clock and the start and end events for each interval.

[Starter tasks](CONTRIBUTING.md#starter-tasks) · [Small offline checks](docs/checkpoints/2026-12-29-trigger-directions.md#离线复核)
