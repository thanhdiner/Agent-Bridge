# Execution engine · dev only

The default build has no batch entry point. Use `cargo check --locked --features dev-execution` and targeted debug tests. The opt-in build exposes `execute` on stdio. Shared also requires an empty file named `execution.dev` next to the **isolated dev** pairing store. Tests create their own loopback listener, issuer, credentials and store. Keep the live store, CF tunnel, installed binaries and service processes untouched.

Shared adds one destructive, open-world MCP tool to the authorized catalog. There are 30 desktop and 25 additional owner-dev definitions. Use top-level uiSession:true for a [managed UI batch](ui-sessions.md). Manual session IDs and explicit session_begin/session_end stay outside execute. Each request binds one device, the original grant and a private input session. Shared authorizes all named native actions and probes against the selected device before dispatch, including conditional branches. One denied tool rejects the entire plan. The Windows Agent resolves refs and runs each selected action through the native single-call validator and executor. OAuth scope, PIN binding, role, device preset, Full Access, command validation, capture permissions and dispatch authorization continue to apply. Stdio uses the same local validator, aliases and Agent executor as single calls. The two device discovery methods are Shared-only.

## Example arguments

```json
{
  "timeoutMs": 12000,
  "steps": [
    {"id":"info","tool":"fs_stat","args":{"path":"C:/sandbox/note.txt"}},
    {"id":"read","tool":"fs_read","args":{"path":"C:/sandbox/note.txt"},
     "when":{"ref":"info/exists","equals":true}},
    {"id":"copyText","tool":"fs_write",
     "when":{"ref":"info/exists","equals":true},
     "args":{"path":"C:/sandbox/output.txt","createIfMissing":true,
             "content":{"$ref":"read/content"}},
     "timeoutMs":3000,
     "wait":{"mode":"until","probe":{"tool":"fs_stat","args":{"path":"C:/sandbox/output.txt"}},
             "pointer":"/exists","equals":true}},
    {"id":"missing","tool":"fs_list","args":{"path":"C:/sandbox"},
     "when":{"ref":"info/exists","equals":true,"not":true}}
  ]
}
```

Use optional top-level `deviceId` on Shared. Step IDs have 1–48 ASCII letters, digits, dashes or underscores. A reference is an earlier successful ID followed by a JSON pointer into its data. A reference replaces a complete value and preserves its JSON type. Neither refs nor conditions can read image bytes or private input tokens. A skipped step has no data. A missing reference fails the step. A false condition skips it. Complementary conditions implement two branches.

## Parallel reads

Consecutive `parallel:true` steps form a group of up to four unconditional reads without refs or waits. A fifth consecutive member rejects the plan. All siblings finish before the next group starts. Results retain input order. Failure stops later groups. A running sibling may still complete.

- Both probes and groups accept `fs_read`, `fs_read_range`, `fs_stat`, `fs_batch_stat`, `fs_list`, `window_list`, `ui_find`, `powershell_status` and Shared `device_status`.
- Groups additionally accept `fs_batch_read`, `fs_tree`, `fs_search`, `fs_search_context` and `ui_tree`. These heavier reads cannot serve as polling probes.
- The agent has four operation permits shared across requests. File reads use a shared lock. File mutations, UI Automation and PowerShell launches take the exclusive lock. A synchronous script holds it through execution. Background processes can outlive the lock. Grouping UI reads can overlap waiting but the native UI calls remain serialized. Never mark clipboard, mouse, keyboard, window changes, PowerShell launch, cancellation or filesystem writes parallel.
- The engine cannot isolate changes made by other applications or background jobs. Use hashes and explicit state checks when an operation depends on an earlier observation.

## Batch confirmation

Set top-level `requestConfirmation` to true for a batch containing `fs_delete`, `fs_rmdir`, `fs_move`, `fs_copy`, `powershell_exec`, `powershell_exec_visible`, `powershell_start`, `clipboard_read` or `clipboard_write`. It can also be used voluntarily. Omitting it for a sensitive action without full owner preapproval returns `CONFIRMATION_REQUIRED`, including conditional actions.

