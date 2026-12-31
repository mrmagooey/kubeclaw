//! `/work/out` of a warm sandbox (docs/specs/2026-12-30-v2-run-file-export.md 7, 8.3, 8.4): cleared before each command, and after it
//! every regular file the command left there is moved to the export bucket under the call's anchor, then removed. The model sees one
//! metadata line per file; the bytes go pod to bucket and never reach a row, a log, a result or a guard.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use kubeclaw_store::run_export::{self as rx, Anchor, ExportCaps, NewExport, Reserved};
use kubeclaw_store::warm_sandbox::WarmRow;
use tokio::time::Instant;
use uuid::Uuid;

use super::sandbox::SandboxEntry;
use super::{TurnContext, TurnDeps};
use crate::export::protocol::{self, Listed, Why, OUT_JSON_CAP, OUT_OP_DEADLINE};
use crate::export::upload::{self, UploadError};
use crate::export::{metrics, Exports};
use crate::jobs::WarmExecError;

/// A clear that failed refuses the call before its command runs.
pub const CLEAR_REFUSAL: &str = "the sandbox could not prepare /work/out; try again";
/// Files moved per call, at most.
pub const MOVE_FILES: usize = 64;
/// Moving time per call, at most (waiting for a transfer slot counts).
pub const MOVE_BUDGET: Duration = Duration::from_secs(600);
/// One file's transfer, at most.
pub const FILE_DEADLINE: Duration = Duration::from_secs(300);
/// How long a move may hold the pod: `moving_until` is set this far ahead when it starts (the budget plus 30 s of slack).
pub const MOVING_FOR: Duration = Duration::from_secs(630);

const KEEP: &str = "it will be deleted before the next command in this sandbox";

/// Why a file was not exported; the texts are the fixed reasons of the result note.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NotExported {
    TooLarge(u64),
    AnchorFull,
    PrincipalFull,
    StorageFull,
    NotRegular,
    BadName,
    Unavailable,
    TransferFailed,
    Changed,
}

impl NotExported {
    pub(super) fn text(&self) -> String {
        match self {
            NotExported::TooLarge(n) => format!("larger than the per-file limit of {n} bytes"),
            NotExported::AnchorFull => "the task's export limit is reached".into(),
            NotExported::PrincipalFull => "the user's export storage is full".into(),
            NotExported::StorageFull => "export storage is full".into(),
            NotExported::NotRegular => "not a regular file".into(),
            NotExported::BadName => "the name is not allowed".into(),
            NotExported::Unavailable => "export storage is unavailable".into(),
            NotExported::TransferFailed => "the transfer failed".into(),
            NotExported::Changed => "the file changed while it was read".into(),
        }
    }

    /// The metric label.
    pub(super) fn label(&self) -> &'static str {
        match self {
            NotExported::TooLarge(_) => "file_too_large",
            NotExported::AnchorFull => "anchor_full",
            NotExported::PrincipalFull => "principal_full",
            NotExported::StorageFull => "storage_full",
            NotExported::NotRegular => "not_regular",
            NotExported::BadName => "bad_name",
            NotExported::Unavailable => "unavailable",
            NotExported::TransferFailed => "failed",
            NotExported::Changed => "changed",
        }
    }
}

/// One line of the result note.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum NoteLine {
    Exported {
        path: String,
        size: u64,
        sha256: [u8; 32],
        id: Uuid,
        /// The remove found the file changed: the export holds the bytes that were read, the file stays for the next clear.
        changed_after: bool,
    },
    NotExported {
        path: String,
        why: NotExported,
    },
    /// Files beyond the per-call file limit.
    More(usize),
    /// Files not tried because the move's time ran out (or the sandbox was stopped).
    OutOfTime(usize),
    /// Refused entries beyond the per-call limit on note lines.
    MoreRefused(usize),
    /// The listing stopped at its entry limit: there were more entries than it could list.
    Unlisted,
    /// `/work/out` could not be listed.
    Unreadable,
}

