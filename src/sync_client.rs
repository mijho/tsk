//! Configuration and transport for the opt-in online workspace.

pub(crate) mod outbox;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use toml_edit::{DocumentMut, Item};
use ureq::http::Uri;
use uuid::Uuid;

use crate::domain::{DomainState, Intent, Op, UndoEntry, OWNER};

/// The protocol version this server speaks.
pub const PROTOCOL_VERSION: u32 = 7;

/// The oldest client protocol this server still answers.
pub const MIN_PROTOCOL_VERSION: u32 = 7;

/// The request header that names the client's protocol version.
pub const PROTOCOL_HEADER: &str = "X-Tsk-Protocol";

/// What became of one submitted op.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "status", deny_unknown_fields)]
pub enum OpResult {
    /// Applied at `seq`; `numbers` are the tasks it created, by id.
    Accepted {
        op_id: Uuid,
        seq: i64,
        numbers: BTreeMap<Uuid, u64>,
    },
    /// Not applied, and never will be: resend a new op instead.
    Rejected { op_id: Uuid, reason: String },
}

/// The private sidecar in a CLI state directory. Its absence leaves the CLI local.
pub const CONFIG_FILE: &str = "sync.toml";

pub struct Config {
    pub endpoint: Uri,
    pub workspace: Uuid,
    pub actor: String,
    pub host_id: Option<Uuid>,
    token: String,
    pub projects: BTreeMap<PathBuf, Uuid>,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncConfig").finish_non_exhaustive()
    }
}

impl Config {
    pub(crate) fn project_snapshot(&self, snapshot: Snapshot) -> Result<DomainState, String> {
        let reverse: BTreeMap<_, _> = self.projects.iter().map(|(path, id)| (*id, path)).collect();
        snapshot
            .state
            .project_for_client(self.host_id, &self.actor, |key| {
                let id =
                    wire_project_id(key).ok_or("authority returned an invalid project UUID")?;
                reverse
                    .get(&id)
                    .and_then(|path| path.to_str())
                    .map(str::to_owned)
                    .ok_or_else(|| {
                        format!("map project {id} in sync.toml before using this workspace")
                    })
            })
    }

    pub(crate) fn wire_op(&self, op: &mut Op) -> Result<(), String> {
        if let Intent::RecordSharedDispatch { machine, .. } = &mut op.intent {
            *machine = self
                .host_id
                .ok_or("set [sync] host_id before recording a dispatch")?;
        }
        op.map_projects(|path| {
            let mut matches = self.projects.iter().filter(|(local, _)| {
                local
                    .to_str()
                    .is_some_and(|local| crate::scope::paths_equivalent(local, path))
            });
            match (matches.next(), matches.next()) {
                (Some((_, id)), None) => Ok(id.to_string()),
                (None, _) => Err(format!("map project {path} in sync.toml before writing")),
                _ => Err(format!(
                    "project {path} matches multiple entries in sync.toml"
                )),
            }
        })
    }

    pub fn load(state_dir: &Path) -> io::Result<Option<Self>> {
        let file = match std::fs::File::open(state_dir.join(CONFIG_FILE)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(io::Error::other("sync.toml must be a regular file"));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o077 != 0 {
                return Err(io::Error::other("sync.toml must be private (chmod 600)"));
            }
        }
        let mut text = String::new();
        let limit = 128 * 1024;
        file.take(limit + 1).read_to_string(&mut text)?;
        if text.len() as u64 > limit {
            return Err(io::Error::other("sync.toml exceeds 128 KiB"));
        }
        Self::parse(&text)
            .map(Some)
            .map_err(|message| io::Error::new(io::ErrorKind::InvalidData, message))
    }