```json
{
  "requestConfirmation": true,
  "timeoutMs": 90000,
  "steps": [
    {"id":"inspect","tool":"powershell_exec","args":{"workingDirectory":"C:/sandbox","script":"Get-ChildItem -Name"}},
    {"id":"backup","tool":"fs_copy","args":{"path":"C:/sandbox/note.txt","destination":"C:/sandbox/note-copy.txt","overwrite":false}}
  ]
}
```

Shared checks authorization for the selected device and all branches and probes. It evaluates the [owner policy](owner-trusted.md) only for the owner. Preapproval requires execute and every tool and probe in the batch. The policy cannot override a host confirmation requirement. Without preapproval, review the full plan on the requesting client. No dialog runs on the paired PC.

Shared uses the MCP 2026-07-28 input_required response with a form. The host must display the complete message, collect an explicit approval and retry the identical tools/call with requestState and inputResponses at the protocol level. The single-use state expires in 120 seconds. The server binds it to the authenticated session, device, account, authorization context and plan. A token refresh, changed plan or changed authorization requires a new review. The server relies on the authenticated client to collect the human decision. The requestConfirmation argument requests a policy check, and cannot grant consent. Stdio supports the same modern protocol or negotiated legacy form elicitation. Shared HTTP clients without the required protocol must use separate reviewed tool calls or a compatible host. No fallback accepts a model-supplied confirmation boolean.

The review text is capped at 2400 UTF-16 units. The batch execution clock starts on the authorized call. Do not put secrets in arguments. Grant and runtime checks still apply to each step.

Use literal arguments for confirmed mutations and clipboard calls. The one exception is powershell_cancel with a sessionId reference to the exact /sessionId output of the earlier powershell_start step. Read-only refs are resolved and checked at execution. List account devices separately. After `powershell_start` only status and cancellation steps are supported. For sequential work use `powershell_exec`. Existing process, UAC, workspace, PID, hash and clipboard checks still apply. The review approves the plan only. Runtime checks can still fail after earlier steps have run. External providers, pairing, sharing changes and nested batches remain unavailable.

## Waits and results

| Mode | Parameters and completion |
| --- | --- |
| none | Default. Return after the tool finishes. |
| fixed | Sleep for positive `ms` under both deadlines. |
| until | Probe immediately. Match `pointer` against non-null `equals` using JSON equality. The empty pointer selects the complete result. |
| stable | Require the selected value to stay equal across samples for `ms` (default 150). Optional `equals` further restricts the value. |
| event, auto | Use the local PowerShell completion watch for `powershell_status` with pointer `/state`. Subscribe before reading and verify on wake. Shared now uses the same Windows Agent completion source. Other probes fall back to local polling. Auto without a probe completes with the action. |

Use [ui_find](shared-ui.md) as a wait probe for controls. Clipboard operations require batch confirmation and retain their sequence checks.

Polling sleeps 10, 20, 40, 80, 160, 320, then up to 500 ms between checks, with a maximum of 128 probes per step. Errors propagate immediately. A completed action and the last observation survive a failed wait. A timeout or cancellation can leave the effect of an already dispatched command unknown. Inspect state before taking further action. There is no automatic retry or transactional undo.

The response contains ordered `steps`, `ok`, `calls` (including probes), `images` and `elapsedMs`. Each row gives status, counts, optional data, observation, error and zero-based image index among MCP image blocks. An error stops subsequent groups. Completed siblings of a failed parallel read are reported. MCP progress uses a supplied progress token after each step or group when the transport supports notifications. Cancellation follows the request token or future drop. There is no persistent job registry.

The input lane covers the whole plan for batches containing desktop writes. Singles use the same process-local device lane. Local session drop invalidates held inputs. Shared also locks the device at dispatch. Cancelling or dropping the agent job releases its private session. Action screenshots default to off for intermediate steps. Explicit verification screenshots and `autoScreenshot` modes are retained. Only the final listed step inherits the device preference when supported. A skipped final step causes no extra capture. A final action image precedes its wait. Use an explicit screenshot step after a wait to verify the settled state.

Limits are 8 active batches per process, 32 steps, 256 KiB serialized input and expanded arguments per call, 8 MiB combined result data and images before MCP framing, 3 explicit captures plus possible final feedback, 10 s default / 60 s maximum per step, 30 s default / 120 s maximum per batch. Native quotas still apply. Result size checks happen after dispatch. Output truncation does not roll back writes.