impl NoteLine {
    fn text(&self) -> String {
        match self {
            NoteLine::Exported {
                path,
                size,
                sha256,
                id,
                changed_after,
            } => {
                let head = format!(
                    "exported out/{path}: {size} bytes, sha256 {}, export {id}",
                    hex::encode(sha256)
                );
                if *changed_after {
                    format!("[{head}; the file was changed after it was read; {KEEP}]")
                } else {
                    format!("[{head}]")
                }
            }
            NoteLine::NotExported { path, why } => {
                format!("[not exported out/{path}: {}; {KEEP}]", why.text())
            }
            NoteLine::More(n) => format!(
                "[{n} more file(s) in /work/out were not exported (at most {MOVE_FILES} per call); they will be deleted before the \
                 next command in this sandbox]"
            ),
            NoteLine::OutOfTime(n) => format!(
                "[{n} more file(s) in /work/out were not exported (the move ran out of time); they will be deleted before the next \
                 command in this sandbox]"
            ),
            NoteLine::MoreRefused(n) => format!(
                "[{n} more entries in /work/out were not exported (not regular files or names that are not allowed); they will be \
                 deleted before the next command in this sandbox]"
            ),
            NoteLine::Unlisted => "[/work/out held more entries than could be listed; those were not exported and will be deleted \
                                   before the next command in this sandbox]"
                .into(),
            NoteLine::Unreadable => "[/work/out could not be read; nothing was exported, and it will be cleared before the next \
                                     command in this sandbox]"
                .into(),
        }
    }
}

/// The note the result gains: one line per entry, `None` when there is nothing to say.
pub(super) fn note_text(lines: &[NoteLine]) -> Option<String> {
    if lines.is_empty() {
        return None;
    }
    Some(
        lines
            .iter()
            .map(NoteLine::text)
            .collect::<Vec<_>>()
            .join("\n"),
    )
}

/// Empties the pod's `/work/out`. False on any failure (the caller refuses the call and stops the row).
pub(super) async fn clear(deps: &TurnDeps, pod: &str) -> bool {
    let answer = deps
        .jobs
        .warm_out_op(pod, protocol::clear_spec(), OUT_OP_DEADLINE, OUT_JSON_CAP)
        .await;
    match answer.map(|b| protocol::parse_cleared(&b)) {
        Ok(Ok(_)) => true,
        Ok(Err(e)) => {
            tracing::warn!(pod = %pod, error = %e, "clearing /work/out was refused");
            false
        }
        Err(e) => {
            tracing::warn!(pod = %pod, error = %e, "clearing /work/out failed");
            false
        }
    }
}

/// The heartbeat's end, latched: once it fired it stays fired (the handle is never polled again).
struct Stop<'a> {
    fut: &'a mut (dyn Future<Output = ()> + Unpin + Send),
    fired: bool,
}

impl Stop<'_> {
    fn poll_fired(&mut self, cx: &mut Context<'_>) -> bool {
        if !self.fired && Pin::new(&mut *self.fut).poll(cx).is_ready() {
            self.fired = true;
        }
        self.fired
    }

    /// Whether it fired by now, without waiting.
    fn fired_now(&mut self) -> bool {
        let waker = futures::task::noop_waker();
        self.poll_fired(&mut Context::from_waker(&waker))
    }

    /// Runs `fut` unless the stop fires first (`None`).
    async fn or_stop<T>(&mut self, fut: impl Future<Output = T>) -> Option<T> {
        let mut fut = std::pin::pin!(fut);
        std::future::poll_fn(|cx| {
            if self.poll_fired(cx) {
                return Poll::Ready(None);
            }
            fut.as_mut().poll(cx).map(Some)
        })
        .await
    }
}

/// A read stream that fails once the stop fires, so the upload aborts as on a failed transfer.
struct Stoppable<'s, 'a> {
    inner: &'s mut Pin<Box<dyn tokio::io::AsyncRead + Send>>,
    stop: &'s mut Stop<'a>,
}

