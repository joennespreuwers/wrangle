# The Wrangle daemon API

**Version 1.2.0.** Frozen since 1.0.0: it only grows. Offloads run in the Wrangle daemon, `wrangled`.
The `wrangle` CLI and the macOS app are both clients of this API, and so can
your own scripts and tools. Anything a client can do, it does through this
API.

The machine-readable definition is
[`api/wrangle-api.schema.json`](../api/wrangle-api.schema.json) (JSON Schema
2020-12). This document explains how to use it. If the two disagree, the
schema is right.

## Compatibility promise

From 1.0.0 on, the API changes **only additively** within a major version:

- New methods, new event types, new optional fields, and new values of
  existing enums can be added.
- Nothing is removed or renamed. No field changes type. No optional field
  becomes required.

CI enforces this. It compares the generated schema with every frozen version
in [`api/frozen/`](../api/frozen/) and fails on any change that is not
additive.

So clients **must**:

- ignore fields they don't know;
- ignore event types they don't know (the Swift types decode them as
  `.unrecognized`);
- accept enum values they don't know.

### Versions

`api.hello` returns the daemon's API version. A method the daemon doesn't
have yet fails with `METHOD_NOT_FOUND` (-32601).

| Version | Wrangle | Added |
|---|---|---|
| 1.0.0 | 0.2.0 | The first frozen version. |
| 1.1.0 | 0.3.0 | `verify.cancel` and the verify state `cancelled`; `card_name` in `OffloadRequest` and `JobReport`; the `slow_drive` warning; the refusal `bad_card_name`; the device kind `virtual_disk`. |
| 1.2.0 | 0.3.1 | `job.resume` takes `ResumeParams`: `source` and `moved_destinations` for a card or drive that is mounted at another path now (a `JobRef` is still valid). The warnings `empty_source` and `special_files_skipped`; the refusal `unrecordable_names`. |
| 1.3.0 | 0.4.0 | `selection` in `OffloadRequest` and `JobReport`: copy single files or folders of a source. |

## Connecting

**Transport**

JSON-RPC 2.0 over a local socket. Each message is one JSON object on one
line, ending with `\n`. A line may be at most 4 MiB: the daemon answers a
longer one with an error and closes the connection. A line that is not
UTF-8 gets a `PARSE_ERROR` reply, and the connection stays open. A request
with `"id": null` gets a reply with `"id": null`; only a request without an
`id` is a notification (no reply).

| OS | Address |
|---|---|
| macOS | `~/Library/Application Support/Wrangle/run/wrangled.sock` |
| Linux | `$XDG_RUNTIME_DIR/wrangle/wrangled.sock`, else `~/.local/share/wrangle/run/wrangled.sock` |
| Windows | `\\.\pipe\wrangled-<USERNAME>-<16 hex digits>`; the hex is the FNV-1a 64 hash of the data folder path |

**Access and isolation**

- Only the user who started the daemon can connect. On Unix this is
  enforced by a 0700 folder and a 0600 socket. On Windows it is enforced by
  a pipe ACL that grants the owner and SYSTEM only.
- With `WRANGLE_HOME` set, the data folder is `$WRANGLE_HOME` and the socket
  is `$WRANGLE_HOME/run/wrangled.sock`. This gives a separate daemon, which
  is useful for tests.
- One daemon runs per data folder. It holds `wrangled.lock` in that folder.

**Starting**

- The CLI starts `wrangled` when none is running. The daemon exits after 10
  minutes with no jobs and no clients.
- `wrangle daemon install` makes it a login item instead (launchd or
  systemd).
- The daemon writes its own log to `wrangled.log` in the data folder.

### Handshake

The first call on every connection must be `api.hello`:

```json
{"jsonrpc":"2.0","id":1,"method":"api.hello","params":{"client":"my-tool 0.3","api_version":"1.0.0"}}
{"jsonrpc":"2.0","id":1,"result":{"api_version":"1.2.0","daemon_version":"0.3.3","pid":4242,"data_dir":"/Users/me/Library/Application Support/Wrangle"}}
```

The call fails with `VERSION_MISMATCH` (-32003) when the major versions
differ. Any other method called before the handshake also fails with
`VERSION_MISMATCH`.

## Methods

