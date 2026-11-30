//! The HTTP side of `tsk-sync`.

use std::io::Read;
use std::net::SocketAddr;

use serde::Deserialize;
use tiny_http::{Header, Method, Request, Response, Server};

use super::authority::Authority;
use super::events::Events;
use super::phone;
use super::tokens::{Grant, Scope};
use crate::domain::Op;

/// The largest `POST /ops` body the server reads.
const MAX_BODY: u64 = 4 << 20;

/// The most ops one `GET /ops` page returns, and the default page size.
pub const MAX_PAGE: usize = 500;

/// A `POST /ops` body.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct OpsRequest {
    ops: Vec<Op>,
}

type Reply = Response<std::io::Cursor<Vec<u8>>>;

/// A bound server, ready to answer requests.
pub struct SyncServer {
    http: Server,
    authority: Authority,
    events: Events,
}

impl SyncServer {
    /// Bind `listen` (port 0 picks a free port) over a loaded authority.
    pub fn bind(listen: SocketAddr, authority: Authority) -> std::io::Result<Self> {
        let http = Server::http(listen).map_err(|error| {
            std::io::Error::other(format!("cannot listen on {listen}: {error}"))
        })?;
        let events = Events::new(authority.seq());
        Ok(Self {
            http,
            authority,
            events,
        })
    }

    /// The address actually bound.
    pub fn local_addr(&self) -> SocketAddr {
        self.http
            .server_addr()
            .to_ip()
            .expect("tsk-sync binds an IP address")
    }

    /// Answer requests until the listener fails, which is an error: a server never just stops.
    pub fn serve(&mut self) -> std::io::Result<()> {
        loop {
            self.serve_one()?;
        }
    }

    /// Answer one request. A client that hung up before its answer is logged, not fatal.
    pub fn serve_one(&mut self) -> std::io::Result<()> {
        let mut request = self.http.recv()?;
        let reply = if request.url() == "/events" || request.url().starts_with("/events?") {
            match self.event_subscription(&request) {
                Ok(after) => return self.events.stream(request, after),
                Err(reply) => reply,
            }
        } else {
            self.respond(&mut request)
        };
        let (method, url) = (request.method().clone(), request.url().to_string());
        if let Err(error) = request.respond(reply) {
            eprintln!("tsk-sync: could not answer {method} {url}: {error}");
        }
        Ok(())
    }

    fn respond(&mut self, request: &mut Request) -> Reply {
        if let Some((mime, body)) = phone::asset(request.url()) {
            if !matches!(request.method(), Method::Get | Method::Head) {
                return method_not_allowed("GET, HEAD");
            }
            let response = Response::from_data(body).with_header(header("Content-Type", mime))
                .with_header(header("Cache-Control", "no-cache"))
                .with_header(header("X-Content-Type-Options", "nosniff"))
                .with_header(header("Referrer-Policy", "no-referrer"))
                .with_header(header("Content-Security-Policy", "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; connect-src 'self'; manifest-src 'self'; worker-src 'self'; form-action 'none'; frame-ancestors 'none'; base-uri 'none'"));
            return if request.url() == "/phone/worker.js" {
                response.with_header(header("Service-Worker-Allowed", "/"))
            } else {
                response
            };
        }
        match (request.method(), request.url()) {
            (Method::Get, "/health") => match self.authority.op_count() {
                Ok(ops) => json(
                    200,
                    serde_json::json!({
                        "protocol_version": super::PROTOCOL_VERSION,
                        "min_protocol_version": super::MIN_PROTOCOL_VERSION,
                        "seq": self.authority.seq(),
                        "ops": ops,
                    }),
                ),
                Err(error) => failed(&error),
            },
            (_, "/health") => method_not_allowed("GET"),
            _ => self.authorized(request),
        }
    }

