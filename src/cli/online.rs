//! Shared-workspace CLI save boundary.

use std::{collections::BTreeMap, path::Path};

use uuid::Uuid;

use crate::{
    domain::{acting_as, record_ops, DomainState, Intent, Op},
    store::TaskStore,
    sync_client::{outbox::Outbox, Client, ClientError, Config, OpResult},
};

pub(super) type Numbers = BTreeMap<Uuid, u64>;

pub(super) fn configured(dir: &Path) -> Result<bool, String> {
    config(dir).map(|config| config.is_some())
}

fn config(dir: &Path) -> Result<Option<Config>, String> {
    Config::load(dir).map_err(|error| format!("sync configuration: {error}"))
}

pub(super) fn load(
    store: &TaskStore,
    include_trash: bool,
) -> Result<(DomainState, Vec<crate::store::TrashLine>), String> {
    match config(store.path())? {
        Some(config) => {
            let client = Client::new(&config);
            let mut outbox = open_outbox(store.path(), &config)?;
            Ok((refresh(&config, &client, &mut outbox)?, Vec::new()))
        }
        None => {
            let domain = store.load().map_err(|error| error.to_string())?;
            let trash = if include_trash {
                store.load_trash().map_err(|error| error.to_string())?
            } else {
                Vec::new()
            };
            Ok((domain, trash))
        }
    }
}

fn refresh(config: &Config, client: &Client, outbox: &mut Outbox) -> Result<DomainState, String> {
    flush(client, outbox)?;
    // A write can lose its response even when reads still succeed. Reconcile an
    // exact log match before replaying the remaining queue over the new base.
    match client.pull(outbox.confirmed(), outbox.first()) {
        Ok((snapshot, Some(_))) => {
            let id = outbox.first().expect("pull matched the head").id;
            outbox
                .acknowledge(id, Some(snapshot))
                .map_err(outbox_error)?;
        }
        Ok((snapshot, None)) => outbox.confirm(snapshot).map_err(outbox_error)?,
        Err(ClientError::Transport) => {}
        Err(error) => return Err(error.to_string()),
    }
    outbox.projection(config)
}

fn outbox_error(error: std::io::Error) -> String {
    format!("sync outbox: {error}")
}

fn open_outbox(dir: &Path, config: &Config) -> Result<Outbox, String> {
    Outbox::open(dir, config).map_err(outbox_error)
}

/// None means the authority is unreachable; its cached projection remains usable.
fn flush(client: &Client, outbox: &mut Outbox) -> Result<Option<Numbers>, String> {
    let mut assigned = Numbers::new();
    while let Some(op) = outbox.first() {
        let id = op.id;
        let outcome = match client.push(std::slice::from_ref(op)) {
            Ok(mut results) => results.pop().expect("transport verified one result"),
            Err(ClientError::Http(403)) => OpResult::Rejected {
                op_id: id,
                reason: "the token cannot write".into(),
            },
            Err(ClientError::Transport) => return Ok(None),
            Err(error) => {
                return Err(format!(
                    "{error}; operation {id} is queued and will be retried on the next command"
                ))
            }
        };
        match outcome {
            OpResult::Accepted { seq, numbers, .. } => {
                let (snapshot, observed) = match client.pull(outbox.confirmed(), Some(op)) {
                    Ok(pull) => pull,
                    Err(ClientError::Transport) => return Ok(None),
                    Err(error) => return Err(format!("{error}; operation {id} is still queued")),
                };
                if observed != Some(seq) {
                    return Err(format!(
                        "authority log did not confirm operation {id} at sequence {seq}"
                    ));
                }
                outbox
                    .acknowledge(id, Some(snapshot))
                    .map_err(outbox_error)?;
                assigned.extend(numbers);
            }
            OpResult::Rejected { reason, .. } => {
                outbox.acknowledge(id, None).map_err(outbox_error)?;
                return Err(format!("authority refused operation {id}: {reason}"));
            }
        }
    }
    Ok(Some(assigned))
}

pub(super) fn transition<T>(
    store: &TaskStore,
    work: impl FnOnce(&mut DomainState) -> Result<(T, bool), String>,
) -> Result<T, String> {
    transition_numbered(store, work).map(|(result, _)| result)
}

pub(super) fn transition_numbered<T>(
    store: &TaskStore,
    work: impl FnOnce(&mut DomainState) -> Result<(T, bool), String>,
) -> Result<(T, Option<Numbers>), String> {
    let Some(config) = config(store.path())? else {
        return store
            .locked_transition_if_changed(work)
            .map(|result| (result, None));
    };
    let client = Client::new(&config);
    let mut outbox = open_outbox(store.path(), &config)?;
    let mut state = refresh(&config, &client, &mut outbox)?;
    let (result, ops) = acting_as(&config.actor, || record_ops(|| work(&mut state)));
    let (result, changed) = result?;
    if !changed {
        return Ok((result, Some(Numbers::new())));
    }
    let mut op = match ops.len() {
        0 => return Err("an online change did not produce an operation".into()),
        1 => ops.into_iter().next().expect("one op"),
        // Plans can create several tasks. Use one authority operation so refusal doesn't
        // leave a partially confirmed save. These are local creates with explicit IDs.
        _ => Op::local(
            &config.actor,
            Intent::Transaction {
                intents: ops.into_iter().map(|op| op.intent).collect(),
            },
        ),
    };
    config.wire_op(&mut op)?;
    let id = op.id;
    outbox.enqueue(op).map_err(outbox_error)?;
    let numbers = flush(&client, &mut outbox)?
        .ok_or_else(|| format!("operation {id} is queued offline; run tsk list to retry it"))?;
    Ok((result, Some(numbers)))
}

