//! Shared-workspace CLI save boundary.

use std::{collections::BTreeMap, path::Path};

use uuid::Uuid;

use crate::{
    domain::{acting_as, record_ops, DomainState, Intent, Op},
    store::TaskStore,
    sync_client::{outbox::Outbox, Client, ClientError, Config, OpResult},
};

pub(super) type Numbers = BTreeMap<Uuid, u64>;

/// Where a write landed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Saved {
    /// The local store: numbers are the store's own.
    Local,
    /// The authority confirmed it and numbered what it created.
    Confirmed(Numbers),
    /// The authority is unreachable: the op is queued in the outbox, and what it created
    /// has no number yet.
    Queued(Uuid),
}

impl Saved {
    /// The number a task created by this write shows: the store's, the authority's, or
    /// none while it is queued. `local` is the number the working copy gave it.
    pub(super) fn number(&self, id: Uuid, local: Option<u64>) -> Result<Option<u64>, String> {
        match self {
            Self::Local => Ok(local),
            Self::Confirmed(numbers) => numbers.get(&id).copied().map(Some).ok_or_else(|| {
                "authority confirmed the write without a task number; check the board".into()
            }),
            Self::Queued(_) => Ok(None),
        }
    }
}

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
    if outbox.confirmed().is_none() && outbox.first().is_some() {
        let snapshot = client.snapshot().map_err(|error| error.to_string())?;
        outbox.confirm(snapshot).map_err(outbox_error)?;
    }
    flush(client, outbox)?;
    // A write can lose its response even when reads still succeed. Reconcile an
    // exact log match before replaying the remaining queue over the new base.
    match client.pull(outbox.confirmed(), outbox.first()) {
        Ok((snapshot, Some(_))) => {
            let id = outbox.first().expect("pull matched the head").id;
            outbox.acknowledge(id, snapshot).map_err(outbox_error)?;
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

pub(super) fn claim(
    dir: &Path,
    address: super::parser::TaskAddress,
) -> Result<(u64, String), (String, u8)> {
    let config = config(dir)
        .map_err(|error| (error, 3))?
        .ok_or_else(|| ("online-only: claim needs a shared workspace".into(), 1))?;
    let client = Client::new(&config);
    let store_error = |error| (error, 3);
    let mut outbox = open_outbox(dir, &config).map_err(store_error)?;
    let state = refresh(&config, &client, &mut outbox).map_err(store_error)?;
    if outbox.first().is_some() {
        return Err((
            "claim needs a connection and an empty write queue".into(),
            1,
        ));
    }
    let (id, number) = state
        .tasks()
        .iter()
        .find(|task| address.matches(task))
        .and_then(|task| task.number.map(|number| (task.id, number)))
        .ok_or_else(|| {
            (
                format!("unknown-task: {} is not on the board", address.display()),
                1,
            )
        })?;
    let op = Op::local(&config.actor, Intent::Claim { task: id });
    // Do not enqueue: a disconnected claim must never run on reconnect.
    let result = client
        .push(std::slice::from_ref(&op))
        .map_err(|error| match error {
            ClientError::Http(403) => ("read-only: this token cannot claim tasks".into(), 1),
            _ => (
                format!("{error}; claim outcome unknown, check the task before retrying"),
                3,
            ),
        })?;
    match &result[0] {
        OpResult::Accepted { seq, .. } => {
            let cache = (|| {
                let (snapshot, observed) = client
                    .pull(outbox.confirmed(), Some(&op))
                    .map_err(|error| error.to_string())?;
                if observed != Some(*seq) {
                    return Err(format!(
                        "authority log did not confirm operation {} at sequence {seq}",
                        op.id
                    ));
                }
                outbox.confirm(snapshot).map_err(outbox_error)
            })();
            cache.map_err(|error| {
                (
                    format!("claimed T{number} on the server, but local sync failed: {error}"),
                    3,
                )
            })?;
            Ok((number, config.actor))
        }
        OpResult::Rejected { reason, .. } => Err((reason.clone(), 1)),
    }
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
                // A refreshed base can already include a write whose reply was lost.
                let already_in_snapshot = outbox.confirmed().is_some_and(|base| base.seq >= seq);
                let (snapshot, observed) = match client.pull(outbox.confirmed(), Some(op)) {
                    Ok(pull) => pull,
                    Err(ClientError::Transport) => return Ok(None),
                    Err(error) => return Err(format!("{error}; operation {id} is still queued")),
                };
                if !already_in_snapshot && observed != Some(seq) {
                    return Err(format!(
                        "authority log did not confirm operation {id} at sequence {seq}"
                    ));
                }
                outbox.acknowledge(id, snapshot).map_err(outbox_error)?;
                assigned.extend(numbers);
            }
            OpResult::Rejected { reason, .. } => {
                let message = format!("authority refused operation {id}: {reason}");
                outbox.reject(id, reason).map_err(outbox_error)?;
                return Err(message);
            }
        }
    }
    Ok(Some(assigned))
}

