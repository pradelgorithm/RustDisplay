//! Bounded queued video I/O. The queue owner retains unreaped transfers after a
//! cleanup deadline; callers poison the stream and may retry cleanup explicitly.

use nusb::{
    transfer::{Buffer, Bulk, Out, TransferError},
    Endpoint,
};
use std::time::{Duration, Instant};

const TRANSFER_CHUNK_BYTES: usize = 65536;
const SYNC_WINDOW_TRANSFERS: usize = 8;
const ASYNC_WINDOW_TRANSFERS: usize = 32;
const IO_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, thiserror::Error)]
pub enum Cause {
    #[error("video frame is empty")]
    Empty,
    #[error("pending frame owns {expected} bytes but completion was given {actual}")]
    PayloadLength { expected: usize, actual: usize },
    #[error("video endpoint already retains a pending frame")]
    Pending,
    #[error("failed video frame cannot be acknowledged or retried")]
    Failed,
    #[error("video frame expects {expected} completions but endpoint owns {pending}")]
    QueueState { expected: usize, pending: usize },
    #[error("video queue timed out")]
    Timeout,
    #[error("video transfer failed after {actual} bytes: {source}")]
    Transfer {
        source: TransferError,
        actual: usize,
    },
    #[error("video transfer wrote {actual} of {expected} bytes")]
    Short { actual: usize, expected: usize },
}

#[derive(Debug, thiserror::Error)]
#[error(
    "{cause}; {acknowledged} bytes acknowledged before failure; {unreaped} transfers remain owned"
)]
pub struct Failure {
    pub cause: Cause,
    pub acknowledged: usize,
    pub unreaped: usize,
}

struct Receipt {
    actual: usize,
    status: Result<(), TransferError>,
}
trait Queue {
    fn submit(&mut self, bytes: &[u8]);
    fn pending(&self) -> usize;
    fn wait(&mut self, timeout: Duration) -> Option<Receipt>;
    fn cancel(&mut self);
    fn completed(&mut self, _chunks: usize) {}
}

// Per connector, free + submitted never exceeds the high-water mark of
// the sliding window. No transfer buffer is shared with the frame cache.
#[derive(Default)]
struct ChunkPool {
    free: Vec<Buffer>,
    small_frames: u8,
}

impl ChunkPool {
    fn take(&mut self, bytes: &[u8]) -> Buffer {
        let mut chunk = self
            .free
            .pop()
            .unwrap_or_else(|| Buffer::new(TRANSFER_CHUNK_BYTES));
        chunk.extend_from_slice(bytes);
        chunk
    }

    fn recycle(&mut self, mut chunk: Buffer) {
        if chunk.capacity() == TRANSFER_CHUNK_BYTES && self.free.len() < ASYNC_WINDOW_TRANSFERS {
            chunk.clear();
            self.free.push(chunk);
        }
    }

    // Avoid retaining a whole 2 MiB burst for a stream of small updates.
    fn completed(&mut self, chunks: usize) {
        if chunks <= SYNC_WINDOW_TRANSFERS && self.free.len() > SYNC_WINDOW_TRANSFERS {
            self.small_frames += 1;
            if self.small_frames == 8 {
                self.free.truncate(SYNC_WINDOW_TRANSFERS);
                self.small_frames = 0;
            }
        } else {
            self.small_frames = 0;
        }
    }
}

pub(super) struct VideoEndpoint {
    endpoint: Endpoint<Bulk, Out>,
    pool: ChunkPool,
}

impl VideoEndpoint {
    pub(super) fn new(endpoint: Endpoint<Bulk, Out>) -> Self {
        Self {
            endpoint,
            pool: ChunkPool::default(),
        }
    }
    pub(super) fn pending(&self) -> usize {
        self.endpoint.pending()
    }
}

