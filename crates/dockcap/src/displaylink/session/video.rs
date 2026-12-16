//! Owned mode/pixel submission. Implemented from the Ridge publication; this
//! path has user-confirmed patterns and captured desktop output on the Dell dock.

use super::*;
use crate::displaylink::{
    codec::RidgeProfile,
    edid::Edid,
    mode::Timing,
    video::{self as codec, BgraSurface, FrameKind},
};
use std::time::Instant;

pub(super) struct ActiveVideo {
    timing: Timing,
    next_frame: u32,
    training_until: Instant,
    last_status: Instant,
    next_probe: Option<Instant>,
    presence: downstream::PresenceWatch,
    encoder: codec::DamageEncoder,
    performance: FramePerformance,
    next_replay: Instant,
    frame_interval: Duration,
    max_output_bytes: usize,
    pending: Option<PendingPresentation>,
}

struct PendingPresentation {
    update: codec::PreparedUpdate,
    next_frame: u32,
    encode_time: Duration,
    transfer_started: Instant,
    enqueue_time: Duration,
    bytes: u64,
    max_output_bytes: usize,
    counted: bool,
}

struct FramePerformance {
    since: Instant,
    encode: Duration,
    transfer: Duration,
    blocked: Duration,
    asynchronous: u64,
    updates: u64,
    bytes: u64,
    last_capture_ack: Option<Instant>,
    ack_gaps: [Duration; 256],
    ack_gap_count: usize,
    ack_gap_omitted: u64,
    max_ack_gap: Option<Duration>,
}
impl FramePerformance {
    fn new() -> Self {
        Self {
            since: Instant::now(),
            encode: Duration::ZERO,
            transfer: Duration::ZERO,
            blocked: Duration::ZERO,
            asynchronous: 0,
            updates: 0,
            bytes: 0,
            last_capture_ack: None,
            ack_gaps: [Duration::ZERO; 256],
            ack_gap_count: 0,
            ack_gap_omitted: 0,
            max_ack_gap: None,
        }
    }
    fn captured_at(&mut self, now: Instant) {
        if let Some(previous) = self.last_capture_ack.replace(now) {
            let gap = now.saturating_duration_since(previous);
            self.max_ack_gap = Some(self.max_ack_gap.map_or(gap, |old| old.max(gap)));
            if let Some(slot) = self.ack_gaps.get_mut(self.ack_gap_count) {
                *slot = gap;
                self.ack_gap_count += 1;
            } else {
                self.ack_gap_omitted = self.ack_gap_omitted.saturating_add(1);
            }
        }
    }
    fn gap_p95_ms(&self) -> Option<f64> {
        if self.ack_gap_count == 0 {
            return None;
        }
        let mut sorted = self.ack_gaps;
        sorted[..self.ack_gap_count].sort_unstable();
        Some(sorted[(self.ack_gap_count * 95).div_ceil(100) - 1].as_secs_f64() * 1000.0)
    }
    fn record(
        &mut self,
        connector: u8,
        encode: Duration,
        transfer: Duration,
        bytes: u64,
        blocked: Duration,
        asynchronous: bool,
    ) {
        self.encode += encode;
        self.transfer += transfer;
        self.blocked += blocked;
        self.asynchronous += u64::from(asynchronous);
        self.updates += 1;
        self.bytes = self.bytes.saturating_add(bytes);
        if self.since.elapsed() >= Duration::from_secs(1) {
            eprintln!("video performance connector={connector} updates={} encode_ms_per_update={:.2} usb_completion_observed_ms_per_update={:.2} wire_bytes_per_update={} wire_mib_s={:.1} usb_blocked_ms_per_update={:.2} async_updates={}", self.updates, self.encode.as_secs_f64()*1000.0/self.updates as f64, self.transfer.as_secs_f64()*1000.0/self.updates as f64, self.bytes/self.updates, self.bytes as f64/self.since.elapsed().as_secs_f64()/1048576.0, self.blocked.as_secs_f64()*1000.0/self.updates as f64, self.asynchronous);
            eprintln!("capture pacing connector={connector} ack_gap_samples={} omitted={} p95_gap_ms={:?} max_gap_ms={:?}; intervals include idle time and are not panel scanout measurements", self.ack_gap_count, self.ack_gap_omitted, self.gap_p95_ms(), self.max_ack_gap.map(|d| d.as_secs_f64() * 1000.0));
            let last_capture_ack = self.last_capture_ack;
            *self = Self::new();
            self.last_capture_ack = last_capture_ack;
        }
    }
}

