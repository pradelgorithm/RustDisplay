//! Isolated Rust-heap lifecycle probe. No display, USB or capture calls.
//! Production compression workers retain their normal scheduler initialization.
//! Native allocations, allocator-retained pages and process RSS are outside scope.
use dockcap::displaylink::video::{BgraSurface, DamageEncoder, FrameKind, PreparedUpdate};
use dockcap_codec::RidgeProfile;
use std::{
    alloc::{GlobalAlloc, Layout, System},
    hint::black_box,
    sync::{
        atomic::{AtomicUsize, Ordering::Relaxed},
        mpsc,
    },
    time::Instant,
};

struct Tracked;
static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static LIVE_BLOCKS: AtomicUsize = AtomicUsize::new(0);
static PEAK_BYTES: AtomicUsize = AtomicUsize::new(0);
static ALLOCATIONS: AtomicUsize = AtomicUsize::new(0);

fn added(bytes: usize) {
    ALLOCATIONS.fetch_add(1, Relaxed);
    LIVE_BLOCKS.fetch_add(1, Relaxed);
    let live = LIVE_BYTES.fetch_add(bytes, Relaxed) + bytes;
    PEAK_BYTES.fetch_max(live, Relaxed);
}
// SAFETY: allocation ownership and layouts are forwarded unchanged to System.
// Counters allocate no memory and never inspect the allocated bytes.
unsafe impl GlobalAlloc for Tracked {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc(layout) };
        if !ptr.is_null() {
            added(layout.size());
        }
        ptr
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { System.alloc_zeroed(layout) };
        if !ptr.is_null() {
            added(layout.size());
        }
        ptr
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) };
        LIVE_BYTES.fetch_sub(layout.size(), Relaxed);
        LIVE_BLOCKS.fetch_sub(1, Relaxed);
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        let result = unsafe { System.realloc(ptr, layout, size) };
        if !result.is_null() {
            ALLOCATIONS.fetch_add(1, Relaxed);
            let live = if size >= layout.size() {
                LIVE_BYTES.fetch_add(size - layout.size(), Relaxed) + size - layout.size()
            } else {
                LIVE_BYTES.fetch_sub(layout.size() - size, Relaxed) - (layout.size() - size)
            };
            PEAK_BYTES.fetch_max(live, Relaxed);
        }
        result
    }
}
#[global_allocator]
static ALLOCATOR: Tracked = Tracked;

const BUDGET: usize = 64 * 1024 * 1024;

struct Options {
    cycles: usize,
    profile: RidgeProfile,
}

fn options() -> Result<Option<Options>, Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let mut cycles = None;
    let mut profile = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--cycles" if cycles.is_none() => {
                cycles = Some(args.next().ok_or("missing --cycles value")?.parse::<usize>()?);
            }
            "--profile" if profile.is_none() => {
                profile = Some(args.next().ok_or("missing --profile value")?.parse::<RidgeProfile>()?);
            }
            "--help" | "-h" => {
                println!("usage: encoder_soak [--cycles 1..=1000] [--profile balanced|chroma-detail]");
                return Ok(None);
            }
            _ => return Err("unknown or repeated option; usage: encoder_soak [--cycles 1..=1000] [--profile balanced|chroma-detail]".into()),
        }
    }
    let cycles = cycles.unwrap_or(6);
    if !(1..=1000).contains(&cycles) {
        return Err("cycles must be1..=1000".into());
    }
    Ok(Some(Options {
        cycles,
        profile: profile.unwrap_or(RidgeProfile::Balanced),
    }))
}

#[derive(Default)]
struct Counts {
    updates: usize,
    checksum: u64,
    overlapping_refreshes: usize,
    full_motion_refreshes: usize,
    abandoned_refreshes: usize,
    geometry_rejections: usize,
    geometry_keyframes: usize,
    pending_owner_drops: usize,
}