    pub fn parse(text: &str) -> Result<Self, &'static str> {
        let doc: DocumentMut = text.parse().map_err(|_| "invalid TOML in sync.toml")?;
        if doc
            .iter()
            .any(|(key, _)| !matches!(key, "sync" | "projects"))
        {
            return Err("sync.toml only supports [sync] and [projects]");
        }
        let sync = doc
            .get("sync")
            .and_then(Item::as_table_like)
            .ok_or("sync.toml needs [sync]")?;
        if sync.iter().any(|(key, _)| {
            !matches!(
                key,
                "endpoint" | "workspace" | "actor" | "token" | "host_id"
            )
        }) {
            return Err("unknown key in [sync]");
        }
        let string = |key| sync.get(key).and_then(Item::as_str);
        let host_id = sync
            .get("host_id")
            .map(|item| {
                item.as_str()
                    .and_then(|value| Uuid::parse_str(value).ok())
                    .filter(|id| !id.is_nil())
                    .ok_or("[sync] host_id must be a non-nil UUID")
            })
            .transpose()?;
        let endpoint = string("endpoint")
            .filter(|value| !value.contains('#'))
            .and_then(|value| value.parse::<Uri>().ok())
            .filter(valid_endpoint)
            .ok_or("[sync] endpoint must be an HTTPS origin (HTTP only on loopback)")?;
        let workspace = string("workspace")
            .and_then(|value| Uuid::parse_str(value).ok())
            .filter(|id| !id.is_nil())
            .ok_or("[sync] workspace must be a non-nil UUID")?;
        let actor = string("actor")
            .filter(|name| {
                !name.is_empty()
                    && *name == name.trim()
                    && !name.chars().any(char::is_control)
                    && (!name.eq_ignore_ascii_case(OWNER) || *name == OWNER)
            })
            .ok_or("[sync] actor must be a name, or `you` for the maintainer")?;
        let token = string("token")
            .filter(|value| {
                !value.is_empty()
                    && value
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"-._~+/=".contains(&byte))
            })
            .ok_or("[sync] token must be a bearer token")?;

        let mut projects = BTreeMap::new();
        let mut ids = BTreeSet::new();
        if let Some(entries) = doc.get("projects") {
            let entries = entries
                .as_table_like()
                .ok_or("[projects] must be a table")?;
            for (path, id) in entries.iter() {
                let path = Path::new(path);
                if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir)
                {
                    return Err("[projects] keys must be absolute paths without `..`");
                }
                let id = id
                    .as_str()
                    .and_then(|value| Uuid::parse_str(value).ok())
                    .filter(|id| !id.is_nil())
                    .ok_or("[projects] values must be non-nil UUIDs")?;
                let path: PathBuf = path.components().collect();
                if !ids.insert(id) || projects.insert(path, id).is_some() {
                    return Err("[projects] must map paths and UUIDs one to one");
                }
            }
        }
        Ok(Self {
            endpoint,
            workspace,
            actor: actor.into(),
            host_id,
            token: token.into(),
            projects,
        })
    }

    /// Construct the credential header only at the request boundary.
    pub fn authorization(&self) -> ureq::http::HeaderValue {
        let mut value = format!("Bearer {}", self.token)
            .parse::<ureq::http::HeaderValue>()
            .expect("a validated bearer token is a valid header");
        value.set_sensitive(true);
        value
    }
}

pub(crate) fn wire_project_id(key: &str) -> Option<Uuid> {
    Uuid::parse_str(key)
        .ok()
        .filter(|id| !id.is_nil() && id.to_string() == key)
}

