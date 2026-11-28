//! Configuration and transport for the opt-in online workspace.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use toml_edit::{DocumentMut, Item};
use ureq::http::Uri;
use uuid::Uuid;

use crate::domain::OWNER;

/// The private sidecar in a CLI state directory. Its absence leaves the CLI local.
pub const CONFIG_FILE: &str = "sync.toml";

pub struct Config {
    pub endpoint: Uri,
    pub workspace: Uuid,
    pub actor: String,
    token: String,
    pub projects: BTreeMap<PathBuf, Uuid>,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncConfig").finish_non_exhaustive()
    }
}

impl Config {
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
        if sync
            .iter()
            .any(|(key, _)| !matches!(key, "endpoint" | "workspace" | "actor" | "token"))
        {
            return Err("unknown key in [sync]");
        }
        let string = |key| sync.get(key).and_then(Item::as_str);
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

#[cfg(test)]
mod tests {
    use super::*;

    const PROJECT: &str = if cfg!(windows) {
        "C:/example/tsk"
    } else {
        "/example/tsk"
    };
    const OTHER: &str = if cfg!(windows) { "C:/other" } else { "/other" };

    fn valid() -> String {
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