/// A refused provisional address: the stable code and its message.
pub(super) struct Unresolved {
    pub(super) code: &'static str,
    pub(super) message: String,
}

/// Rewrite each `T~<hex>` task address in `args` to the id of the one task whose id starts
/// with those digits, in an online workspace: a create queued offline is named this way
/// until it has a number, and the label keeps working after. Local workspaces, and
/// arguments with no `T~` address, are left alone.
pub(super) fn resolve_provisional(args: &mut [String], dir: &Path) -> Result<(), Unresolved> {
    let positions = address_positions(args);
    if matches!(positions, Ok(ref positions) if positions.is_empty())
        || !matches!(configured(dir), Ok(true))
    {
        return Ok(());
    }
    let positions = positions?;
    let (state, _) = load(&TaskStore::new(dir), false).map_err(|message| Unresolved {
        code: "store-error",
        message,
    })?;
    for index in positions {
        args[index] = resolve_in(&state, &args[index])?.to_string();
    }
    Ok(())
}

/// Where `args` hold a `T~` task address: the verb's task operand, or for `list` any operand
/// that is not a flag's value. Words after `--` are text and never read. A `T~` value of
/// `--after` or `--on` refuses: a prerequisite or blocker needs the task's number.
fn address_positions(args: &[String]) -> Result<Vec<usize>, Unresolved> {
    let end = args
        .iter()
        .position(|word| word == "--")
        .unwrap_or(args.len());
    let list = args.get(1).is_some_and(|verb| verb == "list");
    let mut positions = Vec::new();
    for index in 2..end {
        let word = &args[index];
        let linked = match word.split_once('=') {
            Some((flag @ ("--after" | "--on"), value)) => Some((flag, value)),
            _ if matches!(word.as_str(), "--after" | "--on") => args
                .get(index + 1)
                .map(|value| (word.as_str(), value.as_str())),
            _ => None,
        };
        if let Some((flag, value)) = linked.filter(|(_, value)| provisional_digits(value).is_some())
        {
            return Err(Unresolved {
                code: "provisional-task",
                message: format!(
                    "{value} has no number yet: use it with {flag} once the sync server numbers it"
                ),
            });
        }
        // `list`'s flags that take a value; its other flags stand alone.
        let value_of = matches!(
            args[index - 1].as_str(),
            "-p" | "--project" | "--thread" | "--assignee" | "--group" | "--sort" | "--state-dir"
        );
        let operand = index == 2 || (list && !value_of);
        if operand && provisional_digits(word).is_some() {
            positions.push(index);
        }
    }
    Ok(positions)
}

/// The one task in `state` a `T~<hex>` address names.
fn resolve_in(state: &DomainState, address: &str) -> Result<Uuid, Unresolved> {
    let digits = provisional_digits(address).expect("callers pass a T~ address");
    let matches: Vec<_> = state
        .tasks()
        .iter()
        .filter(|task| !task.is_notice() && task.id.simple().to_string().starts_with(&digits))
        .collect();
    match matches.as_slice() {
        [task] => Ok(task.id),
        [] => Err(Unresolved {
            code: "unknown-task",
            message: format!("{address} is not on the board"),
        }),
        several => {
            let labels: Vec<String> = several
                .iter()
                .map(|task| {
                    task.number.map_or_else(
                        || task.provisional_label().unwrap_or_default(),
                        |number| format!("T{number}"),
                    )
                })
                .collect();
            Err(Unresolved {
                code: "ambiguous-task",
                message: format!(
                    "{address} matches {}: give more of its id",
                    labels.join(", ")
                ),
            })
        }
    }
}