| Method | Params | Result | |
|---|---|---|---|
| `api.hello` | HelloParams | Hello | Handshake; the first call on every connection. |
| `daemon.status` | Empty | DaemonStatus | Daemon version, uptime, active jobs, clients. |
| `daemon.shutdown` | ShutdownParams | Empty | Stop the daemon. Refused (`BUSY`) while jobs or verifications run, unless `force`: then jobs are paused and verifications stopped first. |
| `subscribe` | SubscribeParams | Subscribed | Start receiving `event` notifications on this connection. |
| `unsubscribe` | Empty | Empty | Stop receiving events. |
| `job.plan` | OffloadRequest | Plan | Scan and preflight an offload without writing anything. |
| `job.start` | OffloadRequest | Started | Start an offload. Returns at once; progress and a preflight refusal arrive as events. |
| `job.pause` | JobRef | Empty | Pause a running job at the next safe point; it stays resumable. |
| `job.resume` | ResumeParams | Started | Continue a paused, interrupted or partial job. `source`: the card's mount path now, when it came back at another path (`/Volumes/NO NAME 1`); it must still be the same card. `moved_destinations`: `[{destination, path}]` for drives mounted at another path now (`destination` from 0, `path` the folder that holds the card folder). The new paths are kept for later resumes. |
| `job.cancel` | JobRef | Empty | Stop a job for good (a paused one too). |
| `job.list` | ListParams | [JobInfo] | Recent jobs, most recent first. |
| `job.get` | JobRef | JobDetail | Everything about one job, including its latest report. |
| `card.list` | CardListParams | [CardSummary] | Cards offloaded recently, with their SAFE TO FORMAT verdict. |
| `card.status` | CardRef | CardSummary | One card, by fingerprint. |
| `volume.list` | Empty | [Volume] | Mounted volumes, with labels and UUIDs. |
| `preset.list` | Empty | [PresetInfo] | Presets saved in the daemon's data folder. |
| `preset.get` | PresetName | Preset | |
| `preset.save` | PresetSave | Empty | Create or replace a preset. |
| `preset.delete` | PresetName | Empty | |
| `verify.start` | VerifyParams | VerifyStarted | Re-check a folder against its ASC MHL history, uncached. |
| `verify.get` | VerifyRef | VerifyTask | |
| `verify.cancel` | VerifyRef | Empty | Stop a running verification. It ends in state `cancelled`, without a verdict. Since 1.1. |
| `catalog.search` | SearchParams | [CatalogueHit] | Find a clip in every job ever run. |

`Empty` is `{}`. You can also leave `params` out.

### OffloadRequest

`OffloadRequest` mirrors the flags of `wrangle offload` one to one:

- `source`
- `selection`: copy only these files and folders, relative to `source`, e.g.
  `["CLIPS/A001C003.MOV"]`. They keep their place in the card folder, and the
  verdict is never SAFE TO FORMAT. Leave it out to copy everything. Since
  1.3: **an older daemon ignores the field and copies the whole source**, so
  check `api_version` from `api.hello` before you send it.
- `destinations`: paths, or `{volume, uuid, path}` drive references
- `card_name`: the card folder's name on the destinations, for a card that
  mounts as `Untitled`. It is also the label for the preset's card rules and
  the `{reel}` and `{card_label}` tokens. Since 1.1.
- `preset`: `{"name": …}` for a saved preset, or `{"inline": {…}}`
- `path`, `tokens`, `date`, `mode`, `hash`, `copies`, `legacy_mhl`,
  `existing`, `unknown_devices_sign_off`, `reports`, `chunk_mib`

How the daemon fills in each field:

- A field you leave out comes from the preset. If the preset doesn't set it
  either, the default is used.
- `reports: []` turns reports off. Leaving `reports` out writes the default
  formats.
- All paths must be absolute. Relative paths are refused with `BAD_REQUEST`.

## Events

After `subscribe`, the daemon sends notifications:

```json
{"jsonrpc":"2.0","method":"event","params":{"seq":118,"time":1764800000.25,"event":{"type":"job.progress","job_id":"20261203-…","progress":{…}}}}
```

**Filtering**

- `topics` picks which kinds of events you get: `jobs`, `volumes`,
  `verify`. Leave it empty to get all of them.
- `job_id` narrows `jobs` and `verify` events to one job or verify task.

**Event types**

| Type | |
|---|---|
| `job.state` | The job's state changed: preparing, running, pausing, paused, refused, finished, cancelled, error. A refusal carries `{kind, message}`, where `kind` is a stable name such as `destination_missing`, `no_space`, `merge_conflict` (the folder holds another card) or `in_use` (another job writes into that card folder). |
| `job.stage` | Scan, preflight, copy, verify, done. |
| `job.scanned` | Files, bytes, ignored OS junk. |
| `job.progress` | About 10 per second: stage, done and total bytes, bytes/s, ETA. `limiting_stage` is reserved and always `null` in 1.0. |
| `job.retry`, `file.failed` | Per file. |
| `destination.unavailable` | A destination dropped out. The others continue. |
| `preflight.warning` | A warning. Most come from preflight, but some come later: `slow_drive` (since 1.1) arrives while copying or verifying, when a drive becomes very slow or stops responding. |
| `card.safe`, `card.not_safe` | The verdict at the end of a run, with the reasons. A run that ends paused or cancelled also sends `card.not_safe`: the card is not safe to format then. |
| `job.finished` | The run is over: final state, outcome, and the CLI's exit code. Then call `job.get` for the report. |
| `volume.mounted`, `volume.unmounted` | |
| `verify.progress`, `verify.done` | `verify.done` carries the final state and the CLI's exit code. |