impl Queue for VideoEndpoint {
    fn submit(&mut self, bytes: &[u8]) {
        self.endpoint.submit(self.pool.take(bytes));
    }
    fn pending(&self) -> usize {
        self.endpoint.pending()
    }
    fn wait(&mut self, timeout: Duration) -> Option<Receipt> {
        let c = self.endpoint.wait_next_complete(timeout)?;
        // Cancellation never returns storage until the endpoint reaps it.
        if c.status.is_ok() {
            self.pool.recycle(c.buffer);
        }
        Some(Receipt {
            actual: c.actual_len,
            status: c.status,
        })
    }
    fn cancel(&mut self) {
        self.endpoint.cancel_all();
        self.pool = ChunkPool::default();
    }
    fn completed(&mut self, chunks: usize) {
        self.pool.completed(chunks);
    }
}

fn cleanup(queue: &mut impl Queue) -> usize {
    queue.cancel();
    let deadline = Instant::now() + IO_TIMEOUT;
    while queue.pending() != 0 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || queue.wait(remaining).is_none() {
            break;
        }
    }
    queue.pending()
}

/// A bounded sliding window over one immutable encoded frame. The caller owns
/// the original bytes until completion; the endpoint owns at most ASYNC_WINDOW_TRANSFERS
/// chunk copies. No frame-sized staging copy or producer backlog is retained.
pub(super) struct PendingFrame {
    frame_bytes: usize,
    submitted_bytes: usize,
    acknowledged: usize,
    window_transfers: usize,
    deadline: Instant,
    failed: bool,
}

impl PendingFrame {
    // FIFO transfers are all full-sized except the final tail. The byte
    // counters therefore describe the entire ledger without a per-frame Vec.
    fn pending_count(&self) -> usize {
        (self.submitted_bytes - self.acknowledged).div_ceil(TRANSFER_CHUNK_BYTES)
    }

    fn fill(&mut self, queue: &mut impl Queue, bytes: &[u8]) {
        while self.submitted_bytes < self.frame_bytes
            && self.pending_count() < self.window_transfers
        {
            let end = self.submitted_bytes
                + (self.frame_bytes - self.submitted_bytes).min(TRANSFER_CHUNK_BYTES);
            queue.submit(&bytes[self.submitted_bytes..end]);
            self.submitted_bytes = end;
        }
    }
}

fn begin_with_window(
    queue: &mut impl Queue,
    bytes: &[u8],
    window_transfers: usize,
) -> Result<PendingFrame, Failure> {
    if queue.pending() != 0 {
        return Err(Failure {
            cause: Cause::Pending,
            acknowledged: 0,
            unreaped: queue.pending(),
        });
    }
    if bytes.is_empty() {
        return Err(Failure {
            cause: Cause::Empty,
            acknowledged: 0,
            unreaped: 0,
        });
    }
    let mut pending = PendingFrame {
        frame_bytes: bytes.len(),
        submitted_bytes: 0,
        acknowledged: 0,
        window_transfers,
        deadline: Instant::now() + IO_TIMEOUT,
        failed: false,
    };
    pending.fill(queue, bytes);
    Ok(pending)
}

fn begin(queue: &mut impl Queue, bytes: &[u8]) -> Result<PendingFrame, Failure> {
    begin_with_window(queue, bytes, ASYNC_WINDOW_TRANSFERS)
}

fn send(queue: &mut impl Queue, bytes: &[u8]) -> Result<usize, Failure> {
    let mut frame = begin_with_window(queue, bytes, SYNC_WINDOW_TRANSFERS)?;
    finish(queue, &mut frame, bytes, true)?;
    Ok(frame.acknowledged)
}

fn fail_frame(
    queue: &mut impl Queue,
    frame: &mut PendingFrame,
    cause: Cause,
    wait: bool,
) -> Failure {
    // Terminal failure belongs to the completion ledger, not merely its caller.
    // Even an error on the final completion must never become success on retry.
    frame.failed = true;
    let unreaped = if wait {
        cleanup(queue)
    } else {
        queue.cancel();
        queue.pending()
    };
    Failure {
        cause,
        acknowledged: frame.acknowledged,
        unreaped,
    }
}

