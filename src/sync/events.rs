//! Bounded SSE subscriptions. Events carry a high-water mark, not a copy of the op log.

use std::io::{self, Write};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use tiny_http::Request;

const MAX_STREAMS: usize = 32;
const HEARTBEAT: Duration = Duration::from_secs(15);

type Watch = (Mutex<Option<i64>>, Condvar);

pub(super) struct Events(Arc<Watch>);

impl Events {
    pub(super) fn new(seq: i64) -> Self {
        Self(Arc::new((Mutex::new(Some(seq)), Condvar::new())))
    }

    /// Called after the database commits, without waiting on any network writer.
    pub(super) fn publish(&self, seq: i64) {
        let (cursor, wake) = self.0.as_ref();
        let mut cursor = cursor.lock().expect("event cursor");
        if *cursor != Some(seq) {
            *cursor = Some(seq);
            wake.notify_all();
        }
    }

    pub(super) fn is_full(&self) -> bool {
        Arc::strong_count(&self.0) > MAX_STREAMS
    }

    pub(super) fn stream(&self, request: Request, after: i64) -> io::Result<()> {
        let watch = Arc::clone(&self.0);
        std::thread::Builder::new()
            .name("tsk-sync-events".into())
            .spawn(move || {
                if let Err(error) = write_stream(request.into_writer(), after, &watch) {
                    if !matches!(
                        error.kind(),
                        io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                    ) {
                        eprintln!("tsk-sync: event stream ended: {error}");
                    }
                }
            })?;
        Ok(())
    }
}

impl Drop for Events {
    fn drop(&mut self) {
        let (cursor, wake) = self.0.as_ref();
        *cursor.lock().expect("event cursor") = None;
        wake.notify_all();
    }
}

fn write_stream(mut out: impl Write, mut after: i64, (cursor, wake): &Watch) -> io::Result<()> {
    // tiny_http's ordinary chunked response buffers short frames. Use its raw
    // writer so each notification and heartbeat is flushed immediately.
    out.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache, no-transform\r\nX-Accel-Buffering: no\r\nTransfer-Encoding: chunked\r\n\r\n")?;
    chunk(&mut out, ": connected\n\n")?;
    loop {
        let current = {
            let (cursor, _) = wake
                .wait_timeout_while(cursor.lock().expect("event cursor"), HEARTBEAT, |seq| {
                    seq.is_some_and(|seq| seq <= after)
                })
                .expect("event cursor");
            *cursor
        };
        match current {
            None => {
                out.write_all(b"0\r\n\r\n")?;
                return out.flush();
            }
            Some(seq) if seq > after => {
                chunk(
                    &mut out,
                    &format!("id: {seq}\nevent: cursor\ndata: {seq}\n\n"),
                )?;
                after = seq;
            }
            Some(_) => chunk(&mut out, ": keepalive\n\n")?,
        }
    }
}

fn chunk(out: &mut impl Write, frame: &str) -> io::Result<()> {
    write!(out, "{:x}\r\n{frame}\r\n", frame.len())?;
    out.flush()
}
