//! Live session authentication. Certificate public keys come from the attached
//! peer; H', L' and V' prove possession, not certificate-authority trust.

use super::{
    auth,
    link::ControlLink,
    wire::{self, Envelope},
};
use rand::{rngs::OsRng, RngCore};
use rsa::{sha2::Sha256, BoxedUint, Oaep, PublicKey};
use std::{collections::VecDeque, time::Duration};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;
mod control_latency;
mod downstream;
mod video;
pub use downstream::Monitor;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Mode(#[from] super::mode::Error),
    #[error(transparent)]
    VideoEncoding(#[from] super::video::Error),
    #[error(transparent)]
    Cipher(#[from] auth::CipherError),
    #[error("{0}")]
    Link(#[from] super::link::Error),
    #[error("{0}")]
    Wire(#[from] wire::Error),
    #[error("RSA public-key operation failed: {0}")]
    Rsa(#[from] rsa::Error),
    #[error("OS random source failed: {0}")]
    Random(#[from] rand::Error),
    #[error(
        "expected HDCP message {expected:#x}, received {actual:#x} with {bytes} payload bytes"
    )]
    Message {
        expected: u8,
        actual: u8,
        bytes: usize,
    },
    #[error("authentication verifier failed: {0}")]
    Verify(&'static str),
    #[error("control reply budget exceeded after {examined} wire bytes")]
    ControlReplyBudget { examined: usize },
    #[error("HDCP response limit reached")]
    ResponseLimit,
    #[error("control cipher counter would wrap")]
    Counter,
    #[error("encrypted control acknowledgment missing after bounded reply drain")]
    MissingControlAck,
    #[error(
        "request {word:#x}/{subtype:#x} received no matching authenticated reply for counter {counter}"
    )]
    MissingReply {
        word: u16,
        subtype: u16,
        counter: u16,
    },
    #[error("monitor disconnected from dock output {0}")]
    MonitorDisconnected(u8),
    #[error("control session is unusable after an incomplete transaction")]
    Poisoned,
}

/// Does not implement Debug: these keys must never become diagnostic output.
pub struct AuthenticatedSession {
    key: Zeroizing<[u8; 16]>,
    nonce: [u8; 8],
    peer: PublicKey,
    receiver_ids: Vec<u8>,
    next_counter: u16,
}

impl AuthenticatedSession {
    pub fn next_counter(&self) -> u16 {
        self.next_counter
    }
    pub fn receiver_ids(&self) -> &[u8] {
        &self.receiver_ids
    }
    pub fn peer_key(&self) -> &PublicKey {
        &self.peer
    }

    /// Offline sealing at a caller-owned block counter. Does not submit I/O or
    /// advance a live counter; the control-session layer must commit it after I/O.
    pub fn seal_control(
        &self,
        sequence: u32,
        auxiliary: u16,
        content: &[u8],
    ) -> Result<Vec<u8>, Error> {
        let encrypted = self.crypt(&self.nonce, sequence, content)?;
        let mut body = encrypted;
        let tag = self.tag(&self.nonce, sequence, &body);
        body.extend_from_slice(&tag);
        Ok(wire::encode(4, 0x24, auxiliary, sequence, &body)?)
    }

    fn crypt(&self, nonce: &[u8; 8], sequence: u32, content: &[u8]) -> Result<Vec<u8>, Error> {
        Ok(auth::crypt(&self.key, nonce, sequence, content)?)
    }

    fn tag(&self, nonce: &[u8; 8], sequence: u32, ciphertext: &[u8]) -> [u8; 16] {
        auth::traffic_tag(&self.key, nonce, sequence, ciphertext)
    }

    pub fn open_control_reply(&self, raw: &[u8]) -> Result<Vec<u8>, Error> {
        let envelope = Envelope::parse(raw)?;
        if envelope.message_type() != 4 || envelope.identifier() != 0x45 {
            return Err(Error::Verify("control reply envelope"));
        }
        let body = envelope.body();
        if body.len() < 16 {
            return Err(Error::Verify("control tag length"));
        }
        let (ciphertext, tag) = body.split_at(body.len() - 16);
        // Observed inbound direction/head variants. Authentication, rather than
        // plaintext plausibility, selects the applicable nonce.
        for head in [0, 0x80] {
            for direction in [1, 0] {
                let mut nonce = self.nonce;
                nonce[0] ^= head;
                nonce[7] ^= direction;
                if bool::from(self.tag(&nonce, envelope.sequence(), ciphertext).ct_eq(tag)) {
                    return self.crypt(&nonce, envelope.sequence(), ciphertext);
                }
            }
        }
        Err(Error::Verify("control CMAC"))
    }

    /// Consumes the authenticated state so a failed/partial arm cannot be reused.
    /// Success proves one encrypted hello acknowledgment, not display readiness.
    pub fn engage(
        self,
        mut link: ControlLink,
        mut observe: impl FnMut(&str),
    ) -> Result<ControlSession, Error> {
        let mut arm = Vec::with_capacity(64);
        for (identifier, value, flags) in [(0x24, 4, 6), (0x45, 5, 14)] {
            let mut body = [0; 16];
            body[0] = value;
            body[2] = flags;
            arm.extend_from_slice(&wire::encode(2, identifier, 0, 0, &body)?);
        }
        link.send("control arm EP02", &arm)?;
        let mut hello = [0; 32];
        hello[0] = 0x14;
        hello[4..6].copy_from_slice(&self.next_counter.to_le_bytes());
        OsRng.try_fill_bytes(&mut hello[22..])?;
        link.send(
            "encrypted control hello EP02",
            &self.seal_control(0, 10, &hello)?,
        )?;
        observe("encrypted control hello submitted");
        for _ in 0..24 {
            let raw = link.receive("encrypted control hello EP84")?;
            let mut remaining = &raw[..];
            while !remaining.is_empty() {
                let (envelope, rest) = Envelope::split(remaining)?;
                let frame = &remaining[..remaining.len() - rest.len()];
                remaining = rest;
                if envelope.identifier() != 0x45 {
                    continue;
                }
                let body = self.open_control_reply(frame)?;
                if body.len() >= 8
                    && body[..4] == [0x4c, 0, 0, 0]
                    && body[4..6] == self.next_counter.to_le_bytes()
                    && body[6..8] == [0, 0]
                {
                    let next_counter = self.next_counter.wrapping_add(1);
                    observe("encrypted control hello acknowledged with verified CMAC");
                    let pending = if rest.is_empty() {
                        VecDeque::new()
                    } else {
                        VecDeque::from([rest.to_vec()])
                    };
                    return Ok(ControlSession {
                        link,
                        authentication: self,
                        next_counter,
                        block_counter: 2,
                        next_heartbeat: std::time::Instant::now() + Duration::from_secs(3),
                        hello_reply: body,
                        poisoned: false,
                        pending,
                        heads: Vec::new(),
                        monitors: Vec::new(),
                        video: [None, None],
                        damage_updates: false,
                        video_profile: super::codec::RidgeProfile::Balanced,
                        completed_video_updates: 0,
                        control_latency: control_latency::Stats::new(),
                    });
                }
            }
        }
        Err(Error::MissingControlAck)
    }
}

/// Owns the cipher counters following a verified encrypted hello.
pub struct ControlSession {
    link: ControlLink,
    authentication: AuthenticatedSession,
    next_counter: u16,
    block_counter: u32,
    next_heartbeat: std::time::Instant,
    hello_reply: Vec<u8>,
    poisoned: bool,
    pending: VecDeque<Vec<u8>>,
    heads: Vec<downstream::VideoHead>,
    monitors: Vec<Monitor>,
    video: [Option<video::ActiveVideo>; 2],
    damage_updates: bool,
    video_profile: super::codec::RidgeProfile,
    completed_video_updates: u64,
    control_latency: control_latency::Stats,
}

struct Reply {
    sealed: bool,
    word: u16,
    subtype: u16,
    counter: u16,
    body: Vec<u8>,
}

fn describe_replies(replies: &[Reply]) -> String {
    if replies.is_empty() {
        return "nothing".into();
    }
    let mut list: Vec<String> = replies
        .iter()
        .take(8)
        .map(|r| {
            let seal = if r.sealed { "" } else { " unsealed" };
            format!("{:#x}/{:#x} counter {}{seal}", r.word, r.subtype, r.counter)
        })
        .collect();
    if replies.len() > list.len() {
        list.push(format!("{} more", replies.len() - list.len()));
    }
    list.join(", ")
}

// Observe a late sink-state reply only after the normal request has failed.
// Never extend the acceptance deadline or retry a command on this session.
fn late_marker_wait(word: u16, subtype: u16, elapsed: Duration) -> Option<Duration> {
    if (word, subtype) != (0x16, 0x2e) {
        return None;
    }
    let remaining = Duration::from_millis(500).saturating_sub(elapsed);
    (!remaining.is_zero()).then_some(remaining)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReplyPolicy {
    Drain,
    Required,
    PresenceSample,
}

/// Keep the same pairing rule at the batch boundary, in the drain loop and
/// when committing the request. A matching counter on another kind of
/// notification is not a set-mode response.
#[derive(Clone, Copy)]
struct ExpectedReply {
    counter: u16,
    mode: bool,
    presence: bool,
}
impl ExpectedReply {
    fn new(counter: u16, word: u16, subtype: u16) -> Self {
        Self {
            counter,
            mode: (word, subtype) == (0x48, 0x22),
            presence: (word, subtype) == (0x15, 0x20),
        }
    }
    fn matches(self, reply: &Reply) -> bool {
        reply.sealed
            && reply.counter == self.counter
            && (!self.presence
                || (reply.word == 0x44 && reply.subtype == 0x20 && reply.body.len() >= 27))
            && (!self.mode
                || (reply.word == 0x14 && reply.subtype == 0x22 && reply.body.len() >= 22))
    }
}

impl ControlSession {
    pub fn counters(&self) -> (u16, u32) {
        (self.next_counter, self.block_counter)
    }
    pub fn receiver_ids(&self) -> &[u8] {
        self.authentication.receiver_ids()
    }
    pub fn hello_reply(&self) -> &[u8] {
        &self.hello_reply
    }

    fn status(&mut self) -> Result<(), Error> {
        let mut body = vec![0; 32];
        OsRng.try_fill_bytes(&mut body[22..])?;
        self.request_paired(0x14, 0x0c, body)?;
        Ok(())
    }

    // The session heartbeat is independent of status polling and per-head
    // training. Its deadline belongs to the control session shared by all heads.
    fn heartbeat(&mut self) -> Result<Vec<Reply>, Error> {
        let mut body = vec![0; 32];
        body[22..24].copy_from_slice(&[0xe0, 0x2e]);
        let replies = self.request_paired(0x16, 0x75, body)?;
        self.next_heartbeat = std::time::Instant::now() + Duration::from_secs(3);
        eprintln!("session heartbeat acknowledged");
        Ok(replies)
    }

    fn heartbeat_if_due(&mut self) -> Result<Vec<Reply>, Error> {
        if std::time::Instant::now() >= self.next_heartbeat {
            self.heartbeat()
        } else {
            Ok(Vec::new())
        }
    }

    fn request(
        &mut self,
        word: u16,
        subtype: u16,
        body: Vec<u8>,
        wait: Duration,
    ) -> Result<Vec<Reply>, Error> {
        self.request_with_reply(word, subtype, body, wait, ReplyPolicy::Drain)
    }

    fn request_paired(
        &mut self,
        word: u16,
        subtype: u16,
        body: Vec<u8>,
    ) -> Result<Vec<Reply>, Error> {
        self.request_with_reply(
            word,
            subtype,
            body,
            Duration::from_millis(64),
            ReplyPolicy::Required,
        )
    }

    fn request_with_reply(
        &mut self,
        word: u16,
        subtype: u16,
        mut body: Vec<u8>,
        wait: Duration,
        policy: ReplyPolicy,
    ) -> Result<Vec<Reply>, Error> {
        if self.poisoned {
            return Err(Error::Poisoned);
        }
        if body.len() < 22 {
            return Err(Error::Verify("outgoing control header length"));
        }
        let latency_started = control_latency::Traffic::for_recipe(word, subtype)
            .map(|traffic| (traffic, std::time::Instant::now()));
        // The16-bit echoed message ID wraps independently of the monotonic
        //32-bit cipher block counter. Wrapping the former never reuses a nonce.
        let counter = self.next_counter;
        let next = counter.wrapping_add(1);
        let block_next = self
            .block_counter
            .checked_add(body.len().div_ceil(16) as u32)
            .ok_or(Error::Counter)?;
        body[..2].copy_from_slice(&word.to_le_bytes());
        body[2..4].copy_from_slice(&subtype.to_le_bytes());
        body[4..6].copy_from_slice(&self.next_counter.to_le_bytes());
        let auxiliary = match word {
            0x14 => 10,
            0x15 => 9,
            0x16 => 8,
            0x19 => 5,
            0x1f => 15,
            0x22 => 12,
            0x26 => 8,
            0x2a => 4,
            0x32 => 12,
            0x48 => 6,
            0x9a => 4,
            _ => return Err(Error::Verify("unknown outgoing control recipe")),
        };
        let raw = self
            .authentication
            .seal_control(self.block_counter, auxiliary, &body)?;
        self.poisoned = true;
        let sent = std::time::Instant::now();
        self.link.send("encrypted control request EP02", &raw)?;
        self.next_counter = next;
        self.block_counter = block_next;
        let expected =
            (policy != ReplyPolicy::Drain).then(|| ExpectedReply::new(counter, word, subtype));
        let replies = self.drain_until(wait, expected)?;
        if let Some(expected) = expected.filter(|_| policy == ReplyPolicy::Required) {
            let Some(reply) = replies.iter().find(|r| expected.matches(r)) else {
                // Silence and a wrong reply need different fixes; say which one happened.
                eprintln!(
                    "request {word:#x}/{subtype:#x} counter {counter}: no match {} ms after send; received {}",
                    sent.elapsed().as_millis(),
                    describe_replies(&replies)
                );
                if let Some(extra) = late_marker_wait(word, subtype, sent.elapsed()) {
                    // This drain only reads. The failed session stays poisoned
                    // regardless of what the device returns during observation.
                    match self.drain_until(extra, Some(expected)) {
                        Ok(late) => eprintln!(
                            "marker counter {counter} after {} ms: late_match={} received {}",
                            sent.elapsed().as_millis(),
                            late.iter().any(|r| expected.matches(r)),
                            describe_replies(&late)
                        ),
                        Err(error) => {
                            eprintln!("marker counter {counter} observation failed: {error}")
                        }
                    }
                }
                return Err(Error::MissingReply {
                    word,
                    subtype,
                    counter,
                });
            };
            if expected.mode {
                // A short 0x14 reply has no declared payload after its header.
                // Padded trailing bytes are not proof of a trained display link.
                eprintln!("mode reply request_counter={counter} word={:#x} subtype={:#x} bytes={}; panel signal unverified",
                    reply.word, reply.subtype, reply.body.len());
            }
        }
        self.poisoned = false;
        if let Some((traffic, started)) = latency_started {
            self.control_latency.success(traffic, started.elapsed());
        }
        Ok(replies)
    }

    fn drain(&mut self, first_wait: Duration) -> Result<Vec<Reply>, Error> {
        self.drain_until(first_wait, None)
    }

    fn drain_until(
        &mut self,
        first_wait: Duration,
        stop_at: Option<ExpectedReply>,
    ) -> Result<Vec<Reply>, Error> {
        let deadline = std::time::Instant::now() + first_wait;
        let mut replies = Vec::new();
        let mut examined = 0usize;
        // Interactive replies use a time/byte budget, not setup's24-read drain
        // cap: the publication observed bursts of50 sealed Ridge responses.
        let read_limit = if stop_at.is_some() { usize::MAX } else { 24 };
        for attempt in 0..read_limit {
            if stop_at.is_some() && std::time::Instant::now() >= deadline {
                break;
            }

            let raw = if let Some(raw) = self.pending.pop_front() {
                raw
            } else {
                let mut wait = if attempt == 0 {
                    first_wait
                } else {
                    Duration::from_millis(10)
                };
                if stop_at.is_some() {
                    wait = wait.min(deadline.saturating_duration_since(std::time::Instant::now()));
                    if wait.is_zero() {
                        break;
                    }
                }
                match self
                    .link
                    .receive_timeout("encrypted control replies EP84", wait)
                {
                    Ok(bytes) => bytes,
                    Err(super::link::Error::Transfer {
                        source: nusb::transfer::TransferError::Cancelled,
                        bytes,
                        ..
                    }) if bytes.is_empty() => {
                        if stop_at.is_some() && std::time::Instant::now() < deadline {
                            continue;
                        }
                        break;
                    }
                    Err(error) => return Err(error.into()),
                }
            };
            examined += raw.len();
            if examined > 1024 * 1024 {
                return Err(Error::ControlReplyBudget { examined });
            }
            let (decoded, tail) = self.authentication.decode_batch(&raw, stop_at)?;
            let matched =
                stop_at.is_some_and(|expected| decoded.iter().any(|r| expected.matches(r)));
            replies.extend(decoded);
            if let Some(tail) = tail {
                self.pending.push_front(tail);
            }
            if matched {
                break;
            }
        }
        Ok(replies)
    }
}

impl AuthenticatedSession {
    fn decode_batch(
        &self,
        raw: &[u8],
        stop_at: Option<ExpectedReply>,
    ) -> Result<(Vec<Reply>, Option<Vec<u8>>), Error> {
        let mut decoded = Vec::new();
        let mut remaining = raw;
        while !remaining.is_empty() {
            let (envelope, rest) = Envelope::split(remaining)?;
            let frame = &remaining[..remaining.len() - rest.len()];
            remaining = rest;
            if let Some(reply) = self.decode_reply(envelope, frame)? {
                let matched = stop_at.is_some_and(|expected| expected.matches(&reply));
                decoded.push(reply);
                if matched {
                    return Ok((decoded, (!rest.is_empty()).then(|| rest.to_vec())));
                }
            }
        }
        Ok((decoded, None))
    }

    fn decode_reply(&self, envelope: Envelope<'_>, frame: &[u8]) -> Result<Option<Reply>, Error> {
        let sealed = envelope.identifier() == 0x45;
        let body = match envelope.identifier() {
            0x45 => self.open_control_reply(frame)?,
            // Ridge also sends plaintext HDCP pushes. Restrict this exception to
            // that message family; it never constitutes a verified control ACK
            // or an authenticated EDID/readiness response.
            0x25 if envelope.message_type() == 4 => {
                let body = envelope.body();
                if body.len() < 10 || body[2..4] != [0x84, 0] {
                    return Ok(None);
                }
                body.to_vec()
            }
            _ => return Ok(None),
        };
        if body.len() < 8 {
            return Err(Error::Verify("incoming control header length"));
        }
        Ok(Some(Reply {
            sealed,
            word: u16::from_le_bytes(body[..2].try_into().unwrap()),
            subtype: u16::from_le_bytes(body[2..4].try_into().unwrap()),
            counter: u16::from_le_bytes(body[4..6].try_into().unwrap()),
            body,
        }))
    }
}

struct Authentication<'a, F> {
    link: &'a mut ControlLink,
    observe: F,
    queued: VecDeque<(u8, Vec<u8>)>,
}

impl<F: FnMut(&str)> Authentication<'_, F> {
    fn receive(&mut self, expected: u8, minimum: usize) -> Result<Vec<u8>, Error> {
        for attempt in 0..=24 {
            if let Some((id, data)) = self.queued.pop_front() {
                if id != expected || data.len() < minimum {
                    return Err(Error::Message {
                        expected,
                        actual: id,
                        bytes: data.len(),
                    });
                }
                return Ok(data);
            }
            if attempt == 24 {
                break;
            }
            let raw = self.link.receive("authentication EP84")?;
            let mut remaining = &raw[..];
            while !remaining.is_empty() {
                let (frame, rest) = Envelope::split(remaining)?;
                remaining = rest;
                if frame.message_type() == 4
                    && frame.identifier() == 0x25
                    && frame.body().len() >= 10
                {
                    let id = frame.body()[9];
                    if id != 0 {
                        self.queued.push_back((id, frame.body()[10..].to_vec()));
                    }
                }
            }
        }
        Err(Error::ResponseLimit)
    }

    fn pace(&mut self, counter: u32) {
        for _ in 0..8 {
            let Ok(raw) = self
                .link
                .receive_timeout("authentication pacing", Duration::from_millis(30))
            else {
                break;
            };
            if raw.len() >= 24 && u32::from_le_bytes(raw[20..24].try_into().unwrap()) == counter {
                break;
            }
        }
    }

    fn send(
        &mut self,
        counter: u32,
        id: u8,
        data: &[u8],
        body: usize,
        size: u16,
        auxiliary: u16,
    ) -> Result<(), Error> {
        self.link.send(
            "authentication EP02",
            &auth::message(counter, id, data, body, size, auxiliary),
        )?;
        Ok(())
    }
}

/// Completes only the authentication phase. The returned session has not armed
/// encrypted control, selected a display mode, or sent video.
pub fn authenticate(
    link: &mut ControlLink,
    observe: impl FnMut(&str),
) -> Result<AuthenticatedSession, Error> {
    let mut run = Authentication {
        link,
        observe,
        queued: VecDeque::new(),
    };
    run.link
        .send("session acknowledgment EP02", &auth::initial_ack())?;
    run.pace(1);
    let mut tx = [0; 8];
    OsRng.try_fill_bytes(&mut tx)?;
    let mut payload = [0; 11];
    payload[..8].copy_from_slice(&tx);
    run.send(2, 2, &payload, 48, 0x22, 0x0c)?;
    let certificate = run.receive(3, 523)?;
    let repeater = certificate[0] != 0;
    let peer = PublicKey::new(
        BoxedUint::from_be_slice_vartime(&certificate[6..134]),
        BoxedUint::from_be_slice_vartime(&certificate[134..137]),
    )?;
    (run.observe)("receiver certificate public key received");
    run.send(3, 0x13, &[0, 6, 2, 0, 2], 48, 0x1f, 0x0f)?;
    let _ = run.receive(0x14, 0)?;
    let mut master = Zeroizing::new([0; 16]);
    OsRng.try_fill_bytes(master.as_mut())?;
    let encrypted = peer.encrypt(
        &mut getrandom::SysRng,
        Oaep::<Sha256>::new(),
        master.as_ref(),
    )?;
    run.send(4, 4, &encrypted, 160, 0x9a, 4)?;
    let rx: [u8; 8] = run.receive(6, 8)?[..8].try_into().unwrap();
    let remote_h = run.receive(7, 32)?;
    let derived = auth::derived_key(&master, &tx, &rx);
    if !bool::from(auth::h_prime(&derived, &tx, repeater).ct_eq(&remote_h[..32])) {
        return Err(Error::Verify("H prime"));
    }
    (run.observe)("H prime verified");
    let _ = run.receive(8, 16)?;
    let mut locality = [0; 8];
    OsRng.try_fill_bytes(&mut locality)?;
    run.send(5, 9, &locality, 48, 0x22, 0x0c)?;
    let remote_l = run.receive(10, 32)?;
    if !bool::from(auth::l_prime(&derived, &rx, &locality).ct_eq(&remote_l[..32])) {
        return Err(Error::Verify("L prime"));
    }
    (run.observe)("L prime verified");
    let mut session_key = Zeroizing::new([0; 16]);
    OsRng.try_fill_bytes(session_key.as_mut())?;
    let mut nonce = [0; 8];
    OsRng.try_fill_bytes(&mut nonce)?;
    let mut delivery = [0; 24];
    delivery[..16].copy_from_slice(&auth::wrap_session_key(
        &master,
        &tx,
        &rx,
        &locality,
        &session_key,
    ));
    delivery[16..].copy_from_slice(&nonce);
    run.send(6, 11, &delivery, 64, 0x32, 0x0c)?;
    let mut receiver_ids = Vec::new();
    let next_counter = if repeater {
        let list = run.receive(12, 16)?;
        let boundary = list.len() - 16;
        let verifier = auth::mac(derived.as_ref(), &list[..boundary]);
        if !bool::from(verifier[..16].ct_eq(&list[boundary..])) {
            return Err(Error::Verify("V prime"));
        }
        (run.observe)("V prime verified");
        receiver_ids.extend_from_slice(&list[..boundary]);
        run.send(7, 15, &verifier[16..], 48, 0x2a, 4)?;
        run.pace(7);
        let mut streams = [0; 20];
        streams[4] = 2;
        streams[8] = 4;
        streams[15] = 5;
        run.send(8, 16, &streams, 48, 0x2d, 1)?;
        run.pace(8);
        // Bounded terminal burst drain. Capability fields are decoded by the
        // next control layer; authentication never treats this as EDID success.
        for _ in 0..48 {
            if run
                .link
                .receive_timeout("authentication terminal burst", Duration::from_millis(5))
                .is_err()
            {
                break;
            }
        }
        9
    } else {
        7
    };
    auth::traffic_key(&mut session_key);
    nonce[7] ^= 4;
    Ok(AuthenticatedSession {
        key: session_key,
        nonce,
        peer,
        receiver_ids,
        next_counter,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::Aes128;
    use cmac::{Cmac, Mac};

    fn fixture() -> AuthenticatedSession {
        AuthenticatedSession {
            key: Zeroizing::new([0x5a; 16]),
            nonce: [0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17],
            peer: PublicKey::new(
                BoxedUint::from_be_slice_vartime(&[0xb5; 128]),
                BoxedUint::from(65537u64),
            )
            .unwrap(),
            receiver_ids: Vec::new(),
            next_counter: 9,
        }
    }

    #[test]
    fn late_observation_is_bounded_and_only_for_sink_state() {
        let normal = Duration::from_millis(64);
        assert_eq!(
            late_marker_wait(0x16, 0x2e, normal),
            Some(Duration::from_millis(436))
        );
        for (word, subtype) in [(0x16, 0x2f), (0x16, 0x75), (0x48, 0x22), (0x14, 0x2e)] {
            assert_eq!(late_marker_wait(word, subtype, normal), None);
        }
        for ms in [500, 501, 1000] {
            assert_eq!(
                late_marker_wait(0x16, 0x2e, Duration::from_millis(ms)),
                None
            );
        }
    }

    #[test]
    fn missing_reply_report_tells_silence_from_a_wrong_reply() {
        assert_eq!(describe_replies(&[]), "nothing");
        let reply = |sealed, counter| Reply {
            sealed,
            word: 0x14,
            subtype: 0x2f,
            counter,
            body: Vec::new(),
        };
        assert_eq!(
            describe_replies(&[reply(true, 214), reply(false, 215)]),
            "0x14/0x2f counter 214, 0x14/0x2f counter 215 unsealed"
        );
        let burst: Vec<_> = (0..50).map(|i| reply(true, i)).collect();
        assert!(describe_replies(&burst).ends_with("counter 7, 42 more"));
    }

    #[test]
    fn encrypted_reply_requires_valid_mac_envelope_and_counter() {
        let session = fixture();
        let plaintext = [0x4c, 0, 0, 0, 9, 0, 0, 0, 1, 2, 3];
        let mut frame = session.seal_control(7, 10, &plaintext).unwrap();
        frame[8] = 0x45; // Inbound envelope around a synthetic, authenticated body.
        assert_eq!(session.open_control_reply(&frame).unwrap(), plaintext);
        for offset in 16..frame.len() {
            let mut damaged = frame.clone();
            damaged[offset] ^= 1;
            assert!(session.open_control_reply(&damaged).is_err());
        }
        for offset in [4, 8, 12, 13, 14, 15] {
            let mut damaged = frame.clone();
            damaged[offset] ^= 1;
            assert!(session.open_control_reply(&damaged).is_err());
        }
        for length in 0..frame.len() {
            assert!(session.open_control_reply(&frame[..length]).is_err());
        }
        assert!(session.seal_control(u32::MAX, 0, &[1]).is_err());
        assert!(session.seal_control(0, 0, &vec![0; 65508]).is_err());
    }

    #[test]
    fn paired_reply_wait_ignores_clear_echo_and_retains_later_envelopes() {
        let session = fixture();
        let incoming = |counter: u16, sequence: u32| {
            let mut body = [0; 8];
            body[0] = 0x4c;
            body[4..6].copy_from_slice(&counter.to_le_bytes());
            let mut raw = session.seal_control(sequence, 10, &body).unwrap();
            raw[8] = 0x45;
            raw
        };
        let first = incoming(9, 0);
        let mut clear = [0; 10];
        clear[2] = 0x84;
        clear[4] = 10;
        clear[9] = 6;
        let clear = wire::encode(4, 0x25, 0, 0, &clear).unwrap();
        let matched = incoming(10, 1);
        let later = incoming(11, 2);
        let batch = [first, clear, matched, later.clone()].concat();
        let (replies, tail) = session
            .decode_batch(&batch, Some(ExpectedReply::new(10, 0x14, 0x0c)))
            .unwrap();
        assert_eq!(
            replies
                .iter()
                .map(|r| (r.counter, r.sealed))
                .collect::<Vec<_>>(),
            [(9, true), (10, false), (10, true)]
        );
        assert_eq!(tail.as_deref(), Some(later.as_slice()));
        let (next, tail) = session
            .decode_batch(
                tail.as_ref().unwrap(),
                Some(ExpectedReply::new(11, 0x14, 0x0c)),
            )
            .unwrap();
        assert_eq!(next.len(), 1);
        assert_eq!(next[0].counter, 11);
        assert!(tail.is_none());
        let mut corrupt = batch;
        corrupt[17] ^= 1;
        assert!(session
            .decode_batch(&corrupt, Some(ExpectedReply::new(10, 0x14, 0x0c)))
            .is_err());
    }

    #[test]
    fn mode_pairing_skips_same_counter_notifications_and_preserves_tail() {
        let session = fixture();
        let incoming = |word: u16, subtype: u16, len: usize, sequence: u32| {
            let mut body = vec![0; len];
            body[0..2].copy_from_slice(&word.to_le_bytes());
            body[2..4].copy_from_slice(&subtype.to_le_bytes());
            body[4..6].copy_from_slice(&10u16.to_le_bytes());
            let mut raw = session.seal_control(sequence, 10, &body).unwrap();
            raw[8] = 0x45;
            raw
        };
        let expected = ExpectedReply::new(10, 0x48, 0x22);
        let unrelated = [
            incoming(0x14, 0x0c, 32, 0),
            incoming(0x44, 0x22, 32, 1),
            incoming(0x14, 0x22, 8, 2),
        ]
        .concat();
        let (ignored, tail) = session.decode_batch(&unrelated, Some(expected)).unwrap();
        assert_eq!(ignored.len(), 3);
        assert!(!ignored.iter().any(|r| expected.matches(r)));
        assert!(tail.is_none());
        let later = incoming(0x14, 0x75, 32, 4);
        let batch = [unrelated, incoming(0x14, 0x22, 32, 3), later.clone()].concat();
        let (replies, tail) = session.decode_batch(&batch, Some(expected)).unwrap();
        assert_eq!(replies.len(), 4);
        assert!(expected.matches(replies.last().unwrap()));
        assert_eq!(tail, Some(later));
    }

    #[test]
    fn plaintext_exception_only_admits_hdcp_pushes_and_preserves_provenance() {
        let session = fixture();
        let mut body = [0; 18];
        body[2] = 0x84;
        body[9] = 6;
        body[10..].copy_from_slice(&[0xaa; 8]);
        let raw = wire::encode(4, 0x25, 0, 0, &body).unwrap();
        let reply = session
            .decode_reply(Envelope::parse(&raw).unwrap(), &raw)
            .unwrap()
            .unwrap();
        assert!(!reply.sealed);
        assert_eq!(reply.subtype, 0x84);
        assert_eq!(reply.body[9], 6);
        assert_eq!(reply.body[10..], [0xaa; 8]);
        // Clear EDID/control acknowledgments and truncated pushes must never
        // inherit the encrypted transport's integrity claim.
        for subtype in [0, 0x20, 0x21] {
            body[2] = subtype;
            let raw = wire::encode(4, 0x25, 0, 0, &body).unwrap();
            assert!(session
                .decode_reply(Envelope::parse(&raw).unwrap(), &raw)
                .unwrap()
                .is_none());
        }
        for length in 0..10 {
            let raw = wire::encode(4, 0x25, 0, 0, &body[..length]).unwrap();
            assert!(session
                .decode_reply(Envelope::parse(&raw).unwrap(), &raw)
                .unwrap()
                .is_none());
        }
    }

    #[test]
    fn cmac_primitive_matches_rfc4493_empty_message_vector() {
        let key = [
            0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6, 0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf,
            0x4f, 0x3c,
        ];
        let mac = <Cmac<Aes128> as Mac>::new_from_slice(&key).unwrap();
        assert_eq!(
            mac.finalize().into_bytes().as_slice(),
            &[
                0xbb, 0x1d, 0x69, 0x29, 0xe9, 0x59, 0x37, 0x28, 0x7f, 0xa3, 0x7d, 0x12, 0x9b, 0x75,
                0x67, 0x46
            ]
        );
    }
}
