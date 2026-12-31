# Browser and desktop capability matrix

This document is the single index for the current browser and desktop device
paths. The wire contract is [ADAPTER-PROTOCOL.md](ADAPTER-PROTOCOL.md). A
device capability never grants a Trigger right. Host authorization, scene
freshness and release handling remain in the Rust bridge.

## Implementations

| Adapter | Runtime and entry point | Intended use | Current status | Explicit refusal or boundary |
| --- | --- | --- | --- | --- |
| Chromium browser | `browser/adapter.mjs`, Playwright Chromium/CDP | Default `device.kind=browser`; Chrome, Edge and other installed Chromium channels | Browser-free scene/capture/panel contracts run in the default CI path. Live Chromium suites and the Host path are available when a browser is installed. Reports the actual engine in `hello.caps.engine` | An unavailable channel or browser launch failure stops startup. Unsupported operations are refused from `hello.caps.ops` before dispatch. |
| Firefox browser | `browser/firefox-adapter.mjs`, Playwright Firefox | Explicitly selected, controlled fixture or allowlisted source | Adapter suite is separate and direct protocol support is documented. Host Job integration is not accepted yet. | Only `--channel firefox` is accepted. Main-world execution is not an isolation boundary. Windows Host Job startup still has an open compatibility issue in [#717](https://github.com/s772Au/HyperReactor/issues/717). Do not claim Host end-to-end support until an x86 Windows Job-in/out comparison passes. |
| Synthetic desktop | `desktop/adapter.mjs` | Deterministic protocol and Host cleanup tests without OS input, screen access or a browser | Supported in the default desktop test and `scoped_desktop` example | It has no native window, screen capture, object discovery or network target. Those requests return `unsupported_op` or are refused by the Host capability check. |
| Native Windows desktop | `desktop/native/adapter.mjs` plus the helper | Explicit opt-in Win32 deployment checks for a uniquely identified window | Protocol tests are offline. Native tests require Windows, an exclusive desktop session and `HRT_TEST_NATIVE_DESKTOP=1` | It does not accept a browser URL or DOM operations. Target lookup, screen capture and SendInput failures are typed adapter refusals. Never run the opt-in suite on a user's active desktop session. |
| Custom stdio device | Any operator-selected executable implementing `hyperreactor-adapter/1` | Future browsers, robots and other devices | Supported as a protocol boundary. The host uses the same `hello.caps` preflight and receipt lifecycle | The executable and arguments are operator configuration. Missing capabilities are refused before dispatch. The host does not infer support from a device name. |

## Capability surface

| Capability | Chromium | Firefox | Synthetic desktop | Native Windows desktop |
| --- | --- | --- | --- | --- |
| scene and epoch/revision | yes | yes, with the Firefox main-world limitation | yes, synthetic | yes, native window observation |
| keyboard and pointer actions | yes | yes | yes, synthetic state | yes, SendInput-backed |
| DOM candidates and restricted eval | yes | yes, main world only | no, `unsupported_op` | no, `unsupported_op` |
| JPEG/PNG capture | yes | yes | no, `unsupported_op` | yes, CopyFromScreen-backed |
| dynamic screen/window geometry | browser viewport | browser viewport | fixed synthetic geometry | sampled Win32 geometry and DPI |
| external user-input events | adapter-dependent | not proven in headless suite | synthetic only | native path is opt-in and environment-dependent |
| Windows Host Job end-to-end | verified for Chromium path | open in #717 | not applicable | the stdio Job path is the deployment boundary |

The Host bridge reads `hello.caps.ops` once per device session. A non-empty
capability list is enforced before an action is sent. `release` and emergency
stop remain available for cleanup even when an action is absent from the list.
An `act` that is rejected before device dispatch is `rejected`; a request sent
before a device closes may be `uncertain` and is never replayed automatically.

## Configuration and process lifecycle

- `device.adapter`, local `device.url`, `device.user_data_dir` and
  `device.allow_roots` resolve against the configuration directory.
- A bare `device.node` such as `node` uses the operating-system PATH. An
  explicit relative or absolute `device.node` path resolves from the
  configuration directory. This is enforced by `browser_command` and covered
  by the Host preparation test in PR #746.
- Windows stdio devices, including browser Node adapters, are placed in a
  kill-on-close Job. The Job is not configured for breakaway. This preserves
  process-tree cleanup while Firefox compatibility is being investigated.
- Managed program build directories are host-owned and removed when their
  service stops. A retained caller-owned path still needs the lifecycle
  contract tracked by [#738](https://github.com/s772Au/HyperReactor/issues/738).

## Reproducible checks

```powershell
# Chromium browser adapter protocol checks (headless Chrome)
node --test browser/adapter.test.mjs

# Direct Firefox adapter, only when the Playwright Firefox cache is installed
npm run test:firefox

# Synthetic desktop and Host cleanup path
npm run test:desktop

# Native Win32 deployment check, on an exclusive Windows session only
$env:HRT_TEST_NATIVE_DESKTOP = '1'
node --test desktop/native/native.test.mjs
```

The Firefox command is intentionally separate from the default suite. A direct
adapter pass does not establish that Firefox can run under the Windows Host Job.
That boundary requires a matched Job-outside and Job-inside run with the same
Node, Playwright and Firefox versions, plus an exit and leftover-process check.
