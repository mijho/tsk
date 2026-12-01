//! The authority: the one `DomainState` every client's ops land on, in arrival order. It
//! assigns each accepted op a `seq` and numbers what it creates, and keeps every result so a
//! resent op gets the same answer.

use std::collections::BTreeMap;

use rusqlite::{params, Connection, OptionalExtension};
use uuid::Uuid;

use super::db::DbError;
use crate::domain::{DomainState, Intent, Op, UndoEntry, STORE_FORMAT_VERSION};
use crate::sync_client::{apply_confirmed_intent, finish_confirmed, Release, SequencedOp};

pub use crate::sync_client::OpResult;

/// The authoritative state and the database it lives in.
pub struct Authority {
    db: Connection,
    state: DomainState,
    seq: i64,
}

impl Authority {
    /// Seed a fresh migrated database without fabricating accepted operations.
    pub(super) fn import_baseline(db: &mut Connection, state: &DomainState) -> Result<(), DbError> {
        if state.format_version() != STORE_FORMAT_VERSION {
            return Err(DbError::Corrupt(
                "import needs the current board format".into(),
            ));
        }
        let json = serde_json::to_string(state).map_err(DbError::Json)?;
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let occupied: bool = tx.query_row(
            "SELECT EXISTS (SELECT 1 FROM baseline UNION ALL SELECT 1 FROM projection
                UNION ALL SELECT 1 FROM ops UNION ALL SELECT 1 FROM rejections
                UNION ALL SELECT 1 FROM counters UNION ALL SELECT 1 FROM tokens
                UNION ALL SELECT 1 FROM sqlite_sequence WHERE name = 'ops')",
            [],
            |row| row.get(0),
        )?;
        if occupied {
            return Err(DbError::Corrupt(
                "import destination is not a fresh authority".into(),
            ));
        }
        tx.execute("INSERT INTO baseline (id, state) VALUES (1, ?1)", [&json])?;
        tx.execute(
            "INSERT INTO projection (id, seq, state) VALUES (1, 0, ?1)",
            [&json],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Load the projection from a migrated database; an empty one starts from nothing.
    pub fn load(db: Connection) -> Result<Self, DbError> {
        let row: Option<(i64, String)> = db
            .query_row(
                "SELECT seq, state FROM projection WHERE id = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let (seq, state): (i64, DomainState) = match row {
            Some((seq, state)) => (seq, serde_json::from_str(&state).map_err(DbError::Json)?),
            None => (0, DomainState::new()),
        };
        let mut authority = Self { db, state, seq };
        match authority.state.format_version() {
            19..=21 => authority.rebuild_projection()?,
            STORE_FORMAT_VERSION => {}
            version => {
                return Err(DbError::Corrupt(format!(
                    "unsupported projection format {version}"
                )))
            }
        }
        authority.state.take_undo_entries();
        Ok(authority)
    }

    /// Rebuild older projections from the baseline and accepted log.
    fn rebuild_projection(&mut self) -> Result<(), DbError> {
        let baseline: Option<String> = self
            .db
            .query_row("SELECT state FROM baseline WHERE id = 1", [], |row| {
                row.get(0)
            })
            .optional()?;
        let mut state: DomainState = match baseline {
            Some(json) => serde_json::from_str(&json).map_err(DbError::Json)?,
            None => DomainState::new(),
        };
        if state.format_version() != STORE_FORMAT_VERSION {
            return Err(DbError::Corrupt(format!(
                "unsupported baseline format {}",
                state.format_version()
            )));
        }
        let mut cursor = 0;
        while cursor < self.seq {
            let page = self.ops_after(cursor, 256)?;
            if page.is_empty() {
                return Err(DbError::Corrupt("projection leads the accepted log".into()));
            }
            for row in page {
                row.replay(&mut state).map_err(|reason| {
                    DbError::Corrupt(format!("replay op {}: {reason}", row.seq))
                })?;
                cursor = row.seq;
            }
        }
        if cursor != self.seq {
            return Err(DbError::Corrupt("accepted log leads the projection".into()));
        }
        self.db.execute(
            "UPDATE projection SET state = ?1 WHERE id = 1",
            [serde_json::to_string(&state).map_err(DbError::Json)?],
        )?;
        self.state = state;
        Ok(())
    }

    /// The last accepted op's `seq`, 0 before any.
    pub fn seq(&self) -> i64 {
        self.seq
    }

    pub fn state(&self) -> &DomainState {
        &self.state
    }

    /// Accepted ops with `seq` above `after`, oldest first, at most `limit` of them.
    pub fn ops_after(&self, after: i64, limit: usize) -> Result<Vec<SequencedOp>, DbError> {
        let mut statement = self
            .db
            .prepare("SELECT seq, body, releases, compensation FROM ops WHERE seq > ?1 ORDER BY seq LIMIT ?2")?;
        let rows = statement.query_map(params![after, limit as i64], |row| {
            Ok((
                row.get(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?;
        rows.map(|row| {
            let (seq, body, releases, compensation) = row?;
            Ok(SequencedOp {
                seq,
                op: serde_json::from_str(&body).map_err(DbError::Json)?,
                releases: serde_json::from_str(&releases).map_err(DbError::Json)?,
                compensation: compensation
                    .as_deref()
                    .map(serde_json::from_str)
                    .transpose()
                    .map_err(DbError::Json)?,
            })
        })
        .collect()
    }

    /// How many ops the log holds.
    pub fn op_count(&self) -> Result<i64, DbError> {
        Ok(self
            .db
            .query_row("SELECT count(*) FROM ops", [], |row| row.get(0))?)
    }

    /// The grant a bearer token carries, if it is one of ours.
    pub fn grant(&self, token: &str) -> Result<Option<super::tokens::Grant>, DbError> {
        super::tokens::verify(&self.db, token)
    }

    /// Apply `ops`, pushed by `actor`, in order as one durable batch. Each op is accepted or
    /// refused on its own: an op that names another actor is refused `actor-mismatch`; a
    /// resent op (same id, actor, and body) gets its stored result, and an op id reused for
    /// anything else is refused. Nothing is kept unless the whole batch commits.
    pub fn submit(&mut self, actor: &str, ops: &[Op]) -> Result<Vec<OpResult>, DbError> {
        let mut state = self.state.clone();
        let mut seq = self.seq;
        let transaction = self.db.transaction()?;
        let mut results = Vec::with_capacity(ops.len());
        for op in ops {
            if op.actor != actor {
                results.push(OpResult::Rejected {
                    op_id: op.id,
                    reason: format!(
                        "actor-mismatch: this token speaks for {actor}, the op names {}",
                        op.actor
                    ),
                });
                continue;
            }
            let body = serde_json::to_string(op).map_err(DbError::Json)?;
            if let Some(result) = stored(&transaction, op)? {
                results.push(result);
                continue;
            }
            let mut staged = state.clone();
            let undo = if matches!(op.intent, Intent::Undo) {
                latest_inverse(&transaction, actor)?
            } else {
                None
            };
            let applied = if matches!(op.intent, Intent::Undo) {
                undo.as_ref()
                    .ok_or_else(|| {
                        "nothing-to-undo: no reversible action for this actor".to_owned()
                    })
                    .and_then(|(_, inverse)| staged.compensate(op, inverse.clone()))
                    .and_then(|()| finish_confirmed(&mut staged, op, &[]))
                    .map(|()| Vec::new())
            } else {
                accept(&mut staged, op)
            };
            let result = match applied {
                Ok(releases) => {
                    let mut entries = staged.take_undo_entries();
                    let inverse = if undo.is_some() {
                        None
                    } else {
                        match entries.len() {
                            0 => None,
                            1 => entries.pop(),
                            _ => Some(UndoEntry::Batch { entries }),
                        }
                    };
                    let before = numbered(&state);
                    let numbers: BTreeMap<Uuid, u64> = staged
                        .tasks()
                        .iter()
                        .filter(|task| !before.contains(&task.id))
                        .filter_map(|task| Some((task.id, task.number?)))
                        .collect();
                    transaction.execute(
                        "INSERT INTO ops (op_id, actor, at, body, numbers, releases, inverse, compensation)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                        params![
                            op.id.to_string(),
                            op.actor,
                            serde_json::to_string(&op.at).map_err(DbError::Json)?,
                            body,
                            serde_json::to_string(&numbers).map_err(DbError::Json)?,
                            serde_json::to_string(&releases).map_err(DbError::Json)?,
                            inverse.as_ref().map(serde_json::to_string).transpose().map_err(DbError::Json)?,
                            undo.as_ref().map(|(_, entry)| serde_json::to_string(entry)).transpose().map_err(DbError::Json)?,
                        ],
                    )?;
                    seq = transaction.last_insert_rowid();
                    if let Some((undone, _)) = undo {
                        transaction
                            .execute("UPDATE ops SET inverse = NULL WHERE seq = ?1", [undone])?;
                    }
                    state = staged;
                    OpResult::Accepted {
                        op_id: op.id,
                        seq,
                        numbers,
                    }
                }
                Err(reason) => {
                    transaction.execute(
                        "INSERT INTO rejections (op_id, actor, body, reason)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![op.id.to_string(), op.actor, body, reason],
                    )?;
                    OpResult::Rejected {
                        op_id: op.id,
                        reason,
                    }
                }
            };
            results.push(result);
        }
        transaction.execute(
            "INSERT INTO projection (id, seq, state) VALUES (1, ?1, ?2)
             ON CONFLICT (id) DO UPDATE SET seq = excluded.seq, state = excluded.state",
            params![seq, serde_json::to_string(&state).map_err(DbError::Json)?],
        )?;
        transaction.commit()?;
        self.state = state;
        self.seq = seq;
        Ok(results)
    }
}

fn latest_inverse(db: &Connection, actor: &str) -> Result<Option<(i64, UndoEntry)>, DbError> {
    let row: Option<(i64, String)> = db.query_row(
        "SELECT seq, inverse FROM ops WHERE actor = ?1 AND inverse IS NOT NULL ORDER BY seq DESC LIMIT 1",
        [actor],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).optional()?;
    row.map(|(seq, body)| {
        serde_json::from_str(&body)
            .map(|inverse| (seq, inverse))
            .map_err(DbError::Json)
    })
    .transpose()
}

/// Apply an incoming op and decide release on the authoritative state.
///
/// On `Err` the state may be half-applied, so callers apply to a staged copy.
fn accept(state: &mut DomainState, op: &Op) -> Result<Vec<Release>, String> {
    if let Some(reason) = server_refusal(op) {
        return Err(reason.to_string());
    }
    op.clone().map_projects(|key| {
        crate::sync_client::wire_project_id(key)
            .map(|_| key.to_owned())
            .ok_or_else(|| "invalid-project: a shared project needs a canonical UUID".to_owned())
    })?;
    apply_confirmed_intent(state, op)?;
    let completed = state.take_completed();
    let releases: Vec<_> = state
        .released_by(&completed)
        .into_iter()
        .map(|(task, after)| Release { task, after })
        .collect();
    finish_confirmed(state, op, &releases)?;
    Ok(releases)
}

/// Refuse host-only actions and require shared dispatch records to be standalone.
fn server_refusal(op: &Op) -> Option<&'static str> {
    match &op.intent {
        Intent::RecordSharedDispatch { .. } | Intent::Claim { .. } => None,
        intent => refusal(intent),
    }
}

/// [`server_refusal`] for one intent, looking inside a transaction's intents too.
fn refusal(intent: &Intent) -> Option<&'static str> {
    match intent {
        Intent::Transaction { intents } => intents.iter().find_map(refusal),
        Intent::Undo => Some("not-on-server: undo must be its own operation"),
        Intent::Claim { .. } => Some("not-on-server: claim must be its own operation"),
        Intent::Dispatch { .. } => {
            Some("not-on-server: local host actions are not shared operations")
        }
        Intent::RecordSharedDispatch { .. } => {
            Some("not-on-server: a shared dispatch record must be its own operation")
        }
        _ => None,
    }
}

/// The tasks that already have a number.
fn numbered(state: &DomainState) -> std::collections::BTreeSet<Uuid> {
    state
        .tasks()
        .iter()
        .filter(|task| task.number.is_some())
        .map(|task| task.id)
        .collect()
}

/// Whether a stored body is `op`: compared parsed, so a change in how ops serialise never
/// turns a resend into a reuse.
fn same_op(stored: &str, op: &Op) -> Result<bool, DbError> {
    let stored: Op = serde_json::from_str(stored).map_err(DbError::Json)?;
    Ok(stored == *op)
}

/// The result an op id already has: its own when actor and body match, else a refusal.
fn stored(db: &Connection, op: &Op) -> Result<Option<OpResult>, DbError> {
    let id = op.id.to_string();
    let accepted: Option<(i64, String, String, String)> = db
        .query_row(
            "SELECT seq, actor, body, numbers FROM ops WHERE op_id = ?1",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()?;
    let rejected: Option<(String, String, String)> = db
        .query_row(
            "SELECT actor, body, reason FROM rejections WHERE op_id = ?1",
            [&id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let reused = || OpResult::Rejected {
        op_id: op.id,
        reason: "op-id-reused: this op id names a different op".into(),
    };
    Ok(match (accepted, rejected) {
        (Some((seq, actor, stored_body, numbers)), _) => {
            Some(if actor == op.actor && same_op(&stored_body, op)? {
                OpResult::Accepted {
                    op_id: op.id,
                    seq,
                    numbers: serde_json::from_str(&numbers).map_err(DbError::Json)?,
                }
            } else {
                reused()
            })
        }
        (None, Some((actor, stored_body, reason))) => {
            Some(if actor == op.actor && same_op(&stored_body, op)? {
                OpResult::Rejected {
                    op_id: op.id,
                    reason,
                }
            } else {
                reused()
            })
        }
        (None, None) => None,
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::domain::{HumanStatus, Intent, PrerequisitePolicy, ProvenanceOrigin, TaskScope};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    /// A migrated database file that is removed on drop.
    struct TempDb(std::path::PathBuf);

    impl TempDb {
        fn new() -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            Self(std::env::temp_dir().join(format!("tsk-sync-authority-{nanos}-{seq}.db")))
        }

        fn authority(&self) -> Authority {
            Authority::load(super::super::db::open(&self.0).unwrap()).unwrap()
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
            }
        }
    }

    fn create(task: Uuid, title: &str) -> Op {
        Op::local(
            "you",
            Intent::Create {
                task,
                title: title.into(),
                notes: None,
                scope: TaskScope::Global,
                provenance: ProvenanceOrigin::Manual,
                thread: None,
                assignee: None,
                base: None,
                due: None,
                after: Vec::new(),
                steps: Vec::new(),
            },
        )
    }

    #[test]
    fn projection_rebuild_keeps_the_imported_baseline() {
        let db = TempDb::new();
        let imported = Uuid::new_v4();
        let mut baseline = DomainState::new();
        baseline.apply(&create(imported, "imported task")).unwrap();
        baseline.assign_numbers_for_persistence();
        let mut connection = super::super::db::open(&db.0).unwrap();
        Authority::import_baseline(&mut connection, &baseline).unwrap();
        assert!(Authority::import_baseline(&mut connection, &DomainState::new()).is_err());
        drop(connection);
        let next = Uuid::new_v4();
        let mut authority = db.authority();
        let result = authority
            .submit("you", &[create(next, "created after import")])
            .unwrap();
        assert!(matches!(result.as_slice(), [OpResult::Accepted { .. }]));
        authority.rebuild_projection().unwrap();
        assert_eq!(authority.state().get(imported).unwrap().number, Some(1));
        assert_eq!(authority.state().get(next).unwrap().number, Some(2));
    }

    fn start(task: Uuid) -> Op {
        Op::local(
            "you",
            Intent::SetStatus {
                task,
                from: HumanStatus::Open,
                to: HumanStatus::Started,
                prerequisite_policy: PrerequisitePolicy::Check,
                undo: false,
            },
        )
    }

    #[test]
    fn two_offline_completions_release_the_waiting_task_once_at_the_authority() {
        let db = TempDb::new();
        let mut authority = db.authority();
        let [left, right, waiting] = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        let mut child = create(waiting, "waiting");
        let Intent::Create { after, .. } = &mut child.intent else {
            unreachable!()
        };
        *after = vec![left, right];
        let set = |actor, task, to| {
            Op::local(
                actor,
                Intent::SetStatus {
                    task,
                    from: HumanStatus::Open,
                    to,
                    prerequisite_policy: PrerequisitePolicy::NotApplicable,
                    undo: true,
                },
            )
        };
        let seed = [
            create(left, "left"),
            create(right, "right"),
            child,
            set("you", waiting, HumanStatus::Ready),
        ];
        assert!(authority
            .submit("you", &seed)
            .unwrap()
            .iter()
            .all(|op| matches!(op, OpResult::Accepted { .. })));
        let snapshot = authority.state().clone();
        let cursor = authority.seq();
        let mut alice = snapshot.clone();
        let mut bob = alice.clone();
        let left_done = set("alice", left, HumanStatus::Done);
        let right_done = set("bob", right, HumanStatus::Done);
        alice.apply(&left_done).unwrap();
        bob.apply(&right_done).unwrap();
        for replica in [&alice, &bob] {
            assert_eq!(replica.get(waiting).unwrap().status, HumanStatus::Ready);
        }
        assert!(matches!(
            authority.submit("alice", &[left_done]).unwrap()[0],
            OpResult::Accepted { .. }
        ));
        assert_eq!(
            authority.state().get(waiting).unwrap().status,
            HumanStatus::Ready
        );
        let accepted = authority
            .submit("bob", std::slice::from_ref(&right_done))
            .unwrap();
        assert!(matches!(accepted[0], OpResult::Accepted { .. }));
        assert_eq!(authority.submit("bob", &[right_done]).unwrap(), accepted);
        drop(authority);
        let authority = db.authority();
        let page = authority.ops_after(cursor, 10).unwrap();
        assert_eq!(page.len(), 2);
        assert!(page[0].releases.is_empty());
        assert_eq!(
            page[1].releases,
            [Release {
                task: waiting,
                after: 2
            }]
        );
        for mut replica in [snapshot.clone(), snapshot] {
            for row in &page {
                row.replay(&mut replica).unwrap();
            }
            assert_eq!(
                serde_json::to_value(&replica).unwrap(),
                serde_json::to_value(authority.state()).unwrap(),
            );
        }
        let child = authority.state().get(waiting).unwrap();
        assert_eq!(child.status, HumanStatus::Started);
        let releases: Vec<_> = child
            .history
            .iter()
            .filter(|e| e.detail.as_ref().is_some_and(|d| d.after.is_some()))
            .collect();
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0].by.as_deref(), Some("bob"));
        assert_eq!(releases[0].detail.as_ref().unwrap().after, Some(2));
        let mut authority = authority;
        let undo = Op::local("bob", Intent::Undo);
        let result = authority.submit("bob", &[undo]).unwrap();
        assert!(matches!(result[0], OpResult::Accepted { .. }), "{result:?}");
        assert_eq!(
            authority.state().get(waiting).unwrap().status,
            HumanStatus::Ready
        );
        assert_eq!(
            authority.state().get(right).unwrap().status,
            HumanStatus::Open
        );
        assert_eq!(
            authority.state().get(left).unwrap().status,
            HumanStatus::Done
        );
    }

    #[test]
    fn concurrent_status_writes_keep_a_conflict_on_the_shared_paper_trail() {
        let db = TempDb::new();
        let mut authority = db.authority();
        let task = Uuid::new_v4();
        authority.submit("you", &[create(task, "shared")]).unwrap();
        let base = authority.state().clone();
        authority.submit("you", &[start(task)]).unwrap();
        let stale = Op::local(
            "alice",
            Intent::SetStatus {
                task,
                from: HumanStatus::Open,
                to: HumanStatus::Ready,
                prerequisite_policy: PrerequisitePolicy::NotApplicable,
                undo: false,
            },
        );
        let first = authority
            .submit("alice", std::slice::from_ref(&stale))
            .unwrap();
        assert!(matches!(first[0], OpResult::Accepted { seq: 3, .. }));
        assert_eq!(authority.submit("alice", &[stale]).unwrap(), first);
        let mut replica = base;
        for row in authority.ops_after(1, 10).unwrap() {
            row.replay(&mut replica).unwrap();
        }
        let mut old = serde_json::to_value(authority.state()).unwrap();
        old["format_version"] = 19.into();
        old["tasks"][0]["history"]
            .as_array_mut()
            .unwrap()
            .retain(|event| event["kind"] != "sync_status_conflict");
        authority
            .db
            .execute("UPDATE projection SET state = ?1", [old.to_string()])
            .unwrap();
        drop(authority);
        let reloaded = db.authority();
        assert_eq!(
            serde_json::to_value(&replica).unwrap(),
            serde_json::to_value(reloaded.state()).unwrap()
        );
        let task = replica.get(task).unwrap();
        assert_eq!(task.status, HumanStatus::Ready);
        let conflicts: Vec<_> = crate::activity::paper_trail(task)
            .into_iter()
            .filter(|row| row.text.contains("status conflict"))
            .collect();
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].by.as_deref(), Some("alice"));
        assert!(conflicts[0].text.contains("expected open"));
        assert!(conflicts[0].text.contains("found started"));
    }

    #[test]
    fn field_writes_merge_by_arrival_and_keep_replaced_values() {
        use crate::domain::{Field, NotesEdit, SharedField, TaskEventKind, TaskPatch};
        let db = TempDb::new();
        let mut authority = db.authority();
        let task = Uuid::new_v4();
        authority.submit("you", &[create(task, "shared")]).unwrap();
        let edit = |actor, title: &str, notes| {
            Op::local(
                actor,
                Intent::EditTask {
                    task,
                    patch: Box::new(TaskPatch {
                        title: Some(title.into()),
                        notes,
                        ..TaskPatch::default()
                    }),
                },
            )
        };
        let mut last = edit("alice", "last to arrive", None);
        last.at = std::time::UNIX_EPOCH;
        let first = edit(
            "bob",
            "first to arrive",
            Some(NotesEdit::Replace(Field::Set("keep me".into()))),
        );
        assert!(matches!(
            authority.submit("bob", &[first]).unwrap()[0],
            OpResult::Accepted { .. }
        ));
        assert!(matches!(
            authority.submit("alice", &[last]).unwrap()[0],
            OpResult::Accepted { .. }
        ));
        let task = authority.state().get(task).unwrap();
        assert_eq!(task.title, "last to arrive");
        assert_eq!(task.notes.as_deref(), Some("keep me"));
        let event = task.history.last().unwrap();
        assert_eq!(event.kind, TaskEventKind::SyncFieldsReplaced);
        assert_eq!(
            event.detail.as_ref().unwrap().replaced,
            [(SharedField::Title, Some("first to arrive".into()))].into()
        );
    }

    #[test]
    fn claim_records_replacing_a_same_named_agent_with_a_person() {
        use crate::domain::{Assignee, SharedField, TaskEventKind};
        let db = TempDb::new();
        let mut authority = db.authority();
        let task = Uuid::new_v4();
        let mut added = create(task, "assigned to agent alice");
        let Intent::Create { assignee, .. } = &mut added.intent else {
            unreachable!();
        };
        *assignee = Some(Assignee::agent("alice"));
        authority.submit("you", &[added]).unwrap();
        let mut replica = authority.state().clone();
        let claim = Op::local("alice", Intent::Claim { task });
        assert!(matches!(
            authority.submit("alice", &[claim]).unwrap()[0],
            OpResult::Accepted { seq: 2, .. }
        ));
        authority.ops_after(1, 1).unwrap()[0]
            .replay(&mut replica)
            .unwrap();
        for state in [authority.state(), &replica] {
            let task = state.get(task).unwrap();
            assert_eq!(task.assigned(), Some(Assignee::person("alice")));
            let event = task.history.last().unwrap();
            assert_eq!(event.kind, TaskEventKind::SyncFieldsReplaced);
            assert_eq!(
                event.detail.as_ref().unwrap().replaced,
                [(SharedField::Assignee, Some("alice (agent)".into()))].into()
            );
        }
    }

    #[test]
    fn direct_due_changes_keep_replaced_values_on_authority_and_replica() {
        use crate::domain::{SharedField, TaskEventKind};
        let db = TempDb::new();
        let mut authority = db.authority();
        let task = Uuid::new_v4();
        authority.submit("you", &[create(task, "shared")]).unwrap();
        let mut replica = authority.state().clone();
        for (actor, due) in [
            ("alice", Some("2027-01-01")),
            ("bob", Some("2027-01-02")),
            ("alice", None),
        ] {
            let op = Op::local(
                actor,
                Intent::SetDue {
                    task,
                    due: due.map(str::to_owned),
                },
            );
            assert!(matches!(
                authority.submit(actor, &[op]).unwrap()[0],
                OpResult::Accepted { .. }
            ));
        }
        for row in authority.ops_after(1, 10).unwrap() {
            row.replay(&mut replica).unwrap();
        }
        assert_eq!(
            serde_json::to_value(&replica).unwrap(),
            serde_json::to_value(authority.state()).unwrap()
        );
        let task = replica.get(task).unwrap();
        assert_eq!(task.due, None);
        let previous: Vec<_> = task
            .history
            .iter()
            .filter(|event| event.kind == TaskEventKind::SyncFieldsReplaced)
            .map(|event| event.detail.as_ref().unwrap().replaced[&SharedField::Due].as_deref())
            .collect();
        assert_eq!(previous, [None, Some("2027-01-01"), Some("2027-01-02")]);
    }

    #[test]
    fn accepted_ops_get_a_seq_and_numbers_and_survive_a_reload() {
        let db = TempDb::new();
        let mut authority = db.authority();
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        let ops = [
            create(first, "first"),
            create(second, "second"),
            start(first),
        ];
        let results = authority.submit("you", &ops).unwrap();
        assert_eq!(
            results,
            [
                OpResult::Accepted {
                    op_id: ops[0].id,
                    seq: 1,
                    numbers: BTreeMap::from([(first, 1)]),
                },
                OpResult::Accepted {
                    op_id: ops[1].id,
                    seq: 2,
                    numbers: BTreeMap::from([(second, 2)]),
                },
                OpResult::Accepted {
                    op_id: ops[2].id,
                    seq: 3,
                    numbers: BTreeMap::new(),
                },
            ]
        );
        let state = serde_json::to_value(authority.state()).unwrap();
        drop(authority);
        let reloaded = db.authority();
        assert_eq!(reloaded.seq(), 3);
        assert_eq!(serde_json::to_value(reloaded.state()).unwrap(), state);
        assert_eq!(reloaded.op_count().unwrap(), 3);
        let started = reloaded.state().get(first).unwrap();
        assert_eq!(started.status, HumanStatus::Started);
    }

    #[test]
    fn a_resent_op_gets_its_original_result_and_a_reused_id_refuses() {
        let db = TempDb::new();
        let mut authority = db.authority();
        let task = Uuid::new_v4();
        let op = create(task, "once");
        let first = authority.submit("you", std::slice::from_ref(&op)).unwrap();
        let again = authority.submit("you", &[op.clone(), op.clone()]).unwrap();
        assert_eq!(again, [first[0].clone(), first[0].clone()]);
        assert_eq!(authority.op_count().unwrap(), 1, "applied once");
        assert_eq!(authority.state().tasks().len(), 1);

        let mut reused = create(Uuid::new_v4(), "something else");
        reused.id = op.id;
        let mut other_actor = op.clone();
        other_actor.actor = "pi".into();
        for op in [reused, other_actor] {
            assert!(matches!(
                authority.submit(&op.actor.clone(), std::slice::from_ref(&op)).unwrap().as_slice(),
                [OpResult::Rejected { reason, .. }] if reason.starts_with("op-id-reused")
            ));
        }
        assert_eq!(authority.op_count().unwrap(), 1);
        // An op that names an actor other than the token's never reaches the log.
        let stranger = create(Uuid::new_v4(), "as someone else");
        assert!(matches!(
            authority.submit("pi", std::slice::from_ref(&stranger)).unwrap().as_slice(),
            [OpResult::Rejected { reason, .. }] if reason.starts_with("actor-mismatch")
        ));
        assert_eq!(authority.op_count().unwrap(), 1);
    }

    #[test]
    fn a_refused_op_keeps_its_reason_and_changes_nothing() {
        let db = TempDb::new();
        let mut authority = db.authority();
        let missing = start(Uuid::new_v4());
        let before = serde_json::to_value(authority.state()).unwrap();
        let refused = authority
            .submit("you", std::slice::from_ref(&missing))
            .unwrap();
        let [OpResult::Rejected { reason, .. }] = refused.as_slice() else {
            panic!("{refused:?}");
        };
        assert!(reason.contains("unknown task id"), "{reason}");
        assert_eq!(authority.seq(), 0);
        assert_eq!(serde_json::to_value(authority.state()).unwrap(), before);
        drop(authority);
        let mut reloaded = db.authority();
        assert_eq!(reloaded.submit("you", &[missing]).unwrap(), refused);
    }

    /// A batch commits whole or not at all: a database failure on its second op keeps
    /// neither the first op nor any change to the state, the seq, or the numbering.
    #[test]
    fn a_batch_that_fails_midway_keeps_nothing() {
        let db = TempDb::new();
        let mut authority = db.authority();
        let (first, second) = (Uuid::new_v4(), Uuid::new_v4());
        let ops = [create(first, "first"), create(second, "second")];
        authority
            .db
            .execute_batch(&format!(
                "CREATE TRIGGER fail_second BEFORE INSERT ON ops
                 WHEN NEW.op_id = '{}' BEGIN SELECT RAISE(ABORT, 'injected'); END;",
                ops[1].id
            ))
            .unwrap();
        let before = serde_json::to_value(authority.state()).unwrap();
        assert!(authority.submit("you", &ops).is_err());
        assert_eq!(authority.seq(), 0);
        assert_eq!(authority.op_count().unwrap(), 0);
        assert_eq!(serde_json::to_value(authority.state()).unwrap(), before);
        authority
            .db
            .execute_batch("DROP TRIGGER fail_second")
            .unwrap();
        drop(authority);
        let mut reloaded = db.authority();
        assert_eq!(reloaded.seq(), 0, "no projection was written");
        let results = reloaded.submit("you", &ops).unwrap();
        assert_eq!(
            results,
            [
                OpResult::Accepted {
                    op_id: ops[0].id,
                    seq: 1,
                    numbers: BTreeMap::from([(first, 1)]),
                },
                OpResult::Accepted {
                    op_id: ops[1].id,
                    seq: 2,
                    numbers: BTreeMap::from([(second, 2)]),
                },
            ]
        );
    }

    #[test]
    fn undo_only_reverses_the_callers_action_and_replays_after_restart() {
        let db = TempDb::new();
        let mut authority = db.authority();
        let (alice, bob) = (Uuid::new_v4(), Uuid::new_v4());
        authority
            .submit("you", &[create(alice, "Alice"), create(bob, "Bob")])
            .unwrap();
        let base = authority.state().clone();
        for (actor, task) in [("alice", alice), ("bob", bob)] {
            let done = Op::local(
                actor,
                Intent::SetStatus {
                    task,
                    from: HumanStatus::Open,
                    to: HumanStatus::Done,
                    prerequisite_policy: PrerequisitePolicy::NotApplicable,
                    undo: true,
                },
            );
            assert!(matches!(
                authority.submit(actor, &[done]).unwrap()[0],
                OpResult::Accepted { .. }
            ));
        }
        drop(authority);
        let mut authority = db.authority();
        let undo = Op::local("alice", Intent::Undo);
        let first = authority
            .submit("alice", std::slice::from_ref(&undo))
            .unwrap();
        assert!(matches!(first[0], OpResult::Accepted { .. }), "{first:?}");
        assert_eq!(authority.submit("alice", &[undo]).unwrap(), first);
        assert_eq!(
            authority.state().get(alice).unwrap().status,
            HumanStatus::Open
        );
        assert_eq!(
            authority.state().get(bob).unwrap().status,
            HumanStatus::Done
        );
        let mut replayed = base;
        for row in authority.ops_after(2, 10).unwrap() {
            row.replay(&mut replayed).unwrap();
        }
        assert_eq!(
            serde_json::to_value(&replayed).unwrap(),
            serde_json::to_value(authority.state()).unwrap()
        );
    }

    #[test]
    fn undo_refuses_to_overwrite_another_actors_change() {
        let db = TempDb::new();
        let mut authority = db.authority();
        let task = Uuid::new_v4();
        authority.submit("you", &[create(task, "shared")]).unwrap();
        let mut done = Op::local(
            "alice",
            Intent::SetStatus {
                task,
                from: HumanStatus::Open,
                to: HumanStatus::Done,
                prerequisite_policy: PrerequisitePolicy::NotApplicable,
                undo: true,
            },
        );
        authority
            .submit("alice", std::slice::from_ref(&done))
            .unwrap();
        done = Op::local(
            "bob",
            Intent::SetDue {
                task,
                due: Some("2027-01-01".into()),
            },
        );
        authority.submit("bob", &[done]).unwrap();
        let undo = Op::local("alice", Intent::Undo);
        for result in authority.submit("alice", &[undo.clone(), undo]).unwrap() {
            assert!(
                matches!(result, OpResult::Rejected { reason, .. } if reason.starts_with("stale-undo"))
            );
        }
        assert_eq!(authority.seq(), 3);
        assert_eq!(
            authority.state().get(task).unwrap().status,
            HumanStatus::Done
        );
    }

    #[test]
    fn undo_reverses_two_project_renames_in_reverse_order() {
        let db = TempDb::new();
        let mut authority = db.authority();
        let project = Uuid::new_v4().to_string();
        let mut seed = create(Uuid::new_v4(), "in project");
        let Intent::Create { scope, .. } = &mut seed.intent else {
            unreachable!()
        };
        *scope = TaskScope::Project {
            path: project.clone(),
        };
        assert!(matches!(
            authority.submit("you", &[seed]).unwrap()[0],
            OpResult::Accepted { .. }
        ));
        let rename = |title: &str| Intent::SetProjectTitle {
            project: project.clone(),
            title: Some(title.into()),
        };
        let batch = Op::local(
            "alice",
            Intent::Transaction {
                intents: vec![rename("First"), rename("Second")],
            },
        );
        assert!(matches!(
            authority.submit("alice", &[batch]).unwrap()[0],
            OpResult::Accepted { .. }
        ));
        assert_eq!(authority.state().project_title(&project), Some("Second"));
        let undo = Op::local("alice", Intent::Undo);
        let result = authority.submit("alice", &[undo]).unwrap();
        assert!(matches!(result[0], OpResult::Accepted { .. }), "{result:?}");
        assert_eq!(authority.state().project_title(&project), None);
    }

    #[test]
    fn undo_reverses_a_transaction_that_edits_one_task_twice() {
        let db = TempDb::new();
        let mut authority = db.authority();
        let task = Uuid::new_v4();
        authority.submit("you", &[create(task, "shared")]).unwrap();
        let set = |from, to| Intent::SetStatus {
            task,
            from,
            to,
            prerequisite_policy: PrerequisitePolicy::NotApplicable,
            undo: true,
        };
        let batch = Op::local(
            "alice",
            Intent::Transaction {
                intents: vec![
                    set(HumanStatus::Open, HumanStatus::Ready),
                    set(HumanStatus::Ready, HumanStatus::Done),
                ],
            },
        );
        authority.submit("alice", &[batch]).unwrap();
        let result = authority
            .submit("alice", &[Op::local("alice", Intent::Undo)])
            .unwrap();
        assert!(matches!(result[0], OpResult::Accepted { .. }), "{result:?}");
        assert_eq!(
            authority.state().get(task).unwrap().status,
            HumanStatus::Open
        );
    }

    #[test]
    fn claim_keeps_the_replaced_assignee_in_authority_and_replica_history() {
        use crate::domain::{Assignee, AssigneeKind, SharedField, TaskEventKind};
        let db = TempDb::new();
        let mut authority = db.authority();
        let task = Uuid::new_v4();
        let mut added = create(task, "assigned before claim");
        let Intent::Create { assignee, .. } = &mut added.intent else {
            unreachable!();
        };
        *assignee = Some(Assignee {
            name: "carol".into(),
            kind: AssigneeKind::Person,
        });
        authority.submit("you", &[added]).unwrap();
        let mut replica = authority.state().clone();
        let claim = Op::local("alice", Intent::Claim { task });
        assert!(matches!(
            authority.submit("alice", &[claim]).unwrap()[0],
            OpResult::Accepted { seq: 2, .. }
        ));
        for row in authority.ops_after(1, 10).unwrap() {
            row.replay(&mut replica).unwrap();
        }
        for state in [authority.state(), &replica] {
            let task = state.get(task).unwrap();
            let event = task.history.last().unwrap();
            assert_eq!(event.kind, TaskEventKind::SyncFieldsReplaced);
            assert_eq!(
                event.detail.as_ref().unwrap().replaced,
                [(SharedField::Assignee, Some("carol".into()))].into()
            );
        }
    }

    #[test]
    fn phone_flags_an_old_claim_without_releasing_the_task() {
        use std::time::{Duration, SystemTime};

        let db = TempDb::new();
        let mut authority = db.authority();
        let task = Uuid::new_v4();
        authority
            .submit("you", &[create(task, "long-running")])
            .unwrap();
        let mut claim = Op::local("alice", Intent::Claim { task });
        claim.at = SystemTime::now() - Duration::from_secs(48 * 60 * 60);
        assert!(matches!(
            authority.submit("alice", &[claim]).unwrap()[0],
            OpResult::Accepted { seq: 2, .. }
        ));
        let snapshot = super::super::phone::snapshot(2, authority.state());
        let row = &snapshot["sections"][1]["tasks"][0];
        assert_eq!(row["stale_claim"], true);
        assert_eq!(row["status"], "started");
        assert_eq!(row["assignee"], "alice");

        let mut old = serde_json::to_value(authority.state()).unwrap();
        old["format_version"] = 21.into();
        for event in old["tasks"][0]["history"].as_array_mut().unwrap() {
            if event["kind"] == "claimed" {
                event["kind"] = "status_set".into();
            }
        }
        authority
            .db
            .execute("UPDATE projection SET state = ?1", [old.to_string()])
            .unwrap();
        drop(authority);
        let mut upgraded = db.authority();
        assert_eq!(super::super::phone::snapshot(2, upgraded.state()), snapshot);
        let reassign = Op::local(
            "you",
            Intent::SetAssignee {
                tasks: vec![task],
                assignee: Some(crate::domain::Assignee::person("bob")),
            },
        );
        assert!(matches!(
            upgraded.submit("you", &[reassign]).unwrap()[0],
            OpResult::Accepted { seq: 3, .. }
        ));
        let snapshot = super::super::phone::snapshot(3, upgraded.state());
        let row = &snapshot["sections"][1]["tasks"][0];
        assert_eq!(row["stale_claim"], false);
        assert_eq!(row["status"], "started");
        assert_eq!(row["assignee"], "bob");
    }

    #[test]
    fn only_first_claim_wins_and_the_winners_queued_edit_replays() {
        let db = TempDb::new();
        let mut authority = db.authority();
        let task = Uuid::new_v4();
        authority.submit("you", &[create(task, "before")]).unwrap();
        let claim = |actor| Op::local(actor, Intent::Claim { task });
        let first = claim("alice");
        assert!(matches!(
            authority
                .submit("alice", std::slice::from_ref(&first))
                .unwrap()[0],
            OpResult::Accepted { seq: 2, .. }
        ));
        assert!(matches!(
            &authority.submit("bob", &[claim("bob")]).unwrap()[0],
            OpResult::Rejected { reason, .. } if reason.starts_with("not-claimable:")
        ));
        assert!(matches!(
            authority.submit("alice", &[first]).unwrap()[0],
            OpResult::Accepted { seq: 2, .. }
        ));
        let mut offline = authority.state().clone();
        let edit = Op::local(
            "alice",
            Intent::EditTask {
                task,
                patch: Box::new(crate::domain::TaskPatch {
                    title: Some("edited offline".into()),
                    ..Default::default()
                }),
            },
        );
        offline.apply(&edit).unwrap();
        assert!(matches!(
            authority.submit("alice", &[edit]).unwrap()[0],
            OpResult::Accepted { seq: 3, .. }
        ));
        let task = authority.state().get(task).unwrap();
        assert_eq!(task.status, HumanStatus::Started);
        assert_eq!(task.assignee.as_deref(), Some("alice"));
        assert_eq!(task.title, "edited offline");
        assert!(task.dispatch.is_none());
    }

    #[test]
    fn actors_without_valid_assignee_names_cannot_claim() {
        let db = TempDb::new();
        let mut authority = db.authority();
        let task = Uuid::new_v4();
        authority
            .submit("you", &[create(task, "still open")])
            .unwrap();
        for actor in ["me", "two words", "Alice"] {
            let claim = Op::local(actor, Intent::Claim { task });
            assert!(matches!(
                &authority.submit(actor, &[claim]).unwrap()[0],
                OpResult::Rejected { reason, .. } if reason.starts_with("invalid-assignee:")
            ));
        }
        let task = authority.state().get(task).unwrap();
        assert_eq!(task.status, HumanStatus::Open);
        assert!(task.assignee.is_none());
    }

    #[test]
    fn dispatch_is_retained_only_in_the_owning_host_projection() {
        use crate::{
            domain::{AgentHost, Dispatch},
            sync_client::{Config, Snapshot},
        };
        let db = TempDb::new();
        let mut authority = db.authority();
        let task = Uuid::new_v4();
        authority.submit("you", &[create(task, "shared")]).unwrap();
        let mut replica = authority.state().clone();
        let machine = Uuid::new_v4();
        let elsewhere = Uuid::new_v4();
        let record = |actor, machine, expected_revision| {
            let record = Dispatch {
                argv: vec!["agent".into()],
                worktree: "/local/only".into(),
                branch: "feature".into(),
                base: None,
                base_ref: None,
                base_commit: None,
                base_remote: None,
                host: AgentHost::Herdr,
                session: "workspace".into(),
                at: std::time::UNIX_EPOCH,
                cleaned: false,
            };
            Op::local(
                actor,
                Intent::RecordSharedDispatch {
                    task,
                    machine,
                    expected_revision,
                    record: Box::new(record),
                },
            )
        };
        let config = |actor, host: Option<Uuid>| {
            let host = host.map_or_else(String::new, |id| format!("host_id = \"{id}\"\n"));
            Config::parse(&format!(
                "[sync]\nendpoint = \"http://127.0.0.1:8080\"\nworkspace = \"{}\"\nactor = \"{actor}\"\ntoken = \"test\"\n{host}", Uuid::new_v4(),
            )).unwrap()
        };
        let mut first = record("alice", Uuid::nil(), replica.get(task).unwrap().revision);
        assert!(config("alice", None).wire_op(&mut first).is_err());
        config("alice", Some(machine)).wire_op(&mut first).unwrap();
        let accepted = authority.submit("alice", &[first]).unwrap();
        assert!(
            matches!(accepted[0], OpResult::Accepted { .. }),
            "{accepted:?}"
        );
        let revision = authority.state().get(task).unwrap().revision;
        for (actor, wrong) in [("alice", elsewhere), ("bob", machine)] {
            let refused = authority
                .submit(actor, &[record(actor, wrong, revision)])
                .unwrap();
            assert!(
                matches!(&refused[0], OpResult::Rejected { reason, .. } if reason.contains("other-host"))
            );
        }
        for row in authority.ops_after(1, 10).unwrap() {
            row.replay(&mut replica).unwrap();
        }
        drop(authority);
        assert_eq!(
            serde_json::to_value(&replica).unwrap(),
            serde_json::to_value(db.authority().state()).unwrap()
        );
        for (actor, host, visible) in [
            ("alice", Some(machine), true),
            ("alice", Some(elsewhere), false),
            ("bob", Some(machine), false),
            ("alice", None, false),
        ] {
            let state = config(actor, host)
                .project_snapshot(Snapshot {
                    seq: 2,
                    state: replica.clone(),
                })
                .unwrap();
            let task = state.get(task).unwrap();
            assert_eq!(task.status, HumanStatus::Open);
            assert_eq!(task.dispatch.is_some(), visible);
        }
    }

    /// Unsupported actions are refused, never logged.
    #[test]
    fn nested_undo_and_dispatch_are_refused() {
        let db = TempDb::new();
        let mut authority = db.authority();
        let task = Uuid::new_v4();
        authority.submit("you", &[create(task, "kept")]).unwrap();
        let dispatch = Intent::Dispatch {
            change: Box::new(crate::domain::DispatchIntent::ReleaseStart {
                task,
                prerequisite: task,
            }),
        };
        let ops = [
            Op::local("you", dispatch.clone()),
            Op::local(
                "you",
                Intent::Transaction {
                    intents: vec![Intent::Undo],
                },
            ),
            Op::local(
                "you",
                Intent::Transaction {
                    intents: vec![dispatch],
                },
            ),
        ];
        let state = serde_json::to_value(authority.state()).unwrap();
        for _ in 0..2 {
            // The resend gets the same refusal.
            let results = authority.submit("you", &ops).unwrap();
            assert!(
                results.iter().all(|result| matches!(
                    result,
                    OpResult::Rejected { reason, .. } if reason.starts_with("not-on-server")
                )),
                "{results:?}"
            );
        }
        assert_eq!(
            authority.op_count().unwrap(),
            1,
            "only the create is logged"
        );
        assert_eq!(serde_json::to_value(authority.state()).unwrap(), state);
    }

    /// A resend is the same op even when its stored text differs, say in key order.
    #[test]
    fn a_resend_matches_the_stored_op_parsed_not_as_text() {
        let db = TempDb::new();
        let mut authority = db.authority();
        let op = create(Uuid::new_v4(), "stored");
        let first = authority.submit("you", std::slice::from_ref(&op)).unwrap();
        let mut value = serde_json::to_value(&op).unwrap();
        let reordered: serde_json::Map<String, serde_json::Value> = value
            .as_object_mut()
            .unwrap()
            .iter()
            .rev()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        let text = serde_json::Value::Object(reordered).to_string();
        assert_ne!(text, serde_json::to_string(&op).unwrap());
        authority
            .db
            .execute(
                "UPDATE ops SET body = ?1 WHERE op_id = ?2",
                params![text, op.id.to_string()],
            )
            .unwrap();
        assert_eq!(authority.submit("you", &[op]).unwrap(), first);
    }

    /// A client that takes the snapshot, then replays the ops after its seq,
    /// reaches the authority's state exactly; pages come in seq order.
    #[test]
    fn a_snapshot_plus_the_ops_after_it_replays_to_the_authority_state() {
        let db = TempDb::new();
        let mut authority = db.authority();
        let (first, second, third) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        authority
            .submit(
                "you",
                &[
                    create(first, "first"),
                    create(second, "second"),
                    start(first),
                ],
            )
            .unwrap();
        let (snapshot_seq, mut replica) = (authority.seq(), authority.state().clone());
        let step = Op::local(
            "you",
            Intent::Step {
                task: second,
                change: crate::domain::StepChange::Insert {
                    step: crate::domain::NewStep {
                        id: Uuid::new_v4(),
                        text: "a step".into(),
                    },
                    anchor: crate::domain::StepAnchor::End,
                },
                undo: true,
            },
        );
        let later = [create(third, "third"), step, start(second)];
        authority.submit("you", &later).unwrap();
        assert_eq!(authority.seq(), 6);

        let page = authority.ops_after(snapshot_seq, 2).unwrap();
        assert_eq!(page.iter().map(|row| row.seq).collect::<Vec<_>>(), [4, 5]);
        let rest = authority.ops_after(5, 2).unwrap();
        assert_eq!(rest.iter().map(|row| row.seq).collect::<Vec<_>>(), [6]);
        for row in page.iter().chain(&rest) {
            row.replay(&mut replica).unwrap();
        }
        assert_eq!(
            serde_json::to_value(&replica).unwrap(),
            serde_json::to_value(authority.state()).unwrap()
        );
        assert_eq!(replica.get(third).unwrap().number, Some(3));
        assert!(authority.ops_after(6, 10).unwrap().is_empty());
    }

    /// The token's actor is who every event of its ops names.
    #[test]
    fn events_name_the_actor_that_pushed_the_op() {
        let db = TempDb::new();
        let mut authority = db.authority();
        let task = Uuid::new_v4();
        let mut made = create(task, "by mark");
        made.actor = "mark".into();
        let mut started = start(task);
        started.actor = "mark".into();
        let results = authority.submit("mark", &[made, started]).unwrap();
        assert!(results
            .iter()
            .all(|result| matches!(result, OpResult::Accepted { .. })));
        let history = &authority.state().get(task).unwrap().history;
        assert_eq!(history.len(), 2);
        assert!(history
            .iter()
            .all(|event| event.by.as_deref() == Some("mark")));
    }
}
