//! Clean-room MIT embedded `usbmuxd` server and Apple USB-TCP muxer.
//!
//! Eliminates the external `usbmuxd` system daemon requirement on Linux (and opt-in on other Unix
//! platforms via `--embedded-usbmuxd` / `PHONE_CLI_EMBEDDED_USBMUXD=1`) while plugging cleanly
//! into `lusor-ios-native` / `idevice` through `USBMUXD_SOCKET_ADDRESS`:
//! - Owner-only (`0700` dir / `0600` socket) `AF_UNIX` server speaking the standard Apple
//!   `usbmuxd` XML plist protocol (`ListDevices`, `ReadBUID`, `ReadPairRecord`, `SavePairRecord`,
//!   `DeletePairRecord`, `Listen`, `Connect` -> `Result` + raw bidirectional stream),
//! - Lockdown pair record store in owner-only `0700/0600` `~/.config/phone-cli/lockdown/` with
//!   read-only fallback to `/var/lib/lockdown/`, never logging private keys or pair record bodies,
//! - Pure-Rust `nusb` Apple USB bulk interface discovery (VID `0x05ac`, PID `0x1290..=0x12af` /
//!   `0x1901..=0x1905`, class `0xFF`, subclass `0xFE`, protocol `0x02`),
//! - Version-1 (28-byte mux+TCP header) and Version-2 (36-byte mux+TCP header) Apple USB mux
//!   framing with minimal RFC 9293 TCP-over-USB connection state machine and bounded buffers.

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::{self, Read as _};
use std::net::{SocketAddr, TcpStream as StdTcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use nusb::descriptors::TransferType;
use nusb::transfer::{Buffer, Bulk, Direction as UsbDirection, In, Out};
use nusb::{Device as UsbDevice, Endpoint, Interface as UsbInterface, MaybeFuture};
use plist::{Dictionary, Value as PlistValue};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::{mpsc, oneshot, watch, Mutex as AsyncMutex};
use uuid::Uuid;

use crate::device_aliases::write_private_file_atomic;
use crate::direct_adb::ensure_owner_only_dir;

/// Apple USB Vendor ID (`0x05ac`).
pub const APPLE_USB_VID: u16 = 0x05ac;
/// Apple USB `usbmux` interface class (`0xFF` vendor-specific).
pub const USBMUX_USB_CLASS: u8 = 0xFF;
/// Apple USB `usbmux` interface subclass (`0xFE`).
pub const USBMUX_USB_SUBCLASS: u8 = 0xFE;
/// Apple USB `usbmux` interface protocol (`0x02`).
pub const USBMUX_USB_PROTOCOL: u8 = 0x02;

/// Standard system `usbmuxd` Unix socket path.
pub const SYSTEM_USBMUXD_SOCKET: &str = "/var/run/usbmuxd";
/// Environment variable read by `idevice` / `lusor-ios-native` to locate `usbmuxd`.
pub const USBMUXD_SOCKET_ADDRESS_ENV: &str = "USBMUXD_SOCKET_ADDRESS";
/// Environment variable controlling embedded `usbmuxd` (`1` forces on, `0` disables auto-fallback).
pub const EMBEDDED_USBMUXD_ENV: &str = "PHONE_CLI_EMBEDDED_USBMUXD";

/// `usbmuxd` client-daemon protocol version (`1` = XML plist).
pub const USBMUX_PLIST_VERSION: u32 = 1;
/// `usbmuxd` message type for XML plist envelopes (`8`).
pub const USBMUX_MESSAGE_PLIST: u32 = 8;
/// `usbmuxd` message type for binary result envelopes (`1`).
pub const USBMUX_MESSAGE_RESULT: u32 = 1;

/// `usbmuxd` Result code: OK (`0`).
pub const USBMUX_RESULT_OK: u64 = 0;
/// `usbmuxd` Result code: `BadCommand` (`1`).
pub const USBMUX_RESULT_BAD_COMMAND: u64 = 1;
/// `usbmuxd` Result code: `BadDevice` / `NotFound` (`2`).
pub const USBMUX_RESULT_BAD_DEVICE: u64 = 2;
/// `usbmuxd` Result code: `ConnectionRefused` (`3`).
pub const USBMUX_RESULT_CONN_REFUSED: u64 = 3;

/// Apple USB mux protocol constant: version negotiation (`0`).
pub const MUX_PROTO_VERSION: u32 = 0;
/// Apple USB mux protocol constant: control (`1`).
pub const MUX_PROTO_CONTROL: u32 = 1;
/// Apple USB mux protocol constant: setup (`2`).
pub const MUX_PROTO_SETUP: u32 = 2;
/// Apple USB mux protocol constant: TCP-over-USB (`6`).
pub const MUX_PROTO_TCP: u32 = 6;

/// Outgoing Apple USB mux v2 header magic (`0xfeedface`).
///
/// Incoming device packets are NOT rejected if they carry another magic (for example
/// `0xfaceface` observed on some iOS builds), matching standard `usbmuxd` behavior.
pub const MUX_V2_OUTGOING_MAGIC: u32 = 0xfeed_face;

/// Fixed Apple USB mux version packet length (`20` bytes).
pub const MUX_VERSION_PACKET_LEN: usize = 20;
/// Apple USB mux version-1 header length (`8` bytes: `protocol`, `length`).
pub const MUX_V1_HEADER_LEN: usize = 8;
/// Apple USB mux version-2 header length (`16` bytes: `protocol`, `length`, `magic`, `tx_seq`, `rx_seq`).
pub const MUX_V2_HEADER_LEN: usize = 16;
/// Minimal RFC 9293 TCP header length (`20` bytes, no options).
pub const TCP_HEADER_LEN: usize = 20;
/// Combined Apple USB mux version-1 header + TCP header size (`28` bytes).
pub const MUX_V1_TCP_HEADER_LEN: usize = MUX_V1_HEADER_LEN + TCP_HEADER_LEN;
/// Combined Apple USB mux version-2 header + TCP header size (`36` bytes).
pub const MUX_V2_TCP_HEADER_LEN: usize = MUX_V2_HEADER_LEN + TCP_HEADER_LEN;

/// Maximum incoming `usbmuxd` plist packet size (`4 MiB`).
pub const MAX_USBMUX_PLIST_PACKET: usize = 4 * 1024 * 1024;
/// Maximum lockdown pair record file size read into memory (`1 MiB`).
pub const MAX_PAIR_RECORD_BYTES: usize = 1024 * 1024;
/// Maximum Apple USB mux packet size (`64 KiB + 64`).
pub const MAX_USB_MUX_PACKET_LEN: usize = 65_536 + 64;
/// Maximum payload bytes per TCP-over-USB segment (`16 KiB`).
pub const MAX_USB_TCP_SEGMENT_LEN: usize = 16 * 1024;
/// Default TCP receive window advertised to the iOS device (`65535`).
pub const DEFAULT_TCP_WINDOW: u16 = 65_535;
/// Bounded duplex stream buffer size per bridged TCP connection (`64 KiB`).
const BRIDGED_STREAM_BUF_BYTES: usize = 64 * 1024;
/// Bounded timeout for USB TCP SYN -> SYN|ACK handshake.
const USB_TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
/// Bounded probe timeout for checking system `usbmuxd` reachability.
const SYSTEM_USBMUXD_PROBE_TIMEOUT: Duration = Duration::from_millis(300);

/// TCP FIN flag (`0x01`).
pub const TCP_FLAG_FIN: u8 = 0x01;
/// TCP SYN flag (`0x02`).
pub const TCP_FLAG_SYN: u8 = 0x02;
/// TCP RST flag (`0x04`).
pub const TCP_FLAG_RST: u8 = 0x04;
/// TCP PSH flag (`0x08`).
pub const TCP_FLAG_PSH: u8 = 0x08;
/// TCP ACK flag (`0x10`).
pub const TCP_FLAG_ACK: u8 = 0x10;

/// Errors produced by the embedded `usbmuxd` server and Apple USB muxer.
#[derive(Debug, Error)]
pub enum EmbeddedUsbmuxError {
    /// Socket, filesystem, or stream I/O error.
    #[error("embedded usbmuxd I/O error: {0}")]
    Io(#[from] io::Error),
    /// USB enumeration, configuration, claim, or transfer error.
    #[error("embedded usbmuxd USB error: {0}")]
    Usb(String),
    /// Plist or wire packet framing error.
    #[error("embedded usbmuxd protocol error: {0}")]
    Protocol(String),
    /// Lockdown pair record validation or storage error.
    #[error("embedded usbmuxd lockdown error: {0}")]
    Lockdown(String),
    /// Target USB device not attached.
    #[error("embedded usbmuxd device {0} not found")]
    DeviceNotFound(u32),
    /// Target TCP port refused connection on the iOS device.
    #[error("embedded usbmuxd connection refused on port {0}")]
    ConnectionRefused(u16),
    /// Operation timed out.
    #[error("embedded usbmuxd timed out: {0}")]
    Timeout(String),
}

/// Returns `true` when `pid` is an Apple iOS/iPadOS USB Product ID (`0x1290..=0x12af` or
/// `0x1901..=0x1905`).
#[must_use]
pub const fn is_apple_ios_pid(pid: u16) -> bool {
    (pid >= 0x1290 && pid <= 0x12af) || (pid >= 0x1901 && pid <= 0x1905)
}

/// Normalizes a raw Apple USB serial string into canonical UDID formatting.
///
/// Modern 24-character hex ECID UDIDs are formatted as `XXXXXXXX-XXXXXXXXXXXXXXXX` by Apple's
/// `usbmuxd`, while 40-character legacy UDIDs are preserved verbatim.
#[must_use]
pub fn normalize_apple_usb_serial(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.len() == 24 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        format!("{}-{}", &trimmed[..8], &trimmed[8..])
    } else {
        trimmed.to_string()
    }
}

/// Negotiated Apple USB mux framing version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MuxProtocolVersion {
    /// Version 1: 8-byte mux header + 20-byte TCP header (`28` bytes total).
    V1,
    /// Version 2: 16-byte mux header (`magic`, `tx_seq`, `rx_seq`) + 20-byte TCP header (`36` bytes total).
    V2,
}

impl MuxProtocolVersion {
    /// Returns the mux header byte length (excluding TCP header).
    #[must_use]
    pub const fn header_len(self) -> usize {
        match self {
            Self::V1 => MUX_V1_HEADER_LEN,
            Self::V2 => MUX_V2_HEADER_LEN,
        }
    }

    /// Returns the combined mux + minimal TCP header length (`28` for v1, `36` for v2).
    #[must_use]
    pub const fn tcp_header_total_len(self) -> usize {
        self.header_len() + TCP_HEADER_LEN
    }
}

/// 20-byte Apple USB mux version negotiation packet (`MUX_PROTO_VERSION = 0`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MuxVersionHeader {
    /// Major protocol version (`1` or `2`).
    pub major: u32,
    /// Minor protocol version (`0`).
    pub minor: u32,
    /// Padding word (`0`).
    pub allnull: u32,
}

impl MuxVersionHeader {
    /// Encodes the 20-byte big-endian version negotiation packet.
    #[must_use]
    pub fn encode(&self) -> [u8; MUX_VERSION_PACKET_LEN] {
        let mut out = [0u8; MUX_VERSION_PACKET_LEN];
        out[0..4].copy_from_slice(&MUX_PROTO_VERSION.to_be_bytes());
        out[4..8].copy_from_slice(&20u32.to_be_bytes());
        out[8..12].copy_from_slice(&self.major.to_be_bytes());
        out[12..16].copy_from_slice(&self.minor.to_be_bytes());
        out[16..20].copy_from_slice(&self.allnull.to_be_bytes());
        out
    }

    /// Decodes a 20-byte big-endian version negotiation packet.
    ///
    /// # Errors
    ///
    /// Returns [`EmbeddedUsbmuxError::Protocol`] on bad protocol ID or length.
    pub fn decode(bytes: &[u8]) -> Result<Self, EmbeddedUsbmuxError> {
        if bytes.len() < MUX_VERSION_PACKET_LEN {
            return Err(EmbeddedUsbmuxError::Protocol(format!(
                "truncated USB mux version packet: got {} bytes, need {MUX_VERSION_PACKET_LEN}",
                bytes.len()
            )));
        }
        let protocol = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let length = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
        if protocol != MUX_PROTO_VERSION {
            return Err(EmbeddedUsbmuxError::Protocol(format!(
                "expected MUX_PROTO_VERSION (0), got {protocol}"
            )));
        }
        if length < MUX_VERSION_PACKET_LEN || length > bytes.len() {
            return Err(EmbeddedUsbmuxError::Protocol(format!(
                "invalid USB mux version packet length {length}"
            )));
        }
        let major = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        let minor = u32::from_be_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
        let allnull = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        Ok(Self {
            major,
            minor,
            allnull,
        })
    }
}

/// Minimal RFC 9293 20-byte TCP header carried inside Apple USB mux `MUX_PROTO_TCP` packets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MuxTcpHeader {
    /// Host-side ephemeral TCP port (or device source port on incoming packets).
    pub src_port: u16,
    /// Device-side destination TCP port (or host port on incoming packets).
    pub dst_port: u16,
    /// TCP sequence number.
    pub seq: u32,
    /// TCP acknowledgment number.
    pub ack: u32,
    /// TCP header length in 32-bit words (typically `5` = 20 bytes).
    pub data_offset_words: u8,
    /// TCP control flags (`SYN`, `ACK`, `FIN`, `RST`, `PSH`).
    pub flags: u8,
    /// Advertised TCP receive window.
    pub window: u16,
}

impl MuxTcpHeader {
    /// Creates a minimal 20-byte TCP header (`data_offset_words = 5`).
    #[must_use]
    pub const fn new(
        src_port: u16,
        dst_port: u16,
        seq: u32,
        ack: u32,
        flags: u8,
        window: u16,
    ) -> Self {
        Self {
            src_port,
            dst_port,
            seq,
            ack,
            data_offset_words: 5,
            flags,
            window,
        }
    }