/// The lowercase hex digits of a `T~<hex>` address, at least four of them.
fn provisional_digits(word: &str) -> Option<String> {
    let digits = word
        .strip_prefix("T~")
        .or_else(|| word.strip_prefix("t~"))?;
    (digits.len() >= 4 && digits.len() <= 32 && digits.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| digits.to_ascii_lowercase())
}

pub(super) fn transition<T>(
    store: &TaskStore,
    work: impl FnOnce(&mut DomainState) -> Result<(T, bool), String>,
) -> Result<T, String> {
    match transition_numbered(store, work)? {
        (_, Saved::Queued(id)) => Err(queued(id)),
        (result, _) => Ok(result),
    }
}

fn queued(id: Uuid) -> String {
    format!("operation {id} is queued offline; run tsk list to retry it")
}

/// [`transition`] for creates, which report where they landed so a queued one shows its
/// provisional `T~` label instead of a number.
pub(super) fn transition_numbered<T>(
    store: &TaskStore,
    work: impl FnOnce(&mut DomainState) -> Result<(T, bool), String>,
) -> Result<(T, Saved), String> {
    let Some(config) = config(store.path())? else {
        return store
            .locked_transition_if_changed(work)
            .map(|result| (result, Saved::Local));
    };
    let client = Client::new(&config);
    let mut outbox = open_outbox(store.path(), &config)?;
    let mut state = refresh(&config, &client, &mut outbox)?;
    let (result, ops) = acting_as(&config.actor, || record_ops(|| work(&mut state)));
    let (result, changed) = result?;
    if !changed {
        return Ok((result, Saved::Confirmed(Numbers::new())));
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
    Ok(match flush(&client, &mut outbox)? {
        Some(numbers) => (result, Saved::Confirmed(numbers)),
        None => (result, Saved::Queued(id)),
    })
}

#[cfg(all(test, feature = "sync-server", unix))]
mod tests {
    use std::{fs, io::Write};

    use super::*;
    use crate::sync::{authority::Authority, db, server::SyncServer, tokens};

    #[test]
    fn claim_refuses_a_local_workspace_without_creating_state() {
        let dir = std::env::temp_dir().join(format!("tsk-claim-local-{}", Uuid::new_v4()));
        let args = [
            "tsk".to_owned(),
            "claim".to_owned(),
            "T1".to_owned(),
            format!("--state-dir={}", dir.display()),
        ];
        let result = crate::cli::run_with(args, std::io::empty(), false);
        assert_eq!(result.code, 1, "{result:?}");
        assert!(result.stderr.contains("online-only"), "{result:?}");
        assert!(!dir.exists());
    }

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
        let activity = listed[0]["activity"].as_array().unwrap();
        let replaced = activity
            .iter()
            .find(|event| event["kind"] == "sync_fields_replaced")
            .expect("the shared edit's replaced value is visible on the other client");
        assert_eq!(replaced["by"], "bob");
        assert_eq!(replaced["detail"]["replaced"]["title"], "shared task");
        assert!(activity.iter().any(|event| event["by"] == "alice"));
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

    /// A create made offline shows `T~<id prefix>`, answers to it across restarts, and
    /// takes the authority's number on the next online command, keeping its id.
    #[test]
    fn an_offline_create_is_provisional_until_the_authority_numbers_it() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        db::migrate(&mut db).unwrap();
        let token = tokens::add(&db, "alice", tokens::Scope::Write).unwrap();
        let mut server =
            SyncServer::bind("127.0.0.1:0".parse().unwrap(), Authority::load(db).unwrap()).unwrap();
        let upstream = server.local_addr();
        std::thread::spawn(move || server.serve());
        // A forwarder the test switches: off, it drops every connection, so the client sees
        // the authority as unreachable without its endpoint changing.
        let online = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = proxy.local_addr().unwrap();
        let switch = online.clone();
        std::thread::spawn(move || {
            for client in proxy.incoming() {
                let client = client.unwrap();
                if !switch.load(std::sync::atomic::Ordering::SeqCst) {
                    drop(client);
                    continue;
                }
                let server = std::net::TcpStream::connect(upstream).unwrap();
                let (mut client_read, mut server_write) =
                    (client.try_clone().unwrap(), server.try_clone().unwrap());
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut client_read, &mut server_write);
                    let _ = server_write.shutdown(std::net::Shutdown::Write);
                });
                let (mut server_read, mut client_write) = (server, client);
                std::thread::spawn(move || {
                    let _ = std::io::copy(&mut server_read, &mut client_write);
                    let _ = client_write.shutdown(std::net::Shutdown::Write);
                });
            }
        });
        let go = |up: bool| online.store(up, std::sync::atomic::Ordering::SeqCst);

        let dir = std::env::temp_dir().join(format!("tsk-provisional-{}", Uuid::new_v4()));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(dir.clone());
        fs::create_dir_all(&dir).unwrap();
        let mut file =
            crate::fsperm::create_private_file(&dir.join(crate::sync_client::CONFIG_FILE)).unwrap();
        writeln!(
            file,
            "[sync]\nendpoint = \"http://{address}\"\n\
             workspace = \"53884d0a-0e6d-46af-ba3d-b9c38207adf8\"\n\
             actor = \"alice\"\ntoken = \"{token}\"\n"
        )
        .unwrap();
        drop(file);
        let run = |args: &[&str]| {
            let mut argv = vec!["tsk".to_owned()];
            argv.extend(args.iter().map(ToString::to_string));
            argv.push(format!("--state-dir={}", dir.display()));
            crate::cli::run_with(argv, std::io::empty(), false)
        };
        let rows = |args: &[&str]| {
            let output = run(args);
            assert_eq!(output.code, 0, "{args:?}: {output:?}");
            serde_json::from_str::<serde_json::Value>(&output.stdout).unwrap()
        };

        assert_eq!(rows(&["list", "--all", "--json"]), serde_json::json!([]));
        let first = run(&["add", "--title", "made online", "--desk"]);
        assert_eq!(first.code, 0, "{first:?}");
        let claimed = run(&["claim", "T1"]);
        assert_eq!(claimed.code, 0, "{claimed:?}");
        assert_eq!(claimed.stdout, "claimed T1 as @alice\n");
        go(false);
        let cached = rows(&["list", "T1", "--json"]);
        assert_eq!(cached[0]["status"], "started");
        assert_eq!(cached[0]["assignee"], "alice");
        let edit = run(&["edit", "T1", "--title", "edited under claim offline"]);
        assert_eq!(edit.code, 3, "{edit:?}");
        assert!(edit.stderr.contains("queued offline"), "{edit:?}");
        assert_eq!(
            rows(&["list", "T1", "--json"])[0]["title"],
            "edited under claim offline"
        );
        let added = run(&["add", "--title", "made offline", "--desk", "--json"]);
        assert_eq!(added.code, 0, "{added:?}");
        let added: serde_json::Value = serde_json::from_str(&added.stdout).unwrap();
        let id = added["id"].as_str().unwrap().to_string();
        let label = format!("T~{}", &id.replace('-', "")[..8]);
        assert_eq!(added["number"], serde_json::Value::Null);
        assert_eq!(added["provisional"], label.as_str());
        let text = run(&["add", "--title", "made offline", "--desk"]);
        assert_eq!(text.code, 0, "{text:?}");
        assert_eq!(text.stdout, "task already exists\n");

        // Another process, still offline: the queued create is listed and addressable.
        let listed = rows(&["list", "--all", "--json"]);
        let pending = listed
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id.as_str())
            .expect("the queued create is listed");
        assert_eq!(pending["number"], serde_json::Value::Null);
        assert_eq!(pending["provisional"], label.as_str());
        let text = run(&["list", "--all"]);
        assert!(
            text.stdout.contains(&format!("- {label} made offline")),
            "{text:?}"
        );
        let short = &label[..6];
        assert_eq!(rows(&["list", short, "--json"])[0]["id"], id.as_str());
        assert_eq!(rows(&["list", "--json", short])[0]["id"], id.as_str());
        // A prerequisite or blocker needs a number: a T~ there refuses, never stored as text.
        for args in [
            ["edit", "T1", "--after", short],
            ["edit", "T1", "--on", short],
        ] {
            let refused = run(&args);
            assert_eq!(refused.code, 1, "{refused:?}");
            assert!(refused.stderr.contains("provisional-task"), "{refused:?}");
        }
        let missing = run(&["list", "T~0000", "--json"]);
        assert_eq!(missing.code, 1, "{missing:?}");
        assert!(missing.stderr.contains("unknown-task"), "{missing:?}");

        // Online again: the next command confirms the edit and the provisional create.
        go(true);
        let confirmed = rows(&["list", short, "--json"]);
        assert_eq!(confirmed[0]["id"], id.as_str());
        assert_eq!(confirmed[0]["number"], 2);
        assert!(confirmed[0].get("provisional").is_none());
        assert_eq!(rows(&["list", "T2", "--json"])[0]["id"], id.as_str());
        assert_eq!(
            rows(&["list", "T1", "--json"])[0]["title"],
            "edited under claim offline"
        );
        go(false);
        let refused = run(&["claim", "T2"]);
        assert_ne!(refused.code, 0, "{refused:?}");
        go(true);
        assert_eq!(rows(&["list", "T2", "--json"])[0]["status"], "open");
    }
}