#[cfg(all(test, feature = "sync-server", unix))]
mod tests {
    use std::{fs, io::Write};

    use super::*;
    use crate::sync::{authority::Authority, db, server::SyncServer, tokens};

    #[test]
    fn two_cli_clients_share_authority_numbers_and_remap_project_paths() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        db::migrate(&mut db).unwrap();
        let writer = tokens::add(&db, "alice", tokens::Scope::Write).unwrap();
        let second_writer = tokens::add(&db, "bob", tokens::Scope::Write).unwrap();
        let mut server =
            SyncServer::bind("127.0.0.1:0".parse().unwrap(), Authority::load(db).unwrap()).unwrap();
        let address = server.local_addr();
        let serve = std::thread::spawn(move || {
            for _ in 0..12 {
                server.serve_one().unwrap();
            }
        });

        let temp = std::env::temp_dir().join(format!("tsk-online-{}", Uuid::new_v4()));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(temp.clone());
        let clients = [("alice", writer), ("bob", second_writer)].map(|(actor, token)| {
            let dir = temp.join(actor);
            let project = dir.join("my-project");
            fs::create_dir_all(&project).unwrap();
            fs::write(dir.join("config.toml"), "[board]\nme = \"carol\"\n").unwrap();
            let mut file =
                crate::fsperm::create_private_file(&dir.join(crate::sync_client::CONFIG_FILE))
                    .unwrap();
            writeln!(
                file,
                r#"
[sync]
endpoint = "http://{address}"
workspace = "53884d0a-0e6d-46af-ba3d-b9c38207adf8"
actor = "{actor}"
token = "{token}"

[projects]
"{}" = "8c7c397d-54b5-4c82-869f-49d87d121cd7"
"#,
                project.display()
            )
            .unwrap();
            (dir, project)
        });
        let [(alice, alice_project), (bob, bob_project)] = clients;
        let run = |dir: &Path, args: &[&str]| {
            let mut argv = vec!["tsk".to_owned()];
            argv.extend(args.iter().map(ToString::to_string));
            argv.push(format!("--state-dir={}", dir.display()));
            crate::cli::run_with(argv, std::io::empty(), false)
        };
        let added = run(
            &alice,
            &[
                "add",
                "--title",
                "shared task",
                "-p",
                alice_project.to_str().unwrap(),
                "--assignee",
                "carol",
                "--json",
            ],
        );
        assert_eq!(added.code, 0, "{added:?}");
        let added: serde_json::Value = serde_json::from_str(&added.stdout).unwrap();
        assert_eq!(added["number"], 1);
        assert_eq!(added["assignee"], "carol");

        let blocked = run(&alice, &["status", "T1", "blocked", "--on", "carol"]);
        assert_eq!(blocked.code, 0, "{blocked:?}");
        let edited = run(&bob, &["edit", "T1", "--title", "edited by Bob"]);
        assert_eq!(edited.code, 0, "{edited:?}");
        let listed = run(&bob, &["list", "T1", "--json"]);
        assert_eq!(listed.code, 0, "{listed:?}");
        let listed: serde_json::Value = serde_json::from_str(&listed.stdout).unwrap();
        assert_eq!(listed[0]["number"], 1);
        assert_eq!(listed[0]["project"], bob_project.to_str().unwrap());
        assert_eq!(listed[0]["status"], "blocked");
        assert_eq!(listed[0]["title"], "edited by Bob");
        assert_eq!(listed[0]["block"]["on"], "other:carol");
        assert_eq!(listed[0]["activity"][0]["by"], "bob");
        assert_eq!(listed[0]["activity"][1]["by"], "alice");
        let filtered = run(&bob, &["list", "--all", "--assignee", "carol", "--json"]);
        assert_eq!(filtered.code, 0, "{filtered:?}");
        let filtered: serde_json::Value = serde_json::from_str(&filtered.stdout).unwrap();
        assert_eq!(filtered[0]["number"], 1);
        let deleted = run(&bob, &["list", "--deleted", "--all", "--json"]);
        assert_eq!(deleted.code, 0, "{deleted:?}");
        assert_eq!(deleted.stdout.trim(), "[]");
        assert!(!alice.join("tsk.json").exists());
        assert!(!bob.join("tsk.json").exists());
        assert!(!bob.join("tsk.json.lock").exists());

        let refused = run(&bob, &["reply", "T1", "should not launch", "--send"]);
        assert_eq!(refused.code, 1, "{refused:?}");
        assert!(refused
            .stderr
            .contains("not available in an online workspace"));
        serve.join().unwrap();
    }
}
