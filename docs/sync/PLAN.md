# Shared workspace: plan

One tsk workspace shared by many hosts: agent VMs write offline, humans edit the same
tasks at once, a PWA reads and edits it from a phone. The work items live on the tsk
board (thread `sync-*`), not here. Process: `docs/sync/PROCESS.md`.

## Decisions

| Question | Decision |
| --- | --- |
| Shared unit | The whole workspace, desk included. Each host's `tsk.json` becomes a replica. |
| Offline | Agents write offline. Every client keeps an outbox. |
| Authority | One server, `tsk-sync`, SQLite, on an exe.dev VM. It owns order and numbers. |
| Concurrency | Humans edit the same task at once. Merge by meaning, per field, not per task. |
| Wire model | Clients send ops (intents), never proposed state. |
| Prior art | `feature/s2-multi-user-sync`: keep config, tokens, idempotency, validation, project UUIDs. Drop S2, full-state events, proposed-state mutations. |

### S2 prototype inventory

Use the prototype at `5b65fcd` as reference, not as a branch to merge.

| Prototype files (`src/sync/`) | Carry forward |
| --- | --- |
| `config.rs`, `client.rs` | Strict private config for endpoint, workspace, and credentials. Map each host's local project paths to shared project UUIDs, not wire-level absolute paths. |
| `server.rs` | Authenticate bearer tokens and derive the actor server-side. Store token hashes and scopes in SQLite, not plaintext bearer values in server config. |
| `client.rs`, `projection.rs` | Persist pending writes before sending. Retry with the same op id. Return the original result for the same actor and op content, and refuse reuse with different content or actor. |
| `validation.rs` | Keep state and ID invariants. Validate each op and the state it produces through domain functions, not a client-supplied proposed state. |
| `s2log.rs`, `protocol.rs`, `mod.rs` | Drop the S2 adapter, full-state events, and proposed-state requests. Use the SQLite op log and protocol below. |

## Model

An **op** is one named domain mutation with an id: `SetStatus`, `ToggleStep`, `SetTitle`,
`AddReply`, `Create`, … The domain functions already exist; an op is their serialisable
call. One op is one undo-entry boundary; a bulk verb is one `Batch` op.

- **Client.** Replica = server snapshot at cursor `N` + pending ops replayed on top.
  Outbox is durable and ordered; op ids make resend safe.
- **Push.** `POST /ops` with a batch. The server replays each op against current state,
  assigns `seq` and task numbers, returns accepted/rejected per op. Body
  `{"ops": [Op…]}`; answer `{"results": [{"status": "accepted", "op_id", "seq", "numbers":
  {task id: number}} | {"status": "rejected", "op_id", "reason"}]}` in order. A resent op
  (same id, actor, body) gets its stored result; an id reused for anything else is
  rejected `op-id-reused`. A batch commits as one SQLite transaction with the projection.
- **Rejections.** The client atomically removes a refused write from its outbox and
  records a local notice with its id and reason (T18). The CLI reports the new refusal
  as exit 3 and displays saved notices separately from its task output. The replica
  includes them as desk notice rows without sending them to the authority. The online
  board remains unavailable in phase 2; T25 connects it to the replica in phase 3
  and verifies that it shows the local notices.
- **Pull.** `GET /ops?after=N`. Client applies, drops confirmed
  ops from the outbox, replays the rest. Answer `{"ops": [{"seq", "op", "releases"}], "next"}`: at most
  `limit` (default and cap 500) ops in seq order, `next` the seq to ask after for the
  following page, null on the last. `after` and `limit` are plain digits, once each; an
  `after` past the server's last op answers 409 (the server's store is not the one the
  client synced with).
- **Notifications.** `GET /events?after=N` sends SSE `cursor` events with the latest
  committed sequence as `id` and `data`. Fetch the missing rows via `/ops`; one event
  can cover several rows. Omit `after` to watch from the current cursor. On reconnect
  `Last-Event-ID` overrides `after`; a cursor ahead of the server answers 409.
  The stream uses the same bearer and protocol headers as `/ops`. Idle streams send
  keepalive comments. The authority accepts up to 32 concurrent streams and does not
  wait for their readers before committing writes.
- **Snapshot.** `GET /snapshot` for cold start and catch-up: `{"seq", "state"}`, the
  authority's `DomainState` after op `seq`. Replaying later ops and their recorded releases
  (apply, number, apply releases, prune undo after every op) reaches the
  authority's state exactly.

## Conflict rules

| Field | Rule |
| --- | --- |
| Steps, replies, blocks, review rounds | Stable ids or append-only: union. |
| Title, notes, thread, assignee, due, base | Last replacement to reach the server wins for each named field. Replaced values land in the paper trail. Notes append does not replace. |
| Status | Op carries `from`. If current ≠ `from`, apply the otherwise valid move and record expected, actual, and resulting status in the paper trail. |
| `after` | Stored by task id. Numbers are display only. |
| Create | Server assigns the number. Offline creates show `T~<idprefix>` until confirmed. |
| Done → release | Server starts eligible ready tasks in the same commit as the done op. Each log row carries the decided releases (`task` UUID and `after` prerequisite number). Offline replay does not decide releases. No host launch. |
| Delete / restore | Tombstone; restore is an op. |
| Undo | The authority compensates the requesting actor's latest reversible op. It refuses stale inverses without consuming them. Clients replay the logged inverse, not a shared undo stack. The online board's `ctrl+u` integration lands with T25. |
| Dispatch record | Tagged with the submitting actor and its configured host UUID. Another host's client projection drops the record. Snapshots and the accepted log still contain it. |

