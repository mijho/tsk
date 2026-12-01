//! Offline import from an explicit, frozen local board copy.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::path::Path;

use uuid::Uuid;

use crate::domain::DomainState;
use crate::store::TaskStore;

use super::{authority::Authority, db};

/// Seed a new, private database. Read the source and mapping before opening the destination.
pub fn import_board(
    source: &Path,
    mapping: &Path,
    destination: &Path,
) -> Result<usize, Box<dyn std::error::Error>> {
    let pairs: Vec<(String, Uuid)> = serde_json::from_reader(fs::File::open(mapping)?)?;
    let state = TaskStore::read_import_source(source)?;
    let trash_path = source.with_file_name("trash.jsonl");
    let trash = match fs::read_to_string(trash_path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.into()),
    };
    let state = prepare(state, pairs, &trash)?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut sidecar = destination.as_os_str().to_owned();
        sidecar.push(suffix);
        match fs::symlink_metadata(sidecar) {
            Ok(_) => return Err("import destination has existing SQLite sidecars".into()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(destination)?;
    let mut connection = db::open(destination)?;
    Authority::import_baseline(&mut connection, &state)?;
    Ok(state.tasks().len())
}

fn prepare(
    state: DomainState,
    mapping: Vec<(String, Uuid)>,
    trash: &str,
) -> Result<DomainState, String> {
    let mut projects = BTreeMap::new();
    let mut project_ids = BTreeSet::new();
    for (path, id) in mapping {
        if !Path::new(&path).is_absolute()
            || id.is_nil()
            || !project_ids.insert(id)
            || projects.insert(path, id).is_some()
        {
            return Err(
                "import project mapping must pair unique absolute paths and non-nil UUIDs".into(),
            );
        }
    }
    let mut ids = BTreeSet::new();
    let mut numbers = BTreeSet::new();
    let mut notices = BTreeSet::new();
    let mut catalogs = BTreeSet::new();
    for task in state.tasks() {
        if task.id.is_nil() || !ids.insert(task.id) {
            return Err("import source has a missing or duplicate task ID".into());
        }
        let valid_number = match &task.notice {
            Some(notice) => {
                task.number.is_none()
                    && catalogs.insert(&notice.catalog_id)
                    && notice.number.is_some_and(|n| n > 0 && notices.insert(n))
            }
            None => task.number.is_some_and(|n| n > 0 && numbers.insert(n)),
        };
        if !valid_number {
            return Err("import source has a missing or duplicate task or notice number".into());
        }
    }
    // Hard trash stays in the private source archive. Reserve any numbers it held.
    #[derive(serde::Deserialize)]
    struct TrashIdentity {
        task: Identity,
    }
    #[derive(serde::Deserialize)]
    struct Identity {
        id: Uuid,
        number: u64,
    }
    for line in trash.lines().filter(|line| !line.trim().is_empty()) {
        let row: TrashIdentity =
            serde_json::from_str(line).map_err(|_| "invalid trash row in the frozen source")?;
        if row.task.id.is_nil()
            || !ids.insert(row.task.id)
            || row.task.number == 0
            || !numbers.insert(row.task.number)
        {
            return Err("trash contains a missing or conflicting task identity".into());
        }
    }
    let map = |key: &str| {
        projects.get(key).map(Uuid::to_string).ok_or_else(|| {
            "import project mapping does not cover every stored project path".to_owned()
        })
    };
    // The same projection boundary remaps scopes and strips local undo and dispatch data.
    let mut state = state.project_for_client(None, "", map)?;
    let next = |current: u64, used: BTreeSet<u64>| {
        used.last()
            .copied()
            .unwrap_or(0)
            .checked_add(1)
            .map(|next| current.max(next))
            .filter(|next| *next < u64::MAX)
            .ok_or_else(|| "import source exhausted its number allocator".to_owned())
    };
    state.next_task_number = next(state.next_task_number, numbers)?;
    state.next_notice_number = next(state.next_notice_number, notices)?;
    state.clear_merge_bases();
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{HumanStatus, ProvenanceOrigin, TaskScope};

    #[test]
    fn remaps_project_keys_without_changing_task_data_and_reserves_trash_numbers() {
        let mut source = DomainState::new();
        let path = if cfg!(windows) {
            r"C:\local\project"
        } else {
            "/local/project"
        };
        let id = source
            .create(
                "from the board",
                None,
                TaskScope::Project { path: path.into() },
                ProvenanceOrigin::Manual,
                None,
            )
            .unwrap();
        source.assign_numbers_for_persistence();
        source.set_project_title(path, "Imported project").unwrap();
        source.set_status(id, HumanStatus::Done).unwrap();
        source.clear_merge_bases();
        let mut expected = serde_json::to_value(source.get(id).unwrap()).unwrap();
        let project = Uuid::new_v4();
        let trash = serde_json::json!({"task": {"id": Uuid::new_v4(), "number": 99}});
        let wire = prepare(
            source.clone(),
            vec![(path.into(), project)],
            &trash.to_string(),
        )
        .unwrap();
        expected["scope"]["project"]["path"] = project.to_string().into();
        assert_eq!(
            serde_json::to_value(wire.get(id).unwrap()).unwrap(),
            expected
        );
        assert_eq!(
            wire.project_title(&project.to_string()),
            Some("Imported project")
        );
        assert_eq!(wire.next_task_number, 100);
        assert!(prepare(source.clone(), vec![], "").is_err());
        assert!(prepare(
            source,
            vec![(path.into(), project), (path.into(), project)],
            ""
        )
        .is_err());
    }
}
