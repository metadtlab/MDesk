//! Source-side OLE requests run on the existing native clipboard STA. The CM
//! runtime/ContextSend lock only enqueue owned values; no COM pointer crosses
//! apartments and neither queue nor connection locks survive a COM call.
use super::windows::*;
use crate::{file_stream, send_data, ClipboardFile};
use hbb_common::log;
use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

const MAX_PENDING: usize = 32;
const MAX_AGE: Duration = Duration::from_secs(30);

struct Job {
    conn: i32,
    sequence: u32,
    active: Arc<AtomicBool>,
    queued: Instant,
    request: ClipboardFile,
}

impl Job {
    fn current(&self, sequence: u32) -> bool {
        self.active.load(Ordering::Acquire)
            && self.sequence == sequence
            && self.queued.elapsed() < MAX_AGE
    }
}

#[derive(Default)]
struct Queue {
    pending: VecDeque<Job>,
    connections: HashMap<i32, Arc<AtomicBool>>,
}

impl Queue {
    fn push(
        &mut self,
        conn: i32,
        sequence: u32,
        request: ClipboardFile,
    ) -> Result<(), ClipboardFile> {
        if self.pending.len() >= MAX_PENDING {
            return Err(request);
        }
        let active = self
            .connections
            .entry(conn)
            .or_insert_with(|| Arc::new(AtomicBool::new(true)))
            .clone();
        self.pending.push_back(Job {
            conn,
            sequence,
            active,
            queued: Instant::now(),
            request,
        });
        Ok(())
    }

    fn cancel(&mut self, conn: i32) {
        if let Some(active) = self.connections.remove(&conn) {
            active.store(false, Ordering::Release);
        }
        self.pending.retain(|job| job.conn != conn);
    }
}

lazy_static::lazy_static! { static ref QUEUE: Mutex<Queue> = Mutex::new(Queue::default()); }
thread_local! { static REPLIES: RefCell<Option<Vec<ClipboardFile>>> = const { RefCell::new(None) }; }

extern "C" {
    fn wf_cliprdr_post_source(context: *mut CliprdrClientContext) -> i32;
}
extern "system" {
    fn GetClipboardSequenceNumber() -> u32;
}

pub(super) fn enqueue(
    context: &mut CliprdrClientContext,
    conn: i32,
    request: ClipboardFile,
) -> u32 {
    // This availability probe does not render data. Reject before queueing:
    // the STA may itself be waiting in a remote IDataObject::GetData call.
    if has_remote_file_clipboard() {
        log::info!(
            "[ClipboardFile] stage=source.request.rejected conn={} reason=mdesk_provider",
            conn
        );
        let _ = send_data(conn, failure(&request));
        return 0;
    }
    let sequence = unsafe { GetClipboardSequenceNumber() };
    // Post while holding only the queue lock: dispatch can never take a job
    // before a failed PostMessage has removed that exact tail entry.
    let mut queue = QUEUE.lock().unwrap();
    let rejected = match queue.push(conn, sequence, request) {
        Err(request) => Some(request),
        Ok(()) if unsafe { wf_cliprdr_post_source(context) } == 0 => {
            queue.pending.pop_back().map(|job| job.request)
        }
        Ok(()) => None,
    };
    let depth = queue.pending.len();
    drop(queue);
    if let Some(request) = rejected {
        log::warn!(
            "[ClipboardFile] stage=source.queue.rejected conn={} depth={}",
            conn,
            depth
        );
        let _ = send_data(conn, failure(&request));
    } else {
        log::debug!(
            "[ClipboardFile] stage=source.queued conn={} seq={} depth={}",
            conn,
            sequence,
            depth
        );
    }
    0 // A rejected request has its own failure response, not a broken connection.
}

pub(crate) fn cancel(conn: i32) {
    QUEUE.lock().unwrap().cancel(conn);
}

pub(super) fn cancel_all() {
    let mut queue = QUEUE.lock().unwrap();
    for active in queue.connections.values() {
        active.store(false, Ordering::Release);
    }
    queue.connections.clear();
    queue.pending.clear();
}

pub(super) fn capture(reply: &ClipboardFile) -> bool {
    REPLIES.with(|slot| {
        let mut slot = slot.borrow_mut();
        if let Some(replies) = slot.as_mut() {
            replies.push(reply.clone());
            true
        } else {
            false
        }
    })
}

fn failure(request: &ClipboardFile) -> ClipboardFile {
    match request {
        ClipboardFile::FileStream(frame) => ClipboardFile::FileStream(file_stream::Frame {
            kind: file_stream::ERROR,
            data: vec![],
            compressed: false,
            ..frame.clone()
        }),
        ClipboardFile::FileContentsRequest { stream_id, .. } => {
            ClipboardFile::FileContentsResponse {
                msg_flags: 2,
                stream_id: *stream_id,
                requested_data: vec![],
            }
        }
        _ => ClipboardFile::FormatDataResponse {
            msg_flags: 2,
            format_data: vec![],
        },
    }
}

