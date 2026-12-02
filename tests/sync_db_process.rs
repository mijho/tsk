//! Acknowledged writes must survive stopping an authority without a final checkpoint.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::{fs, path::PathBuf};

use tsk_tui::sync::{authority::Authority, db};
use uuid::Uuid;

struct Scratch(PathBuf);
impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn acknowledged_writes_survive_a_token_command_and_abrupt_restart() {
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
    let command = |bin: &str| {
        let mut command = Command::new(bin);
        command
            .env("TSK_STATE_DIR", &scratch.0)
            .current_dir(&scratch.0);
        command
    };
    let sync = || command(env!("CARGO_BIN_EXE_tsk-sync"));
    let checked = |command: &mut Command| {
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let token = checked(sync().args(["token", "add"]).arg(&config).arg("--owner"));
    let mut server = Server(
        sync()
            .arg("serve")
            .arg(&config)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut stdout = BufReader::new(server.0.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let address = line
        .trim()
        .strip_prefix("tsk-sync: listening on 127.0.0.1:")
        .unwrap();
    let mut sync_config = fs::OpenOptions::new();
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    writeln!(sync_config.write(true).create_new(true).mode(0o600).open(scratch.0.join("sync.toml")).unwrap(),
        "[sync]\nendpoint = 'http://127.0.0.1:{address}'\nworkspace = '{}'\nactor = 'you'\ntoken = '{}'", Uuid::new_v4(), token.trim()).unwrap();
    let write = |title, number| {
        let output = checked(
            command(env!("CARGO_BIN_EXE_tsk")).args(["add", "--desk", "--title", title, "--json"]),
        );
        let result: serde_json::Value = serde_json::from_str(&output).unwrap();
        assert_eq!(result["number"], number);
        result["id"].as_str().unwrap().parse::<Uuid>().unwrap()
    };
    let first = write("first", 1);
    checked(sync().args(["token", "list"]).arg(&config));
    let second = write("second", 2);
    let third = write("third", 3);
    drop(server);
    let reopened = Authority::load(db::open(&path).unwrap()).unwrap();
    assert_eq!(reopened.seq(), 3);
    for id in [first, second, third] {
        assert!(reopened.state().get(id).is_some());
    }
}
