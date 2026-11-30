//! The phone app shell and its read-only view of the authority.

use std::time::SystemTime;

use serde_json::{json, Value};

use crate::domain::{DomainState, HumanStatus, TaskScope};
use crate::ui::queue::is_needs_you;

pub(super) fn asset(path: &str) -> Option<(&'static str, &'static [u8])> {
    Some(match path {
        "/" => (
            "text/html; charset=utf-8",
            include_bytes!("phone/index.html"),
        ),
        "/phone/board.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("phone/board.js"),
        ),
        "/phone/board.css" => ("text/css; charset=utf-8", include_bytes!("phone/board.css")),
        "/phone/worker.js" => (
            "text/javascript; charset=utf-8",
            include_bytes!("phone/worker.js"),
        ),
        "/phone/manifest.webmanifest" => (
            "application/manifest+json",
            include_bytes!("phone/manifest.webmanifest"),
        ),
        "/phone/icon-192.png" => ("image/png", include_bytes!("phone/icon-192.png")),
        "/phone/icon-512.png" => ("image/png", include_bytes!("phone/icon-512.png")),
        _ => return None,
    })
}

pub(super) fn snapshot(seq: i64, state: &DomainState) -> Value {
    let now = SystemTime::now();
    let mut sections = [
        ("Needs you", Vec::new()),
        ("In motion", Vec::new()),
        ("On deck", Vec::new()),
        ("Inbox", Vec::new()),
        ("Done", Vec::new()),
        ("Archived", Vec::new()),
    ];
    let mut tasks: Vec<_> = state
        .tasks()
        .iter()
        .filter(|task| !task.soft_deleted && !task.is_notice())
        .collect();
    tasks.sort_by_key(|task| std::cmp::Reverse(task.number));
    for task in tasks {
        let project = match &task.scope {
            TaskScope::Global => None,
            TaskScope::Project { path } => Some(path.as_str()),
        };
        let section = if task.archived || project.is_some_and(|key| state.is_project_archived(key))
        {
            5
        } else {
            match task.status {
                HumanStatus::Blocked | HumanStatus::Review if is_needs_you(task, state.tasks()) => {
                    0
                }
                HumanStatus::Started | HumanStatus::Blocked | HumanStatus::Review => 1,
                HumanStatus::Ready => 2,
                HumanStatus::Open => 3,
                HumanStatus::Done => 4,
            }
        };
        let stale_in_ms = (section != 5)
            .then(|| task.claim_stale_at())
            .flatten()
            .map(|at| {
                // Keep durations exactly representable in JSON and JavaScript.
                const MAX_SAFE_MILLIS: u128 = (1 << 53) - 1;
                at.duration_since(now)
                    .unwrap_or_default()
                    .as_millis()
                    .min(MAX_SAFE_MILLIS) as u64
            });
        sections[section].1.push(json!({
            "id": task.id, "number": task.number, "title": task.title,
            "status": task.status, "notes": task.notes, "assignee": task.assignee,
            "due": task.due, "thread": task.thread, "steps": task.steps, "block": task.block,
            "project": project.map(|key| state.project_title(key).unwrap_or(key)),
            "stale_claim": stale_in_ms == Some(0), "stale_claim_in_ms": stale_in_ms,
        }));
    }
    json!({"seq": seq, "sections": sections.map(|(name, tasks)| json!({"name": name, "tasks": tasks})) })
}