/// Called only by cliprdr_proc on its OleInitialize/message-loop thread.
#[no_mangle]
pub unsafe extern "C" fn mdesk_clipboard_run_source_request(
    context: *mut CliprdrClientContext,
) -> i32 {
    if context.is_null() {
        return 0;
    }
    let job = QUEUE.lock().unwrap().pending.pop_front();
    if let Some(job) = job {
        let started = Instant::now();
        let current = job.current(GetClipboardSequenceNumber());
        REPLIES.with(|slot| *slot.borrow_mut() = Some(Vec::new()));
        let rc = if current {
            match &job.request {
                ClipboardFile::FormatDataRequest {
                    requested_format_id,
                } => server_format_data_request(context, job.conn, *requested_format_id),
                ClipboardFile::FileStream(frame) => {
                    if file_stream::source_is_current(frame.generation, job.sequence) {
                        server_format_data_request(context, job.conn, frame.index as i32)
                    } else {
                        1
                    }
                }
                ClipboardFile::FileContentsRequest {
                    stream_id,
                    list_index,
                    dw_flags,
                    n_position_low,
                    n_position_high,
                    cb_requested,
                    have_clip_data_id,
                    clip_data_id,
                } => server_file_contents_request(
                    context,
                    job.conn,
                    *stream_id,
                    *list_index,
                    *dw_flags,
                    *n_position_low,
                    *n_position_high,
                    *cb_requested,
                    *have_clip_data_id,
                    *clip_data_id,
                ),
                _ => 1,
            }
        } else {
            1
        };
        let mut replies = REPLIES.with(|slot| slot.borrow_mut().take().unwrap_or_default());
        // Serialize final publication with disconnect/id reuse. This lock is
        // acquired only after COM has returned, never during source I/O.
        let publication = QUEUE.lock().unwrap();
        if !job.active.load(Ordering::Acquire) {
            // A later connection may reuse the numeric id. Never send there.
            replies.clear();
        } else if rc != 0 || !job.current(GetClipboardSequenceNumber()) || replies.is_empty() {
            replies = vec![failure(&job.request)];
        } else if let ClipboardFile::FileStream(frame) = &job.request {
            replies = replies
                .into_iter()
                .filter_map(|reply| match reply {
                    ClipboardFile::FormatDataResponse {
                        msg_flags,
                        format_data,
                    } => {
                        if msg_flags == 1 {
                            file_stream::remember_metadata(
                                job.conn,
                                frame.generation,
                                &format_data,
                            );
                        }
                        Some(ClipboardFile::FileStream(file_stream::Frame {
                            kind: if msg_flags == 1 {
                                file_stream::DESCRIPTORS_RESPONSE
                            } else {
                                file_stream::ERROR
                            },
                            data: format_data,
                            compressed: false,
                            ..frame.clone()
                        }))
                    }
                    _ => None,
                })
                .collect();
        }
        for reply in replies {
            let _ = send_data(job.conn, reply);
        }
        drop(publication);
        if !matches!(job.request, ClipboardFile::FileContentsRequest { .. })
            || rc != 0
            || started.elapsed() >= Duration::from_secs(1)
        {
            log::info!("[ClipboardFile] stage=source.completed conn={} seq={} active={} rc={} elapsed_ms={} queue_age_ms={}",
                job.conn, job.sequence, job.active.load(Ordering::Acquire), rc,
                started.elapsed().as_millis(), job.queued.elapsed().as_millis());
        }
    }
    (!QUEUE.lock().unwrap().pending.is_empty()) as i32
}

#[cfg(test)]
mod tests {
    use super::*;
    fn request() -> ClipboardFile {
        ClipboardFile::FormatDataRequest {
            requested_format_id: 123,
        }
    }

    #[test]
    fn pending_bound_and_disconnect_do_not_wait_for_source() {
        let mut queue = Queue::default();
        queue.push(1, 7, request()).unwrap();
        let running = queue.pending.pop_front().unwrap();
        for _ in 0..MAX_PENDING {
            queue.push(1, 7, request()).unwrap();
        }
        assert!(queue.push(2, 7, request()).is_err());
        queue.cancel(1);
        assert!(queue.pending.is_empty());
        assert!(!running.current(7));
        queue.push(1, 7, request()).unwrap();
        assert!(queue.pending.front().unwrap().current(7));
        assert!(!running.current(7)); // id reuse cannot revive the old request
    }

    #[test]
    fn source_change_expiry_and_failure_keep_request_identity() {
        let mut queue = Queue::default();
        queue.push(2, 8, request()).unwrap();
        let mut job = queue.pending.pop_front().unwrap();
        assert!(!job.current(9));
        job.queued -= MAX_AGE;
        assert!(!job.current(8));
        let request = ClipboardFile::FileStream(file_stream::Frame {
            kind: file_stream::DESCRIPTORS_REQUEST,
            generation: 71,
            request_id: 29,
            ..Default::default()
        });
        let ClipboardFile::FileStream(reply) = failure(&request) else {
            panic!()
        };
        assert_eq!(
            (reply.kind, reply.generation, reply.request_id),
            (file_stream::ERROR, 71, 29)
        );
    }
}