    /// Encodes the 20-byte big-endian TCP header (checksum and urgent pointer zeroed per Apple USB mux).
    #[must_use]
    pub fn encode(&self) -> [u8; TCP_HEADER_LEN] {
        let mut out = [0u8; TCP_HEADER_LEN];
        out[0..2].copy_from_slice(&self.src_port.to_be_bytes());
        out[2..4].copy_from_slice(&self.dst_port.to_be_bytes());
        out[4..8].copy_from_slice(&self.seq.to_be_bytes());
        out[8..12].copy_from_slice(&self.ack.to_be_bytes());
        out[12] = (self.data_offset_words & 0x0F) << 4;
        out[13] = self.flags;
        out[14..16].copy_from_slice(&self.window.to_be_bytes());
        // Bytes 16..20 (checksum, urgent pointer) remain 0 over USB.
        out
    }

    /// Decodes a TCP header from `bytes` (at least 20 bytes) and returns `(header, header_byte_len)`.
    ///
    /// # Errors
    ///
    /// Returns [`EmbeddedUsbmuxError::Protocol`] if truncated or `data_offset_words < 5`.
    pub fn decode(bytes: &[u8]) -> Result<(Self, usize), EmbeddedUsbmuxError> {
        if bytes.len() < TCP_HEADER_LEN {
            return Err(EmbeddedUsbmuxError::Protocol(format!(
                "truncated USB-TCP header: got {} bytes, need {TCP_HEADER_LEN}",
                bytes.len()
            )));
        }
        let src_port = u16::from_be_bytes([bytes[0], bytes[1]]);
        let dst_port = u16::from_be_bytes([bytes[2], bytes[3]]);
        let seq = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        let ack = u32::from_be_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        let data_offset_words = bytes[12] >> 4;
        let hdr_len = usize::from(data_offset_words) * 4;
        if hdr_len < TCP_HEADER_LEN || hdr_len > bytes.len() {
            return Err(EmbeddedUsbmuxError::Protocol(format!(
                "invalid USB-TCP header data offset {data_offset_words} ({hdr_len} bytes, packet has {})",
                bytes.len()
            )));
        }
        let flags = bytes[13];
        let window = u16::from_be_bytes([bytes[14], bytes[15]]);
        Ok((
            Self {
                src_port,
                dst_port,
                seq,
                ack,
                data_offset_words,
                flags,
                window,
            },
            hdr_len,
        ))
    }
}

/// Decoded Apple USB mux frame (v1 or v2).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MuxUsbFrame {
    /// Protocol version handshake packet (`MUX_PROTO_VERSION = 0`).
    Version(MuxVersionHeader),
    /// TCP-over-USB packet (`MUX_PROTO_TCP = 6`).
    Tcp {
        /// Framing version (`V1` = 28-byte header, `V2` = 36-byte header).
        version: MuxProtocolVersion,
        /// Transmit packet sequence counter (v2; 0 for v1).
        tx_seq: u16,
        /// Receive packet sequence counter (v2; 0 for v1).
        rx_seq: u16,
        /// Embedded RFC 9293 TCP header.
        tcp: MuxTcpHeader,
        /// TCP segment payload bytes.
        payload: Vec<u8>,
    },
    /// Non-TCP mux packet (control/setup).
    Other {
        /// Mux protocol identifier (`1` = control, `2` = setup, ...).
        protocol: u32,
        /// Framing version.
        version: MuxProtocolVersion,
        /// Transmit packet sequence counter.
        tx_seq: u16,
        /// Receive packet sequence counter.
        rx_seq: u16,
        /// Raw payload bytes after the mux header.
        payload: Vec<u8>,
    },
}

impl MuxUsbFrame {
    /// Encodes a `MUX_PROTO_TCP` frame using either v1 (28-byte header) or v2 (36-byte header).
    ///
    /// # Errors
    ///
    /// Returns [`EmbeddedUsbmuxError::Protocol`] if total length exceeds [`MAX_USB_MUX_PACKET_LEN`].
    pub fn encode_tcp(
        version: MuxProtocolVersion,
        tx_seq: u16,
        rx_seq: u16,
        tcp: MuxTcpHeader,
        payload: &[u8],
    ) -> Result<Vec<u8>, EmbeddedUsbmuxError> {
        let total = version.tcp_header_total_len() + payload.len();
        if total > MAX_USB_MUX_PACKET_LEN {
            return Err(EmbeddedUsbmuxError::Protocol(format!(
                "USB mux TCP packet length {total} exceeds {MAX_USB_MUX_PACKET_LEN}-byte limit"
            )));
        }
        let total_u32 = u32::try_from(total)
            .map_err(|_| EmbeddedUsbmuxError::Protocol("USB mux length overflow".to_string()))?;
        let mut out = Vec::with_capacity(total);
        out.extend_from_slice(&MUX_PROTO_TCP.to_be_bytes());
        out.extend_from_slice(&total_u32.to_be_bytes());
        if version == MuxProtocolVersion::V2 {
            out.extend_from_slice(&MUX_V2_OUTGOING_MAGIC.to_be_bytes());
            out.extend_from_slice(&tx_seq.to_be_bytes());
            out.extend_from_slice(&rx_seq.to_be_bytes());
        }
        out.extend_from_slice(&tcp.encode());
        out.extend_from_slice(payload);
        Ok(out)
    }

    /// Decodes one Apple USB mux frame from `bytes` under `version`.
    ///
    /// For `MUX_PROTO_VERSION` packets, always decodes the 20-byte version header regardless of
    /// `version`. For v2 non-version packets, `magic` is deliberately not compared against
    /// `0xfeedface` because iOS devices may send other values such as `0xfaceface`.
    ///
    /// # Errors
    ///
    /// Returns [`EmbeddedUsbmuxError::Protocol`] on truncation or invalid length.
    pub fn decode(bytes: &[u8], version: MuxProtocolVersion) -> Result<Self, EmbeddedUsbmuxError> {
        if bytes.len() < MUX_V1_HEADER_LEN {
            return Err(EmbeddedUsbmuxError::Protocol(format!(
                "truncated USB mux frame: {} bytes",
                bytes.len()
            )));
        }
        let protocol = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let length = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]) as usize;
        if !(MUX_V1_HEADER_LEN..=MAX_USB_MUX_PACKET_LEN).contains(&length) || length > bytes.len() {
            return Err(EmbeddedUsbmuxError::Protocol(format!(
                "invalid USB mux frame length {length} (buffer {})",
                bytes.len()
            )));
        }
        if protocol == MUX_PROTO_VERSION {
            return Ok(Self::Version(MuxVersionHeader::decode(&bytes[..length])?));
        }

        let mux_hdr_len = version.header_len();
        if length < mux_hdr_len {
            return Err(EmbeddedUsbmuxError::Protocol(format!(
                "USB mux frame length {length} smaller than {mux_hdr_len}-byte header"
            )));
        }
        let (tx_seq, rx_seq) = if version == MuxProtocolVersion::V2 {
            (
                u16::from_be_bytes([bytes[12], bytes[13]]),
                u16::from_be_bytes([bytes[14], bytes[15]]),
            )
        } else {
            (0, 0)
        };

        let body = &bytes[mux_hdr_len..length];
        if protocol == MUX_PROTO_TCP {
            let (tcp, tcp_hdr_len) = MuxTcpHeader::decode(body)?;
            return Ok(Self::Tcp {
                version,
                tx_seq,
                rx_seq,
                tcp,
                payload: body[tcp_hdr_len..].to_vec(),
            });
        }
        Ok(Self::Other {
            protocol,
            version,
            tx_seq,
            rx_seq,
            payload: body.to_vec(),
        })
    }
}

/// Discovered USB Apple iOS device exposed by the embedded `usbmuxd` server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppleUsbDeviceInfo {
    /// Assigned `usbmuxd` numeric `DeviceID` (`>= 1`).
    pub device_id: u32,
    /// Canonical device UDID (`SerialNumber`).
    pub serial_number: String,
    /// USB Vendor ID (`0x05ac`).
    pub vendor_id: u16,
    /// USB Product ID (`0x1290..=0x12af` or `0x1901..=0x1905`).
    pub product_id: u16,
    /// Synthetic USB `LocationID` (`(bus << 16) | addr`).
    pub location_id: u32,
    /// OS bus identifier string.
    pub bus_id: String,
    /// USB device address.
    pub device_address: u8,
}

impl AppleUsbDeviceInfo {
    /// Builds the `usbmuxd` plist `Properties` dictionary matching `idevice`'s `ListDevices` parser.
    #[must_use]
    pub fn to_properties_plist(&self) -> Dictionary {
        let mut props = Dictionary::new();
        props.insert("ConnectionType".into(), PlistValue::String("USB".into()));
        props.insert(
            "DeviceID".into(),
            PlistValue::from(u64::from(self.device_id)),
        );
        props.insert(
            "LocationID".into(),
            PlistValue::from(u64::from(self.location_id)),
        );
        props.insert(
            "ProductID".into(),
            PlistValue::from(u64::from(self.product_id)),
        );
        props.insert(
            "SerialNumber".into(),
            PlistValue::String(self.serial_number.clone()),
        );
        props
    }

    /// Builds a `DeviceList` entry dictionary (`DeviceID`, `MessageType = "Attached"`, `Properties`).
    #[must_use]
    pub fn to_list_entry_plist(&self) -> PlistValue {
        let mut entry = Dictionary::new();
        entry.insert(
            "DeviceID".into(),
            PlistValue::from(u64::from(self.device_id)),
        );
        entry.insert("MessageType".into(), PlistValue::String("Attached".into()));
        entry.insert(
            "Properties".into(),
            PlistValue::Dictionary(self.to_properties_plist()),
        );
        PlistValue::Dictionary(entry)
    }
}

/// Enumerates attached Apple iOS devices over USB via `nusb` (VID `0x05ac`, iOS PIDs).
///
/// # Errors
///
/// Returns [`EmbeddedUsbmuxError::Usb`] if OS USB enumeration fails.
pub fn list_apple_usb_devices() -> Result<Vec<AppleUsbDeviceInfo>, EmbeddedUsbmuxError> {
    let devices = nusb::list_devices()
        .wait()
        .map_err(|err| EmbeddedUsbmuxError::Usb(format!("USB enumeration failed: {err}")))?;
    let mut found = Vec::new();
    let mut next_id = 1u32;
    for info in devices {
        if info.vendor_id() != APPLE_USB_VID || !is_apple_ios_pid(info.product_id()) {
            continue;
        }
        let serial_raw = info
            .serial_number()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map_or_else(
                || {
                    format!(
                        "apple-{:04x}-{}-{}",
                        info.product_id(),
                        info.bus_id(),
                        info.device_address()
                    )
                },
                ToString::to_string,
            );
        let serial_number = normalize_apple_usb_serial(&serial_raw);
        let bus_num: u32 = info.bus_id().parse().unwrap_or(0);
        let location_id = (bus_num << 16) | u32::from(info.device_address());
        found.push(AppleUsbDeviceInfo {
            device_id: next_id,
            serial_number,
            vendor_id: info.vendor_id(),
            product_id: info.product_id(),
            location_id,
            bus_id: info.bus_id().to_string(),
            device_address: info.device_address(),
        });
        next_id = next_id.saturating_add(1);
    }
    Ok(found)
}

/// Async bulk packet transport abstraction for [`UsbTcpMuxEngine`].
///
/// Implemented by [`NusbAppleUsbLink`] for real Apple iOS hardware and by mock links in tests.
pub trait UsbMuxBulkLink: Send + Sync {
    /// Sends one raw Apple USB mux frame over the bulk OUT endpoint.
    fn send_frame(
        &self,
        frame: Vec<u8>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), EmbeddedUsbmuxError>> + Send + '_>,
    >;

