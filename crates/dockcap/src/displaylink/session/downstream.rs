//! Ridge downstream authentication and EDID discovery. No pixel submissions.

use super::*;

#[derive(Clone)]
pub struct Monitor {
    pub connector: u8,
    pub edid: Vec<u8>,
}

pub(super) struct VideoHead {
    pub connector: u8,
    pub material: Zeroizing<[u8; 24]>,
}

fn event(replies: &[Reply], id: u8) -> Option<&[u8]> {
    replies
        .iter()
        .find(|r| r.subtype == 0x84 && r.body.len() >= 10 && r.body[9] == id)
        .map(|r| &r.body[10..])
}

fn restatement(connector: u8, id: u8, payload: &[u8], length: usize) -> Result<Vec<u8>, Error> {
    let mut body = vec![0; length];
    body[23] = connector + 1;
    body[27] = id;
    body[28..28 + payload.len()].copy_from_slice(payload);
    OsRng.try_fill_bytes(&mut body[28 + payload.len()..])?;
    Ok(body)
}

fn short_body(connector: u8, second: Option<u8>) -> Result<Vec<u8>, Error> {
    let mut body = vec![0; 32];
    body[22] = connector;
    let start = if let Some(second) = second {
        body[23] = second;
        24
    } else {
        23
    };
    OsRng.try_fill_bytes(&mut body[start..])?;
    Ok(body)
}

/// Restore an idle Ridge output after an interrupted modeset or sink shutdown.
/// Only run on initial setup, before starting any video on this session.
fn prepare_output(mut send: impl FnMut(u16, u8) -> Result<(), Error>) -> Result<(), Error> {
    for (marker, value) in [(0x2f, 1), (0x2e, 0), (0x2f, 0), (0x2e, 0)] {
        send(marker, value)?;
    }
    Ok(())
}

/// The EDID-ready bit describes the shared handler, not whether an active
/// video cable is attached. Only an explicit absence on two consecutive
/// authenticated probes may end a desktop. Silence is inconclusive.
#[derive(Default)]
pub(super) struct PresenceWatch {
    previous: Option<bool>,
    disconnected: bool,
}
impl PresenceWatch {
    pub(super) fn disconnected(&self) -> bool {
        self.disconnected
    }

    pub(super) fn observe(&mut self, connector: u8, sample: Option<bool>) {
        if sample != self.previous {
            if let Some(present) = sample {
                eprintln!(
                    "connector {connector}: monitor present={present}; physical picture unverified"
                );
            }
        }
        self.disconnected = self.previous == Some(false) && sample == Some(false);
        self.previous = sample;
    }
}

fn probe_presence(counter: u16, replies: &[Reply]) -> Option<bool> {
    let expected = ExpectedReply::new(counter, 0x15, 0x20);
    replies
        .iter()
        .find(|reply| expected.matches(reply))
        .map(|r| r.body[23] & 0x10 != 0)
}

impl ControlSession {
    pub(super) fn sample_presence(&mut self, connector: u8) -> Result<Option<bool>, Error> {
        let counter = self.next_counter;
        let replies = self.request_with_reply(
            0x15,
            0x20,
            short_body(connector, None)?,
            Duration::from_millis(6),
            ReplyPolicy::PresenceSample,
        )?;
        Ok(probe_presence(counter, &replies))
    }

    /// Opens both Ridge downstream channels and returns only validated physical
    /// monitor EDIDs. A channel without an Rrx response remains unconfirmed.
    pub fn initialize_monitors(
        &mut self,
        observe: impl FnMut(&str),
    ) -> Result<Vec<Monitor>, Error> {
        self.initialize_selected_monitors(&[0, 1], observe)
    }

    /// Authenticate the shared Ridge session, but discover EDIDs only for the
    /// caller-selected outputs. Unselected outputs are not declared absent.
    pub fn initialize_selected_monitors(
        &mut self,
        selected: &[u8],
        mut observe: impl FnMut(&str),
    ) -> Result<Vec<Monitor>, Error> {
        validate_selection(selected)?;
        if self.poisoned || !self.heads.is_empty() {
            return Err(Error::Poisoned);
        }
        let result = self.setup_monitors(selected, &mut observe);
        if let Ok(monitors) = &result {
            self.monitors = monitors.clone();
        }
        if result.is_err() {
            self.poisoned = true;
        }
        result
    }