    /// Data endpoints need a bearer token; pushing needs write scope.
    fn authorized(&mut self, request: &mut Request) -> Reply {
        let grant = match self.grant(request) {
            Ok(grant) => grant,
            Err(refusal) => return refusal,
        };
        match (request.method(), request.url()) {
            (Method::Post, "/ops") if grant.scope != Scope::Write => text(
                403,
                &format!("{}'s token is read-only: it cannot push ops", grant.actor),
            ),
            (Method::Post, "/ops") => self.post_ops(request, &grant.actor),
            (Method::Post, "/phone/actions") if grant.scope != Scope::Write => {
                text(403, "This token cannot write.")
            }
            (Method::Post, "/phone/actions") => self.post_phone_action(request, &grant.actor),
            (Method::Get, "/phone/snapshot") => {
                let mut snapshot = phone::snapshot(self.authority.seq(), self.authority.state());
                snapshot["can_write"] = (grant.scope == Scope::Write).into();
                json(200, snapshot).with_header(header("Cache-Control", "no-store"))
            }
            (Method::Get, "/snapshot") => json(
                200,
                serde_json::json!({
                    "seq": self.authority.seq(),
                    "state": self.authority.state(),
                }),
            ),
            (Method::Get, url) if url == "/ops" || url.starts_with("/ops?") => self.get_ops(url),
            (_, "/ops") => method_not_allowed("GET, POST"),
            (_, "/snapshot") => method_not_allowed("GET"),
            (_, "/phone/snapshot") => method_not_allowed("GET"),
            (_, "/phone/actions") => method_not_allowed("POST"),
            (_, url) if url.starts_with("/ops?") => method_not_allowed("GET"),
            _ => text(404, "not found"),
        }
    }

    fn grant(&self, request: &Request) -> Result<Grant, Reply> {
        protocol(request)?;
        let token = bearer(request)?;
        self.authority
            .grant(&token)
            .map_err(|error| failed(&error))?
            .ok_or_else(|| text(401, "that token is not one this server issued"))
    }

    fn event_subscription(&self, request: &Request) -> Result<i64, Reply> {
        self.grant(request)?;
        if request.method() != &Method::Get {
            return Err(method_not_allowed("GET"));
        }
        if (request.http_version().0, request.http_version().1) != (1, 1) {
            return Err(text(
                505,
                "the event stream requires HTTP/1.1 at the authority",
            ));
        }
        let seq = self.authority.seq();
        let after = event_after(request, seq).map_err(|reason| text(400, reason))?;
        if after > seq {
            return Err(cursor_ahead(after, seq));
        }
        if self.events.is_full() {
            return Err(text(503, "too many open event streams"));
        }
        Ok(after)
    }

    /// `GET /ops?after=N&limit=M`: accepted ops after `seq` N in order; `next` is the seq to
    /// ask after for the following page, absent on the last one.
    fn get_ops(&self, url: &str) -> Reply {
        let (after, limit) = match page(url) {
            Ok(page) => page,
            Err(reason) => return text(400, &reason),
        };
        if after > self.authority.seq() {
            // A client past the server's log means the server's store was reset or lost.
            return cursor_ahead(after, self.authority.seq());
        }
        // One row past the page says whether another page follows.
        match self.authority.ops_after(after, limit + 1) {
            Ok(mut ops) => {
                let next = (ops.len() > limit).then(|| {
                    ops.truncate(limit);
                    ops.last().map(|row| row.seq)
                });
                json(
                    200,
                    serde_json::json!({ "ops": ops, "next": next.flatten() }),
                )
            }
            Err(error) => failed(&error),
        }
    }

    fn post_ops(&mut self, request: &mut Request, actor: &str) -> Reply {
        let mut body = Vec::new();
        let read = request
            .as_reader()
            .take(MAX_BODY + 1)
            .read_to_end(&mut body);
        if let Err(error) = read {
            return text(400, &format!("cannot read the body: {error}"));
        }
        if body.len() as u64 > MAX_BODY {
            return text(413, &format!("the body is over {MAX_BODY} bytes"));
        }
        let parsed: OpsRequest = match serde_json::from_slice(&body) {
            Ok(parsed) => parsed,
            Err(error) => return text(400, &format!("not an ops batch: {error}")),
        };
        match self.authority.submit(actor, &parsed.ops) {
            Ok(results) => {
                self.events.publish(self.authority.seq());
                json(200, serde_json::json!({ "results": results }))
            }
            Err(error) => failed(&error),
        }
    }