    /// Receives the next raw Apple USB mux frame from the bulk IN endpoint.
    fn recv_frame(
        &self,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<u8>, EmbeddedUsbmuxError>> + Send + '_>,
    >;
}

/// Real `nusb` bulk IN/OUT link to an Apple USB device's `usbmux` interface (`0xFF/0xFE/0x02`).
pub struct NusbAppleUsbLink {
    _device: UsbDevice,
    _interface: UsbInterface,
    ep_in: AsyncMutex<Endpoint<Bulk, In>>,
    ep_out: AsyncMutex<Endpoint<Bulk, Out>>,
    rx_accum: AsyncMutex<Vec<u8>>,
}

impl NusbAppleUsbLink {
    /// Opens the Apple USB device matching `serial_number`, switches to the configuration exposing
    /// the `usbmux` interface (`0xFF/0xFE/0x02`) if needed, claims it, and opens its bulk endpoints.
    ///
    /// # Errors
    ///
    /// Returns [`EmbeddedUsbmuxError::Usb`] if the device or `usbmux` interface cannot be claimed.
    pub async fn open_by_serial(serial_number: &str) -> Result<Self, EmbeddedUsbmuxError> {
        let devices = nusb::list_devices()
            .await
            .map_err(|err| EmbeddedUsbmuxError::Usb(format!("USB enumeration failed: {err}")))?;
        let target_info = devices
            .into_iter()
            .find(|info| {
                if info.vendor_id() != APPLE_USB_VID || !is_apple_ios_pid(info.product_id()) {
                    return false;
                }
                let raw = info.serial_number().unwrap_or_default();
                normalize_apple_usb_serial(raw).eq_ignore_ascii_case(serial_number)
                    || raw.eq_ignore_ascii_case(serial_number)
            })
            .ok_or_else(|| {
                EmbeddedUsbmuxError::Usb(format!(
                    "Apple USB device \"{serial_number}\" is no longer attached"
                ))
            })?;

        let device = target_info.open().await.map_err(|err| {
            EmbeddedUsbmuxError::Usb(format!(
                "failed to open Apple USB device \"{serial_number}\": {err}"
            ))
        })?;

        let (config_val, intf_num, bulk_in, bulk_out) =
            find_apple_usbmux_config_and_endpoints(&device).ok_or_else(|| {
                EmbeddedUsbmuxError::Usb(format!(
                    "Apple USB device \"{serial_number}\" does not expose usbmux interface 0xFF/0xFE/0x02"
                ))
            })?;

        let active_cfg = device
            .active_configuration()
            .ok()
            .map(|c| c.configuration_value());
        if active_cfg != Some(config_val) {
            device.set_configuration(config_val).await.map_err(|err| {
                EmbeddedUsbmuxError::Usb(format!(
                    "failed to select USB configuration {config_val} for \"{serial_number}\": {err}"
                ))
            })?;
        }

        let interface = match device.detach_and_claim_interface(intf_num).await {
            Ok(i) => i,
            Err(_) => device.claim_interface(intf_num).await.map_err(|err| {
                EmbeddedUsbmuxError::Usb(format!(
                    "failed to claim Apple usbmux interface {intf_num}: {err}"
                ))
            })?,
        };

        let ep_in = interface.endpoint::<Bulk, In>(bulk_in).map_err(|err| {
            EmbeddedUsbmuxError::Usb(format!("failed to open bulk IN 0x{bulk_in:02x}: {err}"))
        })?;
        let ep_out = interface.endpoint::<Bulk, Out>(bulk_out).map_err(|err| {
            EmbeddedUsbmuxError::Usb(format!("failed to open bulk OUT 0x{bulk_out:02x}: {err}"))
        })?;

        Ok(Self {
            _device: device,
            _interface: interface,
            ep_in: AsyncMutex::new(ep_in),
            ep_out: AsyncMutex::new(ep_out),
            rx_accum: AsyncMutex::new(Vec::new()),
        })
    }
}

fn find_apple_usbmux_config_and_endpoints(device: &UsbDevice) -> Option<(u8, u8, u8, u8)> {
    let mut best: Option<(u8, u8, u8, u8)> = None;
    for cfg in device.configurations() {
        for alt in cfg.interface_alt_settings() {
            if alt.class() == USBMUX_USB_CLASS
                && alt.subclass() == USBMUX_USB_SUBCLASS
                && alt.protocol() == USBMUX_USB_PROTOCOL
            {
                let mut ep_in: Option<u8> = None;
                let mut ep_out: Option<u8> = None;
                for ep in alt.endpoints() {
                    if ep.transfer_type() != TransferType::Bulk {
                        continue;
                    }
                    match ep.direction() {
                        UsbDirection::In if ep_in.is_none() => ep_in = Some(ep.address()),
                        UsbDirection::Out if ep_out.is_none() => ep_out = Some(ep.address()),
                        _ => {}
                    }
                }
                if let (Some(in_addr), Some(out_addr)) = (ep_in, ep_out) {
                    // Prefer the highest configuration value (Apple composite PTP+usbmux config).
                    best = Some((
                        cfg.configuration_value(),
                        alt.interface_number(),
                        in_addr,
                        out_addr,
                    ));
                }
            }
        }
    }
    best
}

impl UsbMuxBulkLink for NusbAppleUsbLink {
    fn send_frame(
        &self,
        frame: Vec<u8>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), EmbeddedUsbmuxError>> + Send + '_>,
    > {
        Box::pin(async move {
            let mut ep_out = self.ep_out.lock().await;
            let mps = ep_out.max_packet_size().max(64);
            let len = frame.len();
            ep_out.submit(Buffer::from(frame));
            ep_out
                .next_complete()
                .await
                .into_result()
                .map_err(|err| EmbeddedUsbmuxError::Usb(format!("USB mux OUT failed: {err}")))?;
            if len > 0 && len.is_multiple_of(mps) {
                ep_out.submit(Buffer::from(Vec::<u8>::new()));
                ep_out.next_complete().await.into_result().map_err(|err| {
                    EmbeddedUsbmuxError::Usb(format!("USB mux ZLP failed: {err}"))
                })?;
            }
            Ok(())
        })
    }

    fn recv_frame(
        &self,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<Vec<u8>, EmbeddedUsbmuxError>> + Send + '_>,
    > {
        Box::pin(async move {
            let mut accum = self.rx_accum.lock().await;
            let mut ep_in = self.ep_in.lock().await;
            let mps = ep_in.max_packet_size().max(64);
            let read_chunk = (16usize * 1024).div_ceil(mps) * mps;

            loop {
                if accum.len() >= MUX_V1_HEADER_LEN {
                    let pkt_len =
                        u32::from_be_bytes([accum[4], accum[5], accum[6], accum[7]]) as usize;
                    if !(MUX_V1_HEADER_LEN..=MAX_USB_MUX_PACKET_LEN).contains(&pkt_len) {
                        accum.clear();
                        return Err(EmbeddedUsbmuxError::Protocol(format!(
                            "corrupt USB mux length {pkt_len}"
                        )));
                    }
                    if accum.len() >= pkt_len {
                        let frame: Vec<u8> = accum.drain(..pkt_len).collect();
                        return Ok(frame);
                    }
                }
                ep_in.submit(Buffer::new(read_chunk));
                let buf =
                    ep_in.next_complete().await.into_result().map_err(|err| {
                        EmbeddedUsbmuxError::Usb(format!("USB mux IN failed: {err}"))
                    })?;
                if !buf.is_empty() {
                    if accum.len().saturating_add(buf.len()) > MAX_USB_MUX_PACKET_LEN * 2 {
                        accum.clear();
                        return Err(EmbeddedUsbmuxError::Protocol(
                            "USB mux receive buffer exceeded limit".to_string(),
                        ));
                    }
                    accum.extend_from_slice(&buf);
                }
            }
        })
    }
}

enum TcpConnState {
    SynSent {
        reply_tx: Option<oneshot::Sender<Result<DuplexStream, EmbeddedUsbmuxError>>>,
        device_port: u16,
        tx_seq: u32,
    },
    Established {
        device_port: u16,
        tx_seq: u32,
        rx_seq: u32,
        peer_window: u16,
        to_client: mpsc::Sender<Vec<u8>>,
    },
}

struct UsbTcpMuxShared {
    link: Arc<dyn UsbMuxBulkLink>,
    version: MuxProtocolVersion,
    tx_pkt_seq: u16,
    rx_pkt_seq: u16,
    next_host_port: u16,
    conns: HashMap<u16, TcpConnState>,
}

impl UsbTcpMuxShared {
    fn alloc_host_port(&mut self) -> Option<u16> {
        for _ in 0..=u16::MAX {
            let candidate = self.next_host_port;
            self.next_host_port = self.next_host_port.wrapping_add(1).max(1024);
            if candidate >= 1024 && !self.conns.contains_key(&candidate) {
                return Some(candidate);
            }
        }
        None
    }

    fn next_tx_pkt_seq(&mut self) -> (u16, u16) {
        let tx = self.tx_pkt_seq;
        self.tx_pkt_seq = self.tx_pkt_seq.wrapping_add(1);
        (tx, self.rx_pkt_seq)
    }
}

/// Multiplexed Apple USB-TCP connection engine managing virtual TCP connections over one USB link.
pub struct UsbTcpMuxEngine {
    shared: Arc<AsyncMutex<UsbTcpMuxShared>>,
    shutdown_tx: watch::Sender<bool>,
    rx_task: tokio::task::JoinHandle<()>,
}

impl UsbTcpMuxEngine {
    /// Negotiates the Apple USB mux protocol version (v2 preferred, v1 fallback) and starts the
    /// background USB RX dispatcher loop.
    ///
    /// # Errors
    ///
    /// Returns [`EmbeddedUsbmuxError`] if version negotiation fails or times out.
    pub async fn start(link: Arc<dyn UsbMuxBulkLink>) -> Result<Self, EmbeddedUsbmuxError> {
        let version_req = MuxVersionHeader {
            major: 2,
            minor: 0,
            allnull: 0,
        };
        link.send_frame(version_req.encode().to_vec()).await?;
        let reply_raw = tokio::time::timeout(USB_TCP_CONNECT_TIMEOUT, link.recv_frame())
            .await
            .map_err(|_| {
                EmbeddedUsbmuxError::Timeout(
                    "timed out waiting for Apple USB mux version reply".to_string(),
                )
            })??;
        let reply = MuxVersionHeader::decode(&reply_raw)?;
        let negotiated = match reply.major {
            2 => MuxProtocolVersion::V2,
            1 => MuxProtocolVersion::V1,
            other => {
                return Err(EmbeddedUsbmuxError::Protocol(format!(
                    "unsupported Apple USB mux protocol major version {other}"
                )));
            }
        };

        let shared = Arc::new(AsyncMutex::new(UsbTcpMuxShared {
            link: Arc::clone(&link),
            version: negotiated,
            tx_pkt_seq: 0,
            rx_pkt_seq: 0,
            next_host_port: 1024,
            conns: HashMap::new(),
        }));
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let shared_rx = Arc::clone(&shared);

        let rx_task = tokio::spawn(async move {
            loop {
                let raw = tokio::select! {
                    biased;
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                        continue;
                    }
                    res = link.recv_frame() => match res {
                        Ok(frame) => frame,
                        Err(_) => break,
                    }
                };
                if handle_incoming_usb_frame(&shared_rx, &raw).await.is_err() {
                    break;
                }
            }
            // Fail any pending SYN handshakes and close active streams cleanly on USB teardown.
            let mut guard = shared_rx.lock().await;
            for (_, state) in guard.conns.drain() {
                if let TcpConnState::SynSent { mut reply_tx, .. } = state {
                    if let Some(tx) = reply_tx.take() {
                        let _ = tx.send(Err(EmbeddedUsbmuxError::Usb(
                            "USB device disconnected".to_string(),
                        )));
                    }
                }
            }
        });

        Ok(Self {
            shared,
            shutdown_tx,
            rx_task,
        })
    }

    /// Returns the negotiated [`MuxProtocolVersion`] (`V1` or `V2`).
    pub async fn version(&self) -> MuxProtocolVersion {
        self.shared.lock().await.version
    }

    /// Opens a virtual TCP-over-USB connection to `device_port` on the iOS device and returns a
    /// bridged bidirectional [`DuplexStream`].
    ///
    /// # Errors
    ///
    /// Returns [`EmbeddedUsbmuxError::ConnectionRefused`] if the device sends `RST`, or
    /// [`EmbeddedUsbmuxError::Timeout`] / [`EmbeddedUsbmuxError::Usb`] on failure.
    pub async fn connect_port(
        &self,
        device_port: u16,
    ) -> Result<DuplexStream, EmbeddedUsbmuxError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        let (host_port, syn_frame, link) = {
            let mut guard = self.shared.lock().await;
            let host_port = guard.alloc_host_port().ok_or_else(|| {
                EmbeddedUsbmuxError::Protocol("exhausted ephemeral USB-TCP host ports".to_string())
            })?;
            let (tx_pkt, rx_pkt) = guard.next_tx_pkt_seq();
            let initial_seq = 1u32;
            let syn_tcp = MuxTcpHeader::new(
                host_port,
                device_port,
                initial_seq,
                0,
                TCP_FLAG_SYN,
                DEFAULT_TCP_WINDOW,
            );
            let frame = MuxUsbFrame::encode_tcp(guard.version, tx_pkt, rx_pkt, syn_tcp, &[])?;
            guard.conns.insert(
                host_port,
                TcpConnState::SynSent {
                    reply_tx: Some(reply_tx),
                    device_port,
                    tx_seq: initial_seq.wrapping_add(1),
                },
            );
            (host_port, frame, Arc::clone(&guard.link))
        };

        if let Err(err) = link.send_frame(syn_frame).await {
            self.shared.lock().await.conns.remove(&host_port);
            return Err(err);
        }

        match tokio::time::timeout(USB_TCP_CONNECT_TIMEOUT, reply_rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => {
                self.shared.lock().await.conns.remove(&host_port);
                Err(EmbeddedUsbmuxError::ConnectionRefused(device_port))
            }
            Err(_) => {
                self.shared.lock().await.conns.remove(&host_port);
                Err(EmbeddedUsbmuxError::Timeout(format!(
                    "TCP-over-USB SYN to port {device_port} timed out"
                )))
            }
        }
    }

    /// Gracefully stops the background USB RX loop.
    pub fn shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
        self.rx_task.abort();
    }
}