    fn setup_monitors(
        &mut self,
        selected: &[u8],
        observe: &mut impl FnMut(&str),
    ) -> Result<Vec<Monitor>, Error> {
        for connector in 0..2u8 {
            observe(&format!(
                "connector {connector}: starting downstream authentication"
            ));
            let mut tx = [0; 8];
            OsRng.try_fill_bytes(&mut tx)?;
            let certificate = self.request(
                0x22,
                0x10,
                restatement(connector, 2, &tx, 48)?,
                Duration::from_millis(30),
            )?;
            let repeater = event(&certificate, 3)
                .and_then(|b| b.first())
                .map(|v| *v != 0)
                .unwrap_or(true);
            self.request(
                0x1f,
                0x10,
                restatement(connector, 0x13, &[0, 6, 2, 0, 2], 48)?,
                Duration::from_millis(30),
            )?;
            let mut km = Zeroizing::new([0; 16]);
            OsRng.try_fill_bytes(km.as_mut())?;
            let wrapped = self.authentication.peer.encrypt(
                &mut getrandom::SysRng,
                Oaep::<Sha256>::new(),
                km.as_ref(),
            )?;
            let mut responses = self.request(
                0x9a,
                0x10,
                restatement(connector, 4, &wrapped, 160)?,
                Duration::from_millis(30),
            )?;
            responses.extend(self.drain(Duration::from_millis(250))?);
            for reply in &responses {
                observe(&format!(
                    "connector {connector}: reply word0={:#x} subtype={:#x} counter={}",
                    reply.word, reply.subtype, reply.counter
                ));
            }
            let Some(rrx) = event(&responses, 6).filter(|b| b.len() >= 8) else {
                observe(&format!("connector {connector}: no downstream authentication response; presence unconfirmed"));
                continue;
            };
            let rx: [u8; 8] = rrx[..8].try_into().unwrap();
            let kd = auth::derived_key(&km, &tx, &rx);
            if let Some(h) = event(&responses, 7).filter(|b| b.len() >= 32) {
                if !bool::from(auth::h_prime(&kd, &tx, repeater).ct_eq(&h[..32])) {
                    return Err(Error::Verify("downstream H prime"));
                }
                observe(&format!("connector {connector}: H prime verified"));
            }
            let mut locality = [0; 8];
            OsRng.try_fill_bytes(&mut locality)?;
            let replies = self.request(
                0x22,
                0x10,
                restatement(connector, 9, &locality, 48)?,
                Duration::from_millis(30),
            )?;
            if let Some(l) = event(&replies, 10).filter(|b| b.len() >= 32) {
                if !bool::from(auth::l_prime(&kd, &rx, &locality).ct_eq(&l[..32])) {
                    return Err(Error::Verify("downstream L prime"));
                }
                observe(&format!("connector {connector}: L prime verified"));
            }
            let mut key = Zeroizing::new([0; 16]);
            OsRng.try_fill_bytes(key.as_mut())?;
            let mut nonce = [0; 8];
            OsRng.try_fill_bytes(&mut nonce)?;
            let mut delivery = [0; 24];
            delivery[..16].copy_from_slice(&auth::wrap_session_key(&km, &tx, &rx, &locality, &key));
            delivery[16..].copy_from_slice(&nonce);
            let replies = self.request(
                0x32,
                0x10,
                restatement(connector, 11, &delivery, 64)?,
                Duration::from_millis(30),
            )?;
            // Ridge's drain-only receiver path acknowledges the dock-wide
            // receiver-list header. Per-head event payloads may include padding;
            // their trailing bytes are not a V-prime boundary.
            let _ = replies;
            let verifier = auth::mac(kd.as_ref(), &self.authentication.receiver_ids);
            self.request(
                0x2a,
                0x10,
                restatement(connector, 15, &verifier[16..], 48)?,
                Duration::from_millis(30),
            )?;
            let mut manage = [0; 12];
            manage[4] = 1;
            manage[8] = 8 | connector;
            self.request(
                0x26,
                0x10,
                restatement(connector, 16, &manage, 48)?,
                Duration::from_millis(30),
            )?;
            let mut open = vec![0; 32];
            OsRng.try_fill_bytes(&mut open[22..])?;
            self.request(0x14, 0x30, open, Duration::from_millis(30))?;
            let mut stream = short_body(connector, None)?;
            stream[23] = 0;
            stream[24] = 6;
            stream[25] = connector * 4;
            stream[26] = 4;
            self.request(0x19, 0x31, stream, Duration::from_millis(30))?;
            auth::traffic_key(&mut key);
            nonce[7] ^= 8 | connector;
            let mut material = Zeroizing::new([0; 24]);
            material[..16].copy_from_slice(key.as_ref());
            material[16..].copy_from_slice(&nonce);
            self.heads.push(VideoHead {
                connector,
                material,
            });
            observe(&format!("connector {connector}: downstream key delivered"));
        }
        let connectors: Vec<_> = self.heads.iter().map(|h| h.connector).collect();
        for connector in connectors {
            for (word, subtype) in [(0x16, 0x4c), (0x15, 0x4a), (0x16, 0x4c)] {
                self.request(
                    word,
                    subtype,
                    short_body(connector, (subtype == 0x4c).then_some(1))?,
                    Duration::from_millis(30),
                )?;
            }
        }
        self.link.commit_video_engine()?;
        self.heartbeat()?;
        let mut capability = vec![0; 32];
        OsRng.try_fill_bytes(&mut capability[22..])?;
        self.request(0x14, 0, capability, Duration::from_millis(30))?;
        let mut monitors = Vec::new();
        // The two Ridge connectors share the EDID handler. Finish one complete
        // exchange before selecting the other, including asynchronous replies.
        for &connector in selected {
            prepare_output(|marker, value| self.marker(connector, marker, value))?;
            observe(&format!(
                "connector {connector}: pre-probe wake acknowledged"
            ));
            let mut discovery = EdidDiscovery::default();
            for _ in 0..2 {
                discovery.expect_probe(self.next_counter);
                let replies = self.request(
                    0x15,
                    0x20,
                    short_body(connector, None)?,
                    Duration::from_millis(100),
                )?;
                observe_probes(connector, &replies, observe);
                discovery.accept(replies);
                std::thread::sleep(Duration::from_millis(100));
            }
            // An initial absent status can describe a powered-down handler left
            // by the previous owner. Run the bounded kick/engage exchange before
            // deciding discovery failed; only post-engage readiness admits EDID.
            // Preserve the firmware's kick/fetch/engage order, but never
            // attribute an early shared-handler fetch to this connector.
            for (word, subtype, second) in [(0x16, 0x4b, Some(1)), (0x15, 0x21, None)] {
                discovery.accept(self.request(
                    word,
                    subtype,
                    short_body(connector, second)?,
                    Duration::from_millis(100),
                )?);
                std::thread::sleep(Duration::from_millis(100));
            }
            for _ in 0..2 {
                discovery.accept(self.request_paired(
                    0x16,
                    0x23,
                    short_body(connector, Some(connector))?,
                )?);
                std::thread::sleep(Duration::from_millis(100));
            }
            // Readiness observed before ownership moved says nothing about
            // which monitor the shared handler will return now. A fresh echoed
            // probe must establish both presence and readiness after engage.
            discovery.after_engage();
            let deadline = std::time::Instant::now() + Duration::from_secs(6);
            for attempt in 0..250 {
                if discovery.edid.is_some() || std::time::Instant::now() >= deadline {
                    break;
                }
                discovery.accept(self.heartbeat_if_due()?);
                if !discovery.ready {
                    let mut status = vec![0; 32];
                    OsRng.try_fill_bytes(&mut status[22..])?;
                    discovery.accept(self.request(
                        0x14,
                        0x0c,
                        status,
                        Duration::from_millis(20),
                    )?);
                }
                // Either control drain above may have delivered the previous
                // fetch. Keep that result instead of invalidating it with a new probe.
                if discovery.edid.is_some() {
                    break;
                }
                if attempt % 8 == 0 || discovery.ready {
                    discovery.expect_probe(self.next_counter);
                    let replies = self.request(
                        0x15,
                        0x20,
                        short_body(connector, None)?,
                        Duration::from_millis(20),
                    )?;
                    observe_probes(connector, &replies, observe);
                    discovery.accept(replies);
                    discovery.accept(self.request(
                        0x15,
                        0x21,
                        short_body(connector, None)?,
                        Duration::from_millis(20),
                    )?);
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            // Capability query uses a connector bitmask, unlike the index in
            // probe/fetch/engage messages.
            discovery.accept(self.request(
                0x15,
                0x53,
                short_body(1 << connector, None)?,
                Duration::from_millis(30),
            )?);
            if let Some(edid) = discovery.edid {
                observe(&format!(
                    "connector {connector}: validated EDID {} bytes",
                    edid.len()
                ));
                monitors.push(Monitor { connector, edid });
            } else {
                observe(&format!(
                    "connector {connector}: no ready, validated monitor EDID"
                ));
            }
        }
        if !monitors.is_empty() {
            // Ridge's published cold-start sequence settles the downstream link
            // with status traffic before its first mode program. An EDID alone
            // does not establish that this receiver is ready for video yet.
            observe("downstream readiness: polling for 1300ms before mode programming");
            let start = std::time::Instant::now();
            while start.elapsed() < Duration::from_millis(1300) {
                self.status()?;
                self.heartbeat_if_due()?;
                std::thread::sleep(Duration::from_millis(15));
            }
            observe("downstream readiness: status-polling interval completed");
        }
        Ok(monitors)
    }
}

fn validate_selection(selected: &[u8]) -> Result<(), Error> {
    let mut seen = [false; 2];
    if selected.is_empty() {
        return Err(Error::Verify("no monitor connectors selected"));
    }
    for &connector in selected {
        let slot = seen
            .get_mut(usize::from(connector))
            .ok_or(Error::Verify("unsupported monitor connector"))?;
        if *slot {
            return Err(Error::Verify("duplicate monitor connector"));
        }
        *slot = true;
    }
    Ok(())
}

fn observe_probes(connector: u8, replies: &[Reply], observe: &mut impl FnMut(&str)) {
    for reply in replies {
        if reply.sealed && reply.subtype == 0x20 && reply.body.len() >= 27 {
            let status = u32::from_le_bytes(reply.body[22..26].try_into().unwrap());
            observe(&format!(
                "connector {connector}: probe word={:#x} counter={} status={status:#010x} ready={}",
                reply.word,
                reply.counter,
                reply.body[26] & 0x80 != 0
            ));
        }
    }
}

/// Only a CMAC-verified presence response can establish read completion. An EDID
/// offered before that event is discarded rather than carried across the gate.
#[derive(Default)]
struct EdidDiscovery {
    probe: Option<u16>,
    handler_engaged: bool,
    present: Option<bool>,
    ready: bool,
    edid: Option<Vec<u8>>,
}

impl EdidDiscovery {
    fn expect_probe(&mut self, counter: u16) {
        // Never pair a fresh fetch with a previous probe's readiness.
        self.probe = Some(counter);
        self.present = None;
        self.ready = false;
        self.edid = None;
    }

    fn after_engage(&mut self) {
        self.handler_engaged = true;
        self.probe = None;
        self.present = None;
        self.ready = false;
        self.edid = None;
    }

    fn accept(&mut self, replies: Vec<Reply>) {
        for reply in replies {
            if reply.sealed
                && reply.word == 0x44
                && reply.subtype == 0x20
                && self.probe == Some(reply.counter)
                && reply.body.len() >= 27
            {
                self.present = Some(reply.body[23] & 0x10 != 0);
                self.ready = self.present == Some(true) && reply.body[26] & 0x80 != 0;
                if !self.ready {
                    self.edid = None;
                }
            }
            if self.handler_engaged && self.present == Some(true) && self.ready {
                if let Some(edid) = physical_edid(&reply) {
                    self.edid = Some(edid);
                }
            }
        }
    }
}

fn physical_edid(reply: &Reply) -> Option<Vec<u8>> {
    if !reply.sealed || reply.subtype != 0x21 {
        return None;
    }
    let declared = usize::from(reply.word).checked_sub(0x14)?;
    if declared < 128 || declared % 128 != 0 {
        return None;
    }
    let edid = reply.body.get(22..22 + declared)?;
    let parsed = crate::displaylink::edid::Edid::parse(edid).ok()?;
    (!parsed.is_bridge_placeholder()).then(|| parsed.bytes().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn checksum(block: &mut [u8]) {
        block[127] = 0;
        block[127] = 0u8.wrapping_sub(block.iter().fold(0u8, |a, b| a.wrapping_add(*b)));
    }

    fn descriptor(extensions: u8) -> Reply {
        let mut edid = vec![0; (usize::from(extensions) + 1) * 128];
        edid[..8].copy_from_slice(&[0, 255, 255, 255, 255, 255, 255, 0]);
        edid[8..12].copy_from_slice(&[0x10, 0xac, 1, 0]);
        edid[126] = extensions;
        for block in edid.chunks_exact_mut(128) {
            checksum(block);
        }
        let mut body = vec![0; 22];
        body.extend_from_slice(&edid);
        Reply {
            sealed: true,
            word: 0x14 + edid.len() as u16,
            subtype: 0x21,
            counter: 0,
            body,
        }
    }

    fn presence(counter: u16, present: bool, ready: bool) -> Reply {
        let mut body = vec![0; 27];
        body[23] = if present { 0x10 } else { 0 };
        body[26] = if ready { 0x80 } else { 0 };
        Reply {
            sealed: true,
            word: 0x44,
            subtype: 0x20,
            counter,
            body,
        }
    }

    #[test]
    fn runtime_probe_ignores_old_clear_short_and_unrelated_replies() {
        let mut clear = presence(3, false, true);
        clear.sealed = false;
        let mut short = presence(3, false, true);
        short.body.truncate(25);
        let mut other = presence(3, false, true);
        other.subtype = 0x21;
        assert_eq!(
            probe_presence(3, &[presence(2, false, true), clear, short, other]),
            None
        );
        assert_eq!(probe_presence(3, &[presence(3, true, false)]), Some(true));
        assert_eq!(probe_presence(3, &[presence(3, false, true)]), Some(false));
    }

    #[test]
    fn runtime_disconnect_requires_consecutive_explicit_absences() {
        let mut watch = PresenceWatch::default();
        for sample in [
            None,
            Some(false),
            None,
            Some(false),
            Some(true),
            Some(false),
        ] {
            watch.observe(0, sample);
            assert!(!watch.disconnected());
        }
        watch.observe(0, Some(false));
        assert!(watch.disconnected());
    }

    #[test]
    fn wake_sequence_closes_output_and_stops_at_first_failed_marker() {
        for fail_at in 0..=4 {
            let mut sent = Vec::new();
            let result = prepare_output(|kind, value| {
                if sent.len() == fail_at {
                    return Err(Error::MissingControlAck);
                }
                sent.push((kind, value));
                Ok(())
            });
            assert_eq!(result.is_ok(), fail_at == 4);
            assert_eq!(
                sent,
                [(0x2f, 1), (0x2e, 0), (0x2f, 0), (0x2e, 0)][..fail_at]
            );
        }
    }

    #[test]
    fn monitor_selection_rejects_invalid_authority_before_io() {
        for invalid in [&[][..], &[2][..], &[0, 0][..], &[1, 1][..], &[0, 255][..]] {
            assert!(validate_selection(invalid).is_err());
        }
        for valid in [&[0][..], &[1][..], &[0, 1][..], &[1, 0][..]] {
            validate_selection(valid).unwrap();
        }
    }

    #[test]
    fn edid_requires_complete_checked_base_and_every_declared_extension() {
        for extensions in 0..=3 {
            let reply = descriptor(extensions);
            let length = (usize::from(extensions) + 1) * 128;
            assert_eq!(physical_edid(&reply).unwrap().len(), length);
            // Every truncation, including an incomplete extension, must fail.
            for available in 0..reply.body.len() {
                let mut short = descriptor(extensions);
                short.body.truncate(available);
                assert!(physical_edid(&short).is_none());
            }
            for block in 0..=usize::from(extensions) {
                let mut corrupt = descriptor(extensions);
                corrupt.body[22 + block * 128 + 40] ^= 1;
                assert!(physical_edid(&corrupt).is_none());
            }
        }
        let mut bridge = descriptor(0);
        bridge.body[30..34].copy_from_slice(&[0x3a, 0xd4, 0x9c, 7]);
        checksum(&mut bridge.body[22..]);
        assert!(physical_edid(&bridge).is_none());
        let mut incomplete = descriptor(0);
        incomplete.body[22 + 126] = 1;
        checksum(&mut incomplete.body[22..]);
        assert!(physical_edid(&incomplete).is_none());
        let mut clear = descriptor(0);
        clear.sealed = false;
        assert!(physical_edid(&clear).is_none());
    }

    #[test]
    fn absent_before_engage_does_not_prevent_fresh_monitor_discovery() {
        let mut discovery = EdidDiscovery::default();
        discovery.expect_probe(40);
        discovery.accept(vec![presence(40, false, false), descriptor(0)]);
        assert_eq!(discovery.present, Some(false));
        assert!(discovery.edid.is_none());
        discovery.after_engage();
        discovery.expect_probe(43);
        discovery.accept(vec![presence(43, false, false), descriptor(0)]);
        assert!(discovery.edid.is_none());
        discovery.expect_probe(44);
        discovery.accept(vec![presence(44, true, true), descriptor(0)]);
        assert!(discovery.edid.is_some());
    }

    #[test]
    fn shared_handler_discards_sibling_edid_until_fresh_post_engage_probe() {
        let mut discovery = EdidDiscovery::default();
        discovery.expect_probe(40);
        discovery.accept(vec![presence(40, true, true), descriptor(0)]);
        assert_eq!(discovery.present, Some(true));
        assert!(discovery.ready);
        assert!(discovery.edid.is_none()); // Valid real EDID, but handler still belongs elsewhere.
        discovery.after_engage();
        discovery.accept(vec![presence(40, true, true), descriptor(0)]);
        assert_eq!(discovery.present, None);
        assert!(!discovery.ready);
        assert!(discovery.edid.is_none());
        discovery.expect_probe(41);
        discovery.accept(vec![presence(41, true, false)]);
        discovery.expect_probe(42);
        discovery.accept(vec![presence(41, true, true), descriptor(0)]);
        assert!(!discovery.ready); // Older probe cannot restore readiness after a newer request.
        assert!(discovery.edid.is_none());
        discovery.accept(vec![presence(42, true, true), descriptor(1)]);
        assert_eq!(discovery.edid.as_ref().unwrap().len(), 256);
    }

    #[test]
    fn stale_readiness_does_not_admit_an_edid_after_a_new_probe_or_link_loss() {
        let mut d = EdidDiscovery::default();
        d.after_engage();
        d.expect_probe(7);
        d.accept(vec![presence(7, true, true)]);
        d.expect_probe(8);
        d.accept(vec![presence(7, true, true), descriptor(0)]);
        assert!(d.edid.is_none());
        d.accept(vec![presence(8, true, true), descriptor(1)]);
        assert!(d.edid.is_some());
        d.accept(vec![presence(8, true, false), descriptor(1)]);
        assert!(!d.ready);
        assert!(d.edid.is_none());
        d.accept(vec![presence(8, true, true), descriptor(0)]);
        assert_eq!(d.edid.unwrap().len(), 128);
    }

    #[test]
    fn shared_handler_needs_matched_presence_and_readiness_before_edid() {
        let mut discovery = EdidDiscovery::default();
        discovery.after_engage();
        discovery.expect_probe(42);
        discovery.accept(vec![presence(41, true, true), descriptor(0)]);
        assert_eq!(discovery.present, None); // A sibling's late reply is unknown.
        assert!(!discovery.ready);
        assert!(discovery.edid.is_none());
        discovery.accept(vec![presence(42, true, false), descriptor(0)]);
        assert!(discovery.edid.is_none());
        discovery.accept(vec![presence(42, true, true)]);
        assert!(discovery.edid.is_none()); // Never resurrect the premature EDID.
        discovery.accept(vec![descriptor(1)]);
        assert_eq!(discovery.edid.as_ref().unwrap().len(), 256);
        discovery.accept(vec![presence(42, false, true), descriptor(0)]);
        assert_eq!(discovery.present, Some(false));
        assert!(discovery.edid.is_none());
        discovery.accept(vec![presence(42, true, false), descriptor(0)]);
        assert!(!discovery.ready);
        assert!(discovery.edid.is_none());
    }
}
