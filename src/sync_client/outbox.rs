use std::{
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
    time::SystemTime,
};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    domain::{DomainState, Op, STORE_FORMAT_VERSION},
    fsperm,
};

use super::{Config, Snapshot};

const FILE: &str = "sync-outbox.json";
const VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    version: u32,
    workspace: Uuid,
    endpoint: String,
    actor: String,
    pending: Vec<Op>,
    #[serde(default)]
    confirmed: Option<Snapshot>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    rejected: Vec<Rejection>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rejection {
    id: Uuid,
    at: SystemTime,
    reason: String,
}

/// Hold the workspace lock from load through any push and acknowledgment. A retry
/// must send the stored envelope, not reconstruct it from the original command.
pub(crate) struct Outbox {
    _lock: File,
    dir: PathBuf,
    document: Document,
}

impl Outbox {
    pub(crate) fn open(dir: &Path, config: &Config) -> io::Result<Self> {
        fsperm::ensure_private_dir(dir)?;
        let lock = fsperm::open_lock_file(&dir.join("sync-outbox.lock"))?;
        lock.lock()?;
        let endpoint = config.endpoint.to_string();
        let document = match fs::read(dir.join(FILE)) {
            Ok(bytes) => serde_json::from_slice::<Document>(&bytes).map_err(io::Error::other)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Document {
                version: VERSION,
                workspace: config.workspace,
                endpoint: endpoint.clone(),
                actor: config.actor.clone(),
                pending: Vec::new(),
                confirmed: None,
                rejected: Vec::new(),
            },
            Err(error) => return Err(error),
        };
        if document.version != VERSION {
            return Err(io::Error::other("unsupported sync outbox version"));
        }
        if document.workspace != config.workspace
            || document.endpoint != endpoint
            || document.actor != config.actor
        {
            return Err(io::Error::other(
                "sync outbox belongs to another workspace, endpoint, or actor",
            ));
        }
        if document.pending.iter().any(|op| op.actor != document.actor) {
            return Err(io::Error::other(
                "sync outbox contains an operation by another actor",
            ));
        }

        Ok(Self {
            _lock: lock,
            dir: dir.into(),
            document,
        })
    }

    pub(crate) fn first(&self) -> Option<&Op> {
        self.document.pending.first()
    }

    pub(crate) fn confirmed(&self) -> Option<&Snapshot> {
        // Protocol 2 rebuilds shared history. Keep the v19 cursor as a floor,
        // but require a fresh snapshot before replay or push.
        self.document
            .confirmed
            .as_ref()
            .filter(|snapshot| snapshot.state.format_version() != 19)
    }

    pub(crate) fn confirm(&mut self, snapshot: Snapshot) -> io::Result<()> {
        self.check_snapshot(&snapshot)?;
        self.document.confirmed = Some(snapshot);
        self.save()
    }

    fn check_snapshot(&self, snapshot: &Snapshot) -> io::Result<()> {
        if snapshot.state.format_version() != STORE_FORMAT_VERSION {
            return Err(io::Error::other("unsupported sync snapshot format"));
        }
        if self
            .document
            .confirmed
            .as_ref()
            .is_some_and(|old| snapshot.seq < old.seq)
        {
            return Err(io::Error::other("sync authority snapshot moved backwards"));
        }
        Ok(())
    }

    pub(crate) fn projection(&self, config: &Config) -> Result<DomainState, String> {
        let mut snapshot = self
            .confirmed()
            .cloned()
            .ok_or("sync authority unavailable and no confirmed snapshot is cached")?;
        self.check_snapshot(&snapshot)
            .map_err(|error| error.to_string())?;
        for op in &self.document.pending {
            snapshot
                .state
                .apply(op)
                .map_err(|error| format!("cannot replay queued operation {}: {error}", op.id))?;
        }
        // Pending creates stay unnumbered: the CLI names them `T~<id prefix>` until the
        // authority's number arrives with the confirmed snapshot.
        let mut state = config.project_snapshot(snapshot)?;
        for rejection in &self.document.rejected {
            state
                .add_sync_rejection_notice(rejection.id, rejection.at, &rejection.reason)
                .map_err(|error| error.to_string())?;
        }
        state.assign_notice_numbers();
        Ok(state)
    }

    pub(crate) fn enqueue(&mut self, op: Op) -> io::Result<()> {
        if op.actor != self.document.actor
            || self.document.pending.iter().any(|old| old.id == op.id)
        {
            return Err(io::Error::other(
                "invalid actor or duplicate operation in sync outbox",
            ));
        }
        self.document.pending.push(op);
        self.save()
    }

    pub(crate) fn acknowledge(&mut self, id: Uuid, confirmed: Snapshot) -> io::Result<()> {
        self.check_snapshot(&confirmed)?;
        self.check_head(id)?;
        self.document.confirmed = Some(confirmed);
        self.document.pending.remove(0);
        self.save()
    }

    pub(crate) fn reject(&mut self, id: Uuid, reason: String) -> io::Result<()> {
        self.check_head(id)?;
        self.document.pending.remove(0);
        self.document.rejected.push(Rejection {
            id,
            at: SystemTime::now(),
            reason,
        });
        self.save()
    }