impl Drop for UsbTcpMuxEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[allow(clippy::too_many_lines)]
async fn handle_incoming_usb_frame(
    shared: &Arc<AsyncMutex<UsbTcpMuxShared>>,
    raw: &[u8],
) -> Result<(), EmbeddedUsbmuxError> {
    let version = shared.lock().await.version;
    let Ok(frame) = MuxUsbFrame::decode(raw, version) else {
        return Ok(());
    };
    let MuxUsbFrame::Tcp {
        tx_seq: dev_pkt_seq,
        tcp,
        payload,
        ..
    } = frame
    else {
        return Ok(());
    };

    let host_port = tcp.dst_port;
    let mut outbound_frame: Option<(Arc<dyn UsbMuxBulkLink>, Vec<u8>)> = None;
    let mut deliver_payload: Option<(mpsc::Sender<Vec<u8>>, Vec<u8>)> = None;
    let mut spawn_bridge: Option<(DuplexStream, mpsc::Receiver<Vec<u8>>, u16, u16)> = None;

    {
        let mut guard = shared.lock().await;
        guard.rx_pkt_seq = dev_pkt_seq;
        let version = guard.version;
        let link = Arc::clone(&guard.link);

        if tcp.flags & TCP_FLAG_RST != 0 {
            if let Some(TcpConnState::SynSent {
                mut reply_tx,
                device_port,
                ..
            }) = guard.conns.remove(&host_port)
            {
                if let Some(tx) = reply_tx.take() {
                    let _ = tx.send(Err(EmbeddedUsbmuxError::ConnectionRefused(device_port)));
                }
            }
            return Ok(());
        }

        let Some(entry) = guard.conns.get_mut(&host_port) else {
            return Ok(());
        };

        match entry {
            TcpConnState::SynSent {
                reply_tx,
                device_port,
                tx_seq,
            } => {
                if (tcp.flags & (TCP_FLAG_SYN | TCP_FLAG_ACK)) == (TCP_FLAG_SYN | TCP_FLAG_ACK) {
                    let dev_port = *device_port;
                    let our_seq = *tx_seq;
                    let our_ack = tcp.seq.wrapping_add(1);
                    let peer_win = tcp.window.max(1024);
                    let waiter = reply_tx.take();

                    let (client_end, mux_end) = tokio::io::duplex(BRIDGED_STREAM_BUF_BYTES);
                    let (to_client_tx, to_client_rx) = mpsc::channel::<Vec<u8>>(32);

                    *entry = TcpConnState::Established {
                        device_port: dev_port,
                        tx_seq: our_seq,
                        rx_seq: our_ack,
                        peer_window: peer_win,
                        to_client: to_client_tx,
                    };

                    let (tx_pkt, rx_pkt) = guard.next_tx_pkt_seq();
                    let ack_hdr = MuxTcpHeader::new(
                        host_port,
                        dev_port,
                        our_seq,
                        our_ack,
                        TCP_FLAG_ACK,
                        DEFAULT_TCP_WINDOW,
                    );
                    if let Ok(encoded) =
                        MuxUsbFrame::encode_tcp(version, tx_pkt, rx_pkt, ack_hdr, &[])
                    {
                        outbound_frame = Some((link, encoded));
                    }
                    if let Some(tx) = waiter {
                        let _ = tx.send(Ok(client_end));
                    }
                    spawn_bridge = Some((mux_end, to_client_rx, host_port, dev_port));
                }
            }
            TcpConnState::Established {
                device_port,
                tx_seq,
                rx_seq,
                peer_window,
                to_client,
            } => {
                *peer_window = tcp.window.max(1024);
                let mut should_ack = false;
                let mut should_close = false;
                let dev_port = *device_port;
                let our_seq = *tx_seq;

                if !payload.is_empty() {
                    let payload_len_u32 = u32::try_from(payload.len()).unwrap_or(0);
                    *rx_seq = rx_seq.wrapping_add(payload_len_u32);
                    should_ack = true;
                    deliver_payload = Some((to_client.clone(), payload));
                }
                if tcp.flags & TCP_FLAG_FIN != 0 {
                    *rx_seq = rx_seq.wrapping_add(1);
                    should_ack = true;
                    should_close = true;
                }
                let our_ack = *rx_seq;
                if should_close {
                    guard.conns.remove(&host_port);
                }
                if should_ack {
                    let (tx_pkt, rx_pkt) = guard.next_tx_pkt_seq();
                    let flags = if should_close {
                        TCP_FLAG_FIN | TCP_FLAG_ACK
                    } else {
                        TCP_FLAG_ACK
                    };
                    let ack_hdr = MuxTcpHeader::new(
                        host_port,
                        dev_port,
                        our_seq,
                        our_ack,
                        flags,
                        DEFAULT_TCP_WINDOW,
                    );
                    if let Ok(encoded) =
                        MuxUsbFrame::encode_tcp(version, tx_pkt, rx_pkt, ack_hdr, &[])
                    {
                        outbound_frame = Some((link, encoded));
                    }
                }
            }
        }
    }

    if let Some((link, frame_bytes)) = outbound_frame {
        let _ = link.send_frame(frame_bytes).await;
    }
    if let Some((tx, bytes)) = deliver_payload {
        let _ = tx.send(bytes).await;
    }
    if let Some((mux_end, mut to_client_rx, host_port, dev_port)) = spawn_bridge {
        let (mut mux_reader, mut mux_writer) = tokio::io::split(mux_end);
        let shared_tx = Arc::clone(shared);

        tokio::spawn(async move {
            while let Some(chunk) = to_client_rx.recv().await {
                if mux_writer.write_all(&chunk).await.is_err() {
                    break;
                }
            }
            let _ = mux_writer.shutdown().await;
        });

        tokio::spawn(async move {
            let mut buf = vec![0u8; MAX_USB_TCP_SEGMENT_LEN];
            loop {
                match mux_reader.read(&mut buf).await {
                    Ok(0) | Err(_) => {
                        send_tcp_fin(&shared_tx, host_port, dev_port).await;
                        break;
                    }
                    Ok(n) => {
                        let send_res =
                            send_tcp_data(&shared_tx, host_port, dev_port, &buf[..n]).await;
                        if send_res.is_err() {
                            break;
                        }
                    }
                }
            }
        });
    }
    Ok(())
}

async fn send_tcp_data(
    shared: &Arc<AsyncMutex<UsbTcpMuxShared>>,
    host_port: u16,
    dev_port: u16,
    data: &[u8],
) -> Result<(), EmbeddedUsbmuxError> {
    let (link, frame) = {
        let mut guard = shared.lock().await;
        let version = guard.version;
        let link = Arc::clone(&guard.link);
        let Some(TcpConnState::Established { tx_seq, rx_seq, .. }) =
            guard.conns.get_mut(&host_port)
        else {
            return Err(EmbeddedUsbmuxError::Protocol(
                "USB-TCP connection closed".to_string(),
            ));
        };
        let seq = *tx_seq;
        let ack = *rx_seq;
        let len_u32 = u32::try_from(data.len()).unwrap_or(0);
        *tx_seq = tx_seq.wrapping_add(len_u32);
        let (tx_pkt, rx_pkt) = guard.next_tx_pkt_seq();
        let hdr = MuxTcpHeader::new(
            host_port,
            dev_port,
            seq,
            ack,
            TCP_FLAG_PSH | TCP_FLAG_ACK,
            DEFAULT_TCP_WINDOW,
        );
        let encoded = MuxUsbFrame::encode_tcp(version, tx_pkt, rx_pkt, hdr, data)?;
        (link, encoded)
    };
    link.send_frame(frame).await
}

async fn send_tcp_fin(shared: &Arc<AsyncMutex<UsbTcpMuxShared>>, host_port: u16, dev_port: u16) {
    let outbound = {
        let mut guard = shared.lock().await;
        let version = guard.version;
        let link = Arc::clone(&guard.link);
        if let Some(TcpConnState::Established { tx_seq, rx_seq, .. }) =
            guard.conns.remove(&host_port)
        {
            let (tx_pkt, rx_pkt) = guard.next_tx_pkt_seq();
            let hdr = MuxTcpHeader::new(
                host_port,
                dev_port,
                tx_seq,
                rx_seq,
                TCP_FLAG_FIN | TCP_FLAG_ACK,
                DEFAULT_TCP_WINDOW,
            );
            MuxUsbFrame::encode_tcp(version, tx_pkt, rx_pkt, hdr, &[])
                .ok()
                .map(|frame| (link, frame))
        } else {
            None
        }
    };
    if let Some((link, frame)) = outbound {
        let _ = link.send_frame(frame).await;
    }
}

/// Manages lockdown pair records and host BUID storage without logging sensitive key material.
#[derive(Debug, Clone)]
pub struct LockdownPairStore {
    user_dir: PathBuf,
    system_readonly_dir: PathBuf,
}

impl LockdownPairStore {
    /// Creates a store rooted at `user_dir` (writable, `0700`) with read-only fallback
    /// `system_readonly_dir` (standard `/var/lib/lockdown`).
    #[must_use]
    pub fn new(user_dir: PathBuf, system_readonly_dir: PathBuf) -> Self {
        Self {
            user_dir,
            system_readonly_dir,
        }
    }

    /// Creates the default store at `~/.config/phone-cli/lockdown/` with `/var/lib/lockdown` fallback.
    #[must_use]
    pub fn default_store() -> Self {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .or_else(|| std::env::var_os("USERPROFILE"))
                    .map(|h| PathBuf::from(h).join(".config"))
            })
            .unwrap_or_else(|| std::env::temp_dir().join("phone-cli-config"));
        Self::new(
            base.join("phone-cli").join("lockdown"),
            PathBuf::from("/var/lib/lockdown"),
        )
    }

    /// Returns the user-owned lockdown directory path.
    #[must_use]
    pub fn user_dir(&self) -> &Path {
        &self.user_dir
    }

    /// Validates a `PairRecordID` (device UDID) against path traversal and control bytes.
    ///
    /// # Errors
    ///
    /// Returns [`EmbeddedUsbmuxError::Lockdown`] for invalid IDs.
    pub fn validate_record_id(udid: &str) -> Result<&str, EmbeddedUsbmuxError> {
        let trimmed = udid.trim();
        if trimmed.is_empty()
            || trimmed.len() > 128
            || trimmed.contains("..")
            || !trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(EmbeddedUsbmuxError::Lockdown(
                "invalid PairRecordID format".to_string(),
            ));
        }
        Ok(trimmed)
    }

    /// Reads or generates and persists the host `SystemBUID` (`ReadBUID`).
    ///
    /// # Errors
    ///
    /// Returns [`EmbeddedUsbmuxError::Lockdown`] if persistence fails.
    pub fn read_or_create_buid(&self) -> Result<String, EmbeddedUsbmuxError> {
        let user_sys = self.user_dir.join("SystemConfiguration.plist");
        if let Some(buid) = read_buid_from_plist(&user_sys) {
            return Ok(buid);
        }
        let sys_fallback = self.system_readonly_dir.join("SystemConfiguration.plist");
        if let Some(buid) = read_buid_from_plist(&sys_fallback) {
            return Ok(buid);
        }

        ensure_owner_only_dir(&self.user_dir)
            .map_err(|err| EmbeddedUsbmuxError::Lockdown(err.to_string()))?;
        let buid = Uuid::new_v4().to_string().to_uppercase();
        let mut dict = Dictionary::new();
        dict.insert("SystemBUID".into(), PlistValue::String(buid.clone()));
        let mut xml = Vec::new();
        plist::to_writer_xml(&mut xml, &PlistValue::Dictionary(dict))
            .map_err(|err| EmbeddedUsbmuxError::Lockdown(format!("plist encode failed: {err}")))?;
        write_private_file_atomic(&user_sys, &xml)
            .map_err(|err| EmbeddedUsbmuxError::Lockdown(err.message))?;
        Ok(buid)
    }

    /// Reads the raw pair record bytes for `udid`, checking user dir first then read-only system dir.
    ///
    /// Rejects symlinks, non-regular files, overly permissive user-owned files, and oversized
    /// files before allocating the full file into memory.
    ///
    /// # Errors
    ///
    /// Returns [`EmbeddedUsbmuxError::Lockdown`] if `udid` is invalid or the file fails safety
    /// or size checks.
    pub fn read_pair_record(&self, udid: &str) -> Result<Option<Vec<u8>>, EmbeddedUsbmuxError> {
        let clean = Self::validate_record_id(udid)?;
        let file_name = format!("{clean}.plist");
        for (dir, is_user_dir) in [(&self.user_dir, true), (&self.system_readonly_dir, false)] {
            let candidate = dir.join(&file_name);
            let meta = match fs::symlink_metadata(&candidate) {
                Ok(meta) => meta,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => {
                    return Err(EmbeddedUsbmuxError::Lockdown(format!(
                        "failed to inspect pair record {}: {err}",
                        candidate.display()
                    )));
                }
            };
            if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                return Err(EmbeddedUsbmuxError::Lockdown(format!(
                    "refusing non-regular or symlink pair record at {}",
                    candidate.display()
                )));
            }
            #[cfg(unix)]
            if is_user_dir {
                use std::os::unix::fs::PermissionsExt;
                let dir_meta = fs::symlink_metadata(dir).map_err(|err| {
                    EmbeddedUsbmuxError::Lockdown(format!(
                        "failed to inspect user lockdown directory {}: {err}",
                        dir.display()
                    ))
                })?;
                if dir_meta.file_type().is_symlink() || !dir_meta.is_dir() {
                    return Err(EmbeddedUsbmuxError::Lockdown(format!(
                        "user lockdown directory {} must be a real directory",
                        dir.display()
                    )));
                }
                let dir_mode = dir_meta.permissions().mode() & 0o777;
                if dir_mode & 0o077 != 0 {
                    return Err(EmbeddedUsbmuxError::Lockdown(format!(
                        "user lockdown directory {} has overly permissive permissions {:04o}; expected owner-only (0700)",
                        dir.display(),
                        dir_mode
                    )));
                }
                let file_mode = meta.permissions().mode() & 0o777;
                if file_mode & 0o077 != 0 {
                    return Err(EmbeddedUsbmuxError::Lockdown(format!(
                        "pair record {} has overly permissive permissions {:04o}; expected owner-only (0600)",
                        candidate.display(),
                        file_mode
                    )));
                }
            }
            let file = fs::File::open(&candidate).map_err(|err| {
                EmbeddedUsbmuxError::Lockdown(format!(
                    "failed to open pair record {}: {err}",
                    candidate.display()
                ))
            })?;
            let fmeta = file.metadata().map_err(|err| {
                EmbeddedUsbmuxError::Lockdown(format!(
                    "failed to stat opened pair record {}: {err}",
                    candidate.display()
                ))
            })?;
            if !fmeta.file_type().is_file() {
                return Err(EmbeddedUsbmuxError::Lockdown(format!(
                    "opened pair record {} is not a regular file",
                    candidate.display()
                )));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if (fmeta.dev(), fmeta.ino()) != (meta.dev(), meta.ino()) {
                    return Err(EmbeddedUsbmuxError::Lockdown(format!(
                        "pair record {} changed during open",
                        candidate.display()
                    )));
                }
            }
            let mut bytes = Vec::new();
            file.take((MAX_PAIR_RECORD_BYTES + 1) as u64)
                .read_to_end(&mut bytes)
                .map_err(|err| {
                    EmbeddedUsbmuxError::Lockdown(format!(
                        "failed to read pair record {}: {err}",
                        candidate.display()
                    ))
                })?;
            if bytes.len() > MAX_PAIR_RECORD_BYTES {
                return Err(EmbeddedUsbmuxError::Lockdown(format!(
                    "pair record at {} exceeds maximum allowed size ({MAX_PAIR_RECORD_BYTES} bytes)",
                    candidate.display()
                )));
            }
            return Ok(Some(bytes));
        }
        Ok(None)
    }

    /// Saves a pair record atomically with owner-only `0700/0600` permissions in user storage.
    ///
    /// # Errors
    ///
    /// Returns [`EmbeddedUsbmuxError::Lockdown`] on validation or write failure.
    pub fn save_pair_record(&self, udid: &str, data: &[u8]) -> Result<(), EmbeddedUsbmuxError> {
        let clean = Self::validate_record_id(udid)?;
        if data.is_empty() || data.len() > MAX_USBMUX_PLIST_PACKET {
            return Err(EmbeddedUsbmuxError::Lockdown(
                "pair record payload size out of bounds".to_string(),
            ));
        }
        ensure_owner_only_dir(&self.user_dir)
            .map_err(|err| EmbeddedUsbmuxError::Lockdown(err.to_string()))?;
        let target = self.user_dir.join(format!("{clean}.plist"));
        write_private_file_atomic(&target, data)
            .map_err(|err| EmbeddedUsbmuxError::Lockdown(err.message))
    }

    /// Deletes a user-owned pair record for `udid`.
    ///
    /// # Errors
    ///
    /// Returns [`EmbeddedUsbmuxError::Lockdown`] on validation failure or unexpected I/O error.
    pub fn delete_pair_record(&self, udid: &str) -> Result<(), EmbeddedUsbmuxError> {
        let clean = Self::validate_record_id(udid)?;
        let target = self.user_dir.join(format!("{clean}.plist"));
        match fs::remove_file(&target) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(EmbeddedUsbmuxError::Lockdown(format!(
                "failed to delete pair record: {err}"
            ))),
        }
    }
}

