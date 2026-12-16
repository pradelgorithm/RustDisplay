//! Owned native USB control transport and the Ridge plaintext session preamble.
//! No firmware writes, device reset, driver detach or configuration changes.

use super::{
    control::{FirmwareDescriptor, MetadataQuery},
    usb::{MetadataConnection, QueryError},
    wire,
};
use nusb::transfer::{
    Buffer, Bulk, ControlIn, ControlOut, ControlType, In, Out, Recipient, TransferError,
};
use nusb::{Device, DeviceInfo, Endpoint, Interface, MaybeFuture};
use std::time::Duration;

mod videobulk;

const TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Video(#[from] videobulk::Failure),
    #[error("{0}")]
    Metadata(#[from] QueryError),
    #[error("{0}")]
    Identity(#[from] super::control::DescriptorError),
    #[error("USB open failed: {0}")]
    Open(#[from] nusb::Error),
    #[error("unsupported live transport: {0}")]
    Applicability(&'static str),
    #[error("{stage}: {source}; partial response={bytes:02x?}")]
    Transfer {
        stage: &'static str,
        source: TransferError,
        bytes: Vec<u8>,
    },
    #[error("{stage}: transferred {actual} of {expected} bytes")]
    ShortWrite {
        stage: &'static str,
        actual: usize,
        expected: usize,
    },
    #[error("startup returned an empty bulk response")]
    EmptyResponse,
}

/// Endpoints are dropped before their normally claimed interface and device.
/// Each connector retains at most one asynchronous frame; all completion
/// buffers remain owned by its endpoint until explicitly reaped.
pub struct ControlLink {
    video: [Option<videobulk::VideoEndpoint>; 2],
    video_poisoned: bool,
    video_frames: [Option<videobulk::PendingFrame>; 2],
    output: Endpoint<Bulk, Out>,
    input: Endpoint<Bulk, In>,
    _interface: Interface,
    device: Device,
    configuration_bytes: u16,
}

impl ControlLink {
    pub(crate) fn commit_video_engine(&self) -> Result<(), Error> {
        self.device
            .control_out(
                ControlOut {
                    control_type: ControlType::Vendor,
                    recipient: Recipient::Device,
                    request: 0x24,
                    value: 0,
                    index: 0,
                    data: &[],
                },
                TIMEOUT,
            )
            .wait()
            .map_err(|source| Error::Transfer {
                stage: "Ridge video-engine commit",
                source,
                bytes: Vec::new(),
            })?;
        self.device
            .control_in(
                ControlIn {
                    control_type: ControlType::Vendor,
                    recipient: Recipient::Interface,
                    request: 0x22,
                    value: 1,
                    index: 0,
                    length: 28,
                },
                TIMEOUT,
            )
            .wait()
            .map_err(|source| Error::Transfer {
                stage: "Ridge post-commit interface refresh",
                source,
                bytes: Vec::new(),
            })?;
        Ok(())
    }
    pub fn open_ridge(info: &DeviceInfo) -> Result<Self, Error> {
        let identity = {
            let metadata = MetadataConnection::open(info)?;
            FirmwareDescriptor::parse(&metadata.read(MetadataQuery::FirmwareDescriptor)?)?
        };
        if identity.firmware_id() != b"RidgeDoc" {
            return Err(Error::Applicability(
                "plaintext preamble currently validated only for RidgeDoc",
            ));
        }
        let device = info.open().wait()?;
        let configuration = device
            .active_configuration()
            .map_err(|_| Error::Applicability("active configuration unavailable"))?;
        if configuration.configuration_value() != 1 {
            return Err(Error::Applicability(
                "configuration 1 must already be active",
            ));
        }
        let configuration_bytes = u16::try_from(configuration.as_bytes().len())
            .map_err(|_| Error::Applicability("configuration descriptor too large"))?;
        let interface = device.claim_interface(0).wait()?;
        if !interface.descriptor().is_some_and(|d| {
            d.alternate_setting() == 0
                && d.class() == 0xff
                && d.subclass() == 0
                && d.protocol() == 3
        }) {
            return Err(Error::Applicability(
                "interface 0 alternate 0 must already advertise ff/00/03",
            ));
        }
        let output = interface.endpoint::<Bulk, Out>(0x02)?;
        let input = interface.endpoint::<Bulk, In>(0x84)?;
        Ok(Self {
            video: [None, None],
            video_poisoned: false,
            video_frames: [None, None],
            output,
            input,
            _interface: interface,
            device,
            configuration_bytes,
        })
    }

    pub(crate) fn video_pending(&self, connector: u8) -> bool {
        self.video_frames
            .get(usize::from(connector))
            .is_some_and(Option::is_some)
    }

    fn video_endpoint(&mut self, connector: u8) -> Result<&mut videobulk::VideoEndpoint, Error> {
        let slot = self
            .video
            .get_mut(usize::from(connector))
            .ok_or(Error::Applicability("invalid video connector"))?;
        if slot.is_none() {
            *slot = Some(videobulk::VideoEndpoint::new(
                self._interface
                    .endpoint::<Bulk, Out>(if connector == 0 { 0x08 } else { 0x0b })?,
            ));
        }
        Ok(slot.as_mut().unwrap())
    }

    /// Submit a complete frame without waiting. At most 32 owned 64KiB buffers
    /// may be outstanding per connector. The session retains the immutable encoded
    /// frame for refills until completion; no captured pixel borrow survives.
    pub(crate) fn begin_video(&mut self, connector: u8, bytes: &[u8]) -> Result<(), Error> {
        if self.video_poisoned || connector > 1 {
            return Err(Error::Applicability("invalid or poisoned video submission"));
        }
        if self.video_pending(connector) {
            return Err(Error::Applicability(
                "previous video frame still awaits acknowledgment",
            ));
        }
        if bytes.is_empty() {
            return Err(videobulk::Failure {
                cause: videobulk::Cause::Empty,
                acknowledged: 0,
                unreaped: 0,
            }
            .into());
        }
        let frame = videobulk::begin_frame(self.video_endpoint(connector)?, bytes)?;
        self.video_frames[usize::from(connector)] = Some(frame);
        Ok(())
    }

    /// Reap ready completions without blocking, or wait until the frame's two
    /// second deadline. True means every byte completed; false means still owned.
    pub(crate) fn finish_video(
        &mut self,
        connector: u8,
        bytes: &[u8],
        wait: bool,
    ) -> Result<bool, Error> {
        if self.video_poisoned || connector > 1 {
            return Err(Error::Applicability("invalid or poisoned video completion"));
        }
        let index = usize::from(connector);
        let Some(frame) = self.video_frames[index].as_mut() else {
            return Ok(true);
        };
        let endpoint = self.video[index].as_mut().ok_or(Error::Applicability(
            "pending video frame lost endpoint owner",
        ))?;
        match videobulk::finish_frame(endpoint, frame, bytes, wait) {
            Ok(true) => {
                self.video_frames[index] = None;
                Ok(true)
            }
            Ok(false) => Ok(false),
            Err(error) => {
                self.video_poisoned = true;
                Err(error.into())
            }
        }
    }

    /// Submit a complete encoded Ridge frame stream. Does not add control-style
    /// delimiters between64KiB chunks; the first chunk contains arm+pixels.
    pub(crate) fn send_video(&mut self, connector: u8, bytes: &[u8]) -> Result<usize, Error> {
        if self.video_poisoned || connector > 1 || bytes.is_empty() {
            return Err(Error::Applicability("invalid or poisoned video submission"));
        }
        if self.video_pending(connector) {
            return Err(Error::Applicability(
                "previous video frame still awaits acknowledgment",
            ));
        }
        let endpoint = self.video_endpoint(connector)?;
        if endpoint.pending() != 0 {
            self.video_poisoned = true;
            return Err(Error::Applicability(
                "video endpoint retains pending completions",
            ));
        }
        let result = videobulk::send_frame(endpoint, bytes);
        if result.is_err() {
            self.video_poisoned = true;
        }
        Ok(result?)
    }

    /// Cancellation cleanup retains the poisoned state even when all completions
    /// are reaped. A partially submitted stream requires a new authentication.
    pub fn retry_video_cleanup(&mut self) -> usize {
        if self.video_frames.iter().any(Option::is_some) {
            self.video_poisoned = true;
        }
        self.video
            .iter_mut()
            .flatten()
            .map(videobulk::retry_cleanup)
            .sum()
    }

    pub fn send(&mut self, stage: &'static str, bytes: &[u8]) -> Result<(), Error> {
        let result = self
            .output
            .transfer_blocking(bytes.to_vec().into(), TIMEOUT);
        result.status.map_err(|source| Error::Transfer {
            stage,
            source,
            bytes: result.buffer[..result.actual_len].to_vec(),
        })?;
        if result.actual_len != bytes.len() {
            return Err(Error::ShortWrite {
                stage,
                actual: result.actual_len,
                expected: bytes.len(),
            });
        }
        // EP02 messages are delimited by a short packet, including an explicit
        // ZLP when an envelope ends exactly at the physical maximum packet size.
        if !bytes.is_empty() && bytes.len() % self.output.max_packet_size() == 0 {
            let completion = self
                .output
                .transfer_blocking(Vec::<u8>::new().into(), TIMEOUT);
            completion.status.map_err(|source| Error::Transfer {
                stage,
                source,
                bytes: Vec::new(),
            })?;
        }
        Ok(())
    }

    pub fn receive(&mut self, stage: &'static str) -> Result<Vec<u8>, Error> {
        self.receive_timeout(stage, TIMEOUT)
    }

    pub(crate) fn receive_timeout(
        &mut self,
        stage: &'static str,
        timeout: Duration,
    ) -> Result<Vec<u8>, Error> {
        // One USB completion, bounded above the largest observed capability block.
        let completion = self
            .input
            .transfer_blocking(Buffer::new(16 * 1024), timeout);
        let bytes = completion.buffer[..completion.actual_len].to_vec();
        completion.status.map_err(|source| Error::Transfer {
            stage,
            source,
            bytes: bytes.clone(),
        })?;
        Ok(bytes)
    }

    fn descriptor(&self, value: u16, index: u16, length: u16) -> Result<Vec<u8>, TransferError> {
        self.device
            .control_in(
                ControlIn {
                    control_type: ControlType::Standard,
                    recipient: Recipient::Device,
                    request: 6,
                    value,
                    index,
                    length,
                },
                TIMEOUT,
            )
            .wait()
    }

    /// Opens only the plaintext control session; the returned bytes are not proof
    /// of authentication, EDID availability or video readiness.
    pub fn initialize(
        &mut self,
        mut observe: impl FnMut(&str, Result<&[u8], &TransferError>),
    ) -> Result<Vec<u8>, Error> {
        let transition = self
            .device
            .control_out(
                ControlOut {
                    control_type: ControlType::Vendor,
                    recipient: Recipient::Device,
                    request: 0x24,
                    value: 3,
                    index: 0,
                    data: &[],
                },
                TIMEOUT,
            )
            .wait();
        observe("40/24 value=3", transition.as_ref().map(|_| &[][..]));
        let state = self
            .device
            .control_in(
                ControlIn {
                    control_type: ControlType::Vendor,
                    recipient: Recipient::Interface,
                    request: 0x22,
                    value: 1,
                    index: 0,
                    length: 28,
                },
                TIMEOUT,
            )
            .wait();
        observe("c1/22 value=1 interface=0", state.as_deref());
        for length in [40, self.configuration_bytes] {
            let descriptor = self.descriptor(0x0200, 0, length);
            observe("standard configuration read", descriptor.as_deref());
        }
        let [reset, channel, probe] = wire::initialization();
        self.send("init reset EP02", &reset)?;
        observe("init reset EP02", Ok(&reset));
        self.send("init channel EP02", &channel)?;
        observe("init channel EP02", Ok(&channel));
        for (value, index) in [(0x0300, 0), (0x0303, 0x0409)] {
            let descriptor = self.descriptor(value, index, 255);
            observe("standard string read", descriptor.as_deref());
        }
        self.send("init probe EP02", &probe)?;
        observe("init probe EP02", Ok(&probe));
        let response = self.receive("init response EP84")?;
        observe("init response EP84", Ok(&response));
        if response.is_empty() {
            return Err(Error::EmptyResponse);
        }
        Ok(response)
    }
}