fn finish(
    queue: &mut impl Queue,
    pending: &mut PendingFrame,
    bytes: &[u8],
    wait: bool,
) -> Result<bool, Failure> {
    if pending.failed {
        return Err(Failure {
            cause: Cause::Failed,
            acknowledged: pending.acknowledged,
            unreaped: queue.pending(),
        });
    }
    if bytes.len() != pending.frame_bytes {
        return Err(fail_frame(
            queue,
            pending,
            Cause::PayloadLength {
                expected: pending.frame_bytes,
                actual: bytes.len(),
            },
            wait,
        ));
    }
    // Endpoint pending includes completed-but-unreaped transfers. Exact equality
    // therefore proves each completion still belongs to this frame ledger.
    loop {
        let expected_pending = pending.pending_count();
        let actual_pending = queue.pending();
        if actual_pending != expected_pending {
            return Err(fail_frame(
                queue,
                pending,
                Cause::QueueState {
                    expected: expected_pending,
                    pending: actual_pending,
                },
                wait,
            ));
        }
        if expected_pending == 0 {
            debug_assert_eq!(pending.acknowledged, pending.frame_bytes);
            queue.completed(pending.frame_bytes.div_ceil(TRANSFER_CHUNK_BYTES));
            return Ok(true);
        }
        let remaining = pending.deadline.saturating_duration_since(Instant::now());
        let receipt = queue.wait(if wait { remaining } else { Duration::ZERO });
        let cause = match receipt {
            None if !wait && !remaining.is_zero() => return Ok(false),
            None => Cause::Timeout,
            Some(receipt) => {
                let expected =
                    (pending.frame_bytes - pending.acknowledged).min(TRANSFER_CHUNK_BYTES);
                match receipt.status {
                    Err(source) => Cause::Transfer {
                        source,
                        actual: receipt.actual,
                    },
                    Ok(()) if receipt.actual != expected => Cause::Short {
                        actual: receipt.actual,
                        expected,
                    },
                    Ok(()) => {
                        pending.acknowledged += expected;
                        pending.fill(queue, bytes);
                        continue;
                    }
                }
            }
        };
        // Polling must remain nonblocking, including its failure path. Cancel
        // asynchronously and retain every unreaped completion for explicit retry.
        return Err(fail_frame(queue, pending, cause, wait));
    }
}

pub(super) fn begin_frame(
    endpoint: &mut VideoEndpoint,
    bytes: &[u8],
) -> Result<PendingFrame, Failure> {
    begin(endpoint, bytes)
}

pub(super) fn finish_frame(
    endpoint: &mut VideoEndpoint,
    pending: &mut PendingFrame,
    bytes: &[u8],
    wait: bool,
) -> Result<bool, Failure> {
    finish(endpoint, pending, bytes, wait)
}

pub(super) fn send_frame(endpoint: &mut VideoEndpoint, bytes: &[u8]) -> Result<usize, Failure> {
    // No per-chunk ZLP: intermediate full packets belong to the same frame.
    // Ridge's published profile does not split full-packet final tails either.
    send(endpoint, bytes)
}