fn read_buid_from_plist(path: &Path) -> Option<String> {
    let meta = fs::symlink_metadata(path).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take((MAX_PAIR_RECORD_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_PAIR_RECORD_BYTES {
        return None;
    }
    let val: PlistValue = plist::from_bytes(&bytes).ok()?;
    val.as_dictionary()?
        .get("SystemBUID")?
        .as_string()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

/// Backend plug-in supplying USB devices and TCP-over-USB connections to [`EmbeddedUsbmuxServer`].
pub trait UsbmuxDeviceProvider: Send + Sync {
    /// Returns the currently attached USB devices.
    fn list_devices(&self) -> Vec<AppleUsbDeviceInfo>;

    /// Opens a bidirectional stream to `device_id` on host-byte-order `port`.
    fn connect(
        &self,
        device_id: u32,
        port: u16,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<DuplexStream, EmbeddedUsbmuxError>> + Send + '_,
        >,
    >;
}

/// Production [`UsbmuxDeviceProvider`] backed by live `nusb` Apple USB discovery and
/// [`UsbTcpMuxEngine`] per attached device.
#[derive(Default)]
pub struct NusbUsbmuxProvider {
    devices: Mutex<HashMap<u32, AppleUsbDeviceInfo>>,
    engines: AsyncMutex<HashMap<String, Arc<UsbTcpMuxEngine>>>,
}

impl NusbUsbmuxProvider {
    /// Creates a new live `nusb`-backed Apple USB provider.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl UsbmuxDeviceProvider for NusbUsbmuxProvider {
    fn list_devices(&self) -> Vec<AppleUsbDeviceInfo> {
        let discovered = list_apple_usb_devices().unwrap_or_default();
        let mut map = self
            .devices
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        map.clear();
        for dev in &discovered {
            map.insert(dev.device_id, dev.clone());
        }
        discovered
    }

    fn connect(
        &self,
        device_id: u32,
        port: u16,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<DuplexStream, EmbeddedUsbmuxError>> + Send + '_,
        >,
    > {
        Box::pin(async move {
            let serial = {
                let mut map = self
                    .devices
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if !map.contains_key(&device_id) {
                    for dev in list_apple_usb_devices().unwrap_or_default() {
                        map.insert(dev.device_id, dev);
                    }
                }
                map.get(&device_id).map(|d| d.serial_number.clone())
            };
            let Some(serial) = serial else {
                return Err(EmbeddedUsbmuxError::DeviceNotFound(device_id));
            };

            let engine = {
                let mut engines = self.engines.lock().await;
                if let Some(existing) = engines.get(&serial) {
                    Arc::clone(existing)
                } else {
                    let link = Arc::new(NusbAppleUsbLink::open_by_serial(&serial).await?);
                    let created = Arc::new(UsbTcpMuxEngine::start(link).await?);
                    engines.insert(serial.clone(), Arc::clone(&created));
                    created
                }
            };

            match engine.connect_port(port).await {
                Ok(stream) => Ok(stream),
                Err(err) => {
                    if matches!(
                        err,
                        EmbeddedUsbmuxError::Usb(_) | EmbeddedUsbmuxError::Timeout(_)
                    ) {
                        self.engines.lock().await.remove(&serial);
                    }
                    Err(err)
                }
            }
        })
    }
}

/// Encodes one `usbmuxd` XML plist packet (16-byte LE header + XML plist body).
///
/// # Errors
///
/// Returns [`EmbeddedUsbmuxError::Protocol`] if serialization fails or exceeds the frame cap.
pub fn encode_usbmux_plist_packet(
    dict: &Dictionary,
    tag: u32,
) -> Result<Vec<u8>, EmbeddedUsbmuxError> {
    let mut xml = Vec::new();
    plist::to_writer_xml(&mut xml, &PlistValue::Dictionary(dict.clone()))
        .map_err(|err| EmbeddedUsbmuxError::Protocol(format!("plist serialize failed: {err}")))?;
    let total = 16usize.saturating_add(xml.len());
    if total > MAX_USBMUX_PLIST_PACKET {
        return Err(EmbeddedUsbmuxError::Protocol(format!(
            "usbmuxd plist reply size {total} exceeds limit"
        )));
    }
    let total_u32 = u32::try_from(total)
        .map_err(|_| EmbeddedUsbmuxError::Protocol("usbmuxd packet size overflow".to_string()))?;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&total_u32.to_le_bytes());
    out.extend_from_slice(&USBMUX_PLIST_VERSION.to_le_bytes());
    out.extend_from_slice(&USBMUX_MESSAGE_PLIST.to_le_bytes());
    out.extend_from_slice(&tag.to_le_bytes());
    out.extend_from_slice(&xml);
    Ok(out)
}

/// Decoded client `usbmuxd` plist packet.
#[derive(Debug, Clone)]
pub struct DecodedUsbmuxPacket {
    /// Protocol version (`1` = XML plist).
    pub version: u32,
    /// Message type (`8` = plist).
    pub message: u32,
    /// Request tag echoed in the reply.
    pub tag: u32,
    /// Parsed plist dictionary body.
    pub plist: Dictionary,
}

async fn read_usbmux_packet<R: tokio::io::AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Option<DecodedUsbmuxPacket>, EmbeddedUsbmuxError> {
    let mut hdr = [0u8; 16];
    match reader.read_exact(&mut hdr).await {
        Ok(_) => {}
        Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(err) => return Err(EmbeddedUsbmuxError::Io(err)),
    }
    let size = u32::from_le_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
    let version = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]);
    let message = u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
    let tag = u32::from_le_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);
    if !(17..=MAX_USBMUX_PLIST_PACKET).contains(&size) {
        return Err(EmbeddedUsbmuxError::Protocol(format!(
            "invalid usbmuxd packet size {size}"
        )));
    }
    let mut body = vec![0u8; size - 16];
    reader.read_exact(&mut body).await?;
    let value: PlistValue = plist::from_bytes(&body)
        .map_err(|err| EmbeddedUsbmuxError::Protocol(format!("invalid usbmuxd plist: {err}")))?;
    let dict = value.into_dictionary().ok_or_else(|| {
        EmbeddedUsbmuxError::Protocol("usbmuxd plist root must be a dictionary".to_string())
    })?;
    Ok(Some(DecodedUsbmuxPacket {
        version,
        message,
        tag,
        plist: dict,
    }))
}

fn result_plist(number: u64) -> Dictionary {
    let mut d = Dictionary::new();
    d.insert("MessageType".into(), PlistValue::String("Result".into()));
    d.insert("Number".into(), PlistValue::from(number));
    d
}

/// Running embedded `usbmuxd` server listening on an owner-only `AF_UNIX` socket.
#[cfg(unix)]
pub struct EmbeddedUsbmuxServer {
    socket_path: PathBuf,
    socket_dev_ino: (u64, u64),
    run_dir: Option<PathBuf>,
    shutdown_tx: watch::Sender<bool>,
    rt: Option<tokio::runtime::Runtime>,
    task: Option<tokio::task::JoinHandle<()>>,
}

#[cfg(unix)]
impl fmt::Debug for EmbeddedUsbmuxServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EmbeddedUsbmuxServer")
            .field("socket_path", &self.socket_path)
            .finish_non_exhaustive()
    }
}

#[cfg(unix)]
impl EmbeddedUsbmuxServer {
    /// Starts an embedded `usbmuxd` server on a fresh private `0700` directory and `0600`
    /// `AF_UNIX` socket backed by `provider` and `pair_store`.
    ///
    /// # Errors
    ///
    /// Returns [`EmbeddedUsbmuxError`] if directory/socket creation or Tokio runtime init fails.
    pub fn start(
        provider: Arc<dyn UsbmuxDeviceProvider>,
        pair_store: LockdownPairStore,
    ) -> Result<Self, EmbeddedUsbmuxError> {
        let run_dir = create_private_usbmux_run_dir()?;
        let socket_path = run_dir.join("usbmuxd.sock");
        Self::start_at(socket_path, Some(run_dir), provider, pair_store)
    }

    /// Starts an embedded `usbmuxd` server bound to an explicit `socket_path`.
    ///
    /// Requires the parent directory to either be atomically created as `0700` or already exist
    /// as an owner-owned `0700` non-symlink directory (never modifies permissions on an existing
    /// parent directory), and refuses to bind if `socket_path` already exists.
    ///
    /// # Errors
    ///
    /// Returns [`EmbeddedUsbmuxError`] on bind, permission, existing path, or runtime failure.
    pub fn start_at(
        socket_path: PathBuf,
        run_dir: Option<PathBuf>,
        provider: Arc<dyn UsbmuxDeviceProvider>,
        pair_store: LockdownPairStore,
    ) -> Result<Self, EmbeddedUsbmuxError> {
        let parent = socket_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| {
                EmbeddedUsbmuxError::Io(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "socket path {} must include an explicit parent directory",
                        socket_path.display()
                    ),
                ))
            })?;
        verify_or_create_private_socket_parent(parent)?;
        if fs::symlink_metadata(&socket_path).is_ok() {
            return Err(EmbeddedUsbmuxError::Io(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "refusing to overwrite existing socket path {}",
                    socket_path.display()
                ),
            )));
        }

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?;
        let listener = {
            let _guard = rt.enter();
            tokio::net::UnixListener::bind(&socket_path)?
        };

        let socket_dev_ino = {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))?;
            let meta = fs::symlink_metadata(&socket_path)?;
            (meta.dev(), meta.ino())
        };

        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let pair_store = Arc::new(pair_store);

        let task = rt.spawn(async move {
            loop {
                let accept = tokio::select! {
                    biased;
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                        continue;
                    }
                    res = listener.accept() => res,
                };
                match accept {
                    Ok((stream, _)) => {
                        let prov = Arc::clone(&provider);
                        let store = Arc::clone(&pair_store);
                        let client_shutdown = shutdown_rx.clone();
                        tokio::spawn(async move {
                            let _ = serve_usbmux_client(stream, prov, store, client_shutdown).await;
                        });
                    }
                    Err(_) => break,
                }
            }
        });

        Ok(Self {
            socket_path,
            socket_dev_ino,
            run_dir,
            shutdown_tx,
            rt: Some(rt),
            task: Some(task),
        })
    }

    /// Returns the owner-only `AF_UNIX` socket path suitable for `USBMUXD_SOCKET_ADDRESS`.
    #[must_use]
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }
}

#[cfg(unix)]
impl Drop for EmbeddedUsbmuxServer {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(task) = self.task.take() {
            task.abort();
        }
        if let Some(rt) = self.rt.take() {
            rt.shutdown_timeout(Duration::from_millis(200));
        }
        if let Ok(meta) = fs::symlink_metadata(&self.socket_path) {
            use std::os::unix::fs::MetadataExt;
            if (meta.dev(), meta.ino()) == self.socket_dev_ino {
                let _ = fs::remove_file(&self.socket_path);
            }
        }
        if let Some(dir) = self.run_dir.take() {
            let _ = fs::remove_dir(&dir);
        }
    }
}