#[cfg(test)]
mod provisional_tests {
    use super::*;
    use crate::domain::{ProvenanceOrigin, TaskScope};

    fn create(state: &mut DomainState, id: &str) {
        let intent = Intent::Create {
            task: Uuid::parse_str(id).unwrap(),
            title: id.into(),
            notes: None,
            scope: TaskScope::Global,
            provenance: ProvenanceOrigin::Manual,
            thread: None,
            assignee: None,
            base: None,
            due: None,
            after: Vec::new(),
            steps: Vec::new(),
        };
        state.apply_local("you", intent).unwrap();
    }

    /// A `T~` address names the one task whose id starts with its digits, numbered or not;
    /// a prefix two tasks share, or no task has, refuses with a stable code.
    #[test]
    fn a_provisional_address_names_one_task_or_refuses() {
        let mut state = DomainState::new();
        create(&mut state, "abcd1111-0000-4000-8000-000000000000");
        create(&mut state, "abcd2222-0000-4000-8000-000000000000");
        create(&mut state, "ffff0000-0000-4000-8000-000000000000");
        let id = |state: &DomainState, address: &str| {
            resolve_in(state, address).map_err(|refusal| refusal.code)
        };
        assert_eq!(
            id(&state, "T~abcd1"),
            Ok(Uuid::parse_str("abcd1111-0000-4000-8000-000000000000").unwrap())
        );
        assert_eq!(id(&state, "t~ABCD2222"), Ok(state.tasks()[1].id));
        let ambiguous = resolve_in(&state, "T~abcd").unwrap_err();
        assert_eq!(ambiguous.code, "ambiguous-task");
        assert!(
            ambiguous.message.contains("T~abcd1111") && ambiguous.message.contains("T~abcd2222"),
            "{}",
            ambiguous.message
        );
        assert_eq!(id(&state, "T~0000"), Err("unknown-task"));
        // Once numbered, the same label still names it.
        state.assign_numbers_for_persistence();
        assert_eq!(id(&state, "T~ffff"), Ok(state.tasks()[2].id));
        assert_eq!(provisional_digits("T~abc"), None, "four digits at least");
        assert_eq!(provisional_digits("T~xyz1"), None);
        assert_eq!(provisional_digits("T12"), None);
    }