    fn post_phone_action(&mut self, request: &mut Request, actor: &str) -> Reply {
        const LIMIT: u64 = 16 * 1024;
        let mut body = Vec::new();
        if request
            .as_reader()
            .take(LIMIT + 1)
            .read_to_end(&mut body)
            .is_err()
        {
            return text(400, "Could not read the action.");
        }
        if body.len() as u64 > LIMIT {
            return text(413, "The action is too long.");
        }
        let Ok(action) = serde_json::from_slice::<phone::Action>(&body) else {
            return text(400, "Invalid phone action.");
        };
        let op = match action.op(self.authority.state(), actor) {
            Ok(op) => op,
            Err(reason) => return text(409, reason),
        };
        match self.authority.submit(actor, &[op]) {
            Ok(results) => match &results[0] {
                crate::sync_client::OpResult::Accepted { seq, .. } => {
                    self.events.publish(self.authority.seq());
                    json(200, serde_json::json!({"seq": seq}))
                }
                crate::sync_client::OpResult::Rejected { reason, .. } => text(422, reason),
            },
            Err(error) => failed(&error),
        }
    }
}

fn cursor_ahead(after: i64, seq: i64) -> Reply {
    text(
        409,
        &format!("after {after} is past this server's last op {seq}: its store is not the one you synced with"),
    )
}

fn event_after(request: &Request, current: i64) -> Result<i64, &'static str> {
    let parse = |value: &str| {
        if !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()) {
            value.parse::<i64>().ok()
        } else {
            None
        }
    };
    let after = match request.url().split_once('?') {
        None => current,
        Some((_, query)) => query
            .strip_prefix("after=")
            .and_then(parse)
            .ok_or("use /events?after=N with a whole-number cursor")?,
    };
    let mut ids = request
        .headers()
        .iter()
        .filter(|header| header.field.equiv("Last-Event-ID"));
    let Some(id) = ids.next() else {
        return Ok(after);
    };
    if ids.next().is_some() {
        return Err("send only one Last-Event-ID header");
    }
    parse(id.value.as_str().trim()).ok_or("Last-Event-ID must be a whole-number cursor")
}

fn json(status: u16, body: serde_json::Value) -> Reply {
    Response::from_string(body.to_string())
        .with_status_code(status)
        .with_header(Header::from_bytes("Content-Type", "application/json").expect("header"))
}

fn header(name: &str, value: &str) -> Header {
    Header::from_bytes(name, value).expect("valid response header")
}

/// The `after` and `limit` of a `GET /ops` query. `after` is required; `limit` defaults to
/// and is capped at [`MAX_PAGE`]. Unknown or malformed parameters refuse.
fn page(url: &str) -> Result<(i64, usize), String> {
    let query = url.split_once('?').map_or("", |(_, query)| query);
    let (mut after, mut limit) = (None, None);
    // Plain decimal digits only: no sign, no spaces, no encoding.
    let digits = |value: &str| {
        (!value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| value.parse::<u64>().ok())
            .flatten()
    };
    for pair in query.split('&') {
        let (key, value) = pair
            .split_once('=')
            .ok_or_else(|| format!("query parameter `{pair}` needs a value"))?;
        let slot = match key {
            "after" => &mut after,
            "limit" => &mut limit,
            other => return Err(format!("unknown query parameter `{other}`")),
        };
        if slot.is_some() {
            return Err(format!("`{key}` is given twice"));
        }
        *slot =
            Some(digits(value).ok_or_else(|| format!("`{key}` must be a whole number: {value}"))?);
    }
    let after = after.ok_or("`after` is required: /ops?after=N")?;
    let after = i64::try_from(after).map_err(|_| format!("`after` is too large: {after}"))?;
    let limit = match limit {
        None => MAX_PAGE,
        Some(limit) if (1..=MAX_PAGE as u64).contains(&limit) => limit as usize,
        Some(limit) => return Err(format!("`limit` must be 1 to {MAX_PAGE}: {limit}")),
    };
    Ok((after, limit))
}

/// The request's protocol version must be one this server speaks: missing, malformed, below
/// the minimum, or above this server's version answers 426 naming both sides.
fn protocol(request: &Request) -> Result<(), Reply> {
    let given: Vec<&str> = request
        .headers()
        .iter()
        .filter(|header| header.field.equiv(super::PROTOCOL_HEADER))
        .map(|header| header.value.as_str().trim())
        .collect();
    let client = match given.as_slice() {
        [value] => value.parse::<u32>().ok(),
        _ => None,
    };
    let speaks = client.is_some_and(|client| {
        (super::MIN_PROTOCOL_VERSION..=super::PROTOCOL_VERSION).contains(&client)
    });
    if speaks {
        return Ok(());
    }
    Err(json(
        426,
        serde_json::json!({
            "error": format!(
                "send {}: <n> with n from {} to {}",
                super::PROTOCOL_HEADER,
                super::MIN_PROTOCOL_VERSION,
                super::PROTOCOL_VERSION
            ),
            "client": given.first(),
            "minimum": super::MIN_PROTOCOL_VERSION,
            "server": super::PROTOCOL_VERSION,
        }),
    ))
}

