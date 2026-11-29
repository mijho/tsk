//! Exercise real CLI outbox recovery and rejection handling.

use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use tiny_http::{Method, Request, Response, Server};
use tsk_tui::{
    domain::{Intent, Op},
    sync::{authority::Authority, db, tokens},
};
use uuid::Uuid;

struct Temp(PathBuf);

impl Temp {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "tsk-outbox-{}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed),
            Uuid::new_v4(),
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn request(server: &Server, method: &Method, path: &str) -> Request {
    let request = server
        .recv_timeout(Duration::from_secs(15))
        .unwrap()
        .expect("CLI request within deadline");
    assert_eq!(request.method(), method);
    assert_eq!(request.url(), path);
    request
}

fn snapshot(server: &Server, authority: &Authority) {
    request(server, &Method::Get, "/snapshot")
        .respond(Response::from_string(
            serde_json::json!({ "seq": authority.seq(), "state": authority.state() }).to_string(),
        ))
        .unwrap();
}

fn ops_page(server: &Server, after: i64, ops: &[(i64, Op)], next: Option<i64>) {
    let path = format!("/ops?after={after}&limit=8");
    let ops: Vec<_> = ops
        .iter()
        .map(|(seq, op)| serde_json::json!({ "seq": seq, "op": op }))
        .collect();
    request(server, &Method::Get, &path)
        .respond(Response::from_string(
            serde_json::json!({ "ops": ops, "next": next }).to_string(),
        ))
        .unwrap();
}

fn operation(request: &mut Request) -> Op {
    #[derive(serde::Deserialize)]
    struct Batch {
        ops: [Op; 1],
    }
    let Batch { ops: [op] } = serde_json::from_reader(request.as_reader()).unwrap();
    op
}

#[test]
fn killing_a_client_after_commit_retries_the_same_envelope_once() {
    recover_after_interruption(true);
}

#[test]
fn lost_push_response_does_not_prevent_pull_or_duplicate_replay() {
    recover_after_interruption(false);
}

#[test]
fn rejected_write_exits_nonzero_and_leaves_a_notice_after_restart() {
    let temp = Temp::new();
    let authority = Authority::load(db::open(&temp.0.join("authority.db")).unwrap()).unwrap();
    let server = Server::http("127.0.0.1:0").unwrap();
    let address = server.server_addr().to_ip().unwrap();
    let path = temp.0.join("sync.toml");
    fs::write(&path, format!(
        "[sync]\nendpoint = \"http://{address}\"\nworkspace = \"{}\"\nactor = \"alice\"\ntoken = \"test-token\"\n",
        Uuid::new_v4(),
    )).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let cli = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_tsk"))
            .env("TSK_STATE_DIR", &temp.0)
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let add = cli(&["add", "--desk", "-t", "refused draft"]);
    snapshot(&server, &authority);
    let mut post = request(&server, &Method::Post, "/ops");
    let op = operation(&mut post);
    let reason = "the workspace refused this draft";
    post.respond(Response::from_string(
        serde_json::json!({"results": [{"status": "rejected", "op_id": op.id, "reason": reason}]})
            .to_string(),
    ))
    .unwrap();
    let result = add.wait_with_output().unwrap();
    assert_eq!(result.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&result.stderr).contains(reason));

    let list = cli(&["list", "--desk", "--json"]);
    ops_page(&server, 0, &[], None);
    let result = list.wait_with_output().unwrap();
    assert!(result.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&result.stdout).unwrap(),
        serde_json::json!([])
    );
    let notice = String::from_utf8_lossy(&result.stderr);
    assert!(notice.contains(reason), "{notice}");
    assert!(notice.contains(&op.id.to_string()), "{notice}");
}

fn recover_after_interruption(reply_to_retry: bool) {
    let temp = Temp::new();
    let db = db::open(&temp.0.join("authority.db")).unwrap();
    let token = tokens::add(&db, "alice", tokens::Scope::Write).unwrap();
    let mut authority = Authority::load(db).unwrap();
    let server = Server::http("127.0.0.1:0").unwrap();
    let addr = server.server_addr().to_ip().unwrap();
    let path = temp.0.join("sync.toml");
    fs::write(&path, format!(
        "[sync]\nendpoint = \"http://{addr}\"\nworkspace = \"{}\"\nactor = \"alice\"\ntoken = \"{token}\"\n",
        Uuid::new_v4(),
    )).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

    let cli = |args: &[&str]| {
        Process(
            Command::new(env!("CARGO_BIN_EXE_tsk"))
                .env("TSK_STATE_DIR", &temp.0)
                .args(args)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    };
    let mut first = cli(&["add", "--desk", "-t", "write once"]);
    snapshot(&server, &authority);
    let mut interrupted = request(&server, &Method::Post, "/ops");
    let initial = operation(&mut interrupted);
    let result = authority
        .submit("alice", std::slice::from_ref(&initial))
        .unwrap();
    assert_eq!(authority.seq(), 1);
    first.0.kill().unwrap();
    assert!(!first.0.wait().unwrap().success());
    drop(interrupted);

    let mut other = Op::local("bob", initial.intent.clone());
    let Intent::Create { task, title, .. } = &mut other.intent else {
        panic!("expected create");
    };
    *task = Uuid::new_v4();
    *title = "other writer".into();
    authority.submit("bob", &[other]).unwrap();
    assert_eq!(authority.seq(), 2);

    let mut second = cli(&["list", "--desk", "--json"]);
    let mut resent = request(&server, &Method::Post, "/ops");
    let retry = operation(&mut resent);
    assert_eq!(retry, initial);
    let replayed = authority.submit("alice", &[retry]).unwrap();
    assert_eq!(replayed, result);
    if reply_to_retry {
        resent
            .respond(Response::from_string(
                serde_json::json!({ "results": replayed }).to_string(),
            ))
            .unwrap();
    } else {
        let mut writer = resent.into_writer();
        writer.write_all(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\ninvalid-chunk\r\n").unwrap();
        writer.flush().unwrap();
    }
    let ops = authority.ops_after(0, 2).unwrap();
    ops_page(&server, 0, &ops[..1], Some(1));
    ops_page(&server, 1, &ops[1..], None);
    if reply_to_retry {
        ops_page(&server, 2, &[], None);
    }
    assert!(second.0.wait().unwrap().success());
    let rows: serde_json::Value = serde_json::from_reader(second.0.stdout.take().unwrap()).unwrap();
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows
        .iter()
        .any(|row| row["number"] == 1 && row["title"] == "write once"));
    assert!(rows
        .iter()
        .any(|row| row["number"] == 2 && row["title"] == "other writer"));
    assert_eq!(authority.op_count().unwrap(), 2);
    let journal: serde_json::Value =
        serde_json::from_slice(&fs::read(temp.0.join("sync-outbox.json")).unwrap()).unwrap();
    assert_eq!(journal["pending"], serde_json::json!([]));
    assert_eq!(journal["confirmed"]["seq"], 2);
    assert_eq!(
        journal["confirmed"]["state"],
        serde_json::to_value(authority.state()).unwrap()
    );
}