impl ControlSession {
    /// Captured logical updates whose complete USB presentation has succeeded.
    /// Idle buffer-debt repeats are excluded; this is not panel scanout proof.
    pub fn completed_video_updates(&self) -> u64 {
        self.completed_video_updates
    }

    /// Select delivery policy before opening any video channel. Both policies
    /// preserve training; changed-region delivery also drains idle replay debt.
    pub fn set_damage_updates(&mut self, enabled: bool) -> Result<(), Error> {
        if self.poisoned || self.video.iter().any(Option::is_some) {
            return Err(Error::Verify(
                "delivery policy must be selected before video activation",
            ));
        }
        self.damage_updates = enabled;
        Ok(())
    }
    /// Select one encoder/decoder profile before any stream starts. No mid-stream
    /// mutation or mixed-profile cache reuse is permitted.
    pub fn set_codec_profile(&mut self, profile: RidgeProfile) -> Result<(), Error> {
        if self.poisoned || self.video.iter().any(Option::is_some) {
            return Err(Error::Verify(
                "codec profile must be selected before video activation",
            ));
        }
        self.video_profile = profile;
        Ok(())
    }
    pub(super) fn marker(&mut self, connector: u8, subtype: u16, state: u8) -> Result<(), Error> {
        let mut body = vec![0; 32];
        body[22] = connector;
        body[23] = state;
        OsRng.try_fill_bytes(&mut body[24..])?;
        self.request_paired(0x16, subtype, body)?;
        Ok(())
    }