## One round trip on Shared

Both dev binaries need the feature. A native plan uses one authenticated SignalR ReceiveCommand with commandType `ExecutionBatchV1` and one SubmitResult. Unsupported agents fail without replay. The response transports structured data once and returns permitted image blocks separately. Gateway-only discovery plans stay local. In a mixed plan the agent knows its own online status and receives no account device list. Shared fills successful device_list rows on return. References to device_list are limited to discovery-only plans.

The gateway binds the original grant, OAuth scope, PIN, device, preset, capture permission and expiry. The agent checks the exact authorized tool set, active lease, absolute deadline, token expiration and local Full Access for every action and wait probe. The original window, process and workspace guards apply after reference substitution. Keep dev clocks synchronized for absolute deadlines.

The gateway checks live authorization before dispatch, about every 50 ms during execution and again before returning data. Cancellation or revocation sends a one-way CancelBatch. Long batches use one-way renewals about every 400 ms, expiring after 1500 ms without a renewal. Progress, when requested, is one-way and best effort. These frames have no application-level acknowledgements. A revocation can race with a step during the monitoring interval or network transit. A command already handed to a blocking executor may complete. No synchronous remote reauthorization occurs between steps.

## Rollback

Remove only the dev store's `execution.dev` marker to hide and disable Shared batches on subsequent requests. Refresh the dev client catalog. Omit the feature to restore the default binary behavior. Neither path migrates device data or changes OAuth, the Shared route or tunnel configuration.


## Reproduction

Run from the Rust checkout on Windows. No live service is needed.

```powershell
cargo check --locked
cargo check --locked --features dev-execution
cargo test --locked --features dev-execution --bin agentbridge -- execution:: owner_dev_catalog_is_device_and_scope_bound shared_input_sessions_are_private_and_scoped desktop_only_catalog_reload owner_dev_pin_requires_new_consent shared_gateway_pairs_calls_reconnects_and_revokes_over_loopback input_sessions_cancel_on_dropped_request_and_revocation input_queued_down_is_fenced_on_cancel_and_release_all desktop::holds::tests::lease_ feedback_preserves_action --test-threads=1
cargo test --locked --features dev-execution --bin agentbridge -- execution::tests::benchmark_direct shared::tests::execution::benchmark_loopback --ignored --nocapture --test-threads=1
```

The isolated transport benchmark uses a temporary issuer, transient pairing, the Rust Shared gateway, a real WebSocket agent session, and a sandboxed 4096-byte fixture. It confirms 52 baseline tools before enabling the batch marker. It alternates four single fs_stat operations with one four-step batch. The agent counts command, result, cancellation and renewal frames. The worker has no desktop access.

The optional desktop test runs in-process on an interactive Windows desktop with a unique AGENTBRIDGE_DEV_DATA_DIR. It uses a temporary foreground Win32 checkbox and verifies that three guarded clicks toggle its state. It compares three window screenshots, a final-only screenshot, and a batch with one final window screenshot. The timed interval includes response serialization. No desktop data goes to the transport benchmark.

The separately gated Cloudflare test uses a temporary Quick Tunnel to a private random route with two fixed operations. It accepts no tool arguments. Only the synthetic request selector and synthetic results cross Cloudflare. The fixture gateway, OAuth test tokens and worker socket stay local. This measures the public HTTP leg plus a local adapter, OAuth, Shared and worker processing. It does not measure a production hostname, a remote worker tunnel or client model latency.

```powershell
$env:AGENTBRIDGE_DEV_DATA_DIR = Join-Path $env:TEMP ([guid]::NewGuid().ToString())
cargo test --locked --features dev-execution --bin agentbridge -- benchmark_execution_checkbox --ignored --nocapture --test-threads=1
$env:AGENTBRIDGE_CF_SYNTHETIC = "1"
cargo test --locked --features dev-execution --bin agentbridge -- benchmark_cloudflare --ignored --nocapture --test-threads=1
```

## Earlier Windows debug measurements

