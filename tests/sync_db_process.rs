//! Verify an authority's accepted writes survive another process opening its database.

use std::{fs, path::PathBuf, process::Command};
use tsk_tui::domain::{Intent, Op, ProvenanceOrigin, TaskScope};
use tsk_tui::sync::{
    authority::{Authority, OpResult},
    db,
};
use uuid::Uuid;

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn accepted_writes_survive_a_token_command_and_reopen() {
    let scratch = Scratch(std::env::temp_dir().join(format!("tsk-db-process-{}", Uuid::new_v4())));
    fs::create_dir(&scratch.0).unwrap();
    let path = scratch.0.join("authority.db");
    let config = scratch.0.join("server.toml");
    fs::write(
        &config,
        format!(
            "[server]\nlisten = '127.0.0.1:0'\ndatabase = '{}'\n",
            path.display()
        ),
    )
    .unwrap();
    let mut authority = Authority::load(db::open(&path).unwrap()).unwrap();
    let write = |authority: &mut Authority| {
        let task = Uuid::new_v4();
        let op = Op::local(
            "you",
            Intent::Create {
                task,
                title: format!("task {task}"),
                notes: None,
                scope: TaskScope::Global,
                provenance: ProvenanceOrigin::Manual,
                thread: None,
                assignee: None,
                base: None,
                due: None,
                after: vec![],
                steps: vec![],
            },
        );
        assert!(matches!(
            authority.submit("you", &[op]).unwrap().as_slice(),
            [OpResult::Accepted { .. }]
        ));
        task
    };
    let first = write(&mut authority);
    let output = Command::new(env!("CARGO_BIN_EXE_tsk-sync"))
        .args(["token", "list"])
        .arg(&config)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let second = write(&mut authority);
    let shell = Command::new("sqlite3").arg(&path).arg("select 1").output();
    if let Ok(output) = shell {
        assert!(output.status.success());
    }
    let third = write(&mut authority);
    drop(authority);
    let reopened = Authority::load(db::open(&path).unwrap()).unwrap();
    assert_eq!(reopened.seq(), 3);
    assert!(reopened.state().get(first).is_some());
    assert!(reopened.state().get(second).is_some());
    assert!(reopened.state().get(third).is_some());
}