    /// Program a monitor-advertised timing, bracket its downstream link, then
    /// send an opening frame and a second presentation. This performs real USB
    /// I/O when explicitly called. Direct-colour output has live validation.
    /// Success reports submission/completions, not physical scanout proof.
    /// The caller must have exclusive ownership of the dock (vendor app stopped).
    pub fn start_video(
        &mut self,
        connector: u8,
        timing: Timing,
        initial: &BgraSurface<'_>,
        max_output_bytes: usize,
    ) -> Result<(), Error> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        if connector > 1 || self.video[usize::from(connector)].is_some() {
            return Err(Error::Verify("invalid connector or video already active"));
        }
        if initial.dimensions() != timing.dimensions() {
            return Err(Error::Verify(
                "frame dimensions differ from selected timing",
            ));
        }
        let advertised = self
            .monitors
            .iter()
            .filter(|m| m.connector == connector)
            .any(|m| {
                Edid::parse(&m.edid).is_ok_and(|edid| {
                    edid.detailed_timings()
                        .iter()
                        .any(|entry| entry.result.as_ref().is_ok_and(|t| *t == timing))
                })
            });
        if !advertised {
            return Err(Error::Verify(
                "timing is not present in this connector's verified EDID",
            ));
        }
        let head = self
            .heads
            .iter()
            .find(|h| h.connector == connector)
            .ok_or(Error::Verify("connector has no downstream traffic key"))?;
        // Finish all fallible geometry/encoding/random work before any mode I/O.
        let profile = self.video_profile;
        let tokens = codec::ArmTokens::random()?;
        let opening = codec::encode_opening(
            profile,
            initial,
            connector,
            &head.material,
            &tokens,
            max_output_bytes,
        )?;
        let mut carrier = codec::encode_frame(
            profile,
            initial,
            connector,
            1,
            FrameKind::Opening,
            max_output_bytes,
        )?;
        let mut token = [0; 6];
        OsRng.try_fill_bytes(&mut token)?;
        let mode = timing.ridge_set_mode_body(connector, 0, &token)?;
        let mut next_frame = 1u32;
        let mut video_started = Instant::now();
        // (marker, state, sent ms, reply ms), all measured from the mode request.
        let mut window = Vec::with_capacity(8);
        let mut mode_sent = false;
        let mut mode_replied = None;
        let transaction = (|| -> Result<(), Error> {
            self.marker(connector, 0x2f, 1)?;
            self.marker(connector, 0x2e, 3)?;
            self.status()?;
            let anchor = Instant::now();
            mode_sent = true;
            self.request_paired(0x48, 0x22, mode.to_vec())?;
            mode_replied = Some(anchor.elapsed().as_millis());
            self.status()?;
            let mut timed_marker = |session: &mut Self, offset, subtype, state| {
                wait_offset(anchor, offset);
                let sent = anchor.elapsed().as_millis();
                let result = session.marker(connector, subtype, state);
                let reply = result.is_ok().then(|| anchor.elapsed().as_millis());
                window.push((subtype, state, sent, reply));
                result
            };
            for (offset, subtype, state) in [
                (5, 0x2f, 1),
                (9, 0x2e, 0),
                (12, 0x2f, 1),
                (14, 0x2e, 0),
                (20, 0x2f, 1),
                (26, 0x2e, 0),
            ] {
                timed_marker(self, offset, subtype, state)?;
                if offset == 20 {
                    self.status()?;
                }
            }
            for offset in [89, 95, 110] {
                wait_offset(anchor, offset);
                self.status()?;
            }
            let video_anchor = Instant::now();
            video_started = video_anchor;
            self.link.send_video(connector, &opening)?;
            // Both close deadlines are measured from the mode request. A late
            // opening frame has already consumed some or all of that interval.
            timed_marker(self, 123, 0x2f, 0)?;
            timed_marker(self, 125, 0x2e, 0)?;
            // Ridge has a dedicated video endpoint and keeps its carrier
            // flowing for the publication's400ms tail, including static input.
            let tail_deadline = Instant::now() + Duration::from_millis(400);
            loop {
                codec::restate_frame(&mut carrier, connector, next_frame)?;
                let next = next_frame.checked_add(1).ok_or(Error::Counter)?;
                self.link.send_video(connector, &carrier)?;
                next_frame = next;
                if Instant::now() >= tail_deadline {
                    break;
                }
            }
            Ok(())
        })();
        if mode_sent {
            eprintln!("{}", describe_mode_window(mode_replied, &window));
        }
        if transaction.is_err() {
            self.poisoned = true;
            return transaction;
        }
        let (rate_n, rate_d) = timing.refresh_ratio();
        let frame_interval = Duration::from_secs_f64(rate_d as f64 / rate_n as f64);
        self.video[usize::from(connector)] = Some(ActiveVideo {
            timing,
            next_frame,
            training_until: video_started + Duration::from_secs(3),
            last_status: video_started,
            next_probe: Some(video_started + Duration::from_secs(4)),
            presence: downstream::PresenceWatch::default(),
            encoder: codec::DamageEncoder::new(profile, max_output_bytes),
            performance: FramePerformance::new(),
            next_replay: Instant::now() + frame_interval,
            frame_interval,
            max_output_bytes,
            pending: None,
        });
        self.video[usize::from(connector)]
            .as_mut()
            .unwrap()
            .performance
            .captured_at(Instant::now());
        self.completed_video_updates = self.completed_video_updates.saturating_add(1);
        Ok(())
    }

    /// Submit changed strips or a full keyframe. Returns false for unchanged
    /// content with no remaining debt. The frame counter advances only
    /// after every queued completion succeeds. Any partial frame poisons the
    /// whole session; it is never retried with a fresh logical frame number.
    pub fn present_frame(
        &mut self,
        connector: u8,
        surface: &BgraSurface<'_>,
        max_output_bytes: usize,
    ) -> Result<bool, Error> {
        self.present_frame_counted(connector, surface, max_output_bytes, true)
    }

    fn present_frame_counted(
        &mut self,
        connector: u8,
        surface: &BgraSurface<'_>,
        max_output_bytes: usize,
        counted: bool,
    ) -> Result<bool, Error> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        let active = self
            .video
            .get(usize::from(connector))
            .and_then(Option::as_ref)
            .ok_or(Error::Verify("connector video is not active"))?;
        if surface.dimensions() != active.timing.dimensions() {
            return Err(Error::Verify(
                "frame dimensions differ from programmed timing",
            ));
        }
        let training = Instant::now() < active.training_until;
        let kind = if training {
            FrameKind::Opening
        } else {
            FrameKind::Running
        };
        // CPU refresh touches only the computational cache. Its earlier prepared
        // bytes remain immutable and owned while USB consumes its own buffers.
        let started = Instant::now();
        let refreshed = if self.damage_updates {
            self.video[usize::from(connector)]
                .as_mut()
                .unwrap()
                .encoder
                .refresh_for_frame(surface, connector, training)?
        } else {
            None
        };
        let refresh_time = started.elapsed();
        self.finish_update(connector, true)?;
        let active = self.video[usize::from(connector)].as_mut().unwrap();
        let first = active.next_frame;
        let staged_at = Instant::now();
        let update = if let Some(refreshed) = refreshed {
            active.encoder.prepare_refreshed(
                refreshed,
                connector,
                first,
                kind,
                training,
                max_output_bytes,
            )?
        } else {
            active
                .encoder
                .prepare(surface, connector, first, kind, true, max_output_bytes)?
        };
        let encode_time = refresh_time + staged_at.elapsed();
        let Some(update) = update else {
            self.maintain()?;
            return Ok(false);
        };
        let presentations = if training {
            8
        } else if update.is_keyframe() {
            2
        } else {
            1
        };
        self.submit_update(
            connector,
            update,
            presentations,
            encode_time,
            max_output_bytes,
            counted,
        )?;
        self.maintain()?;
        Ok(true)
    }

    fn submit_update(
        &mut self,
        connector: u8,
        mut update: codec::PreparedUpdate,
        presentations: u32,
        encode_time: Duration,
        max_output_bytes: usize,
        counted: bool,
    ) -> Result<(), Error> {
        let first = self.video[usize::from(connector)]
            .as_ref()
            .ok_or(Error::Verify("video is not active"))?
            .next_frame;
        let next = first.checked_add(presentations).ok_or(Error::Counter)?;
        let total_bytes = update.bytes().len() as u64 * u64::from(presentations);
        let transfer_started = Instant::now();
        self.poisoned = true;
        if self.damage_updates && presentations == 1 {
            codec::restate_frame(update.bytes_mut(), connector, first)?;
            self.link.begin_video(connector, update.bytes())?;
            let pending = PendingPresentation {
                update,
                next_frame: next,
                encode_time,
                transfer_started,
                enqueue_time: transfer_started.elapsed(),
                bytes: total_bytes,
                max_output_bytes,
                counted,
            };
            self.video[usize::from(connector)].as_mut().unwrap().pending = Some(pending);
            self.poisoned = false;
            return Ok(());
        }
        for sequence in first..next {
            codec::restate_frame(update.bytes_mut(), connector, sequence)?;
            self.link.send_video(connector, update.bytes())?;
        }
        let active = self.acknowledge_update(connector, update, next, max_output_bytes, counted)?;
        let elapsed = transfer_started.elapsed();
        active
            .performance
            .record(connector, encode_time, elapsed, total_bytes, elapsed, false);
        self.poisoned = false;
        Ok(())
    }

    fn finish_update(&mut self, connector: u8, wait: bool) -> Result<bool, Error> {
        let Some(active) = self
            .video
            .get(usize::from(connector))
            .and_then(Option::as_ref)
        else {
            return Ok(true);
        };
        let Some(pending) = active.pending.as_ref() else {
            return Ok(true);
        };
        if !self.link.video_pending(connector) {
            self.poisoned = true;
            return Err(Error::Verify(
                "pending video completion lost transport owner",
            ));
        }
        let blocked_at = Instant::now();
        match self
            .link
            .finish_video(connector, pending.update.bytes(), wait)
        {
            Ok(false) => return Ok(false),
            Err(error) => {
                self.poisoned = true;
                return Err(error.into());
            }
            Ok(true) => {}
        }
        let active = self.video[usize::from(connector)].as_mut().unwrap();
        let pending = active
            .pending
            .take()
            .ok_or(Error::Verify("pending presentation lost codec owner"))?;
        let active = self.acknowledge_update(
            connector,
            pending.update,
            pending.next_frame,
            pending.max_output_bytes,
            pending.counted,
        )?;
        active.performance.record(
            connector,
            pending.encode_time,
            pending.transfer_started.elapsed(),
            pending.bytes,
            pending.enqueue_time + blocked_at.elapsed(),
            true,
        );
        Ok(true)
    }

    /// Commit cache debt, sequence and counters only after the complete encoded
    /// presentation succeeds. Both transfer policies use this single owner.
    fn acknowledge_update(
        &mut self,
        connector: u8,
        update: codec::PreparedUpdate,
        next_frame: u32,
        max_output_bytes: usize,
        counted: bool,
    ) -> Result<&mut ActiveVideo, Error> {
        let active = self.video[usize::from(connector)]
            .as_mut()
            .ok_or(Error::Verify("completed presentation lost video owner"))?;
        if let Err(error) = active.encoder.acknowledge(update) {
            self.poisoned = true;
            return Err(error.into());
        }
        active.next_frame = next_frame;
        active.next_replay = Instant::now() + active.frame_interval;
        active.max_output_bytes = max_output_bytes;
        if counted {
            active.performance.captured_at(Instant::now());
            self.completed_video_updates = self.completed_video_updates.saturating_add(1);
        }
        Ok(active)
    }

    /// Keep the control dialogue alive even when ScreenCaptureKit emits only
    /// idle frames. One dock-wide status reply refreshes all active channels.
    pub fn maintain(&mut self) -> Result<(), Error> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        for connector in 0..2 {
            self.finish_update(connector, false)?;
        }
        self.heartbeat_if_due()?;
        if self
            .video
            .iter()
            .flatten()
            .any(|active| active.last_status.elapsed() >= Duration::from_millis(250))
        {
            if let Err(error) = self.status() {
                self.poisoned = true;
                return Err(error);
            }
            let now = Instant::now();
            for active in self.video.iter_mut().flatten() {
                active.last_status = now;
            }
        }
        // Status and heartbeat replies confirm the dock alone. Sample the
        // active socket even while the desktop is idle. Do not reprobe EDID
        // or change the downstream power state during scanout.
        for connector in 0..2u8 {
            let index = usize::from(connector);
            if !self.video[index]
                .as_ref()
                .and_then(|v| v.next_probe)
                .is_some_and(|when| Instant::now() >= when)
            {
                continue;
            }
            let sample = self.sample_presence(connector)?;
            let active = self.video[index]
                .as_mut()
                .ok_or(Error::Verify("missing probe owner"))?;
            active.next_probe = Some(Instant::now() + Duration::from_millis(1500));
            active.presence.observe(connector, sample);
            if active.presence.disconnected() {
                active.next_probe = None;
                return Err(Error::MonitorDisconnected(connector));
            }
        }
        if self.damage_updates {
            for connector in 0..2u8 {
                let Some(active) = self.video[usize::from(connector)].as_mut() else {
                    continue;
                };
                if active.pending.is_some()
                    || Instant::now() < active.next_replay
                    || !active.encoder.has_replay()
                {
                    continue;
                }
                let started = Instant::now();
                let budget = active.max_output_bytes;
                let update = active
                    .encoder
                    .prepare_replay(connector, active.next_frame, budget)?;
                if let Some(update) = update {
                    self.submit_update(connector, update, 1, started.elapsed(), budget, false)?;
                }
            }
        }
        Ok(())
    }

    /// Present black across the rotating buffers for the published120ms blank
    /// interval, close the bracket and power down this connector. On failure
    /// ownership remains here and the session is poisoned; no mode is retried.
    pub fn stop_video(&mut self, connector: u8, max_output_bytes: usize) -> Result<(), Error> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        self.finish_update(connector, true)?;
        let active = self
            .video
            .get_mut(usize::from(connector))
            .ok_or(Error::Verify("invalid connector"))?;
        let Some(active) = active else {
            return Ok(());
        };
        active.next_probe = None;
        if active.presence.disconnected() {
            // No sink to blank. A power-down here can strand a later replug.
            self.video[usize::from(connector)] = None;
            self.heads.retain(|head| head.connector != connector);
            return Ok(());
        }
        let (width, height) = active.timing.dimensions();
        let black = BgraSurface::solid(width, height, [0, 0, 0, 255])?;
        let transaction = (|| -> Result<(), Error> {
            let deadline = Instant::now() + Duration::from_millis(120);
            loop {
                self.present_frame_counted(connector, &black, max_output_bytes, false)?;
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(8));
            }
            self.finish_update(connector, true)?;
            self.marker(connector, 0x2f, 0)?;
            self.marker(connector, 0x2e, 0)?;
            self.marker(connector, 0x2f, 1)?;
            self.marker(connector, 0x2e, 1)?; // Ridge sink_down_state.
            self.status()?;
            self.marker(connector, 0x2f, 0)?;
            Ok(())
        })();
        if transaction.is_err() {
            self.poisoned = true;
            return transaction;
        }
        self.video[usize::from(connector)] = None;
        // Retire and zeroize this channel's key after successful shutdown.
        // Other connectors retain their own live channel and counters.
        self.heads.retain(|head| head.connector != connector);
        Ok(())
    }

    pub fn retry_video_cleanup(&mut self) -> usize {
        self.link.retry_video_cleanup()
    }
}