    fn check_head(&self, id: Uuid) -> io::Result<()> {
        if self.first().is_none_or(|op| op.id != id) {
            return Err(io::Error::other(
                "sync outbox acknowledgment is out of order",
            ));
        }
        Ok(())
    }

    fn save(&self) -> io::Result<()> {
        let tmp = self.dir.join(format!(".{FILE}.{}", Uuid::new_v4()));
        let result = (|| {
            let mut file = fsperm::create_private_file(&tmp)?;
            serde_json::to_writer(&mut file, &self.document).map_err(io::Error::other)?;
            file.flush()?;
            file.sync_all()?;
            drop(file);
            fsperm::replace_file(&tmp, &self.dir.join(FILE))?;
            #[cfg(unix)]
            File::open(&self.dir)?.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::Intent;

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let next = NEXT.fetch_add(1, Ordering::Relaxed);
            Self(std::env::temp_dir().join(format!("tsk-outbox-{next}-{}", Uuid::new_v4())))
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn upgrade_preserves_the_cursor_floor_and_pending_envelope() {
        let temp = Temp::new();
        let config = Config::parse(&super::super::tests::valid()).unwrap();
        let op = Op::local(
            &config.actor,
            Intent::HideAssignee {
                name: "example".into(),
            },
        );
        let snapshot = |seq| Snapshot {
            seq,
            state: DomainState::new(),
        };
        {
            let mut outbox = Outbox::open(&temp.0, &config).unwrap();
            let mut old = serde_json::to_value(snapshot(9)).unwrap();
            old["state"]["format_version"] = 19.into();
            outbox.document.confirmed = Some(serde_json::from_value(old).unwrap());
            outbox.enqueue(op.clone()).unwrap();
        }
        for _ in 0..2 {
            let mut outbox = Outbox::open(&temp.0, &config).unwrap();
            assert!(
                outbox.confirmed().is_none(),
                "v19 must not be a replay base"
            );
            assert!(outbox
                .confirm(snapshot(8))
                .unwrap_err()
                .to_string()
                .contains("moved backwards"));
            assert_eq!(outbox.first(), Some(&op));
        }
        let mut outbox = Outbox::open(&temp.0, &config).unwrap();
        outbox.confirm(snapshot(9)).unwrap();
        assert_eq!(outbox.confirmed().unwrap().seq, 9);
        assert_eq!(outbox.first(), Some(&op));
    }

    #[test]
    fn pending_envelope_survives_reopen_until_its_own_acknowledgment() {
        let temp = Temp::new();
        let dir = temp.0.clone();
        let config = Config::parse(&super::super::tests::valid()).unwrap();
        let op = Op::local(
            &config.actor,
            Intent::HideAssignee {
                name: "example".into(),
            },
        );
        {
            let mut outbox = Outbox::open(&dir, &config).unwrap();
            outbox
                .confirm(Snapshot {
                    seq: 0,
                    state: DomainState::new(),
                })
                .unwrap();
            outbox.enqueue(op.clone()).unwrap();
            assert!(outbox
                .acknowledge(Uuid::new_v4(), outbox.confirmed().unwrap().clone())
                .is_err());
        }
        let mut other = Config::parse(&super::super::tests::valid()).unwrap();
        other.workspace = Uuid::new_v4();
        assert!(Outbox::open(&dir, &other).is_err());
        {
            let mut outbox = Outbox::open(&dir, &config).unwrap();
            assert_eq!(outbox.first(), Some(&op));
            assert!(outbox
                .projection(&config)
                .unwrap()
                .hidden_assignees()
                .contains("example"));
            outbox
                .acknowledge(op.id, outbox.confirmed().unwrap().clone())
                .unwrap();
            assert!(!outbox
                .projection(&config)
                .unwrap()
                .hidden_assignees()
                .contains("example"));
        }
        assert!(Outbox::open(&dir, &config).unwrap().first().is_none());
        {
            let mut outbox = Outbox::open(&dir, &config).unwrap();
            outbox.enqueue(op.clone()).unwrap();
            assert!(outbox.reject(Uuid::new_v4(), "wrong head".into()).is_err());
            outbox.reject(op.id, "not permitted".into()).unwrap();
        }
        {
            let outbox = Outbox::open(&dir, &config).unwrap();
            assert!(outbox.first().is_none());
            assert!(outbox.confirmed().unwrap().state.tasks().is_empty());
            let projection = outbox.projection(&config).unwrap();
            let [task] = projection.tasks() else {
                panic!("expected exactly one rejection notice");
            };
            assert_eq!(task.scope, crate::domain::TaskScope::Global);
            assert_eq!(task.notes.as_deref(), Some("not permitted"));
            assert_eq!(task.notice.as_ref().unwrap().number, Some(1));
            assert_eq!(task.number, None);
            assert_eq!(task.id, outbox.projection(&config).unwrap().tasks()[0].id);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(dir.join(FILE)).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }
}