/// The one bearer token the request carries. The scheme is case-insensitive; a missing,
/// repeated, or malformed `Authorization` header refuses.
fn bearer(request: &Request) -> Result<String, Reply> {
    let given: Vec<&str> = request
        .headers()
        .iter()
        .filter(|header| header.field.equiv("Authorization"))
        .map(|header| header.value.as_str())
        .collect();
    let value = match given.as_slice() {
        [] => {
            return Err(text(
                401,
                "a bearer token is required: Authorization: Bearer <token>",
            ))
        }
        [value] => value.trim(),
        _ => return Err(text(400, "send one Authorization header, not several")),
    };
    let token = value
        .split_once(' ')
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, token)| token.trim())
        .filter(|token| !token.is_empty() && !token.contains(char::is_whitespace));
    token.map(str::to_string).ok_or_else(|| {
        text(
            401,
            "a bearer token is required: Authorization: Bearer <token>",
        )
    })
}

/// A server-side failure: said to the client and logged here, never only one of the two.
fn failed(error: &super::db::DbError) -> Reply {
    eprintln!("tsk-sync: {error}");
    text(500, &error.to_string())
}

fn text(status: u16, body: &str) -> Reply {
    Response::from_string(body).with_status_code(status)
}

fn method_not_allowed(allow: &'static str) -> Reply {
    text(405, "method not allowed")
        .with_header(Header::from_bytes("Allow", allow).expect("valid Allow header"))
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};

    use super::*;
    use crate::domain::{Intent, ProvenanceOrigin, TaskScope};
    use crate::sync_client::{OpResult, OpsResponse};

    fn request(
        addr: SocketAddr,
        token: Option<&str>,
        method: &str,
        path: &str,
        body: &str,
    ) -> (u16, String) {
        let auth = token.map_or_else(String::new, |token| {
            format!("Authorization: Bearer {token}\r\n")
        });
        raw(
            addr,
            &format!("X-Tsk-Protocol: 7\r\n{auth}"),
            method,
            path,
            body,
        )
    }

    /// One request with exactly `headers` (each ending in `\r\n`) besides the framing.
    fn raw(addr: SocketAddr, headers: &str, method: &str, path: &str, body: &str) -> (u16, String) {
        let mut stream = std::net::TcpStream::connect(addr).expect("connect");
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: tsk\r\nConnection: close\r\n{headers}\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .expect("request");
        let mut response = String::new();
        stream.read_to_string(&mut response).expect("response");
        let status = response[9..12].parse().expect("status");
        let body = response
            .split_once("\r\n\r\n")
            .map(|(_, body)| body.to_string())
            .unwrap_or_default();
        (status, body)
    }

    #[test]
    fn event_stream_catches_up_and_resumes_without_blocking_writes() {
        fn connect(
            addr: SocketAddr,
            token: &str,
            last_id: Option<i64>,
        ) -> BufReader<std::net::TcpStream> {
            let mut socket = std::net::TcpStream::connect(addr).unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(3)))
                .unwrap();
            let last = last_id.map_or_else(String::new, |id| format!("Last-Event-ID: {id}\r\n"));
            write!(socket, "GET /events?after=0 HTTP/1.1\r\nHost: tsk\r\nAuthorization: Bearer {token}\r\nX-Tsk-Protocol: 7\r\n{last}\r\n").unwrap();
            let mut response = BufReader::new(socket);
            let mut line = String::new();
            response.read_line(&mut line).unwrap();
            assert!(line.starts_with("HTTP/1.1 200 "), "{line:?}");
            loop {
                line.clear();
                assert_ne!(response.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
            }
            response
        }

        fn frame(response: &mut impl BufRead) -> String {
            let mut line = String::new();
            response.read_line(&mut line).unwrap();
            let size = usize::from_str_radix(line.trim_end(), 16).unwrap();
            let mut bytes = vec![0; size + 2];
            response.read_exact(&mut bytes).unwrap();
            assert_eq!(&bytes[size..], b"\r\n");
            String::from_utf8(bytes[..size].to_vec()).unwrap()
        }

        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        super::super::db::migrate(&mut db).unwrap();
        let token = super::super::tokens::add_owner(&db).unwrap();
        let reader = super::super::tokens::add(&db, "reader", Scope::Read).unwrap();
        let mut authority = Authority::load(db).unwrap();
        let op = |name: &str| Op::local("you", Intent::HideAssignee { name: name.into() });
        authority.submit("you", &[op("before")]).unwrap();
        let mut server = SyncServer::bind("127.0.0.1:0".parse().unwrap(), authority).unwrap();
        let addr = server.local_addr();
        let serving = std::thread::spawn(move || {
            for _ in 0..7 {
                server.serve_one().unwrap();
            }
        });
        let mut first = connect(addr, &token, None);
        assert_eq!(frame(&mut first), ": connected\n\n");
        assert_eq!(frame(&mut first), "id: 1\nevent: cursor\ndata: 1\n\n");
        let mut resumed = connect(addr, &reader, Some(1));
        assert_eq!(frame(&mut resumed), ": connected\n\n");
        let body = serde_json::json!({ "ops": [op("after")] }).to_string();
        assert_eq!(request(addr, Some(&token), "POST", "/ops", &body).0, 200);
        assert_eq!(frame(&mut first), "id: 2\nevent: cursor\ndata: 2\n\n");
        assert_eq!(frame(&mut resumed), "id: 2\nevent: cursor\ndata: 2\n\n");
        assert_eq!(
            request(addr, Some(&token), "GET", "/events?after=3", "").0,
            409
        );
        assert_eq!(request(addr, None, "GET", "/events", "").0, 401);
        assert_eq!(
            request(addr, Some(&reader), "GET", "/events?after=-1", "").0,
            400
        );
        assert_eq!(request(addr, Some(&reader), "DELETE", "/events", "").0, 405);
        serving.join().unwrap();
    }

    #[test]
    fn post_ops_answers_per_op_and_health_reports_the_seq() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        super::super::db::migrate(&mut db).unwrap();
        let token = super::super::tokens::add_owner(&db).unwrap();
        let authority = Authority::load(db).unwrap();
        let mut server = SyncServer::bind("127.0.0.1:0".parse().unwrap(), authority).unwrap();
        let addr = server.local_addr();
        let serving = std::thread::spawn(move || {
            for _ in 0..5 {
                server.serve_one().expect("serve");
            }
        });
        let task = uuid::Uuid::new_v4();
        let op = Op::local(
            "you",
            Intent::Create {
                task,
                title: "over the wire".into(),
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
        );
        let batch = serde_json::json!({ "ops": [op] }).to_string();
        let (status, body) = request(addr, Some(&token), "POST", "/ops", &batch);
        assert_eq!(status, 200, "{body}");
        let response: OpsResponse = serde_json::from_str(&body).expect("results");
        assert_eq!(
            response.results,
            [OpResult::Accepted {
                op_id: op.id,
                seq: 1,
                numbers: [(task, 1)].into(),
            }]
        );
        let (status, body) = request(addr, Some(&token), "GET", "/health", "");
        assert_eq!(status, 200);
        assert_eq!(
            body,
            r#"{"min_protocol_version":7,"ops":1,"protocol_version":7,"seq":1}"#
        );
        let (status, body) = request(
            addr,
            Some(&token),
            "POST",
            "/ops",
            r#"{"ops": [], "extra": 1}"#,
        );
        assert_eq!(status, 400, "{body}");
        assert!(body.starts_with("not an ops batch"), "{body}");
        assert_eq!(
            request(addr, Some(&token), "POST", "/ops", "not json").0,
            400
        );
        assert_eq!(request(addr, Some(&token), "GET", "/nope", "").0, 404);
        serving.join().expect("server thread");
    }

    #[test]
    fn known_routes_refuse_wrong_methods() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        super::super::db::migrate(&mut db).unwrap();
        let token = super::super::tokens::add_owner(&db).unwrap();
        let mut server =
            SyncServer::bind("127.0.0.1:0".parse().unwrap(), Authority::load(db).unwrap()).unwrap();
        let addr = server.local_addr();
        let serving = std::thread::spawn(move || {
            for _ in 0..3 {
                server.serve_one().unwrap();
            }
        });
        for (method, route) in [
            ("PUT", "/ops"),
            ("POST", "/snapshot"),
            ("POST", "/ops?after=0"),
        ] {
            assert_eq!(request(addr, Some(&token), method, route, "").0, 405);
        }
        serving.join().unwrap();
    }

    #[test]
    fn snapshot_and_ops_after_page_through_the_log_and_refuse_bad_queries() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        super::super::db::migrate(&mut db).unwrap();
        let token = super::super::tokens::add_owner(&db).unwrap();
        let mut authority = Authority::load(db).unwrap();
        let create = |title: &str| {
            Op::local(
                "you",
                Intent::Create {
                    task: uuid::Uuid::new_v4(),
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
        };
        let ops = [create("one"), create("two"), create("three")];
        authority.submit("you", &ops).unwrap();
        let state = serde_json::to_value(authority.state()).unwrap();
        let mut server = SyncServer::bind("127.0.0.1:0".parse().unwrap(), authority).unwrap();
        let addr = server.local_addr();
        let bad = [
            "/ops",
            "/ops?after=-1",
            "/ops?after=x",
            "/ops?after=0&limit=0",
            "/ops?after=0&limit=501",
            "/ops?after=0&since=1",
            "/ops?after",
        ];
        let serving = std::thread::spawn(move || {
            for _ in 0..4 + bad.len() {
                server.serve_one().expect("serve");
            }
        });
        let (status, body) = request(addr, Some(&token), "GET", "/snapshot", "");
        assert_eq!(status, 200);
        let snapshot: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(snapshot["seq"], 3);
        assert_eq!(snapshot["state"], state);
        let page = |path: &str| {
            let (status, body) = request(addr, Some(&token), "GET", path, "");
            assert_eq!(status, 200, "{path}: {body}");
            serde_json::from_str::<serde_json::Value>(&body).unwrap()
        };
        let first = page("/ops?after=0&limit=2");
        assert_eq!(first["ops"].as_array().unwrap().len(), 2);
        assert_eq!(first["ops"][0]["seq"], 1);
        assert_eq!(
            first["ops"][0]["op"],
            serde_json::to_value(&ops[0]).unwrap()
        );
        assert_eq!(first["next"], 2);
        let last = page("/ops?after=2&limit=2");
        assert_eq!(last["ops"][0]["seq"], 3);
        assert!(last["next"].is_null());
        assert_eq!(page("/ops?after=3")["ops"], serde_json::json!([]));
        for path in bad {
            let (status, body) = request(addr, Some(&token), "GET", path, "");
            assert_eq!(status, 400, "{path}: {body}");
        }
        serving.join().expect("server thread");
    }

    #[test]
    fn phone_shell_is_public_but_phone_snapshot_requires_a_token_and_reports_write_access() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        super::super::db::migrate(&mut db).unwrap();
        let reader = super::super::tokens::add(&db, "phone", Scope::Read).unwrap();
        let writer = super::super::tokens::add_owner(&db).unwrap();
        let authority = Authority::load(db).unwrap();
        let mut server = SyncServer::bind("127.0.0.1:0".parse().unwrap(), authority).unwrap();
        let addr = server.local_addr();
        let serving = std::thread::spawn(move || {
            for _ in 0..5 {
                server.serve_one().unwrap();
            }
        });
        let (status, html) = raw(addr, "", "GET", "/", "");
        assert_eq!(status, 200);
        assert!(html.contains("/phone/manifest.webmanifest"));
        assert_eq!(
            raw(addr, "", "GET", "/phone/manifest.webmanifest", "").0,
            200
        );
        assert_eq!(request(addr, None, "GET", "/phone/snapshot", "").0, 401);
        for (token, can_write) in [(writer, true), (reader, false)] {
            let (status, body) = request(addr, Some(&token), "GET", "/phone/snapshot", "");
            assert_eq!(status, 200, "{body}");
            let snapshot: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(snapshot["can_write"], can_write, "{body}");
        }
        serving.join().unwrap();
    }

    #[test]
    fn phone_actions_require_write_scope_and_use_current_task_revision() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        super::super::db::migrate(&mut db).unwrap();
        let reader = super::super::tokens::add(&db, "phone", Scope::Read).unwrap();
        let writer = super::super::tokens::add_owner(&db).unwrap();
        let mut server =
            SyncServer::bind("127.0.0.1:0".parse().unwrap(), Authority::load(db).unwrap()).unwrap();
        let addr = server.local_addr();
        let serving = std::thread::spawn(move || {
            for _ in 0..9 {
                server.serve_one().unwrap();
            }
        });
        let add = r#"{"kind":"quick_add","title":"from phone"}"#;
        assert_eq!(request(addr, None, "POST", "/phone/actions", add).0, 401);
        assert_eq!(
            request(addr, Some(&reader), "POST", "/phone/actions", add).0,
            403
        );
        let (status, body) = request(addr, Some(&writer), "POST", "/phone/actions", add);
        assert_eq!(status, 200, "{body}");
        let (status, body) = request(addr, Some(&reader), "GET", "/phone/snapshot", "");
        assert_eq!(status, 200, "{body}");
        let snapshot: serde_json::Value = serde_json::from_str(&body).unwrap();
        let inbox = snapshot["sections"][3]["tasks"].as_array().unwrap();
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0]["number"], 1);
        assert_eq!(inbox[0]["title"], "from phone");
        let task = &inbox[0];
        let post = |action: serde_json::Value| {
            request(
                addr,
                Some(&writer),
                "POST",
                "/phone/actions",
                &action.to_string(),
            )
        };
        let status = serde_json::json!({
            "kind": "status", "task": task["id"], "revision": task["revision"], "to": "blocked",
        });
        assert_eq!(post(status.clone()).0, 200);
        assert_eq!(post(status).0, 409);
        let (_, body) = request(addr, Some(&reader), "GET", "/phone/snapshot", "");
        let snapshot: serde_json::Value = serde_json::from_str(&body).unwrap();
        let task = &snapshot["sections"][0]["tasks"][0];
        let reply = serde_json::json!({
            "kind": "reply", "task": task["id"], "revision": task["revision"], "text": "go ahead",
        });
        assert_eq!(post(reply).0, 200);
        let (_, body) = request(addr, Some(&reader), "GET", "/phone/snapshot", "");
        let snapshot: serde_json::Value = serde_json::from_str(&body).unwrap();
        let replies = &snapshot["sections"][0]["tasks"][0]["block"]["replies"];
        assert_eq!(replies[0]["text"], "go ahead");
        assert_eq!(replies[0]["by"], "you");
        serving.join().unwrap();
    }

    /// Every data endpoint but `/health` needs one of the server's tokens, and pushing needs
    /// write scope; the PWA's read token still reads.
    #[test]
    fn requests_need_a_token_and_pushing_needs_write_scope() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        super::super::db::migrate(&mut db).unwrap();
        let read = super::super::tokens::add(&db, "phone", Scope::Read).unwrap();
        let authority = Authority::load(db).unwrap();
        let mut server = SyncServer::bind("127.0.0.1:0".parse().unwrap(), authority).unwrap();
        let addr = server.local_addr();
        let serving = std::thread::spawn(move || {
            for _ in 0..7 {
                server.serve_one().expect("serve");
            }
        });
        let batch = r#"{"ops": []}"#;
        assert_eq!(request(addr, None, "GET", "/health", "").0, 200);
        assert_eq!(request(addr, None, "GET", "/snapshot", "").0, 401);
        assert_eq!(request(addr, None, "POST", "/ops", batch).0, 401);
        assert_eq!(
            request(addr, Some("tsk_forged"), "GET", "/snapshot", "").0,
            401
        );
        assert_eq!(request(addr, Some(&read), "GET", "/snapshot", "").0, 200);
        assert_eq!(request(addr, Some(&read), "GET", "/ops?after=0", "").0, 200);
        let (status, body) = request(addr, Some(&read), "POST", "/ops", batch);
        assert_eq!(status, 403, "{body}");
        serving.join().expect("server thread");
    }

    /// A request must name a protocol this server speaks, before anything else is checked;
    /// the bearer scheme is case-insensitive and one Authorization header is the rule.
    #[test]
    fn requests_name_a_protocol_the_server_speaks_and_one_bearer_token() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        super::super::db::migrate(&mut db).unwrap();
        let token = super::super::tokens::add_owner(&db).unwrap();
        let authority = Authority::load(db).unwrap();
        let mut server = SyncServer::bind("127.0.0.1:0".parse().unwrap(), authority).unwrap();
        let addr = server.local_addr();
        let auth = format!("Authorization: Bearer {token}\r\n");
        let cases: Vec<(String, u16)> = vec![
            (auth.clone(), 426),
            (format!("X-Tsk-Protocol: 0\r\n{auth}"), 426),
            (format!("X-Tsk-Protocol: 1\r\n{auth}"), 426),
            (format!("X-Tsk-Protocol: 2\r\n{auth}"), 426),
            (format!("X-Tsk-Protocol: 3\r\n{auth}"), 426),
            (format!("X-Tsk-Protocol: 4\r\n{auth}"), 426),
            (format!("X-Tsk-Protocol: 5\r\n{auth}"), 426),
            (format!("X-Tsk-Protocol: 6\r\n{auth}"), 426),
            (format!("X-Tsk-Protocol: 8\r\n{auth}"), 426),
            (format!("X-Tsk-Protocol: one\r\n{auth}"), 426),
            (
                format!("X-Tsk-Protocol: 7\r\nX-Tsk-Protocol: 7\r\n{auth}"),
                426,
            ),
            ("X-Tsk-Protocol: 7\r\n".into(), 401),
            (format!("X-Tsk-Protocol: 7\r\n{auth}"), 200),
            (
                format!("X-Tsk-Protocol: 7\r\nAuthorization: bearer  {token}\r\n"),
                200,
            ),
            (format!("X-Tsk-Protocol: 7\r\n{auth}{auth}"), 400),
            (
                format!("X-Tsk-Protocol: 7\r\nAuthorization: Basic {token}\r\n"),
                401,
            ),
        ];
        let count = cases.len() + 1;
        let serving = std::thread::spawn(move || {
            for _ in 0..count {
                server.serve_one().expect("serve");
            }
        });
        let (status, body) = raw(addr, "", "GET", "/health", "");
        assert_eq!(status, 200, "health needs no protocol header");
        assert!(body.contains(r#""min_protocol_version":7"#), "{body}");
        for (headers, expected) in &cases {
            let (status, body) = raw(addr, headers, "GET", "/snapshot", "");
            assert_eq!(status, *expected, "{headers:?}: {body}");
            if status == 426 {
                let refusal: serde_json::Value = serde_json::from_str(&body).unwrap();
                assert_eq!(refusal["minimum"], crate::sync::MIN_PROTOCOL_VERSION);
                assert_eq!(refusal["server"], crate::sync::PROTOCOL_VERSION);
            }
        }
        serving.join().expect("server thread");
    }

    /// The last page says so even when it is exactly full; a strict query, and a client past
    /// the server's log (a reset store), refuse.
    #[test]
    fn paging_ends_on_a_full_last_page_and_refuses_loose_queries_and_a_client_ahead() {
        let mut db = rusqlite::Connection::open_in_memory().unwrap();
        super::super::db::migrate(&mut db).unwrap();
        let token = super::super::tokens::add_owner(&db).unwrap();
        let mut authority = Authority::load(db).unwrap();
        let ops: Vec<Op> = (0..2)
            .map(|index| {
                Op::local(
                    "you",
                    Intent::Create {
                        task: uuid::Uuid::new_v4(),
                        title: format!("task {index}"),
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
            })
            .collect();
        authority.submit("you", &ops).unwrap();
        let mut server = SyncServer::bind("127.0.0.1:0".parse().unwrap(), authority).unwrap();
        let addr = server.local_addr();
        let refused = [
            "/ops?after=1&after=0",
            "/ops?after=+1",
            "/ops?after=-0",
            "/ops?&after=0",
            "/ops?after=0&",
            "/ops?after=0&limit=+2",
        ];
        let count = refused.len() + 3;
        let serving = std::thread::spawn(move || {
            for _ in 0..count {
                server.serve_one().expect("serve");
            }
        });
        let (status, body) = request(addr, Some(&token), "GET", "/ops?after=0&limit=2", "");
        assert_eq!(status, 200, "{body}");
        let page: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(page["ops"].as_array().unwrap().len(), 2);
        assert!(page["next"].is_null(), "the full page is the last: {body}");
        let (status, body) = request(addr, Some(&token), "GET", "/ops?after=0&limit=1", "");
        assert_eq!(status, 200);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body).unwrap()["next"],
            1
        );
        for path in refused {
            assert_eq!(
                request(addr, Some(&token), "GET", path, "").0,
                400,
                "{path}"
            );
        }
        let (status, body) = request(addr, Some(&token), "GET", "/ops?after=3", "");
        assert_eq!(status, 409, "{body}");
        serving.join().expect("server thread");
    }
}