Timing covers a whole sequence. Percentiles use nearest rank. Transport measurements discard three warm-up pairs and alternate the order of baseline and batch. The single-call path is the existing preset implementation on the same dev binary. All 44 catalog definitions are compared separately. The benchmark exercises representative operations, not all 44 actions. Counters are recorded in the Windows Agent session itself.

| Workload | Samples per variant | Single p50 / p95 (ms) | Batch p50 / p95 (ms) | Client requests | Agent commands / replies per sequence | PNGs |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Shared loopback, four fs_stat | 50 | 23.218 / 26.933 | 10.459 / 12.622 | 4 → 1 | 4/4 → 1/1 | 0 → 0 |
| Cloudflare Quick Tunnel, four fs_stat | 20 | 334.321 / 366.703 | 88.049 / 111.421 | 4 → 1 | 4/4 → 1/1 | 0 → 0 |
| Direct Win32, three clicks with every single captured | 20 | 261.939 / 268.668 | 136.746 / 138.280 | In process | 0/0 → 0/0 | 3 → 1 |
| Direct Win32, three clicks with final capture only | 20 | 135.859 / 144.924 | 136.746 / 138.280 | In process | 0/0 → 0/0 | 1 → 1 |

The successful transport runs had zero sample errors, cancellations or renewals. Loopback recorded 200 commands and 200 replies for singles versus 50 and 50 for batches. Cloudflare recorded 80 and 80 versus 20 and 20. A first tunnel attempt failed during DNS provisioning before sampling. The test now waits for public DNS, resolving the generated test hostname via DNS over HTTPS only inside its own client. TLS hostname verification and cf-ray checks stay enabled. The test child process was stopped.

The direct desktop test rotated three configurations over 22 rounds, discarding two warm-ups. Average serialized response sizes were 83,791 bytes for three single captures, 30,221 for singles with final capture only and 30,552 for the batch. All timed checkbox sequences succeeded. The separate wrong-PID case returned SCREEN_FOREGROUND_MISMATCH after one attempted action and the checkbox stayed unchanged. The first test version expected the window-click error code, corrected to the existing screen-click code.

A real-agent regression combined discovery, stat, guarded write, read probe and stale-hash failure within one command and one result. The timeout case hit the agent deadline before a separate cancel frame was needed. Revoking access mid-wait produced one CancelBatch. Neither test created the forbidden late directory. A separate 700 ms wait verified renewal and successful completion. No cancellation latency distribution was measured.

## Release candidate verification · 2026-12-24

The only added MCP name is `execute`. A restricted PIN with the desktop-only consent stays at 30 even with the marker. The owner-dev preset requires its existing permissions, a full-scope token and the marker for 56. Removing the marker blocks new batches and invalidates an in-flight lease. Stdio discovery is controlled by the Cargo feature alone.

The Snap Layout test uses the real Windows desktop. Run `snap_layout_fixture` and `benchmark_execution_checkbox` individually with the ignored-test filter in an idle interactive session with private dev data. A synthetic window opens WIN+Z, verifies the actual Explorer foreground and tries an incorrect target before exercising focus recovery, explicit shell input and Escape. Recovery requires the original HWND and process/thread identity, the recognized foreground, the same input desktop, no newer input and no held keys. Unrelated Explorer surfaces do not establish a Snap target.

The isolated PIN test issuer accepted Codex CLI 0.180.0 with public client authentication, literal loopback IP, dynamic port and /callback. The alternate /callback/<12 URL-safe characters> form was also observed with a discovery stub. Registration binds the literal host and complete path, authorization may change only the port and code redemption checks the exact authorization redirect. The normal S256, resource, PIN and scope checks apply. The CLI tests used synthetic grants. The AGY callback remains exactly https://antigravity.google/oauth-callback. No installed service or production PIN was used.

For the transport-only benchmark run `benchmark_cloudflare` with `AGENTBRIDGE_CF_SYNTHETIC=1`, the feature and ignored-test filter. This now measures three synthetic desktop steps instead of the earlier file workload. A private test agent substitutes hidden Win32 controls for physical input, sets and verifies their checkbox state, renders each requested 960x540 frame with WM_PRINTCLIENT into an isolated bitmap and encodes a real PNG. The only exposed routes use a random path and fixed requests. The client never supplies a command, argument, path or credential. No screen fallback exists. Single calls request a frame after every step. The batch explicitly requests the final frame. Timing includes the HTTPS relay, local authenticated MCP, Shared and the real Windows agent socket, plus response validation. Byte counts are reserialized MCP result bodies and decoded PNG bytes, excluding transport framing. The synthetic click path does not measure physical input or foreground guards.