pub(super) fn retry_cleanup(endpoint: &mut VideoEndpoint) -> usize {
    cleanup(endpoint)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[test]
    fn pool_reuses_only_returned_chunks_and_resets_tail_length() {
        let mut pool = ChunkPool::default();
        let full = vec![0xab; TRANSFER_CHUNK_BYTES];
        let mut submitted: Vec<_> = (0..ASYNC_WINDOW_TRANSFERS)
            .map(|_| pool.take(&full))
            .collect();
        let first = submitted.pop().unwrap();
        let ptr = first.as_ptr();
        pool.recycle(first);
        for n in 1..=1024 {
            let tail = pool.take(&full[..n]);
            assert_eq!(tail.as_ptr(), ptr);
            assert_eq!(&tail[..], &full[..n]);
            assert!(pool.free.is_empty());
            pool.recycle(tail);
        }
        for chunk in submitted {
            assert_eq!(&chunk[..], &full);
            pool.recycle(chunk);
        }
        assert_eq!(pool.free.len(), ASYNC_WINDOW_TRANSFERS);
        for _ in 0..7 {
            pool.completed(1);
        }
        pool.completed(100);
        for _ in 0..7 {
            pool.completed(1);
        }
        assert_eq!(pool.free.len(), ASYNC_WINDOW_TRANSFERS);
        pool.completed(1);
        assert_eq!(pool.free.len(), SYNC_WINDOW_TRANSFERS);
    }

    #[derive(Default)]
    struct Fake {
        pool: ChunkPool,
        allocated: usize,
        in_flight: VecDeque<Buffer>,
        pending: usize,
        max_pending: usize,
        submitted: Vec<usize>,
        stream: Vec<u8>,
        outcomes: VecDeque<Option<Receipt>>,
        cancelled: bool,
        waits: Vec<Duration>,
    }
    impl Queue for Fake {
        fn submit(&mut self, bytes: &[u8]) {
            self.pending += 1;
            self.max_pending = self.max_pending.max(self.pending);
            self.allocated += usize::from(self.pool.free.is_empty());
            let chunk = self.pool.take(bytes);
            self.submitted.push(chunk.len());
            self.stream.extend_from_slice(&chunk);
            self.in_flight.push_back(chunk);
            assert!(self.in_flight.len() + self.pool.free.len() <= ASYNC_WINDOW_TRANSFERS);
        }
        fn pending(&self) -> usize {
            self.pending
        }
        fn wait(&mut self, timeout: Duration) -> Option<Receipt> {
            self.waits.push(timeout);
            let receipt = self.outcomes.pop_front().unwrap_or(Some(Receipt {
                actual: 0,
                status: Err(TransferError::Cancelled),
            }));
            if let Some(ref result) = receipt {
                self.pending -= 1;
                if let Some(chunk) = self.in_flight.pop_front() {
                    if result.status.is_ok() {
                        self.pool.recycle(chunk);
                    }
                }
            }
            receipt
        }
        fn cancel(&mut self) {
            self.cancelled = true;
            self.pool = ChunkPool::default();
        }
        fn completed(&mut self, chunks: usize) {
            self.pool.completed(chunks);
        }
    }
    fn complete(actual: usize) -> Option<Receipt> {
        Some(Receipt {
            actual,
            status: Ok(()),
        })
    }

    #[test]
    fn steady_state_refills_reuse_the_window_across_frames_and_tails() {
        let mut queue = Fake::default();
        for frame_number in 0..12 {
            let bytes = vec![frame_number as u8; TRANSFER_CHUNK_BYTES * 40 + 1 + frame_number];
            queue.stream.clear();
            let mut frame = begin(&mut queue, &bytes).unwrap();
            queue.outcomes.extend(
                bytes
                    .chunks(TRANSFER_CHUNK_BYTES)
                    .map(|chunk| complete(chunk.len())),
            );
            assert!(finish(&mut queue, &mut frame, &bytes, true).unwrap());
            assert_eq!(queue.stream, bytes);
            assert_eq!(queue.allocated, ASYNC_WINDOW_TRANSFERS);
            assert_eq!(queue.pool.free.len(), ASYNC_WINDOW_TRANSFERS);
            assert!(queue.in_flight.is_empty());
        }
        assert_eq!(queue.submitted.len(), 492);
    }

    #[test]
    fn final_failed_completion_never_becomes_success_after_cleanup_or_retry() {
        for status in [Ok(()), Err(TransferError::Disconnected)] {
            let mut queue = Fake::default();
            let bytes = [1, 2, 3];
            let mut frame = begin(&mut queue, &bytes).unwrap();
            queue
                .outcomes
                .push_back(Some(Receipt { actual: 1, status }));
            assert!(finish(&mut queue, &mut frame, &bytes, false).is_err());
            assert_eq!(cleanup(&mut queue), 0);
            assert!(matches!(
                finish(&mut queue, &mut frame, &bytes, true),
                Err(Failure {
                    cause: Cause::Failed,
                    acknowledged: 0,
                    unreaped: 0
                })
            ));
        }
    }

    #[test]
    fn foreign_pending_completions_reject_sync_admission_without_mutation() {
        let mut queue = Fake {
            pending: 1,
            ..Default::default()
        };
        assert!(matches!(
            send(&mut queue, &[1]),
            Err(Failure {
                cause: Cause::Pending,
                unreaped: 1,
                ..
            })
        ));
        assert!(queue.submitted.is_empty());
        assert!(!queue.cancelled);
        assert!(queue.waits.is_empty());
    }

    #[test]
    fn missing_or_extra_async_completions_fail_closed_without_waiting() {
        for actual in [0, 2] {
            let mut queue = Fake::default();
            let bytes = [1];
            let mut frame = begin(&mut queue, &bytes).unwrap();
            queue.pending = actual;
            let error = finish(&mut queue, &mut frame, &bytes, false).unwrap_err();
            assert!(
                matches!(error.cause, Cause::QueueState { expected: 1, pending } if pending == actual)
            );
            assert_eq!(error.unreaped, actual);
            assert!(queue.cancelled);
            assert!(queue.waits.is_empty());
            assert!(matches!(
                finish(&mut queue, &mut frame, &bytes, false),
                Err(Failure {
                    cause: Cause::Failed,
                    ..
                })
            ));
            assert_eq!(cleanup(&mut queue), 0);
        }
    }

    #[test]
    fn async_admission_is_bounded_before_any_submit_and_preserves_stream() {
        let mut queue = Fake::default();
        assert!(matches!(
            begin(&mut queue, &[]),
            Err(Failure {
                cause: Cause::Empty,
                ..
            })
        ));
        assert_eq!(queue.pending, 0);
        assert!(queue.submitted.is_empty());
        let bytes: Vec<_> = (0..(TRANSFER_CHUNK_BYTES * ASYNC_WINDOW_TRANSFERS))
            .map(|index| index as u8)
            .collect();
        let mut frame = begin(&mut queue, &bytes).unwrap();
        assert_eq!(queue.pending, 32);
        assert_eq!(queue.max_pending, 32);
        assert_eq!(queue.stream, bytes);
        assert!(matches!(
            begin(&mut queue, &[1]),
            Err(Failure {
                cause: Cause::Pending,
                ..
            })
        ));
        assert_eq!(queue.submitted.len(), 32);
        queue
            .outcomes
            .extend((0..32).map(|_| complete(TRANSFER_CHUNK_BYTES)));
        assert!(finish(&mut queue, &mut frame, &bytes, true).unwrap());
        assert_eq!(
            frame.acknowledged,
            (TRANSFER_CHUNK_BYTES * ASYNC_WINDOW_TRANSFERS)
        );
        assert_eq!(queue.pending, 0);
    }

    #[test]
    fn large_frame_refills_bounded_window_across_polls_without_changing_stream() {
        let bytes: Vec<_> = (0..TRANSFER_CHUNK_BYTES * (ASYNC_WINDOW_TRANSFERS * 2 + 3) + 17)
            .map(|index| (index % 251) as u8)
            .collect();
        let mut queue = Fake::default();
        let mut frame = begin(&mut queue, &bytes).unwrap();
        let deadline = frame.deadline;
        assert_eq!(
            queue.stream.len(),
            TRANSFER_CHUNK_BYTES * ASYNC_WINDOW_TRANSFERS
        );
        queue
            .outcomes
            .extend((0..ASYNC_WINDOW_TRANSFERS + 2).map(|_| complete(TRANSFER_CHUNK_BYTES)));
        queue.outcomes.push_back(None);
        assert!(!finish(&mut queue, &mut frame, &bytes, false).unwrap());
        assert_eq!(
            frame.acknowledged,
            TRANSFER_CHUNK_BYTES * (ASYNC_WINDOW_TRANSFERS + 2)
        );
        assert_eq!(frame.deadline, deadline); // refills do not extend the frame deadline.
        assert_eq!(queue.pending, ASYNC_WINDOW_TRANSFERS);
        assert!(queue.waits.iter().all(Duration::is_zero));
        queue
            .outcomes
            .extend((0..ASYNC_WINDOW_TRANSFERS + 1).map(|_| complete(TRANSFER_CHUNK_BYTES)));
        queue.outcomes.push_back(complete(17));
        assert!(finish(&mut queue, &mut frame, &bytes, true).unwrap());
        assert_eq!(queue.stream, bytes);
        assert_eq!(frame.acknowledged, bytes.len());
        assert_eq!(queue.max_pending, ASYNC_WINDOW_TRANSFERS);
        assert_eq!(queue.pending, 0);
    }

    #[test]
    fn changed_payload_length_fails_before_any_refill_and_retains_cleanup() {
        let bytes = vec![0; TRANSFER_CHUNK_BYTES * (ASYNC_WINDOW_TRANSFERS + 1)];
        let mut queue = Fake::default();
        let mut frame = begin(&mut queue, &bytes).unwrap();
        let error = finish(
            &mut queue,
            &mut frame,
            &bytes[..TRANSFER_CHUNK_BYTES],
            false,
        )
        .unwrap_err();
        assert!(matches!(error.cause, Cause::PayloadLength { .. }));
        assert_eq!(queue.submitted.len(), ASYNC_WINDOW_TRANSFERS);
        assert_eq!(error.unreaped, ASYNC_WINDOW_TRANSFERS);
        assert!(queue.waits.is_empty());
        assert!(queue.cancelled);
        assert_eq!(cleanup(&mut queue), 0);
        assert!(matches!(
            finish(&mut queue, &mut frame, &bytes, false),
            Err(Failure {
                cause: Cause::Failed,
                ..
            })
        ));
    }

    #[test]
    fn failed_refilled_chunk_never_sends_the_remaining_tail() {
        let bytes = vec![0; TRANSFER_CHUNK_BYTES * ASYNC_WINDOW_TRANSFERS * 3];
        let mut queue = Fake::default();
        let mut frame = begin(&mut queue, &bytes).unwrap();
        queue
            .outcomes
            .extend((0..ASYNC_WINDOW_TRANSFERS).map(|_| complete(TRANSFER_CHUNK_BYTES)));
        queue.outcomes.push_back(complete(7));
        let error = finish(&mut queue, &mut frame, &bytes, false).unwrap_err();
        assert!(matches!(error.cause, Cause::Short { actual: 7, .. }));
        assert_eq!(
            error.acknowledged,
            TRANSFER_CHUNK_BYTES * ASYNC_WINDOW_TRANSFERS
        );
        assert_eq!(queue.submitted.len(), ASYNC_WINDOW_TRANSFERS * 2);
        assert_eq!(error.unreaped, ASYNC_WINDOW_TRANSFERS - 1);
        assert_eq!(queue.max_pending, ASYNC_WINDOW_TRANSFERS);
        assert_eq!(cleanup(&mut queue), 0);
        assert!(finish(&mut queue, &mut frame, &bytes, true).is_err());
    }

    #[test]
    fn async_poll_retains_partial_progress_and_never_cancels_on_not_ready() {
        let mut queue = Fake::default();
        let bytes = vec![19; TRANSFER_CHUNK_BYTES + 7];
        let mut frame = begin(&mut queue, &bytes).unwrap();
        queue
            .outcomes
            .extend([None, complete(TRANSFER_CHUNK_BYTES), None, complete(7)]);
        assert!(!finish(&mut queue, &mut frame, &bytes, false).unwrap());
        assert_eq!(frame.acknowledged, 0);
        assert!(!finish(&mut queue, &mut frame, &bytes, false).unwrap());
        assert_eq!(frame.acknowledged, TRANSFER_CHUNK_BYTES);
        assert_eq!(queue.pending, 1);
        assert!(!queue.cancelled);
        assert!(finish(&mut queue, &mut frame, &bytes, false).unwrap());
        assert_eq!(frame.acknowledged, TRANSFER_CHUNK_BYTES + 7);
    }

    #[test]
    fn async_late_short_write_cancels_without_waiting_and_retains_cleanup_owner() {
        let mut queue = Fake::default();
        let bytes = vec![0; TRANSFER_CHUNK_BYTES * 3];
        let mut frame = begin(&mut queue, &bytes).unwrap();
        queue.outcomes.extend([
            complete(TRANSFER_CHUNK_BYTES),
            complete(12),
            complete(TRANSFER_CHUNK_BYTES),
        ]);
        let error = finish(&mut queue, &mut frame, &bytes, false).unwrap_err();
        assert!(matches!(
            error.cause,
            Cause::Short {
                actual: 12,
                expected: TRANSFER_CHUNK_BYTES
            }
        ));
        assert_eq!(error.acknowledged, TRANSFER_CHUNK_BYTES);
        assert_eq!(error.unreaped, 1);
        assert!(queue.cancelled);
        assert_eq!(queue.outcomes.len(), 1); // nonblocking failure did not drain.
        assert!(queue.waits.iter().all(Duration::is_zero));
        assert_eq!(cleanup(&mut queue), 0);
    }

    #[test]
    fn async_timeout_and_transfer_failure_keep_unreaped_completions_for_retry() {
        for timeout in [false, true] {
            let mut queue = Fake::default();
            let bytes = vec![0; TRANSFER_CHUNK_BYTES * 2];
            let mut frame = begin(&mut queue, &bytes).unwrap();
            if timeout {
                frame.deadline = Instant::now();
                queue.outcomes.extend([None, None]);
            } else {
                queue.outcomes.extend([
                    Some(Receipt {
                        actual: 17,
                        status: Err(TransferError::Disconnected),
                    }),
                    None,
                ]);
            }
            let error = finish(&mut queue, &mut frame, &bytes, true).unwrap_err();
            assert!(if timeout {
                matches!(error.cause, Cause::Timeout)
            } else {
                matches!(error.cause, Cause::Transfer { actual: 17, .. })
            });
            assert_eq!(error.acknowledged, 0);
            assert_eq!(error.unreaped, if timeout { 2 } else { 1 });
            assert!(queue.cancelled);
            assert_eq!(cleanup(&mut queue), 0);
        }
    }

    #[test]
    fn queue_bounds_chunks_and_keeps_arm_and_pixels_continuous() {
        let mut queue = Fake::default();
        for length in [65536; 10].into_iter().chain([16]) {
            queue.outcomes.push_back(Some(Receipt {
                actual: length,
                status: Ok(()),
            }));
        }
        let bytes = vec![0; 10 * 65536 + 16];
        assert_eq!(send(&mut queue, &bytes).unwrap(), bytes.len());
        assert_eq!(queue.max_pending, 8);
        assert_eq!(
            queue.submitted,
            vec![65536, 65536, 65536, 65536, 65536, 65536, 65536, 65536, 65536, 65536, 16]
        );
        assert!(!queue.cancelled);
        assert_eq!(queue.pending, 0);
    }
    #[test]
    fn partial_failure_reaps_mixed_completions_and_never_submits_more() {
        let mut queue = Fake::default();
        queue.outcomes.push_back(Some(Receipt {
            actual: 65536,
            status: Ok(()),
        }));
        queue.outcomes.push_back(Some(Receipt {
            actual: 12,
            status: Ok(()),
        }));
        queue.outcomes.push_back(Some(Receipt {
            actual: 65536,
            status: Ok(()),
        }));
        let failure = send(&mut queue, &vec![0; 12 * 65536]).unwrap_err();
        assert!(matches!(
            failure.cause,
            Cause::Short {
                actual: 12,
                expected: 65536
            }
        ));
        assert_eq!(failure.acknowledged, 65536);
        assert!(queue.cancelled);
        assert_eq!(queue.submitted.len(), 9);
        assert_eq!(failure.unreaped, 0);
    }
    #[test]
    fn timeout_keeps_unreaped_queue_owned_and_cleanup_can_be_retried() {
        let mut queue = Fake::default();
        queue.outcomes.extend([None, None]);
        let failure = send(&mut queue, &vec![0; 2 * 65536]).unwrap_err();
        assert!(matches!(failure.cause, Cause::Timeout));
        assert_eq!(failure.unreaped, 2);
        assert_eq!(queue.pending, 2);
        assert_eq!(cleanup(&mut queue), 0);
    }
}
