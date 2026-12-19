# Controlling Waterfall

Local apps can use `waterfall rpc` to interact with Waterfall. If you only
use Waterfall directly, leave all three switches off.

In **Preferences → Agent → RPC Access**, enable only what the client needs.

- **Observe Sessions** lets it read session status, replies and task updates.
- **Take Screenshots** lets it capture the display you’re sharing.
- **Control Sessions** lets one client at a time start and stop sessions,
  send prompts and mute the microphone. Force Stop disables this permission.

The controls show when a client is attached. Hover over the status for details.

This interface assumes cooperative programs running as the same user. Only
the user can grant permissions, approve actions or retry blocked desktop
access.

## Connect

Keep one `waterfall rpc` process open per client. Send one UTF-8 JSON-RPC 2.0
request per line of stdin, up to 65,536 bytes. Use integer or string IDs.
Omit `params` for calls without arguments. Batches and client notifications
are unsupported. Match replies by ID on stdout, where events can interleave.
Diagnostics go to stderr.

```jsonl
{"jsonrpc":"2.0","id":1,"method":"capabilities"}
{"jsonrpc":"2.0","id":2,"method":"events.subscribe"}
{"jsonrpc":"2.0","id":3,"method":"state.get"}
{"jsonrpc":"2.0","id":4,"method":"control.acquire"}
```

Subscribe before reading state if observation is enabled. Save the returned
`lease_id` and `last_force_stop`. Use that lease on the same connection.
Start from `idle` and wait for `live` before submitting work.

```jsonl
{"jsonrpc":"2.0","id":5,"method":"session.start","params":{"lease_id":"949a0118-b04f-4a6a-9a98-b34c90fe8543"}}
{"jsonrpc":"2.0","id":6,"method":"session.submit","params":{"lease_id":"949a0118-b04f-4a6a-9a98-b34c90fe8543","text":"Find the meeting time"}}
```

| Method | Access and effect |
| --- | --- |
| `capabilities` | Returns version, grants and supported task operations. The task operation list is currently empty. |
| `events.subscribe`, `state.get` | Observation. Follow events or read current state. |
| `screen.snapshot` | Screenshots. Returns a base64 JPEG from the live stream. Repeated calls can follow screen activity. |
| `control.acquire` | Control. Get an exclusive lease. |
| `control.status` | Supply a current or previous `lease_id` to check revocation and the latest Force Stop, even after control is disabled. |
| `session.start`, `session.stop` | Lease. A normal disconnect preserves the lease. |
| `session.submit`, `session.context` | Lease and `text`. Context labels a submission as instructions. It can create or replace a task. |
| `session.mute` | Lease and boolean `muted`. Only a controller that muted the session can undo its mute. |

## Track work

A receipt confirms local acceptance. Match `input.accepted` by submission ID.
Follow `task.changed` by session and task ID. Several changes can share a
revision, and a task can lack a submission ID. Only `completed` indicates
explicit success. See [task semantics](protocol.md#submissions-and-tasks).

A terminal `session.changed` identifies the session entering `idle` or
`blocked`. Failures include a category in `failure`. Details stay local.
For rejected calls, read `error.data.reason`. A full queue returns `busy`,
an incompatible phase returns `not_ready`, and a stopped worker can return
`unavailable`.

## Recover from interruption

Stop sending on `control.revoked`, a lease error or transport failure.
Local takeover, permission withdrawal and connection loss revoke control
and disconnect the session. A lease never survives a restart. An unclean
exit also resets all three grants. The app retains the last 64 revocations.

Esc twice, Ctrl+Shift+Escape, the GNOME extension’s Super+Shift+X or a
configured wake stop phrase triggers Force Stop. Control stays disabled
until the user enables it again. Observers receive `control.force_stopped`.
The affected controller receives `control.revoked` with the same stop ID
even without observation. On reconnect, compare `last_force_stop` IDs for
equality to detect a missed stop. Never replay old work under a new lease.

## Implementation

The bridge pins the session bus owner of `io.github.ToxicPine.Waterfall`.
Object `/io/github/ToxicPine/Waterfall/Control` implements
`io.github.ToxicPine.Waterfall.Control1` with method `Call(s) → s` and
directed signal `Event(s)`. Both use the same JSON messages.

Regenerate the [schema](../schemas/control-v1.json) from the
[Rust contract](../src/control/contract.rs) with
`cargo run --offline --locked --example schema > schemas/control-v1.json`.
Run `python3 scripts/test-orchestration.py` for an
[offline example](../scripts/test-orchestration.py) using a private bus,
Xvfb, synthetic frames and a mock peer.