#[cfg(unix)]
#[allow(clippy::too_many_lines)]
async fn serve_usbmux_client(
    mut stream: tokio::net::UnixStream,
    provider: Arc<dyn UsbmuxDeviceProvider>,
    pair_store: Arc<LockdownPairStore>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> Result<(), EmbeddedUsbmuxError> {
    while let Some(pkt) = read_usbmux_packet(&mut stream).await? {
        let msg_type = pkt
            .plist
            .get("MessageType")
            .and_then(PlistValue::as_string)
            .unwrap_or("");
        match msg_type {
            "ListDevices" => {
                let list: Vec<PlistValue> = provider
                    .list_devices()
                    .iter()
                    .map(AppleUsbDeviceInfo::to_list_entry_plist)
                    .collect();
                let mut resp = Dictionary::new();
                resp.insert("DeviceList".into(), PlistValue::Array(list));
                let encoded = encode_usbmux_plist_packet(&resp, pkt.tag)?;
                stream.write_all(&encoded).await?;
            }
            "ReadBUID" => {
                let buid = pair_store.read_or_create_buid()?;
                let mut resp = Dictionary::new();
                resp.insert("BUID".into(), PlistValue::String(buid));
                let encoded = encode_usbmux_plist_packet(&resp, pkt.tag)?;
                stream.write_all(&encoded).await?;
            }
            "ReadPairRecord" => {
                let udid = pkt
                    .plist
                    .get("PairRecordID")
                    .and_then(PlistValue::as_string)
                    .unwrap_or("");
                let resp = match pair_store.read_pair_record(udid) {
                    Ok(Some(bytes)) => {
                        let mut d = Dictionary::new();
                        d.insert("PairRecordData".into(), PlistValue::Data(bytes));
                        d
                    }
                    Ok(None) | Err(_) => result_plist(USBMUX_RESULT_BAD_DEVICE),
                };
                let encoded = encode_usbmux_plist_packet(&resp, pkt.tag)?;
                stream.write_all(&encoded).await?;
            }
            "SavePairRecord" => {
                let udid = pkt
                    .plist
                    .get("PairRecordID")
                    .and_then(PlistValue::as_string)
                    .unwrap_or("");
                let data = pkt
                    .plist
                    .get("PairRecordData")
                    .and_then(PlistValue::as_data);
                let code = match data {
                    Some(bytes) if pair_store.save_pair_record(udid, bytes).is_ok() => {
                        USBMUX_RESULT_OK
                    }
                    _ => USBMUX_RESULT_BAD_COMMAND,
                };
                let encoded = encode_usbmux_plist_packet(&result_plist(code), pkt.tag)?;
                stream.write_all(&encoded).await?;
            }
            "DeletePairRecord" => {
                let udid = pkt
                    .plist
                    .get("PairRecordID")
                    .and_then(PlistValue::as_string)
                    .unwrap_or("");
                let code = if pair_store.delete_pair_record(udid).is_ok() {
                    USBMUX_RESULT_OK
                } else {
                    USBMUX_RESULT_BAD_COMMAND
                };
                let encoded = encode_usbmux_plist_packet(&result_plist(code), pkt.tag)?;
                stream.write_all(&encoded).await?;
            }
            "Listen" => {
                let ack = encode_usbmux_plist_packet(&result_plist(USBMUX_RESULT_OK), pkt.tag)?;
                stream.write_all(&ack).await?;

                let mut known: HashMap<u32, AppleUsbDeviceInfo> = HashMap::new();
                loop {
                    let current = provider.list_devices();
                    let current_ids: HashMap<u32, AppleUsbDeviceInfo> =
                        current.into_iter().map(|d| (d.device_id, d)).collect();

                    for (id, dev) in &current_ids {
                        if !known.contains_key(id) {
                            if let PlistValue::Dictionary(dict) = dev.to_list_entry_plist() {
                                let ev = encode_usbmux_plist_packet(&dict, 0)?;
                                stream.write_all(&ev).await?;
                            }
                        }
                    }
                    for old_id in known.keys() {
                        if !current_ids.contains_key(old_id) {
                            let mut det = Dictionary::new();
                            det.insert("MessageType".into(), PlistValue::String("Detached".into()));
                            det.insert("DeviceID".into(), PlistValue::from(u64::from(*old_id)));
                            let ev = encode_usbmux_plist_packet(&det, 0)?;
                            stream.write_all(&ev).await?;
                        }
                    }
                    known = current_ids;

                    tokio::select! {
                        biased;
                        changed = shutdown_rx.changed() => {
                            if changed.is_err() || *shutdown_rx.borrow() {
                                return Ok(());
                            }
                        }
                        () = tokio::time::sleep(Duration::from_millis(500)) => {}
                    }
                }
            }
            "Connect" => {
                let dev_id = pkt
                    .plist
                    .get("DeviceID")
                    .and_then(PlistValue::as_unsigned_integer)
                    .and_then(|v| u32::try_from(v).ok());
                let wire_port = pkt
                    .plist
                    .get("PortNumber")
                    .and_then(PlistValue::as_unsigned_integer)
                    .and_then(|v| u16::try_from(v).ok());

                let (Some(dev_id), Some(wire_port)) = (dev_id, wire_port) else {
                    let encoded = encode_usbmux_plist_packet(
                        &result_plist(USBMUX_RESULT_BAD_COMMAND),
                        pkt.tag,
                    )?;
                    stream.write_all(&encoded).await?;
                    continue;
                };
                // INVARIANT: usbmuxd Connect PortNumber is encoded in network byte order (big-endian).
                let host_port = u16::from_be(wire_port);
                match provider.connect(dev_id, host_port).await {
                    Ok(mut bridged) => {
                        let ok_pkt =
                            encode_usbmux_plist_packet(&result_plist(USBMUX_RESULT_OK), pkt.tag)?;
                        stream.write_all(&ok_pkt).await?;
                        let _ = tokio::io::copy_bidirectional(&mut stream, &mut bridged).await;
                        let _ = bridged.shutdown().await;
                        return Ok(());
                    }
                    Err(EmbeddedUsbmuxError::DeviceNotFound(_)) => {
                        let encoded = encode_usbmux_plist_packet(
                            &result_plist(USBMUX_RESULT_BAD_DEVICE),
                            pkt.tag,
                        )?;
                        stream.write_all(&encoded).await?;
                    }
                    Err(_) => {
                        let encoded = encode_usbmux_plist_packet(
                            &result_plist(USBMUX_RESULT_CONN_REFUSED),
                            pkt.tag,
                        )?;
                        stream.write_all(&encoded).await?;
                    }
                }
            }
            _ => {
                let encoded =
                    encode_usbmux_plist_packet(&result_plist(USBMUX_RESULT_BAD_COMMAND), pkt.tag)?;
                stream.write_all(&encoded).await?;
            }
        }
    }
    Ok(())
}

#[cfg(unix)]
fn current_effective_uid() -> Option<u32> {
    use std::os::unix::fs::MetadataExt;
    if let Ok(meta) = fs::metadata("/proc/self") {
        return Some(meta.uid());
    }
    let out = std::process::Command::new("/usr/bin/id")
        .arg("-u")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    String::from_utf8(out.stdout)
        .ok()?
        .trim()
        .parse::<u32>()
        .ok()
}

#[cfg(unix)]
fn verify_owner_only_existing_dir(dir: &Path) -> Result<(), EmbeddedUsbmuxError> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(EmbeddedUsbmuxError::Lockdown(format!(
            "refusing socket directory {} because it is not a real directory",
            dir.display()
        )));
    }
    let mode = meta.permissions().mode() & 0o777;
    if mode & 0o077 != 0 {
        return Err(EmbeddedUsbmuxError::Lockdown(format!(
            "refusing socket directory {} with overly permissive mode {:04o}; expected owner-only (0700)",
            dir.display(),
            mode
        )));
    }
    if let Some(my_uid) = current_effective_uid() {
        if meta.uid() != my_uid {
            return Err(EmbeddedUsbmuxError::Lockdown(format!(
                "refusing socket directory {} owned by uid {} (expected {})",
                dir.display(),
                meta.uid(),
                my_uid
            )));
        }
    }
    Ok(())
}

#[cfg(unix)]
fn verify_or_create_private_socket_parent(parent: &Path) -> Result<(), EmbeddedUsbmuxError> {
    use std::os::unix::fs::DirBuilderExt;
    match fs::symlink_metadata(parent) {
        Ok(_) => verify_owner_only_existing_dir(parent),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            fs::DirBuilder::new().mode(0o700).create(parent)?;
            verify_owner_only_existing_dir(parent)
        }
        Err(err) => Err(EmbeddedUsbmuxError::Io(err)),
    }
}

#[cfg(unix)]
fn create_private_usbmux_run_dir() -> Result<PathBuf, EmbeddedUsbmuxError> {
    use std::os::unix::fs::DirBuilderExt;
    let pid = std::process::id();
    let short_rand = (Uuid::new_v4().as_u128() & 0xffff_ffff) as u32;
    let unique = format!("m-{pid}-{short_rand:08x}");

    let preferred_base = std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config").join("phone-cli"))
        })
        .unwrap_or_else(std::env::temp_dir)
        .join("usbmux");

    // Keep the final AF_UNIX socket path comfortably below Linux's 108-byte SUN_LEN limit.
    let candidate_len = preferred_base
        .join(&unique)
        .join("u.sock")
        .as_os_str()
        .len();
    let base = if candidate_len <= 96 {
        preferred_base
    } else {
        let uid = current_effective_uid().unwrap_or(0);
        std::env::temp_dir().join(format!("pcli-mux-{uid}"))
    };

    match fs::symlink_metadata(&base) {
        Ok(_) => verify_owner_only_existing_dir(&base)?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&base)?;
            verify_owner_only_existing_dir(&base)?;
        }
        Err(err) => return Err(EmbeddedUsbmuxError::Io(err)),
    }

    let run_dir = base.join(unique);
    fs::DirBuilder::new().mode(0o700).create(&run_dir)?;
    verify_owner_only_existing_dir(&run_dir)?;
    Ok(run_dir)
}

/// Resolution mode for embedded `usbmuxd` from `PHONE_CLI_EMBEDDED_USBMUXD` and `--embedded-usbmuxd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddedUsbmuxPreference {
    /// Always use the embedded `usbmuxd` muxer (`--embedded-usbmuxd` or `PHONE_CLI_EMBEDDED_USBMUXD=1`).
    ForceOn,
    /// Explicitly disabled (`PHONE_CLI_EMBEDDED_USBMUXD=0`).
    ForceOff,
    /// Auto: preserve reachable system `usbmuxd`, fall back to embedded on Linux when unreachable.
    Auto,
}

/// Resolves embedded `usbmuxd` preference from CLI flag and `PHONE_CLI_EMBEDDED_USBMUXD`.
#[must_use]
pub fn resolve_embedded_usbmux_preference(cli_flag: bool) -> EmbeddedUsbmuxPreference {
    if cli_flag {
        return EmbeddedUsbmuxPreference::ForceOn;
    }
    if let Ok(raw) = std::env::var(EMBEDDED_USBMUXD_ENV) {
        match raw.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "yes" | "on" => return EmbeddedUsbmuxPreference::ForceOn,
            "0" | "false" | "no" | "off" => return EmbeddedUsbmuxPreference::ForceOff,
            _ => {}
        }
    }
    EmbeddedUsbmuxPreference::Auto
}

/// Summary of `usbmuxd` transport state for `phone doctor` and automatic fallback decisions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbmuxTransportReport {
    /// Active transport mode (`"system"`, `"embedded"`, or `"unavailable"`).
    pub mode: &'static str,
    /// Effective socket address (system path, embedded owner-only path, or TCP addr).
    pub socket_address: String,
    /// Whether the system/configured `usbmuxd` socket was directly reachable before fallback.
    pub system_reachable: bool,
    /// Whether the embedded `usbmuxd` muxer is currently active.
    pub embedded_active: bool,
    /// Number of Apple iOS USB devices currently visible via `nusb`.
    pub usb_apple_devices: usize,
    /// Optional human-readable diagnostic note.
    pub detail: String,
}

/// Probes whether the configured or default system `usbmuxd` socket accepts connections.
#[must_use]
pub fn probe_system_usbmuxd_address() -> (String, bool) {
    if let Ok(raw) = std::env::var(USBMUXD_SOCKET_ADDRESS_ENV) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let reachable = probe_usbmux_endpoint(trimmed);
            return (trimmed.to_string(), reachable);
        }
    }
    #[cfg(unix)]
    {
        let reachable = probe_usbmux_endpoint(SYSTEM_USBMUXD_SOCKET);
        (SYSTEM_USBMUXD_SOCKET.to_string(), reachable)
    }
    #[cfg(not(unix))]
    {
        let addr = "127.0.0.1:27015";
        let reachable = probe_usbmux_endpoint(addr);
        (addr.to_string(), reachable)
    }
}

fn probe_usbmux_endpoint(addr: &str) -> bool {
    if let Ok(sock_addr) = addr.parse::<SocketAddr>() {
        return StdTcpStream::connect_timeout(&sock_addr, SYSTEM_USBMUXD_PROBE_TIMEOUT).is_ok();
    }
    #[cfg(unix)]
    {
        use std::os::unix::net::UnixStream;
        UnixStream::connect(addr).is_ok()
    }
    #[cfg(not(unix))]
    {
        let _ = addr;
        false
    }
}

#[cfg(unix)]
struct ProcessEmbeddedUsbmux {
    server: EmbeddedUsbmuxServer,
    prev_env: Option<String>,
    system_reachable: bool,
    refcount: usize,
}

#[cfg(unix)]
fn process_embedded_slot() -> &'static Mutex<Option<ProcessEmbeddedUsbmux>> {
    static SLOT: OnceLock<Mutex<Option<ProcessEmbeddedUsbmux>>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(None))
}

/// RAII scope that starts/attaches the embedded `usbmuxd` muxer when needed and restores
/// `USBMUXD_SOCKET_ADDRESS` + removes the socket cleanly on drop.
pub struct EmbeddedUsbmuxScope {
    active: bool,
    report: UsbmuxTransportReport,
}

impl fmt::Debug for EmbeddedUsbmuxScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EmbeddedUsbmuxScope")
            .field("active", &self.active)
            .field("report", &self.report)
            .finish()
    }
}