fn valid_endpoint(uri: &Uri) -> bool {
    let Some(authority) = uri.authority() else {
        return false;
    };
    let loopback = authority
        .host()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback());
    !authority.as_str().contains('@')
        && uri.query().is_none()
        && matches!(uri.path(), "" | "/")
        && (uri.scheme_str() == Some("https") || (uri.scheme_str() == Some("http") && loopback))
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub seq: i64,
    pub state: DomainState,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OpsPage {
    ops: Vec<SequencedOp>,
    next: Option<i64>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SequencedOp {
    pub seq: i64,
    pub op: Op,
    pub releases: Vec<Release>,
    pub compensation: Option<UndoEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Release {
    pub task: Uuid,
    pub after: u64,
}

impl SequencedOp {
    /// Replay the authority's recorded decision, not the client's own.
    pub(crate) fn replay(&self, state: &mut DomainState) -> Result<(), String> {
        match (&self.op.intent, &self.compensation) {
            (Intent::Undo, Some(inverse)) => state.compensate(&self.op, inverse.clone())?,
            (Intent::Undo, None) | (_, Some(_)) => return Err("invalid undo log row".into()),
            (_, None) => apply_confirmed_intent(state, &self.op)?,
        }
        finish_confirmed(state, &self.op, &self.releases)?;
        state.take_undo_entries();
        Ok(())
    }
}

pub(crate) fn apply_confirmed_intent(state: &mut DomainState, op: &Op) -> Result<(), String> {
    state.take_undo_entries();
    state.apply_shared(op).map_err(|error| error.to_string())?;
    state.assign_numbers_for_persistence();
    Ok(())
}

pub(crate) fn finish_confirmed(
    state: &mut DomainState,
    op: &Op,
    releases: &[Release],
) -> Result<(), String> {
    state.take_completed();
    state
        .apply_shared_releases(op, releases.iter().map(|r| (r.task, r.after)))
        .map_err(|error| error.to_string())?;
    state.take_pending_launches();
    state.clear_merge_bases();

    Ok(())
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct OpsResponse {
    pub results: Vec<OpResult>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ClientError {
    Http(u16),
    Transport,
    InvalidResponse,
    InvalidBatch,
    Replay(String),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http(status) => write!(f, "sync authority returned HTTP {status}"),
            Self::Transport => f.write_str("could not exchange data with the sync authority"),
            Self::InvalidResponse => f.write_str("invalid response from the sync authority"),
            Self::InvalidBatch => f.write_str("invalid sync operation batch"),
            Self::Replay(message) => write!(f, "could not replay confirmed operation: {message}"),
        }
    }
}

impl std::error::Error for ClientError {}

pub struct Client {
    endpoint: Uri,
    actor: String,
    authorization: ureq::http::HeaderValue,
    agent: ureq::Agent,
}

impl Client {
    pub fn new(config: &Config) -> Self {
        let mut builder = ureq::Agent::config_builder()
            .max_redirects(0)
            .timeout_global(Some(Duration::from_secs(15)));
        if config.endpoint.scheme_str() == Some("http") {
            builder = builder.proxy(None);
        }
        #[cfg(windows)]
        {
            use ureq::tls::{TlsConfig, TlsProvider};
            builder = builder.tls_config(
                TlsConfig::builder()
                    .provider(TlsProvider::NativeTls)
                    .build(),
            );
        }
        Self {
            endpoint: config.endpoint.clone(),
            actor: config.actor.clone(),
            authorization: config.authorization(),
            agent: ureq::Agent::new_with_config(builder.build()),
        }
    }

    pub fn snapshot(&self) -> Result<Snapshot, ClientError> {
        let response = self
            .agent
            .get(self.url("snapshot"))
            .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
            .header("Authorization", self.authorization.clone())
            .call();
        let snapshot: Snapshot = decode(response, 64 << 20)?;
        if snapshot.seq < 0 {
            return Err(ClientError::InvalidResponse);
        }
        Ok(snapshot)
    }

    pub(crate) fn pull(
        &self,
        cached: Option<&Snapshot>,
        pending: Option<&Op>,
    ) -> Result<(Snapshot, Option<i64>), ClientError> {
        let Some(cached) = cached else {
            return self.snapshot().map(|snapshot| (snapshot, None));
        };
        let mut snapshot = cached.clone();
        let mut confirmed = None;
        loop {
            const LIMIT: usize = 8;
            let response = self
                .agent
                .get(self.url(&format!("ops?after={}&limit={LIMIT}", snapshot.seq)))
                .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
                .header("Authorization", self.authorization.clone())
                .call();
            let page: OpsPage = decode(response, 64 << 20)?;
            if page.ops.len() > LIMIT
                || page
                    .next
                    .is_some_and(|next| page.ops.last().is_none_or(|row| row.seq != next))
            {
                return Err(ClientError::InvalidResponse);
            }
            for row in page.ops {
                if row.seq <= snapshot.seq {
                    return Err(ClientError::InvalidResponse);
                }
                row.replay(&mut snapshot.state)
                    .map_err(ClientError::Replay)?;
                if pending == Some(&row.op) {
                    confirmed = Some(row.seq);
                }
                snapshot.seq = row.seq;
            }
            if page.next.is_none() {
                return Ok((snapshot, confirmed));
            }
        }
    }

    pub fn push(&self, ops: &[Op]) -> Result<Vec<OpResult>, ClientError> {
        if ops.is_empty() || ops.iter().any(|op| op.actor != self.actor) {
            return Err(ClientError::InvalidBatch);
        }
        #[derive(Serialize)]
        struct OpsRequest<'a> {
            ops: &'a [Op],
        }
        let body =
            serde_json::to_vec(&OpsRequest { ops }).map_err(|_| ClientError::InvalidBatch)?;
        if body.len() > 4 << 20 {
            return Err(ClientError::InvalidBatch);
        }
        let response = self
            .agent
            .post(self.url("ops"))
            .header(PROTOCOL_HEADER, PROTOCOL_VERSION.to_string())
            .header("Authorization", self.authorization.clone())
            .header("Content-Type", "application/json")
            .send(body);
        let OpsResponse { results } = decode(response, 16 << 20)?;
        if results.len() != ops.len()
            || ops.iter().zip(&results).any(|(op, result)| match result {
                OpResult::Accepted { op_id, seq, .. } => *op_id != op.id || *seq <= 0,
                OpResult::Rejected { op_id, .. } => *op_id != op.id,
            })
        {
            return Err(ClientError::InvalidResponse);
        }
        Ok(results)
    }

    fn url(&self, route: &str) -> String {
        format!(
            "{}/{route}",
            self.endpoint.to_string().trim_end_matches('/')
        )
    }
}

fn decode<T: DeserializeOwned>(
    response: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
    limit: u64,
) -> Result<T, ClientError> {
    let mut response = response.map_err(|error| match error {
        ureq::Error::StatusCode(status) => ClientError::Http(status),
        _ => ClientError::Transport,
    })?;
    if response.status() != 200 {
        return Err(ClientError::Http(response.status().as_u16()));
    }
    let body = response
        .body_mut()
        .with_config()
        .limit(limit)
        .read_to_vec()
        .map_err(|_| ClientError::Transport)?;
    serde_json::from_slice(&body).map_err(|_| ClientError::InvalidResponse)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "sync-server")]
    #[test]
    fn two_clients_see_only_the_authority_snapshot() {
        use crate::domain::{Intent, ProvenanceOrigin, TaskScope};
        use crate::sync::{authority::Authority, db, server::SyncServer, tokens};

        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        db::migrate(&mut db).unwrap();
        let writer = tokens::add(&db, "mark", tokens::Scope::Write).unwrap();
        let reader = tokens::add(&db, "reader", tokens::Scope::Read).unwrap();
        let authority = Authority::load(db).unwrap();
        let mut server = SyncServer::bind("127.0.0.1:0".parse().unwrap(), authority).unwrap();
        let endpoint = server.local_addr();
        let serve = std::thread::spawn(move || {
            for _ in 0..4 {
                server.serve_one().unwrap();
            }
        });
        let client = |actor: &str, token: &str| {
            let mut config = Config::parse(&valid()).unwrap();
            config.endpoint = format!("http://{endpoint}").parse().unwrap();
            config.actor = actor.into();
            config.token = token.into();
            Client::new(&config)
        };
        let writer = client("mark", &writer);
        let reader = client("reader", &reader);
        assert!(reader.snapshot().unwrap().state.tasks().is_empty());
        let task = Uuid::new_v4();
        let op = Op::local(
            "mark",
            Intent::Create {
                task,
                title: "shared".into(),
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
            writer.push(std::slice::from_ref(&op)).unwrap().as_slice(),
            [OpResult::Accepted { op_id, seq: 1, numbers }]
                if *op_id == op.id && numbers[&task] == 1
        ));
        let snapshot = reader.snapshot().unwrap();
        assert_eq!(snapshot.seq, 1);
        assert_eq!(snapshot.state.get(task).unwrap().title, "shared");
        let op = Op {
            actor: "reader".into(),
            ..op
        };
        assert_eq!(reader.push(&[op]).unwrap_err(), ClientError::Http(403));
        serve.join().unwrap();
    }

    const PROJECT: &str = if cfg!(windows) {
        "C:/example/tsk"
    } else {
        "/example/tsk"
    };
    const OTHER: &str = if cfg!(windows) { "C:/other" } else { "/other" };

    pub(super) fn valid() -> String {
        format!(
            r#"
[sync]
endpoint = "https://tsk.example"
workspace = "f0e10860-b28b-4e37-80a0-9b3cdd842587"
actor = "mark"
token = "example-secret"

[projects]
"{PROJECT}" = "9c784712-8ea8-4bd8-bd3d-c60304668168"
"#
        )
    }

    #[test]
    fn config_reads_the_actor_and_shared_project_id() {
        let config = Config::parse(&valid()).unwrap();
        assert_eq!(config.actor, "mark");
        assert_eq!(
            config.projects[Path::new(PROJECT)].to_string(),
            "9c784712-8ea8-4bd8-bd3d-c60304668168"
        );
        assert!(!format!("{config:?}").contains("example-secret"));
    }

    #[test]
    fn config_refuses_typos_and_unsafe_or_ambiguous_values() {
        let valid = valid();
        for bad in [
            valid.replace("endpoint", "endpiont"),
            valid.replace("https://", "http://"),
            valid.replace("https://", "https://user:password@"),
            valid.replace("tsk.example", "tsk.example?query=yes"),
            valid.replace("tsk.example", "tsk.example#fragment"),
            valid.replace(PROJECT, "relative/tsk"),
            valid.replace("actor = \"mark\"", "actor = \"You\""),
            format!("{valid}\"{OTHER}\" = \"9c784712-8ea8-4bd8-bd3d-c60304668168\"\n"),
            format!("{valid}[typo]\n"),
            format!("{valid}token = \"other-secret\"\n"),
        ] {
            let error = Config::parse(&bad).unwrap_err();
            assert!(!error.to_string().contains("example-secret"));
            assert!(!error.to_string().contains("other-secret"));
        }
        assert!(
            Config::parse(&valid.replace("https://tsk.example", "http://127.0.0.1:8001")).is_ok()
        );
    }
}