fn receive_and_ack(
    encoder: &mut DamageEncoder,
    completed: &mpsc::Receiver<(PreparedUpdate, u64)>,
    counts: &mut Counts,
) -> Result<(), Box<dyn std::error::Error>> {
    let (update, checksum) = completed.recv()?;
    counts.checksum = counts.checksum.wrapping_add(checksum);
    counts.updates += 1;
    encoder.acknowledge(update)?;
    Ok(())
}

fn cycle(
    cycle: usize,
    profile: RidgeProfile,
    counts: &mut Counts,
) -> Result<(), Box<dyn std::error::Error>> {
    // The worker owns the actual immutable output token while the encoder refreshes
    // the next input. It models completion ownership, not USB timing or hardware.
    let (submit, submitted) = mpsc::sync_channel::<PreparedUpdate>(1);
    let (complete, completed) = mpsc::sync_channel(1);
    std::thread::scope(|scope| -> Result<(), Box<dyn std::error::Error>> {
        let worker = scope.spawn(move || {
            while let Ok(update) = submitted.recv() {
                let checksum = black_box(update.bytes())
                    .iter()
                    .fold(0u64, |sum, byte| sum.wrapping_add(u64::from(*byte)));
                if complete.send((update, checksum)).is_err() {
                    break;
                }
            }
        });
        // Always close both channel ends and join, including when a scenario fails.
        // Otherwise an early error could strand the scoped worker waiting on recv.
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            let mut encoder = DamageEncoder::new(profile, BUDGET);
            for (width, height) in [(3840, 2160), (1920, 1080), (513, 65)] {
                let mut pixels = vec![0; width * height * 4];
                let surface = BgraSurface::new(width as u16, height as u16, width * 4, &pixels)?;
                let initial = encoder
                    .prepare(&surface, 1, 0, FrameKind::Running, false, BUDGET)?
                    .ok_or("geometry reset produced no keyframe")?;
                assert!(initial.is_keyframe());
                counts.geometry_keyframes += 1;
                submit.send(initial)?;
                for frame in 1..48 {
                    if frame % 8 == 0 {
                        // Change every tile so this also exercises the production
                        // parallel compression workers, not only sparse stripes.
                        for pixel in pixels.chunks_exact_mut(4) {
                            pixel[0] ^= 63;
                        }
                        counts.full_motion_refreshes += 1;
                    }
                    let x = (frame * 64) % width;
                    for row in pixels.chunks_exact_mut(width * 4) {
                        for pixel in row[x * 4..(x + 64).min(width) * 4].chunks_exact_mut(4) {
                            pixel[1] ^= 127;
                        }
                    }
                    let surface =
                        BgraSurface::new(width as u16, height as u16, width * 4, &pixels)?;
                    let refreshed = encoder
                        .refresh_input(&surface, 1)?
                        .ok_or("async refresh unexpectedly disabled")?;
                    counts.overlapping_refreshes += 1;
                    let abandoned = frame % 12 == 0;
                    let refreshed = if abandoned {
                        drop(refreshed);
                        counts.abandoned_refreshes += 1;
                        encoder
                            .refresh_input(&surface, 1)?
                            .ok_or("recovery refresh disabled")?
                    } else {
                        refreshed
                    };
                    receive_and_ack(&mut encoder, &completed, counts)?;
                    let update = encoder
                        .prepare_refreshed(
                            refreshed,
                            1,
                            frame as u32,
                            FrameKind::Running,
                            false,
                            BUDGET,
                        )?
                        .ok_or("moving input produced no output")?;
                    if abandoned {
                        assert!(update.is_keyframe(), "abandoned refresh must re-prime");
                    }
                    submit.send(update)?;
                }
                let resized = BgraSurface::solid(65, 17, [3, 5, 7, 255])?;
                assert!(matches!(
                    encoder.refresh_input(&resized, 1),
                    Err(dockcap::displaylink::video::Error::PendingUpdate)
                ));
                counts.geometry_rejections += 1;
                receive_and_ack(&mut encoder, &completed, counts)?;
                let mut replays = 0;
                while let Some(update) = encoder.prepare_replay(1, 50 + replays, BUDGET)? {
                    assert!(replays < 3, "idle replay must terminate");
                    replays += 1;
                    submit.send(update)?;
                    receive_and_ack(&mut encoder, &completed, counts)?;
                }
                assert!(!encoder.has_replay());
            }
            // Cancellation can drop the encoder or either detached token first.
            let surface = BgraSurface::solid(65, 17, [23, 45, 67, 255])?;
            let pending = encoder
                .prepare(&surface, 1, 60, FrameKind::Running, false, BUDGET)?
                .ok_or("missing cancellation preparation")?;
            let refreshed = encoder
                .refresh_input(&surface, 1)?
                .ok_or("missing cancellation refresh")?;
            if cycle % 2 == 0 {
                drop(encoder);
                drop(pending);
                drop(refreshed);
            } else {
                drop(refreshed);
                drop(pending);
                drop(encoder);
            }
            counts.pending_owner_drops += 1;
            Ok(())
        })();
        drop(submit);
        drop(completed);
        worker.join().map_err(|_| "completion worker panicked")?;
        result
    })
}