    /// Only a task operand is read as a `T~` address; text after `--`, and flag values, never
    /// are; `--after` and `--on` refuse one, since they need a number.
    #[test]
    fn only_task_operands_are_provisional_addresses() {
        let argv = |words: &str| -> Vec<String> {
            std::iter::once("tsk")
                .chain(words.split(' '))
                .map(str::to_string)
                .collect()
        };
        let at = |words: &str| address_positions(&argv(words)).map_err(|refusal| refusal.code);
        assert_eq!(at("edit T~abcd --title x"), Ok(vec![2]));
        assert_eq!(at("list --all T~abcd --json"), Ok(vec![3]));
        assert_eq!(at("list --thread T~abcd"), Ok(vec![]));
        assert_eq!(at("reply T~abcd -- T~beef"), Ok(vec![2]));
        assert_eq!(at("steps T1 add T~abcd"), Ok(vec![]));
        assert_eq!(at("edit T1 --title T~abcd"), Ok(vec![]));
        for words in [
            "edit T1 --on T~abcd",
            "edit T1 --after T~abcd",
            "edit T1 --after=T~abcd",
            "status T1 blocked --why y --on=T~abcd",
        ] {
            assert_eq!(at(words), Err("provisional-task"), "{words}");
        }
        assert_eq!(at("reply T1 -- --on T~abcd"), Ok(vec![]));
    }
}
