# Skydive protocol

Waterfall implements an undocumented, version-dependent ChatGPT protocol.
The [session types](../src/protocol/signaling.rs) describe the wire format.
The public Live WebRTC schema lacks Skydive’s data channel ID, desktop
capabilities and computer commands.

Media observations come from Skydive 26.1213.1002518. The task model is
inferred from the Swift metadata and code paths in Skydive 26.1217.1002610
(ChatGPT 26.1215.40051). Offline fixtures exercise that interpretation.
Live task compatibility and upstream queue cancellation remain unverified.

## Connection

1. Waterfall checks desktop access and starts an isolated `waterfall-rtc`
   worker. A session requires screen sharing, pointer and keyboard control.
2. The controller posts an authenticated offer to
   `https://chatgpt.com/realtime/sd` without following redirects. It sets
   `session.type` to `skydive` and `computer.platform` to `macos` for the
   command vocabulary. The context describes the actual Linux desktop,
   shortcuts and drawing tools.
3. Both SDP descriptions must include SCTP. If the answer echoes the
   transport type or channel ID, they must match the offer. Waterfall waits
   for `session.created` to match the session ID before sending typed input.
   Fresh sessions omit `state_snapshot` and accept a missing or zero
   `state_revision`. A restored session requires the exact saved revision.
   The command editor remains disabled until the handshake succeeds.

Skydive 26.1217.1002610 reads speed choices from the account’s
`skydive-models` configuration. Each option has an ID (such as `fast` or
`ultrafast`), a label and a separate `model` value. Waterfall sends that
value as `session.model` when configured. Leaving it blank omits the field.
Reasoning effort uses `session.computer.reasoning_effort` independently.

| Stream | Behavior |
| --- | --- |
| Screen | Send-only H.264, 90 kHz, packetization mode 1, encoded by OpenH264. |
| Audio | Opus in 20 ms frames. When both inputs are enabled, Waterfall offers a second send-only system audio track. If it is inactive, local voice detection gives the microphone priority on the shared track. |
| Commands | Ordered UTF-8 JSON on pre-negotiated SCTP stream 0 with an empty label. |

The service can send `session.created` before the worker opens stream 0.
The [SCTP patch](../patches/webrtc-sctp-reserve-stream-zero.patch) reserves
that stream before the receive loop starts. The Nix check compares the
vendored crate with the patched upstream release. Changing the channel ID
also requires reviewing this patch.

## Computer actions

Waterfall decodes all updates in a `computer.commands` batch before handling
cancellations or queuing work. Only `ready` updates execute. The session
deduplicates command IDs and requires a fresh frame before allowing input.
Repeated capture failure ends the session. Disconnect releases held keys
and buttons and clears the overlay.

- Pointer coordinates are in image pixels. The Linux backend maps `cmd` to
  Super and `spotlight` to a launcher. A held key can span batches.
- `computer.text` types into the focused application. `computer.ink` with
  the `text1` tool draws on the overlay. `annotations.clear` clears ink.
- `computer.confirm` requires explicit local approval. Denial, cancellation
  or timeout blocks subsequent actions in that batch. Frames and incoming
  channel events continue while the prompt is open.
- `computer.command.results` reports ordered command IDs, outcomes, monotonic
  timestamps in microseconds and held modifiers. Execution details stay
  local. Waterfall acknowledges `computer.hangup` before disconnecting.

The [isolated X11 test](../tests/x11_private.rs) checks real pointer and key
events, duplicate suppression and result ordering against a protocol fixture.
It cannot establish parity with every live service deployment or application.

## Submissions and tasks

A typed request uses `input.text.append` with distinct event and submission
IDs. An in-session context change uses the same message and may create or
replace a task. Waterfall matches `input.accepted` by `client_event_id`,
checks the submission ID when present and requires `inference_transport`
delivery. Acceptance says nothing about completion.

Voice, text and [external clients](control.md) share the same
[task journal](../src/tasks.rs). Waterfall assembles each `memory.update`,
checks the base revision, update ID, allocation counter, records and size,
then acknowledges the commit with `memory.updated`. An identical retry of the
latest update gets the same acknowledgment without repeating transitions.

Visibility is independent of state. A hidden task can still run. Waterfall
maps `done` with reason `success` to `completed`, other `done` records to
`stopped`, and deletions to `removed`. The success spelling is provisional.
Waterfall exposes no task resume or dismiss operation.

## Private data and recovery

Checkpoints under `$XDG_STATE_HOME/waterfall/tasks` can include sensitive
history. Each belongs to one account and member. Secondary instances and
accounts without a stable identity use memory only. The snapshot limit is
7 MiB. While work is active or queued, only the next task ID reaches disk.
Restorable snapshots include the latest retry digest.

Expired history or a rejected revision reduces the checkpoint to the
allocation counter. A revision mismatch ends the connection. A new connection
can start without that history. Signing out of a Waterfall profile or
removing it deletes its checkpoint. Waterfall never replays typed requests
or history after disconnect. Disconnecting cannot retract accepted work.

Use `--trace FILE` only when needed. Traces can contain private text. Keep
them outside the checkout. Waterfall creates files with mode `0600`, refuses
regular files accessible to other users and disables tracing on write failure
while the session continues.
