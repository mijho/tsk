# Domain op catalogue

Each op records intent, not a proposed task or store. This is the phase-0 inventory; conflict rules follow [PLAN.md](PLAN.md). Names here are for the domain, not new CLI verbs.

## Replay contract

- An envelope carries an op ID, actor, and time. Authoritative apply must supply identities, timestamps, and revisions to domain code instead of generating them during replay. A create carries its task ID; new steps and records need stable IDs too.
- Resolve task numbers, short step IDs, check and reply indexes, project paths, and agent names at the input boundary. Target by stable ID in the op. For order changes carry an anchor ID (or start/end), not an index into a possibly changed list.
- A patch distinguishes omitted, set, and cleared fields. An append to notes appends to the current notes; do not turn it into a stale replacement. Compare status with `from` and flag mismatches; keep overwritten scalar values in the paper trail.
- `Batch(ordered intents)` preserves the marked board verb's prevalidation, atomicity, and one undo entry. A dispatching start batch is the exception: each successful external launch lands individually. A transaction with no undo today does not gain local undo in phase 0.

### Local apply boundary

`DomainState::apply` is the local replay seam, not the public wire protocol.
Its typed marked verbs call the existing batch mutations. `Transaction` is
an atomic save of ordered intents and does not combine separate undo entries.
The caller owns persistence, op deduplication, release planning, and host I/O.

Task and step creation carry explicit IDs. Until store migrations and authority
wiring, local project scopes are paths. `after` is stored by task id (store v19); the
CLI and board resolve typed numbers with `after_ids` and show `after_numbers`.
Round, reply, and check selectors use guarded legacy identities without storing
new fields. A check is its exact text and occurrence of that text; an
ambiguous round or reply selector refuses rather than picking a match.
Local undo still addresses the current stack top. Purged-task restore still
requires the store/authority to resolve the tombstone; domain `Restore` can
only clear soft-delete on a retained task.

### CLI routing