impl EmbeddedUsbmuxScope {
    /// Evaluates system `usbmuxd` reachability and starts/attaches the embedded muxer when
    /// explicitly requested (`cli_flag` / `PHONE_CLI_EMBEDDED_USBMUXD=1`) or automatically on
    /// Linux whenever the configured/default `usbmuxd` socket is absent or unreachable.
    #[must_use]
    #[allow(clippy::too_many_lines)]
    pub fn maybe_activate(cli_flag: bool) -> Self {
        let pref = resolve_embedded_usbmux_preference(cli_flag);
        let usb_apple_devices = list_apple_usb_devices().map_or(0, |v| v.len());

        #[cfg(unix)]
        {
            let mut slot = process_embedded_slot()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(existing) = slot.as_mut() {
                existing.refcount += 1;
                let sock = existing.server.socket_path().display().to_string();
                let system_reachable = existing.system_reachable;
                return Self {
                    active: true,
                    report: UsbmuxTransportReport {
                        mode: "embedded",
                        socket_address: sock.clone(),
                        system_reachable,
                        embedded_active: true,
                        usb_apple_devices,
                        detail: format!(
                            "embedded pure-Rust usbmuxd active on owner-only socket {sock} ({usb_apple_devices} Apple USB device(s))"
                        ),
                    },
                };
            }

            let (sys_addr, sys_reachable) = probe_system_usbmuxd_address();
            let should_start = match pref {
                EmbeddedUsbmuxPreference::ForceOn => true,
                EmbeddedUsbmuxPreference::ForceOff => false,
                EmbeddedUsbmuxPreference::Auto => cfg!(target_os = "linux") && !sys_reachable,
            };

            if !should_start {
                let mode = if sys_reachable {
                    "system"
                } else {
                    "unavailable"
                };
                let detail = if sys_reachable {
                    format!("system usbmuxd reachable at {sys_addr}")
                } else {
                    format!("system usbmuxd unavailable at {sys_addr}")
                };
                return Self {
                    active: false,
                    report: UsbmuxTransportReport {
                        mode,
                        socket_address: sys_addr,
                        system_reachable: sys_reachable,
                        embedded_active: false,
                        usb_apple_devices,
                        detail,
                    },
                };
            }

            let provider: Arc<dyn UsbmuxDeviceProvider> = Arc::new(NusbUsbmuxProvider::new());
            let pair_store = LockdownPairStore::default_store();
            match EmbeddedUsbmuxServer::start(provider, pair_store) {
                Ok(server) => {
                    let sock_str = server.socket_path().display().to_string();
                    let prev_env = std::env::var(USBMUXD_SOCKET_ADDRESS_ENV).ok();
                    std::env::set_var(USBMUXD_SOCKET_ADDRESS_ENV, &sock_str);
                    *slot = Some(ProcessEmbeddedUsbmux {
                        server,
                        prev_env,
                        system_reachable: sys_reachable,
                        refcount: 1,
                    });
                    Self {
                        active: true,
                        report: UsbmuxTransportReport {
                            mode: "embedded",
                            socket_address: sock_str.clone(),
                            system_reachable: sys_reachable,
                            embedded_active: true,
                            usb_apple_devices,
                            detail: format!(
                                "embedded pure-Rust usbmuxd active on owner-only socket {sock_str} ({usb_apple_devices} Apple USB device(s))"
                            ),
                        },
                    }
                }
                Err(err) => Self {
                    active: false,
                    report: UsbmuxTransportReport {
                        mode: if sys_reachable {
                            "system"
                        } else {
                            "unavailable"
                        },
                        socket_address: sys_addr,
                        system_reachable: sys_reachable,
                        embedded_active: false,
                        usb_apple_devices,
                        detail: format!("embedded usbmuxd failed to start: {err}"),
                    },
                },
            }
        }

        #[cfg(not(unix))]
        {
            let _ = pref;
            let (sys_addr, sys_reachable) = probe_system_usbmuxd_address();
            Self {
                active: false,
                report: UsbmuxTransportReport {
                    mode: if sys_reachable {
                        "system"
                    } else {
                        "unavailable"
                    },
                    socket_address: sys_addr.clone(),
                    system_reachable: sys_reachable,
                    embedded_active: false,
                    usb_apple_devices,
                    detail: if sys_reachable {
                        format!("system usbmuxd reachable at {sys_addr}")
                    } else {
                        "embedded Unix-socket usbmuxd requires a Unix host; start Apple Mobile Device Service".to_string()
                    },
                },
            }
        }
    }

    /// Returns the transport report captured when this scope was evaluated.
    #[must_use]
    pub const fn report(&self) -> &UsbmuxTransportReport {
        &self.report
    }

    /// Returns `true` when this scope is backed by a live embedded `usbmuxd` server.
    #[must_use]
    pub const fn is_embedded_active(&self) -> bool {
        self.active
    }
}

impl Drop for EmbeddedUsbmuxScope {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        #[cfg(unix)]
        {
            let mut slot = process_embedded_slot()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(active) = slot.as_mut() {
                active.refcount = active.refcount.saturating_sub(1);
                if active.refcount == 0 {
                    if let Some(finished) = slot.take() {
                        match finished.prev_env {
                            Some(prev) => std::env::set_var(USBMUXD_SOCKET_ADDRESS_ENV, prev),
                            None => std::env::remove_var(USBMUXD_SOCKET_ADDRESS_ENV),
                        }
                        drop(finished.server);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    struct MockUsbBulkLink {
        host_to_dev: mpsc::Sender<Vec<u8>>,
        dev_to_host: AsyncMutex<mpsc::Receiver<Vec<u8>>>,
    }

    impl UsbMuxBulkLink for MockUsbBulkLink {
        fn send_frame(
            &self,
            frame: Vec<u8>,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<(), EmbeddedUsbmuxError>> + Send + '_>,
        > {
            Box::pin(async move {
                self.host_to_dev
                    .send(frame)
                    .await
                    .map_err(|_| EmbeddedUsbmuxError::Usb("mock device channel closed".to_string()))
            })
        }

        fn recv_frame(
            &self,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<Vec<u8>, EmbeddedUsbmuxError>> + Send + '_>,
        > {
            Box::pin(async move {
                let mut rx = self.dev_to_host.lock().await;
                rx.recv()
                    .await
                    .ok_or_else(|| EmbeddedUsbmuxError::Usb("mock device EOF".to_string()))
            })
        }
    }

    struct MockUsbmuxProvider {
        devices: Vec<AppleUsbDeviceInfo>,
        refused_port: u16,
    }

    impl UsbmuxDeviceProvider for MockUsbmuxProvider {
        fn list_devices(&self) -> Vec<AppleUsbDeviceInfo> {
            self.devices.clone()
        }

        fn connect(
            &self,
            device_id: u32,
            port: u16,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<Output = Result<DuplexStream, EmbeddedUsbmuxError>>
                    + Send
                    + '_,
            >,
        > {
            Box::pin(async move {
                if !self.devices.iter().any(|d| d.device_id == device_id) {
                    return Err(EmbeddedUsbmuxError::DeviceNotFound(device_id));
                }
                if port == self.refused_port {
                    return Err(EmbeddedUsbmuxError::ConnectionRefused(port));
                }
                let (client_end, mut server_end) = tokio::io::duplex(4096);
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    while let Ok(n) = server_end.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let mut reply = format!("port={port}:").into_bytes();
                        reply.extend_from_slice(&buf[..n]);
                        if server_end.write_all(&reply).await.is_err() {
                            break;
                        }
                    }
                });
                Ok(client_end)
            })
        }
    }

    #[test]
    fn apple_usb_mux_v1_v2_and_alternate_device_magic_framing() {
        assert!(is_apple_ios_pid(0x12a8));
        assert!(is_apple_ios_pid(0x1901));
        assert!(!is_apple_ios_pid(0x1200));
        assert_eq!(
            normalize_apple_usb_serial("00008110001234567890001E"),
            "00008110-001234567890001E"
        );

        let ver = MuxVersionHeader {
            major: 2,
            minor: 0,
            allnull: 0,
        };
        let ver_bytes = ver.encode();
        assert_eq!(ver_bytes.len(), MUX_VERSION_PACKET_LEN);
        assert_eq!(MuxVersionHeader::decode(&ver_bytes).unwrap(), ver);

        let tcp = MuxTcpHeader::new(4000, 62078, 100, 200, TCP_FLAG_PSH | TCP_FLAG_ACK, 32768);
        let v1_frame =
            MuxUsbFrame::encode_tcp(MuxProtocolVersion::V1, 0, 0, tcp, b"hello-v1").unwrap();
        assert_eq!(v1_frame.len(), MUX_V1_TCP_HEADER_LEN + 8);
        assert_eq!(MUX_V1_TCP_HEADER_LEN, 28);
        match MuxUsbFrame::decode(&v1_frame, MuxProtocolVersion::V1).unwrap() {
            MuxUsbFrame::Tcp {
                version,
                tcp: decoded_tcp,
                payload,
                ..
            } => {
                assert_eq!(version, MuxProtocolVersion::V1);
                assert_eq!(decoded_tcp, tcp);
                assert_eq!(payload, b"hello-v1");
            }
            other => panic!("expected v1 TCP frame, got {other:?}"),
        }

        let mut v2_frame =
            MuxUsbFrame::encode_tcp(MuxProtocolVersion::V2, 7, 3, tcp, b"hello-v2").unwrap();
        assert_eq!(v2_frame.len(), MUX_V2_TCP_HEADER_LEN + 8);
        assert_eq!(
            u32::from_be_bytes([v2_frame[8], v2_frame[9], v2_frame[10], v2_frame[11]]),
            MUX_V2_OUTGOING_MAGIC
        );
        // Simulate an iOS device sending an alternate magic (0xfaceface) on incoming v2 frame.
        v2_frame[8..12].copy_from_slice(&0xface_faceu32.to_be_bytes());
        match MuxUsbFrame::decode(&v2_frame, MuxProtocolVersion::V2).unwrap() {
            MuxUsbFrame::Tcp {
                version,
                tx_seq,
                rx_seq,
                tcp: decoded_tcp,
                payload,
            } => {
                assert_eq!(version, MuxProtocolVersion::V2);
                assert_eq!(tx_seq, 7);
                assert_eq!(rx_seq, 3);
                assert_eq!(decoded_tcp, tcp);
                assert_eq!(payload, b"hello-v2");
            }
            other => panic!("expected v2 TCP frame, got {other:?}"),
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn usb_tcp_mux_engine_handshake_echo_and_rst_refusal() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let (h2d_tx, mut h2d_rx) = mpsc::channel::<Vec<u8>>(32);
            let (d2h_tx, d2h_rx) = mpsc::channel::<Vec<u8>>(32);
            let link = Arc::new(MockUsbBulkLink {
                host_to_dev: h2d_tx,
                dev_to_host: AsyncMutex::new(d2h_rx),
            });

            // Simulate Apple USB device responding to version negotiation, SYN/ACK, data echo, and RST.
            let dev_task = tokio::spawn(async move {
                let ver_raw = h2d_rx.recv().await.unwrap();
                let ver_req = MuxVersionHeader::decode(&ver_raw).unwrap();
                assert_eq!(ver_req.major, 2);
                d2h_tx
                    .send(
                        MuxVersionHeader {
                            major: 2,
                            minor: 0,
                            allnull: 0,
                        }
                        .encode()
                        .to_vec(),
                    )
                    .await
                    .unwrap();

                let mut dev_pkt_seq = 1u16;
                while let Some(raw) = h2d_rx.recv().await {
                    let frame = MuxUsbFrame::decode(&raw, MuxProtocolVersion::V2).unwrap();
                    if let MuxUsbFrame::Tcp {
                        tx_seq,
                        tcp,
                        payload,
                        ..
                    } = frame
                    {
                        if tcp.flags == TCP_FLAG_SYN {
                            if tcp.dst_port == 9999 {
                                let rst = MuxTcpHeader::new(
                                    tcp.dst_port,
                                    tcp.src_port,
                                    0,
                                    tcp.seq.wrapping_add(1),
                                    TCP_FLAG_RST | TCP_FLAG_ACK,
                                    0,
                                );
                                let pkt = MuxUsbFrame::encode_tcp(
                                    MuxProtocolVersion::V2,
                                    dev_pkt_seq,
                                    tx_seq,
                                    rst,
                                    &[],
                                )
                                .unwrap();
                                dev_pkt_seq = dev_pkt_seq.wrapping_add(1);
                                let _ = d2h_tx.send(pkt).await;
                            } else {
                                let syn_ack = MuxTcpHeader::new(
                                    tcp.dst_port,
                                    tcp.src_port,
                                    500,
                                    tcp.seq.wrapping_add(1),
                                    TCP_FLAG_SYN | TCP_FLAG_ACK,
                                    32768,
                                );
                                let pkt = MuxUsbFrame::encode_tcp(
                                    MuxProtocolVersion::V2,
                                    dev_pkt_seq,
                                    tx_seq,
                                    syn_ack,
                                    &[],
                                )
                                .unwrap();
                                dev_pkt_seq = dev_pkt_seq.wrapping_add(1);
                                let _ = d2h_tx.send(pkt).await;
                            }
                        } else if !payload.is_empty() {
                            let mut echoed = b"usb:".to_vec();
                            echoed.extend_from_slice(&payload);
                            let resp_tcp = MuxTcpHeader::new(
                                tcp.dst_port,
                                tcp.src_port,
                                501,
                                tcp.seq.wrapping_add(u32::try_from(payload.len()).unwrap()),
                                TCP_FLAG_PSH | TCP_FLAG_ACK,
                                32768,
                            );
                            let pkt = MuxUsbFrame::encode_tcp(
                                MuxProtocolVersion::V2,
                                dev_pkt_seq,
                                tx_seq,
                                resp_tcp,
                                &echoed,
                            )
                            .unwrap();
                            dev_pkt_seq = dev_pkt_seq.wrapping_add(1);
                            let _ = d2h_tx.send(pkt).await;
                        } else if tcp.flags & TCP_FLAG_FIN != 0 {
                            break;
                        }
                    }
                }
            });

            let engine = UsbTcpMuxEngine::start(link)
                .await
                .expect("start mux engine");
            assert_eq!(engine.version().await, MuxProtocolVersion::V2);

            // Refused port returns ConnectionRefused.
            let refused = engine.connect_port(9999).await;
            assert!(matches!(
                refused,
                Err(EmbeddedUsbmuxError::ConnectionRefused(9999))
            ));

            // Open port completes 3-way handshake and echoes payload cleanly.
            let mut stream = engine.connect_port(62078).await.expect("connect lockdown");
            stream.write_all(b"ping-ios").await.unwrap();
            let mut reply = [0u8; 12];
            stream.read_exact(&mut reply).await.unwrap();
            assert_eq!(&reply, b"usb:ping-ios");
            drop(stream);

            let _ = tokio::time::timeout(Duration::from_secs(2), dev_task).await;
            engine.shutdown();
        });
    }

    #[cfg(unix)]
    #[test]
    #[allow(clippy::too_many_lines)]
    fn embedded_usbmuxd_unix_socket_plist_protocol_and_owner_permissions() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let run_dir = tmp.path().join("mux-run");
        let sock_path = run_dir.join("usbmuxd.sock");
        let user_lockdown = tmp.path().join("user-lockdown");
        let sys_lockdown = tmp.path().join("sys-lockdown");
        fs::create_dir_all(&sys_lockdown).unwrap();
        fs::write(
            sys_lockdown.join("00008110-0011223344556677.plist"),
            b"<plist>system-fallback</plist>",
        )
        .unwrap();

        let provider = Arc::new(MockUsbmuxProvider {
            devices: vec![AppleUsbDeviceInfo {
                device_id: 7,
                serial_number: "00008110-0011223344556677".to_string(),
                vendor_id: APPLE_USB_VID,
                product_id: 0x12a8,
                location_id: 0x0001_0002,
                bus_id: "1".to_string(),
                device_address: 2,
            }],
            refused_port: 9999,
        });
        let store = LockdownPairStore::new(user_lockdown.clone(), sys_lockdown);
        let server = EmbeddedUsbmuxServer::start_at(
            sock_path.clone(),
            Some(run_dir.clone()),
            provider,
            store,
        )
        .expect("start embedded usbmuxd");

        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(&run_dir).unwrap().permissions().mode() & 0o777;
            let sock_mode = fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700, "usbmuxd run dir must be 0700");
            assert_eq!(sock_mode, 0o600, "usbmuxd socket must be 0600");
        }

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let mut s = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
            let mut req = Dictionary::new();
            req.insert(
                "MessageType".into(),
                PlistValue::String("ListDevices".into()),
            );
            s.write_all(&encode_usbmux_plist_packet(&req, 1).unwrap())
                .await
                .unwrap();
            let resp = read_usbmux_packet(&mut s).await.unwrap().unwrap();
            assert_eq!(resp.tag, 1);
            let list = resp.plist.get("DeviceList").unwrap().as_array().unwrap();
            assert_eq!(list.len(), 1);
            let props = list[0]
                .as_dictionary()
                .unwrap()
                .get("Properties")
                .unwrap()
                .as_dictionary()
                .unwrap();
            assert_eq!(
                props.get("SerialNumber").unwrap().as_string(),
                Some("00008110-0011223344556677")
            );