impl tokio::io::AsyncRead for Stoppable<'_, '_> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let me = self.get_mut();
        if me.stop.poll_fired(cx) {
            return Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionAborted,
                "the sandbox was stopped",
            )));
        }
        me.inner.as_mut().poll_read(cx, buf)
    }
}

/// What one call's move works with.
struct Move<'a> {
    deps: &'a TurnDeps,
    exports: &'a Exports,
    ctx: &'a TurnContext,
    entry: &'a SandboxEntry,
    pod: &'a str,
    anchor: Anchor,
    /// The end of the move budget.
    end: Instant,
}

/// Lists `/work/out` and moves each regular file, in path order, under the call's anchor; returns the note lines. Racing `stopped`
/// (the heartbeat: the row was stopped): the file in flight is abandoned like a failed transfer and nothing more is tried; exports
/// already committed stay.
pub(super) async fn move_out(
    deps: &TurnDeps,
    exports: &Exports,
    ctx: &TurnContext,
    entry: &SandboxEntry,
    row: &WarmRow,
    me: Uuid,
    stopped: &mut (dyn Future<Output = ()> + Unpin + Send),
) -> Vec<NoteLine> {
    let started = Instant::now();
    let mut stop = Stop {
        fut: stopped,
        fired: false,
    };
    if let Err(e) =
        kubeclaw_store::warm_sandbox::begin_move(&deps.pool, row.id, me, MOVING_FOR).await
    {
        tracing::warn!(warm = %row.id, error = ?e, "recording a warm sandbox move failed");
    }
    let listed = stop
        .or_stop(deps.jobs.warm_out_op(
            &row.pod_name,
            protocol::list_spec(),
            OUT_OP_DEADLINE,
            OUT_JSON_CAP,
        ))
        .await;
    let listing = match listed.map(|r| r.map(|b| protocol::parse_listing(&b))) {
        None => return Vec::new(),
        Some(Ok(Ok(l))) => l,
        Some(Ok(Err(e))) => {
            tracing::warn!(warm = %row.id, error = %e, "listing /work/out was refused");
            return vec![NoteLine::Unreadable];
        }
        Some(Err(e)) => {
            tracing::warn!(warm = %row.id, error = %e, "listing /work/out failed");
            return vec![NoteLine::Unreadable];
        }
    };
    if listing.files.is_empty() && listing.refused.is_empty() {
        return Vec::new();
    }
    let m = Move {
        deps,
        exports,
        ctx,
        entry,
        pod: &row.pod_name,
        anchor: crate::export::anchor_of(ctx),
        end: started + MOVE_BUDGET,
    };
    let lines = m.run(listing, &mut stop).await;
    metrics::observe_move(started.elapsed().as_secs_f64());
    lines
}

/// One entry of a listing, in path order.
enum Entry {
    File(Listed),
    Refused(String, Why),
}

impl Entry {
    fn path(&self) -> &str {
        match self {
            Entry::File(f) => &f.path,
            Entry::Refused(p, _) => p,
        }
    }
}

/// Whether a commit whose answer was lost took effect, by the state the row is read back in (`None`: unreadable or gone).
fn lost_commit(state: Option<&str>) -> bool {
    state == Some("ready")
}

fn refusal(why: Why) -> NotExported {
    match why {
        Why::NotRegular => NotExported::NotRegular,
        Why::BadName | Why::TooDeep => NotExported::BadName,
    }
}