Every mutating CLI verb resolves its input under the store lock, then applies
one `Op::local` (fresh id, wall clock, the verb's actor). A verb's several
changes share one op, so its events share one time.

- `edit` is one `Transaction`: field patch and `after`, then `SetOn`, then
  `SetDue`, keeping the `--on` undo entry's existing staleness.
- `steps` turn positions into stable anchors. `checks set <n>` addresses the
  check by round, text, and occurrence of that text.
- `status started` carries `Check`, or `Override` with `--force`, so the gate
  also holds under the lock.
- Dispatch, cleanup, and release go through the shared `dispatch.rs` helpers
  as `RecordDispatch`, `RecordCleanup`, `ReleaseStart`, and
  `ResolveReleasedLaunch`. A released launch resolves while the release is the
  task's latest status change, even after other edits. If a later status change
  made it stale, a successful launch still records its dispatch, unattributed,
  and a failed one leaves the task as that change left it (started), where the
  pre-op code put it back to ready.
- `trash restore` stays a store operation (see above).

### Replay gate

`tests/op_replay.rs` records every op a CLI and board session applies
(`record_ops`), replays them in order on an empty state, and compares the
exact saved state. The host-free script groups each CLI command's ops and each
persisting board intent into one save. The fake-host dispatch and cleanup
fixture in `tests/cli_dispatch.rs` also replays each save, starting from its
saved baseline. Neither replay runs host actions.

Covered: CLI `add` (flags and plan), `edit` (title, notes, append, assignee,
unassign, thread, due, after, `--on`), `steps` (every action and place),
`status` (every status, block and review open and edit, done that releases,
`--force`, `--no-dispatch`), `reply`, `checks`, `archive`, `unarchive`,
`project` (set and clear title, archive, unarchive), dispatch and cleanup.
Board: done, delete, undo, a marked done, set status, the block and review
cards, the reply box, archive, and the assignee picker.

Not covered yet, each routed through ops by T5 and T6 but not in the session:

- CLI relaunch, `done --clean` and `--merge`, a released launch,
  `reply --send`, and base flags (these need a host or git repository).
- Board quick add and expanded capture (they need the app's capture
  snapshot), the task-page form and step keys, the start and start-anyway
  cards, checks on the page, reply approve, unblock, edit and delete, the
  waiting-on, after, base and due pickers, chain, hiding an
  assignee, project title and archive in the picker, and the dispatch,
  launch and cleanup cards.

Limits: the recorder sees only this thread, so the board's off-loop bulk
dispatch and async cleanup need a different capture boundary. The harness
exercises successful saves, not save-recovery cancellation. Trash restore
and host I/O stay outside ops.

### Board routing

Every board mutation applies one `Op::local` by `you` through
`ui::board::apply_op`. An op refusal outside the domain rules reaches the board
as `DomainError::Refused` with the op's reason.

- A marked status verb is one `StatusBatch`; one task is a `SetStatus` with
  undo. The start card's marked set is a `StartBatch` of start entries.
- Board starts carry `NotApplicable`: the start-anyway card is the board's
  prerequisite gate, asked before the op, and later cards (bulk dispatch,
  relaunch `n`, reply box) never ask again. Wherever an op does carry `Check`,
  only a task whose status moves is checked.
- Creates (expanded capture and quick add) are one `Create`, with `after` and
  the drafted steps. The task-page form is one `EditTask` with `board_steps`.
- The reply box is one `Transaction`: `Guard`, the reply, then `SetStatus`.
- Block and review cards open rounds only on live targets; a task deleted
  since the card opened is left out.
- A single dispatch that starts the task carries its status undo in
  `RecordDispatch`. A marked-set launch whose task was deleted meanwhile
  records without a start: `RecordDispatch` with no start accepts a deleted
  task, so a restore brings the record back.

## Tasks and lifecycle

| Op and payload | Current entry points | Conflict and undo boundary |
| --- | --- | --- |
| `Create(task, scope, provenance, title, notes, thread, assignee, base, due, after, steps)` | CLI add; board quick add and expanded capture: `create_configured`, `set_due_on_create`, `set_after_on_create`, `add_step` | Distinct IDs coexist; number is assigned at save/server, not chosen by caller. Preserve capture provenance and include initial fields and steps in the create. Neither board capture path adds undo. |
| `EditTask(task, field patch, step intents)` | CLI edit: `edit_with_assignee_and_base`, `edit_due`, `edit_after`, `set_on`; board form: `edit_with_step_changes_and_base`, staged due and after | Scalar fields use last arrival, including an explicit board scope patch (desk or project UUID). CLI edit keeps scope. Only staged step changes get board form undo. Keep CLI edits atomic and preserve `SetOn` undo as described below. |
| `SetAssignee`, `SetBase`, `SetDue` (task, value or clear) | Board actions and CLI edit; `assign_batch`, `set_base_batch`, `edit_due` | Scalar last arrival with history. Marked actions keep a single batch undo. Any automatic unhide on assignment stays in the same change. |
| `SetAfter(task, prerequisite IDs)`, `ChainAfter(ordered task IDs)` | CLI edit and create; board after picker and chain; `set_after_batch`, `chain_after` | Validate existence, self-links and cycles against current state. Create and edits cannot add an already-done prerequisite, but edits can retain a done link already present. The picker replaces prerequisites; chain appends each missing predecessor. Both board actions have one atomic undo; CLI `edit --after` adds none. Stored and carried by task id. |
| `SetStatus(task, from, to)`, `Complete(task, from)`, `StartBatch(tasks)` | CLI status, board status/start/done paths; `set_status_by`, `change_status`, `start_batch`, `complete`, `complete_batch` | Flag a stale `from`; preserve close-record effects. Done and its releases share a save. Board status adds undo, and board completion undo includes release effects. CLI ordinary status and done via `set_status_by` add no undo. |
| `SoftDelete(task)`, `Restore(task)` | Board delete and undo; `soft_delete`, `soft_delete_batch`, `restore` | Tombstone by ID. Clearing prerequisites that point to deleted tasks belongs to that same delete and undo. |
| `SetArchived(task, archived)`, `ToggleArchived(task)` | CLI archive/unarchive; board `file_tasks`, `unarchive_task` | Keep archive separate from status. Board toggle has single/batch undo. CLI explicit archive/unarchive is idempotent and has no undo. On an archived task with no live archive entry on top, board `ctrl+u` explicitly unarchives without pushing or popping undo. |
| `RestoreTrash(task)` | CLI trash restore via `TaskStore::restore_from_trash` and `insert_restored` | Resolve the tombstone by ID; the store/authority decides whether a display number is still free. Reject an already-live ID. No undo is added. |

CLI JSON-plan add is partial success, not an atomic `Batch`: refused items and existing
matches emit no op. Record successful creates in input order under the existing single save.

Ordinary CLI `status started` and the board Start verb check current
prerequisites on apply, including when they dispatch. Record CLI `--force`
or board **Start anyway** as an explicit override; do not infer it from the
target status. Reply-box unblock and send-back, direct CLI dispatch and
relaunch, and board `DispatchAgain` carry their own intent and do not use
the ordinary start gate. Release starts have a completion-driven path.

## Rounds and steps

| Op and payload | Current entry points | Conflict and undo boundary |
| --- | --- | --- |
| `OpenBlock(task, from, record, why, needs, options, on)`, `OpenReview(task, from, record, done, checks, next, on)` | CLI status; board block/review cards; `block`, `review`, `block_batch`, `review_batch` | Status conflict check plus distinct round identity; do not replace a newer round silently. Board opens add one batch undo even for one target. CLI opens and in-place edits add none. |
| `EditBlock`, `EditReview`, `SetOn` (task, record, patch) | CLI status and edit; board round cards and selector; `edit_block`, `edit_review`, `set_on`, `set_on_batch` | Patch only the addressed open record. Preserve retained check state when editing the list. Single and marked `SetOn` have undo. CLI `edit --on` also adds that entry, which a later due change in the same edit can stale. |
| `SetCheck(task, record, check, occurrence, state)` | CLI checks; board review checklist | Address the check in its original round. No undo today; carry explicit state rather than a toggle. |
| `AddReply(task, record, reply, text)`, `EditReply`, `DeleteReply` (same IDs, optional text), `MarkReplySent(task, record, reply, sent version)` | CLI reply; board reply editor; `reply`, `edit_reply`, `delete_reply`, `mark_reply_sent` | Union inserts by ID; edits and tombstones target one reply. Changed text clears `sent`. Delivery marks only the still-current round and text. Reply-only saves add no undo. |
| `InsertStep(task, step, text, anchor)`, `MoveStep(task, step, anchor)`, `ToggleStep(task, step)`, `RenameStep(task, step, text)`, `RemoveStep(task, step)` | CLI steps; board task page and form; `insert_step`, `move_step`, `toggle_step`, `rename_step`, `remove_step` | Union new IDs. Order, edits, and removals target the addressed step. Apply toggle once per op ID; concurrent moves are ordered by the authority. Board `with_steps_undo` or form undo owns the boundary; CLI step verbs add none. |

Reply-box unblock, send-back, and approval address the exact open round, even
without a reply. A matching task status is not enough. An empty review send-back
requires a failed check, and a review send-back always targets `started`.

- **Plain unblock or send-back:** Apply the optional reply add or edit before
  `SetStatus` closes the round, in one `as_one_change` transaction. Only status is
  undoable; the reply survives the inverse.
- **Unblock or send-back with dispatch or relaunch:** Save any feedback first,
  keeping the round open. An ordinary block on this route refuses a blank reply
  before launch or confirmation; a review with a failed check can send back
  without feedback. On successful launch, record dispatch and `started` in a
  separate save. Refusal or cancellation does not roll back feedback.
  Declining relaunch with `n`, or retrying a failed feedback save that now
  routes to a plain start, saves an undoable status change separately. Neither
  replaces the dispatch record.
- **Approval:** Save any feedback before entering the normal completion or
  cleanup route. Cancelling the cleanup card leaves the review open and the
  feedback saved.

CLI `reply --send` saves the reply before delivery. After a successful send,
`MarkReplySent` records the guarded result separately. The marker adds no event
or undo entry, but retargets existing undo entries that match the old revision.

## Project, dispatch, and maintenance

| Op and payload | Current entry points | Conflict and undo boundary |
| --- | --- | --- |
| `SetProjectArchived(project, archived)`, `SetProjectTitle(project, title or clear)` | CLI project verbs; board project picker and title dialog | Use project UUID on the wire. Refuse a title another project already uses. A changed title pushes one undo from either entry point; project archive/unarchive adds none. |
| `HideAssignee(name)` | Board assignee header; `hide_assignee` | Keep the hidden-name flag and its existing undo. An assign that shows the same assignee updates it in that assign transaction. |
| `RecordDispatch(task, expected dispatch or revision, host, record, status change if any)` | CLI/board start, dispatch and relaunch via `dispatch.rs`; `record_dispatch`, `record_dispatch_with_status`, `push_start_undo` | Host-tag the record and gate replacement by the expected dispatch. Record only after launch succeeds; replay never launches. A single board launch adds status-only undo if status changes; CLI dispatch and CLI start with dispatch add none. |
| `RecordCleanup(task, expected dispatch, outcome)` | CLI clean, CLI cleanup after done, and async board cleanup; `record_dispatch_cleaned` variants | Ignore stale outcomes for replaced dispatches. Async board cleanup retargets matching undo revisions; CLI cleanup does not. Replay records the outcome without running cleanup. |
| `CompleteAfterCleanup(task, from, optional cleanup { expected dispatch, outcome })` | Board cleanup-before-completion paths; `complete_after_cleanup` variants | Apply the optional cleanup only to the inspected dispatch. The board also rechecks a missing worktree before recording that outcome. If the cleanup is stale, skip only its marker and still complete the task or batch. Cleanup, completion, and releases share a save; only completion and its releases are undoable. |
| `ReleaseStart(task, prerequisite)`, `ResolveReleasedLaunch(task, expected revision, outcome)` | Save/release path in `dispatch.rs`; `start_released`, `note_released_dispatch`, `return_released_to_ready` | Release is part of completion. Success attributes the dispatch to its prerequisite and retargets the release undo to the new revision. A failed or refused launch returns a still-current start to ready and removes only its matching start undo leaf. Take/hold queues are orchestration, not wire ops. |
| `Undo(target change)` | Board undo, including archive and project title | Apply the existing validated local inverse in phase 0. Shared undo is a compensating op for the actor's own change; preserve a batch as one boundary. |

Store merge/reload, number allocation, undo pruning, backup/restore, and trash purge are persistence or operator work, not ordinary user intents. Starter guides and announcements are local notice delivery. A replay harness should compare state after the authoritative effects of ops, not replay file writes, Git calls, or agent launches.

CLI `done --clean` and both `--merge` forms instead save completion and
releases first. They attempt and record cleanup separately; a cleanup refusal
does not roll back completion or releases.