            let mut req_buid = Dictionary::new();
            req_buid.insert("MessageType".into(), PlistValue::String("ReadBUID".into()));
            s.write_all(&encode_usbmux_plist_packet(&req_buid, 2).unwrap())
                .await
                .unwrap();
            let resp_buid1 = read_usbmux_packet(&mut s).await.unwrap().unwrap();
            let buid1 = resp_buid1
                .plist
                .get("BUID")
                .unwrap()
                .as_string()
                .unwrap()
                .to_string();
            assert!(!buid1.is_empty());

            s.write_all(&encode_usbmux_plist_packet(&req_buid, 3).unwrap())
                .await
                .unwrap();
            let resp_buid2 = read_usbmux_packet(&mut s).await.unwrap().unwrap();
            assert_eq!(
                resp_buid2.plist.get("BUID").unwrap().as_string(),
                Some(buid1.as_str())
            );

            let mut req_read = Dictionary::new();
            req_read.insert(
                "MessageType".into(),
                PlistValue::String("ReadPairRecord".into()),
            );
            req_read.insert(
                "PairRecordID".into(),
                PlistValue::String("00008110-0011223344556677".into()),
            );
            s.write_all(&encode_usbmux_plist_packet(&req_read, 4).unwrap())
                .await
                .unwrap();
            let resp_read = read_usbmux_packet(&mut s).await.unwrap().unwrap();
            assert_eq!(
                resp_read.plist.get("PairRecordData").unwrap().as_data(),
                Some(&b"<plist>system-fallback</plist>"[..])
            );

            let mut req_bad = Dictionary::new();
            req_bad.insert(
                "MessageType".into(),
                PlistValue::String("ReadPairRecord".into()),
            );
            req_bad.insert(
                "PairRecordID".into(),
                PlistValue::String("../etc/passwd".into()),
            );
            s.write_all(&encode_usbmux_plist_packet(&req_bad, 5).unwrap())
                .await
                .unwrap();
            let resp_bad = read_usbmux_packet(&mut s).await.unwrap().unwrap();
            assert_eq!(
                resp_bad
                    .plist
                    .get("Number")
                    .and_then(PlistValue::as_unsigned_integer),
                Some(USBMUX_RESULT_BAD_DEVICE)
            );

            let mut req_save = Dictionary::new();
            req_save.insert(
                "MessageType".into(),
                PlistValue::String("SavePairRecord".into()),
            );
            req_save.insert(
                "PairRecordID".into(),
                PlistValue::String("00008110-0011223344556677".into()),
            );
            req_save.insert(
                "PairRecordData".into(),
                PlistValue::Data(b"<plist>user-owned</plist>".to_vec()),
            );
            s.write_all(&encode_usbmux_plist_packet(&req_save, 6).unwrap())
                .await
                .unwrap();
            let resp_save = read_usbmux_packet(&mut s).await.unwrap().unwrap();
            assert_eq!(
                resp_save
                    .plist
                    .get("Number")
                    .and_then(PlistValue::as_unsigned_integer),
                Some(USBMUX_RESULT_OK)
            );
            {
                use std::os::unix::fs::PermissionsExt;
                let rec_mode = fs::metadata(user_lockdown.join("00008110-0011223344556677.plist"))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(rec_mode, 0o600);
            }
            s.write_all(&encode_usbmux_plist_packet(&req_read, 7).unwrap())
                .await
                .unwrap();
            let resp_read2 = read_usbmux_packet(&mut s).await.unwrap().unwrap();
            assert_eq!(
                resp_read2.plist.get("PairRecordData").unwrap().as_data(),
                Some(&b"<plist>user-owned</plist>"[..])
            );

            let mut req_del = Dictionary::new();
            req_del.insert(
                "MessageType".into(),
                PlistValue::String("DeletePairRecord".into()),
            );
            req_del.insert(
                "PairRecordID".into(),
                PlistValue::String("00008110-0011223344556677".into()),
            );
            s.write_all(&encode_usbmux_plist_packet(&req_del, 8).unwrap())
                .await
                .unwrap();
            let resp_del = read_usbmux_packet(&mut s).await.unwrap().unwrap();
            assert_eq!(
                resp_del
                    .plist
                    .get("Number")
                    .and_then(PlistValue::as_unsigned_integer),
                Some(USBMUX_RESULT_OK)
            );

            let mut sc = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
            let mut req_conn = Dictionary::new();
            req_conn.insert("MessageType".into(), PlistValue::String("Connect".into()));
            req_conn.insert("DeviceID".into(), PlistValue::from(7u64));
            req_conn.insert(
                "PortNumber".into(),
                PlistValue::from(u64::from(62078u16.to_be())),
            );
            sc.write_all(&encode_usbmux_plist_packet(&req_conn, 9).unwrap())
                .await
                .unwrap();
            let resp_conn = read_usbmux_packet(&mut sc).await.unwrap().unwrap();
            assert_eq!(
                resp_conn
                    .plist
                    .get("Number")
                    .and_then(PlistValue::as_unsigned_integer),
                Some(USBMUX_RESULT_OK)
            );
            sc.write_all(b"lockdown-hi").await.unwrap();
            let mut echoed = [0u8; 22];
            sc.read_exact(&mut echoed).await.unwrap();
            assert_eq!(&echoed, b"port=62078:lockdown-hi");

            let mut sl = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
            let mut req_listen = Dictionary::new();
            req_listen.insert("MessageType".into(), PlistValue::String("Listen".into()));
            sl.write_all(&encode_usbmux_plist_packet(&req_listen, 10).unwrap())
                .await
                .unwrap();
            let resp_listen = read_usbmux_packet(&mut sl).await.unwrap().unwrap();
            assert_eq!(
                resp_listen
                    .plist
                    .get("Number")
                    .and_then(PlistValue::as_unsigned_integer),
                Some(USBMUX_RESULT_OK)
            );
            let attach_ev = read_usbmux_packet(&mut sl).await.unwrap().unwrap();
            assert_eq!(
                attach_ev
                    .plist
                    .get("MessageType")
                    .and_then(PlistValue::as_string),
                Some("Attached")
            );
            assert_eq!(
                attach_ev
                    .plist
                    .get("DeviceID")
                    .and_then(PlistValue::as_unsigned_integer),
                Some(7)
            );
            drop(sl);

            let mut sr = tokio::net::UnixStream::connect(&sock_path).await.unwrap();
            let mut req_ref = Dictionary::new();
            req_ref.insert("MessageType".into(), PlistValue::String("Connect".into()));
            req_ref.insert("DeviceID".into(), PlistValue::from(7u64));
            req_ref.insert(
                "PortNumber".into(),
                PlistValue::from(u64::from(9999u16.to_be())),
            );
            sr.write_all(&encode_usbmux_plist_packet(&req_ref, 11).unwrap())
                .await
                .unwrap();
            let resp_ref = read_usbmux_packet(&mut sr).await.unwrap().unwrap();
            assert_eq!(
                resp_ref
                    .plist
                    .get("Number")
                    .and_then(PlistValue::as_unsigned_integer),
                Some(USBMUX_RESULT_CONN_REFUSED)
            );
        });

        drop(server);
        assert!(
            !sock_path.exists(),
            "embedded usbmuxd socket must be cleaned up on drop"
        );
    }

    #[cfg(unix)]
    #[test]
    fn embedded_usbmux_refuses_permissive_parent_without_chmod_and_refuses_existing_socket() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let shared_parent = tmp.path().join("shared-parent");
        fs::create_dir(&shared_parent).unwrap();
        fs::set_permissions(&shared_parent, fs::Permissions::from_mode(0o755)).unwrap();

        let provider = Arc::new(MockUsbmuxProvider {
            devices: Vec::new(),
            refused_port: 9999,
        });
        let store = LockdownPairStore::new(tmp.path().join("u"), tmp.path().join("s"));
        let err = EmbeddedUsbmuxServer::start_at(
            shared_parent.join("usbmuxd.sock"),
            None,
            Arc::clone(&provider) as Arc<dyn UsbmuxDeviceProvider>,
            store.clone(),
        )
        .expect_err("must refuse permissive parent directory");
        assert!(
            err.to_string().contains("0700") || err.to_string().contains("permissive"),
            "unexpected error: {err}"
        );
        let mode_after = fs::metadata(&shared_parent).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode_after, 0o755,
            "start_at must never chmod an existing caller-supplied parent directory"
        );

        let private_parent = tmp.path().join("private-parent");
        fs::create_dir(&private_parent).unwrap();
        fs::set_permissions(&private_parent, fs::Permissions::from_mode(0o700)).unwrap();
        let existing_sock = private_parent.join("usbmuxd.sock");
        fs::write(&existing_sock, b"do-not-unlink").unwrap();

        let err2 = EmbeddedUsbmuxServer::start_at(existing_sock.clone(), None, provider, store)
            .expect_err("must refuse existing socket path");
        match err2 {
            EmbeddedUsbmuxError::Io(io_err) => {
                assert_eq!(io_err.kind(), io::ErrorKind::AlreadyExists);
            }
            other => panic!("expected AlreadyExists I/O error, got: {other}"),
        }
        assert_eq!(
            fs::read(&existing_sock).unwrap(),
            b"do-not-unlink",
            "existing file at socket path must not be unlinked"
        );
    }

    #[cfg(unix)]
    #[test]
    fn embedded_usbmux_drop_skips_unlink_when_socket_inode_changed() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let run_dir = tmp.path().join("run-dir");
        fs::create_dir(&run_dir).unwrap();
        fs::set_permissions(&run_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let sock_path = run_dir.join("usbmuxd.sock");

        let provider = Arc::new(MockUsbmuxProvider {
            devices: Vec::new(),
            refused_port: 9999,
        });
        let store = LockdownPairStore::new(tmp.path().join("u"), tmp.path().join("s"));
        let server = EmbeddedUsbmuxServer::start_at(sock_path.clone(), None, provider, store)
            .expect("start server");

        // Replace socket path with a different file (different inode) before drop.
        fs::remove_file(&sock_path).unwrap();
        fs::write(&sock_path, b"replacement-file").unwrap();

        drop(server);
        assert!(
            sock_path.exists(),
            "drop must not unlink path when (dev, ino) changed"
        );
        assert_eq!(fs::read(&sock_path).unwrap(), b"replacement-file");
    }

    #[cfg(unix)]
    #[test]
    fn pair_store_rejects_symlink_permissive_and_oversized_records() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let tmp = tempfile::tempdir().unwrap();
        let user_dir = tmp.path().join("user-lockdown");
        let sys_dir = tmp.path().join("sys-lockdown");
        fs::create_dir(&user_dir).unwrap();
        fs::set_permissions(&user_dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir(&sys_dir).unwrap();

        let store = LockdownPairStore::new(user_dir.clone(), sys_dir);

        // Symlink must be rejected.
        let outside = tmp.path().join("secret.plist");
        fs::write(&outside, b"<plist/>").unwrap();
        symlink(&outside, user_dir.join("udid-symlink.plist")).unwrap();
        let err = store
            .read_pair_record("udid-symlink")
            .expect_err("symlink pair record must be rejected");
        assert!(err.to_string().contains("symlink"), "got: {err}");

        // Overly permissive file in user_dir must be rejected.
        let perm_path = user_dir.join("udid-perm.plist");
        fs::write(&perm_path, b"<plist/>").unwrap();
        fs::set_permissions(&perm_path, fs::Permissions::from_mode(0o644)).unwrap();
        let err = store
            .read_pair_record("udid-perm")
            .expect_err("0644 pair record must be rejected");
        assert!(err.to_string().contains("0600"), "got: {err}");

        // Oversized file must be rejected cleanly by bounded reader.
        let big_path = user_dir.join("udid-big.plist");
        fs::write(&big_path, vec![b'A'; MAX_PAIR_RECORD_BYTES + 16]).unwrap();
        fs::set_permissions(&big_path, fs::Permissions::from_mode(0o600)).unwrap();
        let err = store
            .read_pair_record("udid-big")
            .expect_err("oversized pair record must be rejected");
        assert!(err.to_string().contains("exceeds maximum"), "got: {err}");
    }

    #[cfg(unix)]
    #[test]
    fn embedded_usbmux_start_at_rejects_bare_relative_socket_filename() {
        let tmp = tempfile::tempdir().unwrap();
        let provider = Arc::new(MockUsbmuxProvider {
            devices: Vec::new(),
            refused_port: 9999,
        });
        let store = LockdownPairStore::new(tmp.path().join("u"), tmp.path().join("s"));
        let Err(err) =
            EmbeddedUsbmuxServer::start_at(PathBuf::from("bare.sock"), None, provider, store)
        else {
            panic!("bare relative socket path must be rejected");
        };
        match err {
            EmbeddedUsbmuxError::Io(io_err) => {
                assert_eq!(io_err.kind(), io::ErrorKind::InvalidInput);
            }
            other => panic!("expected InvalidInput I/O error, got: {other}"),
        }
    }
}