/// One line per mode request: when the dock answered it and each bracket
/// marker, in ms after the request. A marker without a reply stays visible.
fn describe_mode_window(
    mode_replied: Option<u128>,
    window: &[(u16, u8, u128, Option<u128>)],
) -> String {
    let mode = mode_replied.map_or("mode reply missing".into(), |ms| format!("mode reply {ms}"));
    let steps: Vec<String> = window
        .iter()
        .map(|(marker, state, sent, replied)| match replied {
            Some(replied) => format!("{marker:#x}/{state} {sent}->{replied}"),
            None => format!("{marker:#x}/{state} {sent}->no reply"),
        })
        .collect();
    format!(
        "mode window (ms after mode request): {mode}; {}",
        steps.join(", ")
    )
}

fn wait_offset(anchor: Instant, milliseconds: u64) {
    let delay = Duration::from_millis(milliseconds).saturating_sub(anchor.elapsed());
    if !delay.is_zero() {
        std::thread::sleep(delay);
    }
}

#[cfg(test)]
mod pacing_tests {
    use super::*;
    #[test]
    fn completion_gaps_preserve_long_stalls_and_bound_sampling_storage() {
        let mut stats = FramePerformance::new();
        let start = Instant::now();
        stats.captured_at(start);
        for n in 1..=256 {
            stats.captured_at(start + Duration::from_millis(n * 8));
        }
        stats.captured_at(start + Duration::from_secs(5));
        assert_eq!(stats.ack_gap_count, 256);
        assert_eq!(stats.ack_gap_omitted, 1);
        assert_eq!(stats.gap_p95_ms(), Some(8.0));
        assert_eq!(stats.max_ack_gap, Some(Duration::from_millis(2952)));
    }
}

#[cfg(test)]
mod tests {
    use super::describe_mode_window;

    #[test]
    fn mode_window_names_the_marker_that_got_no_reply() {
        // The failure seen on hardware: mode answered, 0x2f answered, 0x2e silent.
        assert_eq!(
            describe_mode_window(Some(3), &[(0x2f, 1, 5, Some(6)), (0x2e, 0, 9, None)]),
            "mode window (ms after mode request): mode reply 3; 0x2f/1 5->6, 0x2e/0 9->no reply"
        );
        assert_eq!(
            describe_mode_window(None, &[]),
            "mode window (ms after mode request): mode reply missing; "
        );
    }
}