### Measured sequences

Each row uses 20 timed sequences after warmup. Times are milliseconds. Response and PNG sizes are arithmetic means per sequence in bytes. The Cloudflare relay returns only the call result. Its HTTP request is empty, so these sizes exclude MCP request JSON and network overhead. Local Win32 calls use the same real executor and validation without the network.

| Path | Client calls / agent round trips | PNGs | Mean result bytes | Mean PNG bytes | p50 | p95 | Errors |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |
| Direct, single calls with all frames | 3 local / 0 | 3 | 90811 | n/a | 264.464 | 267.710 | 0 |
| Direct, single calls with final frame | 3 local / 0 | 1 | 32556 | n/a | 141.600 | 146.111 | 0 |
| Direct, execute | 1 local / 0 | 1 | 32888 | n/a | 143.092 | 152.447 | 0 |
| CF final, single calls with all frames | 3 / 3 | 3 | 57204 | 42291 | 494.512 | 528.934 | 0 |
| CF final, execute | 1 / 1 | 1 | 19658 | 14097 | 169.799 | 207.087 | 0 |

The first complete CF run observed 60 commands and replies for singles, 20 for execute and no renewals or cancellations in timed samples. The separate 150 ms deadline returned BATCH_TIMEOUT in 227 ms with no cancel frame. Removing the dev marker during the wait returned FORBIDDEN in 230 ms and emitted one CancelBatch. Neither case created the late directory. These are single observations. The baseline exercises one existing desktop tool three times. Catalog equality covers all 44 definitions. The difference in CF latency includes both fewer requests and fewer frames. Direct calls with the same one-frame policy were slightly faster than execute. Two setup attempts were discarded before timing because a hidden top-level button did not toggle via BM_CLICK and PrintWindow could not render it.

### Cancellation on Shared HTTP

Do not depend on closing a client connection to stop work behind a proxy. In the disconnect experiment the tunnel continued serving the request. The agent received two renewals, no cancellation and completed the delayed temporary-directory operation. A client that needs to stop a live batch must send a separate authenticated POST to the same MCP resource using the same bearer and the original JSON-RPC request ID. Use a unique request ID per call. The notification has no top-level ID.

```json
{"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":"cf-pending"}}
```

The gateway processes this notification only after normal HTTP checks. It matches a live execute request by gateway, bearer fingerprint and typed request ID, keeping up to 64 active registrations and rejecting duplicates. No new tool is involved. The 202 acknowledgement alone cannot prove the request was found or stopped. Check the request result and device state before deciding on any further write. Cancellation cannot undo already-issued input or an in-flight OS operation. Keep an explicit batch deadline for clients that cannot deliver a cancellation notification.

Final Cloudflare run after the cancellation fix, 20 pairs with zero measured errors. Both a Rust build and network variation may affect wall-clock results. The first run before the fix measured single calls at 432.308/452.251 ms and execute at 156.057/171.120 ms. A separate tunnel failed during provisioning before collecting samples. The table above uses the final run, including slower observations.

| Final Cloudflare case | Wall time (ms) | Commands / replies / cancel / renew | Late writes |
| --- | ---: | --- | ---: |
| Explicit notification | 194 after notification, 400 total | 1 / 1 / 1 / 0 | 0 |
| 150 ms deadline | 247 | 1 / 1 / 0 / 0 | 0 |
| Revoke execution.dev | 343 | 1 / 1 / 1 / 0 | 0 |

The cancellation scenario uses an extra HTTPS request to a fixed test route. The flag removal is a local capability revocation in the lab, not a production OAuth revocation. All three are individual observations. The authenticated loopback test checks that a second token cannot cancel a live request. A real Codex login token on /pin/mcp also cancelled an offline device-list wait with a numeric request ID, returning COMMAND_CANCELLED at step level. The remote batch case returns COMMAND_CANCELLED at the top level.