## Claims

`tsk claim T12` is a server-side compare-and-set: open/ready → started with assignee =
actor. Claim requires the token actor to already be a canonical assignee, not the `me`
alias. It never folds two distinct identities into one label. Online only and never queued;
normal edits can still queue offline. A second claim is refused. The claim does not
launch agents. After 24 hours from the claim's timestamp, the phone board flags an
active claim without changing status or ownership. The shared terminal warning (T39)
depends on the terminal replica (T25).

## Server

- Binary `tsk-sync`, same crate, behind cargo feature `sync-server`, so the default `tsk`
  build and CI matrix pull no server deps. Client HTTP uses `ureq` (blocking); the server
  uses `tiny_http` (blocking, no async runtime). Config is `[server] listen, database`,
  every key required and known; the schema version is SQLite's `user_version`.
- SQLite (`rusqlite`, bundled). Tables: `ops(seq, op_id UNIQUE, actor, at, body, numbers, releases)`,
  `rejections(op_id, actor, body, reason)`, `projection(seq, state)` (the authority's
  `DomainState`), `counters`, `tokens(hash, actor, scope)`, `meta(protocol_version)`.
- `Undo` and `RecordSharedDispatch` must be standalone ops. Local `Dispatch` intents
  are refused, alone or nested. A shared record requires the current task revision.
  Only the same actor and host can replace it. Recording does not launch or clean
  anything or change task status. Neither the CLI nor the board submits dispatches yet.
- Endpoints: `POST /ops`, `GET /snapshot`, `GET /ops?after=N`, `GET /events` (SSE).
  `GET /` serves the public phone sign-in shell. The phone app fetches a board
  projection from `/phone/snapshot` with either scope and follows `/events`.
  A write token can submit status changes, block replies and desk quick-add to
  `/phone/actions`. Status changes and replies require the visible task revision.
  The phone app keeps the token in memory and does not cache task data.
- Tokens: `tsk-sync token add <config> <actor> [--read]` prints one once; the database
  keeps its SHA-256 hash, actor, and scope (`write` or `read`). Data endpoints need
  `Authorization: Bearer <token>` (401 without one); `POST /ops` needs
  write scope (403). The token's actor is the op's actor: an op naming another is refused
  `actor-mismatch`. Ops keep their client `at`, so offline work keeps its time.
- The server reserves `you` for the workspace maintainer. Provision it explicitly with
  `tsk-sync token add <config> --owner`; ordinary token names cannot be `you` in any
  casing. Remote commands use their token's configured actor, not `[board] me` or
  `TSK_AGENT`. Those local settings do not grant maintainer permissions remotely.
- Protocol version in every request; the server refuses below its minimum. The strict
  unknown-field rule moves from the file to the protocol. Every data request
  carries `X-Tsk-Protocol: <n>`; a missing, malformed, repeated, lower-than-minimum, or
  higher-than-server value answers 426 `{"error", "client", "minimum", "server"}`, before
  the token is checked. `/health` reports `protocol_version` and `min_protocol_version`.
- Protocol 2 adds shared conflict history. The authority rebuilds its projection from
  the accepted log. Clients replace their cached projection before sending pending
  writes, and refuse a replacement behind their last confirmed sequence.
- Protocol 3 adds releases to each log row. Migration gives old rows an empty
  release list so upgrading does not start tasks retroactively.
- Protocol 4 adds `compensation` to each log row. Normal rows carry `null`; undo rows
  carry the authority's guarded inverse. Mutations accepted before this upgrade do
  not gain undo history.
- Protocol 5 adds host-tagged dispatch records. Clients refresh their cached snapshot
  and keep their previous cursor floor and pending writes, as with protocol 2.
- Protocol 6 adds the standalone `Claim` operation.
- Protocol 7 records claims in task history. The authority rebuilds its projection
  so accepted claims are visible, including claims made before the upgrade.
- Runs under systemd on the VM. Buffered ingress keeps partial uploads and slow
  readers away from the authority worker. Exe.dev fronts HTTPS; CLI clients can
  use an SSH tunnel. See `deploy/tsk-sync/README.md` for installation, the
  SQLite backup timer, private off-VM copies and restore.

## Phases

| # | Ships | Gate |
| --- | --- | --- |
| 0 | Ops locally: every mutation is an op; `after` by id (store migration) | Replay-from-empty equals final state, for every verb |
| 1 | Server + online writes | Two clients on one workspace, CLI only |
| 2 | Outbox, provisional numbers, rejection notices, field merges and status-conflict flags, release, undo, host-tagged dispatch | Agent VM edits offline, reconnects, converges |
| 3 | `/events`, board subscribes, read-only PWA | Phone sees an agent's status change within a second |
| 4 | Claims and stale-claim flags | Two agents race one task; exactly one wins |
| 5 | PWA writes: status verbs, reply, quick-add | Unblock an agent from the phone |

Dogfood: after phase 2, this board moves onto the shared workspace.

## Holds from AGENTS.md

tsk has users. Store changes keep migrations and `deny_unknown_fields`; local-only mode
stays the default and unchanged. Docs ship with each user-visible step. Inside
`src/sync/` (new code) there is no compatibility to keep: one way, no fallbacks.