### Reconnecting without missing anything

Every event has a `seq`. The numbers increase and have no gaps across the
whole daemon. They start at the daemon's start time in microseconds, so a
restarted daemon never reuses a number. The daemon keeps the last 20,000
events.

To catch up after a reconnect, subscribe with `since_seq` set to the last
`seq` you saw. Buffered events after it are replayed first, then live events
follow.

The response says how far you can trust the replay:

- `seq` is the current sequence number.
- `missed: true` means you can't have every event after `since_seq`: some
  were already dropped from the buffer, or `since_seq` is from an earlier
  daemon run. Call `job.get` or `job.list` to resync.

A client that doesn't read its events fast enough (the daemon queues about
21,000 for it) loses its subscription. Subscribe again with `since_seq`.
Subscribing again on the same connection replaces the earlier subscription.

**State lives in the daemon.** A client never needs to keep job state that
`job.get`, `job.list` or `card.list` can't give back.

To avoid a race when you start a job, subscribe first, then call
`job.start`.

## Errors

The standard JSON-RPC codes, plus:

| Code | Name | When |
|---|---|---|
| -32001 | `NOT_FOUND` | Unknown job, task, card or preset. |
| -32002 | `BAD_REQUEST` | The request can't be run as given: relative path, bad token, unknown preset, bad card name, invalid template. Also cancelling something that already finished. |
| -32003 | `VERSION_MISMATCH` | Different API major version. |
| -32004 | `BUSY` | The source is already in an active job, the job is already running (`job.resume`), jobs are running (`daemon.shutdown` without `force`), or the daemon is shutting down. |
| -32005 | `CANNOT_RESUME` | The job was cancelled, or it already finished with every copy verified. |

A preflight refusal is **not** an RPC error. `job.start` succeeds, and the
refusal then arrives as `job.state: refused`. `job.plan` returns it in
`Plan.refusal`.

## Lifecycle and safety

- **Jobs outlive clients.** A client that disconnects, crashes or is closed
  doesn't stop its job.
- **Shutdown.** On SIGTERM, Ctrl-C or `daemon.shutdown {force: true}`, the
  daemon pauses running jobs at a safe point. They stay resumable. Running
  verifications are stopped (since 0.2.1): they end in state `error`,
  without a verdict. Start them again later.
- **Restart.** If the daemon dies mid-job, the job is marked paused
  ("interrupted") when the daemon next starts, and `job.resume` continues
  it.
- **Sleep.** While a job runs, the daemon keeps the computer from sleeping.
- **Reports.** The daemon writes a job's reports when a run ends. If it
  stopped between storing the report and writing the files, it writes them
  when it next starts (jobs of the last 30 days). Reports of earlier runs of
  the same job move to `_reports/earlier/`.
- **Cancelling a paused job** changes its stored report to `cancelled`, so
  `job.get` and the exit code (5) agree.
- **Memory.** The daemon keeps the last 64 finished jobs and verify tasks in
  memory. `job.get` for an older job is answered from the journal, without
  `reports_written` and `notes`; `verify.get` for an older task is
  `NOT_FOUND`.
- **Files.** A data folder the daemon creates is user-only (0700), and so is
  a new journal (0600).

## Swift types

The generated `Codable` types are in
[`macos/WrangleAPI`](../macos/WrangleAPI), a Swift package:

- Tagged unions become enums with associated values.
- Fields are camelCase.
- Values the types don't know decode as `.unrecognized(…)`.
- `Methods.jobStart` and the other method constants pair each method name
  with its params and result types.

## Recordings and the mock daemon

`wrangle watch <job> --raw` prints a job's event stream as JSON Lines,
followed by a `{"job_detail": …}` line.

`wrangled --replay <file> [--speed N]` serves a recording like that to any
client, which is how UI work runs without real drives. It answers
`api.hello`, `job.list` and `job.get`, and replays the events.

Recordings from a real daemon are in [`api/fixtures/`](../api/fixtures/).
The Swift tests decode them.

## Changing the API

The Rust types in `crates/wrangle-api` are the source.

1. Edit them.
2. Run `cargo run -p wrangle-api-gen` to regenerate the schema and
   `API.swift`.
3. Commit all three.

CI runs `cargo run -p wrangle-api-gen -- check`. It fails if the generated
files are stale, or if the change is not additive against `api/frozen/`.

A new major version is frozen with `wrangle-api-gen freeze`.