impl Move<'_> {
    async fn run(&self, listing: protocol::Listing, stop: &mut Stop<'_>) -> Vec<NoteLine> {
        let mut entries: Vec<Entry> = listing.files.into_iter().map(Entry::File).collect();
        entries.extend(
            listing
                .refused
                .into_iter()
                .map(|(p, why)| Entry::Refused(p, why)),
        );
        entries.sort_by(|a, b| a.path().cmp(b.path()));
        let mut lines = Vec::new();
        // Tried files, refused entries named, and what is only counted: over the file limit, out of time, refused beyond the limit.
        let (mut tried, mut named) = (0usize, 0usize);
        let (mut over, mut late, mut unnamed) = (0usize, 0usize, 0usize);
        for e in entries {
            let f = match e {
                Entry::Refused(path, why) => {
                    let why = refusal(why);
                    metrics::record_file(why.label());
                    if named < MOVE_FILES {
                        named += 1;
                        lines.push(NoteLine::NotExported { path, why });
                    } else {
                        unnamed += 1;
                    }
                    continue;
                }
                Entry::File(f) => f,
            };
            if tried >= MOVE_FILES {
                over += 1;
                continue;
            }
            if stop.fired_now() || Instant::now() >= self.end {
                late += 1;
                continue;
            }
            tried += 1;
            let line = self.one(&f, stop).await;
            if let NoteLine::NotExported { why, .. } = &line {
                metrics::record_file(why.label());
            }
            lines.push(line);
        }
        let counted = [
            (over, NoteLine::More as fn(usize) -> NoteLine),
            (late, NoteLine::OutOfTime),
            (unnamed, NoteLine::MoreRefused),
        ];
        lines.extend(
            counted
                .into_iter()
                .filter(|(n, _)| *n > 0)
                .map(|(n, line)| line(n)),
        );
        if listing.more {
            lines.push(NoteLine::Unlisted);
        }
        lines
    }

    fn caps(&self) -> ExportCaps {
        let c = &self.exports.config;
        let cap = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
        ExportCaps {
            anchor_bytes: cap(c.task_max_bytes),
            principal_bytes: cap(c.principal_max_bytes),
            total_bytes: cap(c.total_max_bytes),
        }
    }

    /// One file: pre-check, reserve, stream, commit, remove, audit.
    async fn one(&self, f: &Listed, stop: &mut Stop<'_>) -> NoteLine {
        let not = |why| NoteLine::NotExported {
            path: f.path.clone(),
            why,
        };
        let max = self.exports.config.file_max_bytes;
        if f.size > max {
            return not(NotExported::TooLarge(max));
        }
        if !self.exports.available() {
            return not(NotExported::Unavailable);
        }
        // Waiting for a transfer slot counts against the move budget.
        let permit = match stop
            .or_stop(tokio::time::timeout_at(
                self.end,
                self.exports.transfers().clone().acquire_owned(),
            ))
            .await
        {
            Some(Ok(Ok(p))) => p,
            _ => return not(NotExported::TransferFailed),
        };
        let id = Uuid::new_v4();
        let key = crate::export::object_key(&self.exports.config.prefix, &self.anchor, id);
        if let Err(why) = self.reserve(f, id, &key).await {
            return not(why);
        }
        let outcome = self.transfer(f, id, &key, stop).await;
        drop(permit);
        match outcome {
            Ok(sha256) => self.finish(f, id, sha256).await,
            Err(why) => {
                tracing::info!(export = %id, size = f.size, reason = why.label(), "a file was not exported");
                not(why)
            }
        }
    }

    async fn reserve(&self, f: &Listed, id: Uuid, key: &str) -> Result<(), NotExported> {
        let conversation = (!self.ctx.conversation.0.is_nil()).then_some(self.ctx.conversation.0);
        let new = NewExport {
            id,
            anchor: &self.anchor,
            principal: self.ctx.principal.0,
            conversation_id: conversation,
            run_id: match self.anchor {
                Anchor::Turn(_) => None,
                _ => self.ctx.agent_run(),
            },
            sandbox: &self.entry.name,
            path: &f.path,
            size: i64::try_from(f.size)
                .map_err(|_| NotExported::TooLarge(self.exports.config.file_max_bytes))?,
            object_key: key,
        };
        match rx::reserve(&self.deps.pool, &new, self.caps()).await {
            Ok(Reserved::Ok { .. }) => Ok(()),
            Ok(Reserved::AnchorFull) => Err(NotExported::AnchorFull),
            Ok(Reserved::PrincipalFull) => Err(NotExported::PrincipalFull),
            Ok(Reserved::TotalFull) => Err(NotExported::StorageFull),
            // The anchor ended, or is not this call's principal's any more.
            Ok(Reserved::AnchorGone) => Err(NotExported::TransferFailed),
            Err(e) => {
                tracing::error!(export = %id, error = ?e, "reserving an export failed");
                Err(NotExported::TransferFailed)
            }
        }
    }

    /// Streams the file into the bucket and commits the row. Committed only when the body yielded exactly the listed size, the
    /// read ended with a success status and the upload completed; anything else leaves no readable export and the file in place.
    async fn transfer(
        &self,
        f: &Listed,
        id: Uuid,
        key: &str,
        stop: &mut Stop<'_>,
    ) -> Result<[u8; 32], NotExported> {
        let store = self.exports.store.as_ref();
        let deadline = (Instant::now() + FILE_DEADLINE).min(self.end);
        let read = stop
            .or_stop(self.deps.jobs.warm_out_read(
                self.pod,
                protocol::read_spec(f),
                deadline.saturating_duration_since(Instant::now()),
            ))
            .await;
        let mut read = match read {
            Some(Ok(r)) => r,
            _ => {
                self.discard(id).await;
                return Err(NotExported::TransferFailed);
            }
        };
        let uploaded = {
            let mut body = Stoppable {
                inner: &mut read.body,
                stop: &mut *stop,
            };
            upload::upload(store, &self.deps.pool, id, key, f.size, &mut body, deadline).await
        };
        let sha256 = match uploaded {
            Ok(h) => h,
            Err(failure) => {
                // The read's completion is dropped, never awaited: it would wait for its deadline after a failed body.
                drop(read);
                let why = match failure.error {
                    UploadError::Short | UploadError::Long => NotExported::Changed,
                    UploadError::Deadline | UploadError::Store(_) | UploadError::Gone => {
                        NotExported::TransferFailed
                    }
                };
                // A gone row is someone else's; an upload that could not be undone keeps its row (still counted against the caps)
                // so the sweep can abort or delete what the bucket holds.
                if failure.undone && !matches!(failure.error, UploadError::Gone) {
                    self.discard(id).await;
                }
                return Err(why);
            }
        };
        let done = stop
            .or_stop(tokio::time::timeout_at(deadline, read.done))
            .await;
        let why = match done {
            Some(Ok(Ok(()))) if !stop.fired_now() => return self.commit(id, key, sha256).await,
            // A non-success status after the bytes: the executor found the file changed after it was read.
            Some(Ok(Err(WarmExecError::Status(_)))) => NotExported::Changed,
            _ => NotExported::TransferFailed,
        };
        self.drop_object(id, key).await;
        Err(why)
    }

    async fn commit(&self, id: Uuid, key: &str, sha256: [u8; 32]) -> Result<[u8; 32], NotExported> {
        match rx::commit(&self.deps.pool, id, &sha256).await {
            Ok(true) => Ok(sha256),
            Ok(false) => {
                // The sweep reclaimed the row or an erase marked it: its object goes, the row is theirs.
                if self.exports.store.delete(key).await.is_err() {
                    tracing::warn!(export = %id, "deleting the object of an export whose row was taken failed");
                }
                Err(NotExported::TransferFailed)
            }
            Err(e) => {
                // The answer is lost, not necessarily the update: the row says which. Nothing is deleted on a guess; a row still
                // `uploading` is the sweep's (it deletes the object with the row).
                tracing::error!(export = %id, error = ?e, "committing an export failed");
                let state = rx::get(&self.deps.pool, id, self.exports.config.retain)
                    .await
                    .ok()
                    .flatten()
                    .map(|r| r.state);
                match lost_commit(state.as_deref()) {
                    true => Ok(sha256),
                    false => Err(NotExported::TransferFailed),
                }
            }
        }
    }

    /// Deletes an uploaded object and its `uploading` row; a delete that fails leaves the row for the sweep.
    async fn drop_object(&self, id: Uuid, key: &str) {
        match self.exports.store.delete(key).await {
            Ok(()) => self.discard(id).await,
            Err(_) => {
                tracing::warn!(export = %id, "deleting an uncommitted export object failed; the sweep finishes it")
            }
        }
    }

    /// Releases the reservation.
    async fn discard(&self, id: Uuid) {
        if let Err(e) = rx::discard_uploading(&self.deps.pool, id).await {
            tracing::warn!(export = %id, error = ?e, "releasing an export reservation failed; the sweep finishes it");
        }
    }

    /// After the commit: removes the original, writes the audit row, counts the file.
    async fn finish(&self, f: &Listed, id: Uuid, sha256: [u8; 32]) -> NoteLine {
        let removed = self
            .deps
            .jobs
            .warm_out_op(
                self.pod,
                protocol::remove_spec(f),
                OUT_OP_DEADLINE,
                OUT_JSON_CAP,
            )
            .await
            .ok()
            .and_then(|b| protocol::parse_removed(&b).ok())
            .unwrap_or(false);
        self.audit(id, f.size, &sha256).await;
        metrics::record_file("exported");
        metrics::add_bytes("in", f.size);
        tracing::info!(export = %id, size = f.size, removed, "a file was exported");
        NoteLine::Exported {
            path: f.path.clone(),
            size: f.size,
            sha256,
            id,
            changed_after: !removed,
        }
    }

    /// The `write` audit row: no path (it is user content and audit outlives erasure).
    async fn audit(&self, id: Uuid, size: u64, sha256: &[u8; 32]) {
        let anchor = match &self.anchor {
            Anchor::Task(t) => serde_json::json!({"task": t}),
            Anchor::Run(r) => serde_json::json!({"run": r}),
            Anchor::Turn(t) => serde_json::json!({"turn": t}),
        };
        let mut detail =
            serde_json::json!({"anchor": anchor, "size": size, "sha256": hex::encode(sha256)});
        match self.ctx.agent_run() {
            Some(run) => detail["run_id"] = serde_json::json!(run),
            None => detail["turn_id"] = serde_json::json!(self.ctx.turn_id.0),
        }
        let resource = format!("export:{id}");
        let reason = detail.to_string();
        let row = kubeclaw_store::audit::AuditInsert {
            principal: self.ctx.principal.0,
            verb: "write",
            resource: &resource,
            verdict: "allow",
            reason: &reason,
            via: Some("tool:sandbox_exec"),
            rationale: None,
            agent_run: self.ctx.agent_run(),
        };
        if let Err(e) = kubeclaw_store::audit::insert_audit_full(&self.deps.pool, &row).await {
            tracing::warn!(export = %id, error = ?e, "writing the export audit row failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HASH: [u8; 32] = [0xab; 32];

    #[test]
    fn note_text_matches_the_fixed_lines() {
        assert_eq!(note_text(&[]), None);
        let id = Uuid::from_u128(7);
        let hex = "ab".repeat(32);
        let exported = NoteLine::Exported {
            path: "a b/c.bin".into(),
            size: 12,
            sha256: HASH,
            id,
            changed_after: false,
        };
        assert_eq!(
            note_text(std::slice::from_ref(&exported)).unwrap(),
            format!("[exported out/a b/c.bin: 12 bytes, sha256 {hex}, export {id}]")
        );
        let changed = NoteLine::Exported {
            path: "x".into(),
            size: 0,
            sha256: HASH,
            id,
            changed_after: true,
        };
        assert_eq!(
            note_text(&[changed]).unwrap(),
            format!(
                "[exported out/x: 0 bytes, sha256 {hex}, export {id}; the file was changed after it was read; it will be deleted \
                 before the next command in this sandbox]"
            )
        );
        let reasons = [
            (
                NotExported::TooLarge(100),
                "larger than the per-file limit of 100 bytes",
            ),
            (
                NotExported::AnchorFull,
                "the task's export limit is reached",
            ),
            (
                NotExported::PrincipalFull,
                "the user's export storage is full",
            ),
            (NotExported::StorageFull, "export storage is full"),
            (NotExported::NotRegular, "not a regular file"),
            (NotExported::BadName, "the name is not allowed"),
            (NotExported::Unavailable, "export storage is unavailable"),
            (NotExported::TransferFailed, "the transfer failed"),
            (NotExported::Changed, "the file changed while it was read"),
        ];
        for (why, text) in reasons {
            assert_eq!(why.text(), text);
            assert_eq!(
                note_text(&[NoteLine::NotExported {
                    path: "d/e".into(),
                    why
                }])
                .unwrap(),
                format!("[not exported out/d/e: {text}; it will be deleted before the next command in this sandbox]")
            );
        }
        assert_eq!(
            note_text(&[NoteLine::More(6)]).unwrap(),
            "[6 more file(s) in /work/out were not exported (at most 64 per call); they will be deleted before the next command in \
             this sandbox]"
        );
        assert_eq!(
            note_text(&[NoteLine::Unreadable]).unwrap(),
            "[/work/out could not be read; nothing was exported, and it will be cleared before the next command in this sandbox]"
        );
        assert_eq!(
            note_text(&[NoteLine::OutOfTime(2)]).unwrap(),
            "[2 more file(s) in /work/out were not exported (the move ran out of time); they will be deleted before the next command \
             in this sandbox]"
        );
        assert_eq!(
            note_text(&[NoteLine::MoreRefused(3)]).unwrap(),
            "[3 more entries in /work/out were not exported (not regular files or names that are not allowed); they will be deleted \
             before the next command in this sandbox]"
        );
        assert_eq!(
            note_text(&[NoteLine::Unlisted]).unwrap(),
            "[/work/out held more entries than could be listed; those were not exported and will be deleted before the next command \
             in this sandbox]"
        );
        let two = note_text(&[exported, NoteLine::More(1)]).unwrap();
        assert_eq!(two.lines().count(), 2);
        assert!(!two.ends_with('\n'));
    }

    #[test]
    fn a_lost_commit_counts_only_when_the_row_reads_ready() {
        assert!(lost_commit(Some("ready")));
        for state in [Some("uploading"), Some("erasing"), None] {
            assert!(!lost_commit(state), "{state:?}");
        }
    }

    #[test]
    fn labels_are_snake_case_and_bounded() {
        let all = [
            NotExported::TooLarge(1),
            NotExported::AnchorFull,
            NotExported::PrincipalFull,
            NotExported::StorageFull,
            NotExported::NotRegular,
            NotExported::BadName,
            NotExported::Unavailable,
            NotExported::TransferFailed,
            NotExported::Changed,
        ];
        let labels: Vec<&str> = all.iter().map(NotExported::label).collect();
        assert_eq!(
            labels,
            [
                "file_too_large",
                "anchor_full",
                "principal_full",
                "storage_full",
                "not_regular",
                "bad_name",
                "unavailable",
                "failed",
                "changed"
            ]
        );
        assert_eq!(
            NotExported::TooLarge(5).label(),
            NotExported::TooLarge(9).label()
        );
        for l in labels {
            assert!(l.chars().all(|c| c.is_ascii_lowercase() || c == '_'), "{l}");
        }
    }

    #[test]
    fn the_fixed_limits() {
        assert_eq!(
            (MOVE_FILES, MOVE_BUDGET, FILE_DEADLINE, MOVING_FOR),
            (
                64,
                Duration::from_secs(600),
                Duration::from_secs(300),
                Duration::from_secs(630)
            )
        );
    }
}