#[derive(Clone, Copy)]
struct HeapCheckpoint {
    bytes: usize,
    blocks: usize,
}

impl HeapCheckpoint {
    fn snapshot() -> Self {
        Self {
            bytes: LIVE_BYTES.load(Relaxed),
            blocks: LIVE_BLOCKS.load(Relaxed),
        }
    }

    // Observe each completed cycle, never just the initial warmup watermark.
    // A release is cleanup; a later increase must still fail below that watermark.
    fn observe(&mut self, current: Self) -> Result<bool, (i128, i128)> {
        let bytes = current.bytes as i128 - self.bytes as i128;
        let blocks = current.blocks as i128 - self.blocks as i128;
        if bytes > 0 || blocks > 0 {
            return Err((bytes, blocks));
        }
        *self = current;
        Ok(bytes < 0 || blocks < 0)
    }
}

// Diagnostic collection only: production pools still use Crossbeam normally.
// Joined workers retire epoch participants; retirement is not immediate freeing.
// Eight best-effort passes bound probe work and permit multiple grace epochs.
// This is not a reclamation barrier: remaining positive growth still fails.
fn collect_deferred() {
    for _ in 0..8 {
        crossbeam_epoch::pin().flush();
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    // Parse and drop argument storage before tracking scenario allocations.
    let Some(Options { cycles, profile }) = options()? else {
        return Ok(());
    };
    let cold_bytes = LIVE_BYTES.load(Relaxed);
    let cold_blocks = LIVE_BLOCKS.load(Relaxed);
    // Report cold retention explicitly, then test repeated lifecycles against
    // the initialized runtime baseline. Never disguise one-time retained state
    // as a zero-allocation whole-process result.
    let mut warmup_counts = Counts::default();
    cycle(0, profile, &mut warmup_counts)?;
    collect_deferred();
    let baseline_bytes = LIVE_BYTES.load(Relaxed);
    let baseline_blocks = LIVE_BLOCKS.load(Relaxed);
    let warmup_retained_bytes = baseline_bytes as i128 - cold_bytes as i128;
    let warmup_retained_blocks = baseline_blocks as i128 - cold_blocks as i128;
    let baseline_allocations = ALLOCATIONS.load(Relaxed);
    PEAK_BYTES.store(baseline_bytes, Relaxed);
    let started = Instant::now();
    let mut counts = Counts::default();
    let mut checkpoint = HeapCheckpoint {
        bytes: baseline_bytes,
        blocks: baseline_blocks,
    };
    let mut cleanup_cycles = 0;
    let mut max_pre_reclaim_delta_bytes = 0i128;
    let mut max_pre_reclaim_delta_blocks = 0i128;
    for index in 0..cycles {
        cycle(index, profile, &mut counts)?;
        let before_collection = HeapCheckpoint::snapshot();
        max_pre_reclaim_delta_bytes = max_pre_reclaim_delta_bytes
            .max(before_collection.bytes as i128 - baseline_bytes as i128);
        max_pre_reclaim_delta_blocks = max_pre_reclaim_delta_blocks
            .max(before_collection.blocks as i128 - baseline_blocks as i128);
        collect_deferred();
        // All owned workers, encoder/channel/token storage have completed.
        // Process-wide Rust runtime storage can shrink; do not call that a leak
        // or hide subsequent growth by comparing only with the initial baseline.
        match checkpoint.observe(HeapCheckpoint::snapshot()) {
            Ok(cleanup) => cleanup_cycles += usize::from(cleanup),
            Err((bytes, blocks)) => return Err(format!(
                "cycle {index} grew Rust allocations since preceding completed cycle: bytes={bytes} blocks={blocks}"
            ).into()),
        }
    }
    let elapsed = started.elapsed().as_secs_f64();
    // Snapshot before println initializes stdout storage; process RSS is measured
    // separately and includes native/allocator-retained pages this ledger excludes.
    let remaining_bytes = LIVE_BYTES.load(Relaxed) as i128 - baseline_bytes as i128;
    let remaining_blocks = LIVE_BLOCKS.load(Relaxed) as i128 - baseline_blocks as i128;
    let allocations = ALLOCATIONS.load(Relaxed) - baseline_allocations;
    let peak = PEAK_BYTES.load(Relaxed);
    println!("{{\"profile\":\"{}\",\"experimental\":{},\"cycles\":{cycles},\"warmup_cycles\":1,\"warmup_retained_rust_bytes\":{warmup_retained_bytes},\"warmup_retained_rust_blocks\":{warmup_retained_blocks},\"updates\":{},\"checksum\":{},\"overlapping_refreshes\":{},\"full_motion_refreshes\":{},\"abandoned_refreshes\":{},\"geometry_rejections\":{},\"geometry_keyframes\":{},\"pending_owner_drops\":{},\"elapsed_seconds\":{elapsed:.6},\"allocation_calls\":{allocations},\"cleanup_cycles\":{cleanup_cycles},\"diagnostic_reclaim_passes_per_cycle\":8,\"max_pre_reclaim_delta_bytes\":{max_pre_reclaim_delta_bytes},\"max_pre_reclaim_delta_blocks\":{max_pre_reclaim_delta_blocks},\"heap_policy\":\"reject post-collection growth against preceding completed cycle; report pre-collection retention and cleanup decreases\",\"baseline_rust_bytes\":{baseline_bytes},\"peak_rust_heap_bytes\":{peak},\"warm_delta_rust_bytes\":{remaining_bytes},\"warm_delta_rust_blocks\":{remaining_blocks},\"scope\":\"isolated encoder and mock completion ownership Rust heap after reported warmup; production worker scheduling retained; excludes USB, native allocations and RSS\"}}",
        profile.id(), profile.is_experimental(), counts.updates, counts.checksum, counts.overlapping_refreshes, counts.full_motion_refreshes,
        counts.abandoned_refreshes, counts.geometry_rejections, counts.geometry_keyframes,
        counts.pending_owner_drops);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleanup_advances_checkpoint_without_hiding_later_growth() {
        let mut checkpoint = HeapCheckpoint {
            bytes: 100,
            blocks: 10,
        };
        assert_eq!(
            checkpoint.observe(HeapCheckpoint {
                bytes: 100,
                blocks: 10
            }),
            Ok(false)
        );
        assert_eq!(
            checkpoint.observe(HeapCheckpoint {
                bytes: 80,
                blocks: 8
            }),
            Ok(true)
        );
        assert_eq!(
            checkpoint.observe(HeapCheckpoint {
                bytes: 90,
                blocks: 8
            }),
            Err((10, 0))
        );
        assert_eq!(
            checkpoint.observe(HeapCheckpoint {
                bytes: 79,
                blocks: 9
            }),
            Err((-1, 1))
        );
        // Errors never advance the accepted checkpoint.
        assert_eq!(
            checkpoint.observe(HeapCheckpoint {
                bytes: 80,
                blocks: 8
            }),
            Ok(false)
        );
    }
}
