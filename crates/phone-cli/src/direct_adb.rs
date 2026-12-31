//! Clean-room MIT serverless Direct ADB client (USB bulk via `nusb` + Wireless ADB TLS 1.3 & SPAKE2).
//!
//! Implements the public AOSP Android Debug Bridge wire protocol directly in pure safe Rust with
//! zero external `adb` binary or daemon required:
//! - 24-byte packet framing (`CNXN`, `AUTH`, `STLS`, `OPEN`, `OKAY`, `WRTE`, `CLSE`),
//! - RSA-2048 `~/.android/adbkey` management, Android `RSAPublicKey` struct encoding, and
//!   PKCS#1 v1.5 SHA-1 token signing,
//! - USB bulk transport via `nusb` (interface class `0xFF`, subclass `0x42`, protocol `0x01`)
//!   with zero-length packet termination and bounded timeouts,
//! - Wireless ADB TLS 1.3 (`STLS`) transport over TCP using `rustls` + `aws-lc-rs`,
//! - AOSP Wireless ADB pairing over TLS 1.3 + BoringSSL-compatible Ed25519 SPAKE2 +
//!   HKDF-SHA256 + AES-128-GCM (`phone android pair <host:port> <code>`),
//! - High-level stream, shell, raw `exec:` screenshot, `sync:` file push, and Android UI
//!   control operations.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aws_lc_rs::aead::{Aad, LessSafeKey, Nonce, UnboundKey, AES_128_GCM};
use aws_lc_rs::hkdf::{KeyType, Salt, HKDF_SHA256};
use curve25519_dalek::constants::ED25519_BASEPOINT_POINT;
use curve25519_dalek::edwards::{CompressedEdwardsY, EdwardsPoint};
use curve25519_dalek::scalar::Scalar;
use lusor_drivers::adb::{
    android_media_session_dispatch_cmd, android_permission_prompt_type_error,
    classify_android_form_factor, clipboard_unsupported_reason, encode_adb_text_args,
    is_android_permission_prompt, media_session_dispatch_failed, parse_current_display_size,
    parse_foreground_activity, parse_foreground_package, parse_pm_path_installed,
    parse_pm_uninstall_succeeded, validate_android_text, validate_open_url, validate_package_name,
    AdbConnection, AdbDevice, AdbDeviceState, DeviceOs, FormFactor, ANDROID_DISPLAY_SIZE_COMMAND,
    ANDROID_FOREGROUND_COMMAND, ASCII_CLIPBOARD_PASTE_MIN_CHARS,
};
use lusor_drivers::interact::RawScreen;
use lusor_drivers::uiautomator::{parse_uiautomator_snapshot, ScreenSize};
use nusb::descriptors::TransferType;
use nusb::transfer::{Buffer, Bulk, Direction as UsbDirection, In, Out, TransferError};
use nusb::{
    Device as UsbDevice, Endpoint, ErrorKind as UsbErrorKind, Interface as UsbInterface,
    MaybeFuture,
};
use rsa::pkcs1::{DecodeRsaPrivateKey, LineEnding};
use rsa::pkcs8::{DecodePrivateKey, EncodePrivateKey, EncodePublicKey};
use rsa::rand_core::{CryptoRng, Error as RandError, RngCore};
use rsa::traits::PublicKeyParts;
use rsa::{BigUint, Pkcs1v15Sign, RsaPrivateKey, RsaPublicKey};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{verify_tls12_signature, verify_tls13_signature, CryptoProvider};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::version::TLS13;
use rustls::{ClientConfig, ClientConnection, DigitallySignedStruct, SignatureScheme, StreamOwned};
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use thiserror::Error;

use crate::backend::single_quote_sh;
use crate::device_aliases::write_private_file_atomic;
use crate::output::{decode_base64, encode_base64};

/// ADB command constant `CNXN`.
pub const A_CNXN: u32 = 0x4e58_4e43;
/// ADB command constant `AUTH`.
pub const A_AUTH: u32 = 0x4854_5541;
/// ADB command constant `OPEN`.
pub const A_OPEN: u32 = 0x4e45_504f;
/// ADB command constant `OKAY`.
pub const A_OKAY: u32 = 0x5941_4b4f;
/// ADB command constant `CLSE`.
pub const A_CLSE: u32 = 0x4553_4c43;
/// ADB command constant `WRTE`.
pub const A_WRTE: u32 = 0x4554_5257;
/// ADB command constant `STLS` (Wireless ADB TLS 1.3 upgrade).
pub const A_STLS: u32 = 0x534c_5453;

/// Base ADB wire protocol version (`1.0.0`).
pub const A_VERSION: u32 = 0x0100_0000;
/// ADB wire protocol version supporting checksum skipping (`1.0.1`).
pub const A_VERSION_SKIP_CHECKSUM: u32 = 0x0100_0001;
/// ADB `STLS` protocol version (`1.0.0`).
pub const A_STLS_VERSION: u32 = 0x0100_0000;

/// ADB `AUTH` `arg0`: device sends a 20-byte random token.
pub const ADB_AUTH_TOKEN: u32 = 1;
/// ADB `AUTH` `arg0`: host sends PKCS#1 v1.5 SHA-1 signature over the token.
pub const ADB_AUTH_SIGNATURE: u32 = 2;
/// ADB `AUTH` `arg0`: host sends base64 Android `RSAPublicKey` + label.
pub const ADB_AUTH_RSAPUBLICKEY: u32 = 3;

/// Fixed ADB wire packet header length in bytes.
pub const ADB_HEADER_LEN: usize = 24;
/// Default maximum ADB packet payload requested during `CNXN`.
pub const DEFAULT_ADB_MAXDATA: u32 = 256 * 1024;
/// Hard ceiling on decoded ADB packet payload bytes to bound memory use.
pub const MAX_ADB_PACKET_PAYLOAD: usize = 1024 * 1024;
/// Hard ceiling on buffered output from a single `shell:` or `exec:` command (`32 MiB`).
pub const MAX_ADB_STREAM_OUTPUT_BYTES: usize = 32 * 1024 * 1024;

/// USB interface class for Android Debug Bridge (`0xFF` vendor-specific).
pub const ADB_USB_CLASS: u8 = 0xFF;
/// USB interface subclass for Android Debug Bridge (`0x42`).
pub const ADB_USB_SUBCLASS: u8 = 0x42;
/// USB interface protocol for Android Debug Bridge (`0x01`).
pub const ADB_USB_PROTOCOL: u8 = 0x01;

/// Android `RSAPublicKey` binary struct size for 2048-bit RSA keys (`524` bytes).
pub const ANDROID_RSA_PUBKEY_STRUCT_BYTES: usize = 524;

/// AOSP Wireless ADB pairing header version (`1`).
pub const PAIRING_PACKET_VERSION: u8 = 1;
/// AOSP Wireless ADB pairing packet type: SPAKE2 message (`0`).
pub const PAIRING_PACKET_SPAKE2_MSG: u8 = 0;
/// AOSP Wireless ADB pairing packet type: encrypted `PeerInfo` (`1`).
pub const PAIRING_PACKET_PEER_INFO: u8 = 1;
/// AOSP Wireless ADB `PeerInfo` fixed plaintext size (`8192` bytes).
pub const PAIRING_PEER_INFO_SIZE: usize = 8192;
/// Maximum allowed pairing packet payload size (`16384` bytes).
pub const PAIRING_MAX_PAYLOAD_SIZE: usize = PAIRING_PEER_INFO_SIZE * 2;
/// AOSP `PeerInfo` type: ADB RSA public key (`0`).
pub const PEER_INFO_ADB_RSA_PUB_KEY: u8 = 0;
/// AOSP `PeerInfo` type: ADB device GUID (`1`).
pub const PEER_INFO_ADB_DEVICE_GUID: u8 = 1;

const PAIRING_TLS_EXPORTER_LABEL: &[u8] = b"adb-label\0";
const PAIRING_TLS_EXPORTER_LEN: usize = 64;
const PAIRING_HKDF_INFO: &[u8] = b"adb pairing_auth aes-128-gcm key";
const PAIRING_CLIENT_NAME: &[u8] = b"adb pair client\0";
const PAIRING_SERVER_NAME: &[u8] = b"adb pair server\0";

/// `BoringSSL` Ed25519 SPAKE2 fixed generator `M` (compressed Edwards Y).
const SPAKE2_M_COMPRESSED: [u8; 32] = [
    0x5a, 0xda, 0x7e, 0x4b, 0xf6, 0xdd, 0xd9, 0xad, 0xb6, 0x62, 0x6d, 0x32, 0x13, 0x1c, 0x6b, 0x5c,
    0x51, 0xa1, 0xe3, 0x47, 0xa3, 0x47, 0x8f, 0x53, 0xcf, 0xcf, 0x44, 0x1b, 0x88, 0xee, 0xd1, 0x2e,
];

/// `BoringSSL` Ed25519 SPAKE2 fixed generator `N` (compressed Edwards Y).
const SPAKE2_N_COMPRESSED: [u8; 32] = [
    0x10, 0xe3, 0xdf, 0x0a, 0xe3, 0x7d, 0x8e, 0x7a, 0x99, 0xb5, 0xfe, 0x74, 0xb4, 0x46, 0x72, 0x10,
    0x3d, 0xbd, 0xdc, 0xbd, 0x06, 0xaf, 0x68, 0x0d, 0x71, 0x32, 0x9a, 0x11, 0x69, 0x3b, 0xc7, 0x78,
];

const DEFAULT_IO_TIMEOUT: Duration = Duration::from_secs(15);
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_PAIR_TIMEOUT: Duration = Duration::from_secs(15);
const USB_HANDSHAKE_RETRY_SETTLE: Duration = Duration::from_millis(75);
const USB_DROP_DRAIN_TIMEOUT: Duration = Duration::from_millis(50);
/// Short bounded timeout for passive USB Direct ADB readiness probes during `phone devices`.
pub const USB_READINESS_PROBE_TIMEOUT: Duration = Duration::from_millis(800);
const FORM_FACTOR_PROBE_CMD: &str = r#"echo "ch=$(getprop ro.build.characteristics)"; echo "mf=$(getprop ro.product.manufacturer)"; echo "md=$(getprop ro.product.model)"; pm list features 2>/dev/null"#;
const PNG_SIGNATURE: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
const KEYCODE_ENTER: u32 = 66;
const KEYCODE_V: u32 = 50;
const KEYCODE_CTRL_LEFT: u32 = 113;
const KEYCODE_PASTE: u32 = 279;
const ANDROID_KEYCOMBINATION_MIN_SDK: u32 = 33;
const INPUT_TEXT_CHUNK_PACING: Duration = Duration::from_millis(50);

/// Environment variable forcing serverless Direct ADB mode (`1`, `true`, `yes`).
pub const DIRECT_ADB_ENV: &str = "PHONE_CLI_DIRECT_ADB";
/// Environment variable explicitly opting into legacy plaintext TCP ADB (`1`, `true`, `yes`).
pub const ADB_ALLOW_PLAINTEXT_TCP_ENV: &str = "PHONE_CLI_ADB_ALLOW_PLAINTEXT_TCP";
/// Optional environment variable specifying a pinned Wireless Debugging TLS cert SHA-256 hex digest.
pub const ADB_TLS_PIN_SHA256_ENV: &str = "PHONE_CLI_ADB_TLS_PIN_SHA256";

const MAX_ADB_KEY_FILE_BYTES: u64 = 64 * 1024;
const MAX_KNOWN_DEVICES_FILE_BYTES: u64 = 1024 * 1024;
const KNOWN_DEVICES_FILENAME: &str = "phone-cli-known-devices.json";

/// Returns `true` when legacy plaintext TCP ADB is explicitly enabled via env.
#[must_use]
pub fn allow_plaintext_tcp_env_enabled() -> bool {
    std::env::var(ADB_ALLOW_PLAINTEXT_TCP_ENV).is_ok_and(|raw| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Errors returned by the serverless Direct ADB implementation.
#[derive(Debug, Error)]
pub enum DirectAdbError {
    /// Underlying socket, stream, or filesystem I/O error.
    #[error("direct-adb I/O error: {0}")]
    Io(#[from] io::Error),
    /// USB enumeration, claim, or bulk transfer error.
    #[error("direct-adb USB error: {0}")]
    Usb(String),
    /// TLS 1.3 configuration or handshake error.
    #[error("direct-adb TLS error: {0}")]
    Tls(String),
    /// ADB handshake or key authentication failure.
    #[error("direct-adb authentication error: {0}")]
    Auth(String),
    /// Wire protocol framing, checksum, or state violation.
    #[error("direct-adb protocol error: {0}")]
    Protocol(String),
    /// RSA key generation, loading, encoding, or signing failure.
    #[error("direct-adb key error: {0}")]
    Key(String),
    /// Wireless ADB SPAKE2 pairing failure.
    #[error("direct-adb wireless pairing error: {0}")]
    Pairing(String),
    /// Operation exceeded its bounded deadline.
    #[error("direct-adb operation timed out: {0}")]
    Timeout(String),
    /// Target Android device could not be found.
    #[error("direct-adb device not found: {0}")]
    DeviceNotFound(String),
    /// Remote stream closed unexpectedly.
    #[error("direct-adb stream closed: {0}")]
    StreamClosed(String),
    /// Caller-supplied parameter failed validation.
    #[error("invalid direct-adb parameter: {0}")]
    InvalidInput(String),
    /// Bare untargeted typing was refused because an Android permission prompt is in front.
    #[error("{}", android_permission_prompt_type_error(package))]
    PermissionPrompt {
        /// Foreground Android package name of the active permission prompt.
        package: String,
    },
}

/// Transport backing a [`DirectAdbSession`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectAdbTransportKind {
    /// Pure-Rust USB bulk transport via `nusb`.
    Usb,
    /// Plain TCP transport (e.g. emulator or legacy `tcpip:5555`).
    Tcp,
    /// Wireless ADB TLS 1.3 transport upgraded via `STLS`.
    WirelessTls,
    /// In-memory mock transport used in deterministic tests.
    Mock,
}

impl DirectAdbTransportKind {
    /// Short canonical transport label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Usb => "usb",
            Self::Tcp | Self::WirelessTls => "wifi",
            Self::Mock => "mock",
        }
    }
}

/// Returns `true` when `PHONE_CLI_DIRECT_ADB` requests serverless Direct ADB mode.
#[must_use]
pub fn direct_adb_env_enabled() -> bool {
    std::env::var(DIRECT_ADB_ENV).ok().is_some_and(|raw| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Returns `true` when `target` looks like a TCP `host:port` Wireless ADB target.
#[must_use]
pub fn is_wireless_adb_target(target: &str) -> bool {
    let trimmed = target.trim();
    if trimmed.is_empty() || trimmed.contains("://") || trimmed.chars().any(char::is_whitespace) {
        return false;
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some((host, port_part)) = rest.split_once("]:") {
            return !host.is_empty() && port_part.parse::<u16>().is_ok_and(|port| port > 0);
        }
        return false;
    }
    if let Some((host, port_part)) = trimmed.rsplit_once(':') {
        return !host.is_empty()
            && !host.contains(':')
            && port_part.parse::<u16>().is_ok_and(|port| port > 0);
    }
    false
}

/// Computes the AOSP ADB `data_crc32` payload checksum (wrapping 32-bit byte sum).
#[must_use]
pub fn adb_payload_checksum(data: &[u8]) -> u32 {
    data.iter()
        .fold(0u32, |acc, &byte| acc.wrapping_add(u32::from(byte)))
}

/// Decoded 24-byte ADB wire packet header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdbPacketHeader {
    /// 4-byte ASCII command identifier (`A_CNXN`, `A_AUTH`, `A_OPEN`, ...).
    pub command: u32,
    /// First command-specific 32-bit argument.
    pub arg0: u32,
    /// Second command-specific 32-bit argument.
    pub arg1: u32,
    /// Payload length in bytes following the header.
    pub data_length: u32,
    /// Payload checksum (`adb_payload_checksum`, ignored by peers >= `0x0100_0001`).
    pub data_crc32: u32,
    /// Integrity check word equal to `command ^ 0xFFFF_FFFF`.
    pub magic: u32,
}

impl AdbPacketHeader {
    /// Constructs a valid header with `magic = command ^ 0xFFFF_FFFF`.
    #[must_use]
    pub const fn new(
        command: u32,
        arg0: u32,
        arg1: u32,
        data_length: u32,
        data_crc32: u32,
    ) -> Self {
        Self {
            command,
            arg0,
            arg1,
            data_length,
            data_crc32,
            magic: command ^ 0xFFFF_FFFF,
        }
    }

    /// Serializes the header into 24 little-endian bytes.
    #[must_use]
    pub fn encode(&self) -> [u8; ADB_HEADER_LEN] {
        let mut out = [0u8; ADB_HEADER_LEN];
        out[0..4].copy_from_slice(&self.command.to_le_bytes());
        out[4..8].copy_from_slice(&self.arg0.to_le_bytes());
        out[8..12].copy_from_slice(&self.arg1.to_le_bytes());
        out[12..16].copy_from_slice(&self.data_length.to_le_bytes());
        out[16..20].copy_from_slice(&self.data_crc32.to_le_bytes());
        out[20..24].copy_from_slice(&self.magic.to_le_bytes());
        out
    }

    /// Decodes and validates a 24-byte ADB header.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::Protocol`] when `magic != command ^ 0xFFFF_FFFF` or when
    /// `data_length` exceeds [`MAX_ADB_PACKET_PAYLOAD`].
    pub fn decode(bytes: &[u8; ADB_HEADER_LEN]) -> Result<Self, DirectAdbError> {
        let command = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let arg0 = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        let arg1 = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        let data_length = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]);
        let data_crc32 = u32::from_le_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let magic = u32::from_le_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);

        let expected_magic = command ^ 0xFFFF_FFFF;
        if magic != expected_magic {
            return Err(DirectAdbError::Protocol(format!(
                "invalid ADB packet magic: got 0x{magic:08x}, expected 0x{expected_magic:08x}"
            )));
        }
        if (data_length as usize) > MAX_ADB_PACKET_PAYLOAD {
            return Err(DirectAdbError::Protocol(format!(
                "ADB packet payload length {data_length} exceeds {MAX_ADB_PACKET_PAYLOAD}-byte limit"
            )));
        }
        Ok(Self {
            command,
            arg0,
            arg1,
            data_length,
            data_crc32,
            magic,
        })
    }
}

/// Complete ADB wire packet (24-byte header + payload bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdbPacket {
    /// 4-byte ASCII command word.
    pub command: u32,
    /// First argument word.
    pub arg0: u32,
    /// Second argument word.
    pub arg1: u32,
    /// Payload bytes.
    pub data: Vec<u8>,
}

impl AdbPacket {
    /// Creates a new packet.
    #[must_use]
    pub fn new(command: u32, arg0: u32, arg1: u32, data: Vec<u8>) -> Self {
        Self {
            command,
            arg0,
            arg1,
            data,
        }
    }

    /// Creates a `CNXN` packet advertising protocol version, maxdata, and host banner.
    #[must_use]
    pub fn cnxn(version: u32, maxdata: u32, banner: &str) -> Self {
        let mut data = banner.as_bytes().to_vec();
        if !data.ends_with(&[0]) {
            data.push(0);
        }
        Self::new(A_CNXN, version, maxdata, data)
    }

    /// Creates an `AUTH(SIGNATURE)` packet.
    #[must_use]
    pub fn auth_signature(signature: Vec<u8>) -> Self {
        Self::new(A_AUTH, ADB_AUTH_SIGNATURE, 0, signature)
    }

    /// Creates an `AUTH(RSAPUBLICKEY)` packet with a NUL-terminated Android public key line.
    #[must_use]
    pub fn auth_pubkey(pubkey_line: &str) -> Self {
        let mut data = pubkey_line.as_bytes().to_vec();
        if !data.ends_with(&[0]) {
            data.push(0);
        }
        Self::new(A_AUTH, ADB_AUTH_RSAPUBLICKEY, 0, data)
    }

    /// Creates an `STLS` upgrade packet.
    #[must_use]
    pub fn stls() -> Self {
        Self::new(A_STLS, A_STLS_VERSION, 0, Vec::new())
    }

    /// Creates an `OPEN` packet for a destination service (NUL-terminated).
    #[must_use]
    pub fn open(local_id: u32, destination: &str) -> Self {
        let mut data = destination.as_bytes().to_vec();
        if !data.ends_with(&[0]) {
            data.push(0);
        }
        Self::new(A_OPEN, local_id, 0, data)
    }

    /// Creates an `OKAY` acknowledgment packet.
    #[must_use]
    pub fn okay(local_id: u32, remote_id: u32) -> Self {
        Self::new(A_OKAY, local_id, remote_id, Vec::new())
    }

    /// Creates a `WRTE` data packet.
    #[must_use]
    pub fn wrte(local_id: u32, remote_id: u32, payload: Vec<u8>) -> Self {
        Self::new(A_WRTE, local_id, remote_id, payload)
    }

    /// Creates a `CLSE` stream-close packet.
    #[must_use]
    pub fn clse(local_id: u32, remote_id: u32) -> Self {
        Self::new(A_CLSE, local_id, remote_id, Vec::new())
    }

    /// Computes the wire header for this packet.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::Protocol`] if the payload exceeds `u32::MAX` or
    /// [`MAX_ADB_PACKET_PAYLOAD`].
    pub fn header(&self) -> Result<AdbPacketHeader, DirectAdbError> {
        if self.data.len() > MAX_ADB_PACKET_PAYLOAD {
            return Err(DirectAdbError::Protocol(format!(
                "ADB payload length {} exceeds {MAX_ADB_PACKET_PAYLOAD}-byte limit",
                self.data.len()
            )));
        }
        let len = u32::try_from(self.data.len())
            .map_err(|_| DirectAdbError::Protocol("ADB payload length overflow".to_string()))?;
        Ok(AdbPacketHeader::new(
            self.command,
            self.arg0,
            self.arg1,
            len,
            adb_payload_checksum(&self.data),
        ))
    }

    /// Encodes header and payload into a contiguous byte vector.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::Protocol`] if the payload exceeds the wire limit.
    pub fn encode(&self) -> Result<Vec<u8>, DirectAdbError> {
        let hdr = self.header()?;
        let mut out = Vec::with_capacity(ADB_HEADER_LEN + self.data.len());
        out.extend_from_slice(&hdr.encode());
        out.extend_from_slice(&self.data);
        Ok(out)
    }

    /// Decodes a packet from a byte slice containing the 24-byte header followed by its payload.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::Protocol`] on truncation, invalid magic, length mismatch, or
    /// checksum mismatch when `verify_checksum` is `true`.
    pub fn decode(bytes: &[u8], verify_checksum: bool) -> Result<Self, DirectAdbError> {
        if bytes.len() < ADB_HEADER_LEN {
            return Err(DirectAdbError::Protocol(format!(
                "truncated ADB packet: got {} bytes, need at least {ADB_HEADER_LEN}",
                bytes.len()
            )));
        }
        let mut hdr_buf = [0u8; ADB_HEADER_LEN];
        hdr_buf.copy_from_slice(&bytes[..ADB_HEADER_LEN]);
        let hdr = AdbPacketHeader::decode(&hdr_buf)?;
        let expected_total = ADB_HEADER_LEN + (hdr.data_length as usize);
        if bytes.len() != expected_total {
            return Err(DirectAdbError::Protocol(format!(
                "ADB packet size mismatch: got {} bytes, header expects {expected_total}",
                bytes.len()
            )));
        }
        let data = bytes[ADB_HEADER_LEN..expected_total].to_vec();
        if verify_checksum {
            let actual_crc = adb_payload_checksum(&data);
            if actual_crc != hdr.data_crc32 {
                return Err(DirectAdbError::Protocol(format!(
                    "ADB packet checksum mismatch: got 0x{actual_crc:08x}, header had 0x{:08x}",
                    hdr.data_crc32
                )));
            }
        }
        Ok(Self {
            command: hdr.command,
            arg0: hdr.arg0,
            arg1: hdr.arg1,
            data,
        })
    }
}

/// Safe CSPRNG adapter backed by `aws_lc_rs::rand::fill` for `rsa::rand_core`.
struct AwsLcRng;

impl RngCore for AwsLcRng {
    fn next_u32(&mut self) -> u32 {
        let mut buf = [0u8; 4];
        self.fill_bytes(&mut buf);
        u32::from_le_bytes(buf)
    }

    fn next_u64(&mut self) -> u64 {
        let mut buf = [0u8; 8];
        self.fill_bytes(&mut buf);
        u64::from_le_bytes(buf)
    }

    fn fill_bytes(&mut self, dest: &mut [u8]) {
        assert!(
            aws_lc_rs::rand::fill(dest).is_ok(),
            "aws-lc-rs CSPRNG failure"
        );
    }

    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), RandError> {
        aws_lc_rs::rand::fill(dest).map_err(|_| {
            // INVARIANT: NonZeroU32::new(1) is always Some.
            RandError::from(std::num::NonZeroU32::MIN)
        })
    }
}

impl CryptoRng for AwsLcRng {}

fn fill_random(buf: &mut [u8]) -> Result<(), DirectAdbError> {
    aws_lc_rs::rand::fill(buf)
        .map_err(|_| DirectAdbError::Key("CSPRNG failed to generate random bytes".to_string()))
}

/// RSA-2048 key pair used for ADB `AUTH` signing and Wireless ADB TLS 1.3 client authentication.
///
/// Custom [`fmt::Debug`] deliberately redacts private key material.
#[derive(Clone)]
pub struct AdbKeyPair {
    private: RsaPrivateKey,
    public: RsaPublicKey,
    key_label: String,
    source_path: Option<PathBuf>,
}

impl fmt::Debug for AdbKeyPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AdbKeyPair")
            .field("bits", &(self.public.size() * 8))
            .field("key_label", &self.key_label)
            .field("source_path", &self.source_path)
            .field("private", &"[redacted]")
            .finish()
    }
}

impl AdbKeyPair {
    /// Returns the default `~/.android/adbkey` path.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::Key`] when the user's home directory cannot be resolved.
    pub fn default_path() -> Result<PathBuf, DirectAdbError> {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .ok_or_else(|| {
                DirectAdbError::Key("unable to determine home directory for adbkey".to_string())
            })?;
        Ok(home.join(".android").join("adbkey"))
    }

    /// Generates an in-memory RSA-2048 ADB key pair without touching disk.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::Key`] if key generation fails.
    pub fn generate_in_memory() -> Result<Self, DirectAdbError> {
        let mut rng = AwsLcRng;
        let private = RsaPrivateKey::new(&mut rng, 2048)
            .map_err(|err| DirectAdbError::Key(format!("RSA-2048 generation failed: {err}")))?;
        let public = RsaPublicKey::from(&private);
        Ok(Self {
            private,
            public,
            key_label: default_adb_key_label(),
            source_path: None,
        })
    }

    /// Loads an existing RSA-2048 private key from `path` (PKCS#1 or PKCS#8 PEM), or generates
    /// a new key and persists it with owner-only `0700`/`0600` permissions.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::Key`] on parse, permission, or filesystem failure.
    pub fn load_or_generate(path: &Path) -> Result<Self, DirectAdbError> {
        if fs::symlink_metadata(path).is_ok() {
            return Self::load_from_path(path);
        }
        let mut pair = Self::generate_in_memory()?;
        pair.save_to_path(path)?;
        pair.source_path = Some(path.to_path_buf());
        Ok(pair)
    }

    /// Loads an existing RSA private key from `path` without modifying it.
    ///
    /// Rejects symlinks and overly permissive file or parent directory permissions on Unix.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::Key`] if permissions are unsafe or the file cannot be read or
    /// parsed as 2048-bit RSA PEM.
    pub fn load_from_path(path: &Path) -> Result<Self, DirectAdbError> {
        verify_private_key_path(path)?;
        let file = fs::File::open(path).map_err(|err| {
            DirectAdbError::Key(format!(
                "failed to open adbkey at {}: {err}",
                path.display()
            ))
        })?;
        let mut raw = Vec::new();
        file.take(MAX_ADB_KEY_FILE_BYTES + 1)
            .read_to_end(&mut raw)
            .map_err(|err| {
                DirectAdbError::Key(format!(
                    "failed to read adbkey at {}: {err}",
                    path.display()
                ))
            })?;
        if raw.len() as u64 > MAX_ADB_KEY_FILE_BYTES {
            return Err(DirectAdbError::Key(format!(
                "adbkey at {} exceeds maximum allowed size ({MAX_ADB_KEY_FILE_BYTES} bytes)",
                path.display()
            )));
        }
        let pem = String::from_utf8(raw).map_err(|_| {
            DirectAdbError::Key(format!(
                "adbkey at {} is not valid UTF-8 PEM",
                path.display()
            ))
        })?;
        let private = RsaPrivateKey::from_pkcs8_pem(&pem)
            .or_else(|_| RsaPrivateKey::from_pkcs1_pem(&pem))
            .map_err(|_| {
                DirectAdbError::Key(format!(
                    "failed to parse RSA private key PEM at {}",
                    path.display()
                ))
            })?;
        if private.size() != 256 {
            return Err(DirectAdbError::Key(format!(
                "adbkey at {} is {}-bit; Android ADB requires 2048-bit RSA",
                path.display(),
                private.size() * 8
            )));
        }
        let public = RsaPublicKey::from(&private);
        Ok(Self {
            private,
            public,
            key_label: default_adb_key_label(),
            source_path: Some(path.to_path_buf()),
        })
    }

    /// Loads `~/.android/adbkey` if it already exists without creating or modifying files.
    #[must_use]
    pub fn load_existing_default() -> Option<Self> {
        let path = Self::default_path().ok()?;
        let meta = fs::symlink_metadata(&path).ok()?;
        if !meta.file_type().is_file() {
            return None;
        }
        Self::load_from_path(&path).ok()
    }

    /// Loads `~/.android/adbkey`, generating it on first use.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::Key`] if the default key cannot be resolved, loaded, or created.
    pub fn load_or_generate_default() -> Result<Self, DirectAdbError> {
        let path = Self::default_path()?;
        Self::load_or_generate(&path)
    }

    fn save_to_path(&self, path: &Path) -> Result<(), DirectAdbError> {
        if let Some(parent) = path.parent() {
            ensure_owner_only_dir(parent)?;
        }
        let pem = self
            .private
            .to_pkcs8_pem(LineEnding::LF)
            .map_err(|_| DirectAdbError::Key("failed to encode adbkey PEM".to_string()))?;
        write_private_file_atomic(path, pem.as_bytes()).map_err(|err| {
            DirectAdbError::Key(format!(
                "failed to persist adbkey at {}: {}",
                path.display(),
                err.message
            ))
        })?;
        let pub_path = PathBuf::from(format!("{}.pub", path.display()));
        let pub_line = format!("{}\n", self.android_pubkey_line()?);
        let _ = write_private_file_atomic(&pub_path, pub_line.as_bytes());
        Ok(())
    }

    /// Returns the filesystem path this key was loaded from or written to, if any.
    #[must_use]
    pub fn source_path(&self) -> Option<&Path> {
        self.source_path.as_deref()
    }

    /// Returns the RSA public key.
    #[must_use]
    pub const fn public_key(&self) -> &RsaPublicKey {
        &self.public
    }

    /// Encodes the public key in Android's 524-byte `RSAPublicKey` binary struct format.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::Key`] if the key is not 2048-bit RSA or has an unsupported exponent.
    pub fn android_pubkey_struct(&self) -> Result<Vec<u8>, DirectAdbError> {
        encode_android_rsa_pubkey(&self.public)
    }

    /// Formats the standard `<base64> <label>` Android ADB public key string.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::Key`] if encoding fails.
    pub fn android_pubkey_line(&self) -> Result<String, DirectAdbError> {
        let raw = self.android_pubkey_struct()?;
        Ok(format!("{} {}", encode_base64(&raw), self.key_label))
    }

    /// Signs a 20-byte ADB `AUTH_TOKEN` using PKCS#1 v1.5 SHA-1 `DigestInfo` (prehashed).
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::Key`] if the token is empty or signing fails.
    pub fn sign_auth_token(&self, token: &[u8]) -> Result<Vec<u8>, DirectAdbError> {
        if token.is_empty() {
            return Err(DirectAdbError::Key("empty ADB AUTH token".to_string()));
        }
        self.private
            .sign(Pkcs1v15Sign::new::<Sha1>(), token)
            .map_err(|_| DirectAdbError::Key("failed to sign ADB AUTH token".to_string()))
    }

    /// Verifies a PKCS#1 v1.5 SHA-1 signature produced by [`Self::sign_auth_token`].
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::Auth`] if verification fails.
    pub fn verify_auth_token(&self, token: &[u8], signature: &[u8]) -> Result<(), DirectAdbError> {
        self.public
            .verify(Pkcs1v15Sign::new::<Sha1>(), token, signature)
            .map_err(|_| DirectAdbError::Auth("ADB AUTH signature verification failed".to_string()))
    }

    /// Encodes the private key as PKCS#8 DER for `rustls`.
    fn private_key_pkcs8_der(&self) -> Result<Vec<u8>, DirectAdbError> {
        self.private
            .to_pkcs8_der()
            .map(|doc| doc.as_bytes().to_vec())
            .map_err(|_| DirectAdbError::Key("failed to encode private key DER".to_string()))
    }

    /// Generates a self-signed DER-encoded X.509 v3 certificate for Wireless ADB TLS 1.3.
    ///
    /// Uses subject/issuer `C=US, O=Android, CN=Adb` and `sha256WithRSAEncryption` per AOSP
    /// `crypto/x509_generator.cpp`.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::Key`] if DER encoding or signing fails.
    pub fn self_signed_x509_der(&self) -> Result<Vec<u8>, DirectAdbError> {
        let spki = self.public.to_public_key_der().map_err(|_| {
            DirectAdbError::Key("failed to encode SubjectPublicKeyInfo".to_string())
        })?;

        let mut serial = [0u8; 8];
        fill_random(&mut serial)?;
        serial[0] = (serial[0] & 0x7F) | 0x40;

        let sig_alg_id = der_sha256_rsa_algorithm_id();
        let name = der_adb_x509_name();
        let validity = der_adb_x509_validity();

        let mut tbs_body = Vec::with_capacity(512);
        let version_int = der_tlv(0x02, &[2]);
        tbs_body.extend_from_slice(&der_tlv(0xA0, &version_int));
        tbs_body.extend_from_slice(&der_integer(&serial));
        tbs_body.extend_from_slice(&sig_alg_id);
        tbs_body.extend_from_slice(&name);
        tbs_body.extend_from_slice(&validity);
        tbs_body.extend_from_slice(&name);
        tbs_body.extend_from_slice(spki.as_bytes());

        let tbs_der = der_tlv(0x30, &tbs_body);
        let digest = Sha256::digest(&tbs_der);
        let sig = self
            .private
            .sign(Pkcs1v15Sign::new::<Sha256>(), &digest)
            .map_err(|_| DirectAdbError::Key("failed to sign X.509 certificate".to_string()))?;

        let mut bit_string = Vec::with_capacity(1 + sig.len());
        bit_string.push(0x00);
        bit_string.extend_from_slice(&sig);

        let mut cert_body =
            Vec::with_capacity(tbs_der.len() + sig_alg_id.len() + bit_string.len() + 16);
        cert_body.extend_from_slice(&tbs_der);
        cert_body.extend_from_slice(&sig_alg_id);
        cert_body.extend_from_slice(&der_tlv(0x03, &bit_string));
        Ok(der_tlv(0x30, &cert_body))
    }

    fn tls_client_config_with_verifier(
        &self,
        provider: Arc<CryptoProvider>,
        verifier: Arc<dyn ServerCertVerifier>,
    ) -> Result<Arc<ClientConfig>, DirectAdbError> {
        let cert_der = CertificateDer::from(self.self_signed_x509_der()?);
        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.private_key_pkcs8_der()?));
        let cfg = ClientConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&TLS13])
            .map_err(|err| DirectAdbError::Tls(format!("TLS 1.3 config failed: {err}")))?
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_client_auth_cert(vec![cert_der], key_der)
            .map_err(|err| DirectAdbError::Tls(format!("client cert setup failed: {err}")))?;
        Ok(Arc::new(cfg))
    }

    /// Builds a TLS 1.3-only `rustls::ClientConfig` for Wireless Debugging SPAKE2 pairing,
    /// where the 6-digit pairing code and TLS exporter authenticate the peer.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::Tls`] if TLS configuration fails.
    pub fn tls_client_config_for_pairing(&self) -> Result<Arc<ClientConfig>, DirectAdbError> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let verifier = Arc::new(AcceptAnyAdbServerCert {
            provider: Arc::clone(&provider),
        });
        self.tls_client_config_with_verifier(provider, verifier)
    }

    /// Builds a TLS 1.3-only `rustls::ClientConfig` for paired Wireless Debugging (`STLS`)
    /// connections, presenting this key's client certificate and accepting Android `adbd`'s
    /// ephemeral per-connection self-signed server certificate.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::Tls`] if TLS configuration fails.
    pub fn tls_client_config_for_wireless(&self) -> Result<Arc<ClientConfig>, DirectAdbError> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let verifier = Arc::new(AcceptAnyAdbServerCert {
            provider: Arc::clone(&provider),
        });
        self.tls_client_config_with_verifier(provider, verifier)
    }

    /// Builds a TLS 1.3-only `rustls::ClientConfig` that pins the remote device certificate to
    /// an explicit `expected_sha256` fingerprint.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::Tls`] if TLS configuration fails.
    pub fn tls_client_config_pinned(
        &self,
        expected_sha256: [u8; 32],
    ) -> Result<Arc<ClientConfig>, DirectAdbError> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let verifier = Arc::new(PinnedAdbServerCertVerifier {
            provider: Arc::clone(&provider),
            expected_sha256,
        });
        self.tls_client_config_with_verifier(provider, verifier)
    }
}

/// One permission or file-type issue found while probing `~/.android` and `~/.android/adbkey`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AdbKeyStorageIssue {
    /// Target being inspected (`"dir"` for `~/.android` or `"key"` for `~/.android/adbkey`).
    pub target: &'static str,
    /// Filesystem path that failed validation.
    pub path: PathBuf,
    /// Observed Unix permission bits (`0o777` mask), when applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actual_mode: Option<u32>,
    /// Expected Unix permission bits (`0o700` for directory, `0o600` for key), when applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_mode: Option<u32>,
    /// Human-readable problem description including current and expected modes when applicable.
    pub detail: String,
    /// Optional shell `chmod` command that fixes the permission issue.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix_command: Option<String>,
    /// Human-readable remediation instruction when no single `chmod` command suffices.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix_hint: Option<String>,
}

impl AdbKeyStorageIssue {
    fn to_error_message(&self) -> String {
        if let Some(cmd) = &self.fix_command {
            format!("{}; run `{cmd}`", self.detail)
        } else if let Some(hint) = &self.fix_hint {
            format!("{}; {hint}", self.detail)
        } else {
            self.detail.clone()
        }
    }
}

fn format_shell_path(path: &Path) -> String {
    let raw = path.display().to_string();
    if !raw.is_empty()
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b'~'))
    {
        raw
    } else {
        single_quote_sh(&raw)
    }
}

fn inspect_adb_key_dir(parent: &Path, require_exists: bool) -> Option<AdbKeyStorageIssue> {
    let pmeta = match fs::symlink_metadata(parent) {
        Ok(meta) => meta,
        Err(err) if !require_exists && err.kind() == io::ErrorKind::NotFound => return None,
        Err(err) => {
            return Some(AdbKeyStorageIssue {
                target: "dir",
                path: parent.to_path_buf(),
                actual_mode: None,
                expected_mode: Some(0o700),
                detail: format!(
                    "failed to inspect adbkey parent directory {}: {err}",
                    parent.display()
                ),
                fix_command: None,
                fix_hint: Some(format!(
                    "ensure {} is a readable owner-only directory (0700)",
                    format_shell_path(parent)
                )),
            });
        }
    };
    if pmeta.file_type().is_symlink() || !pmeta.is_dir() {
        return Some(AdbKeyStorageIssue {
            target: "dir",
            path: parent.to_path_buf(),
            actual_mode: None,
            expected_mode: Some(0o700),
            detail: format!(
                "adbkey parent directory {} must be a real directory, not a symlink (expected 0700)",
                parent.display()
            ),
            fix_command: None,
            fix_hint: Some(format!(
                "replace {} with a real owner-only directory (`chmod 700 {}`)",
                format_shell_path(parent),
                format_shell_path(parent)
            )),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let pmode = pmeta.permissions().mode() & 0o777;
        if pmode & 0o077 != 0 {
            let cmd = format!("chmod 700 {}", format_shell_path(parent));
            return Some(AdbKeyStorageIssue {
                target: "dir",
                path: parent.to_path_buf(),
                actual_mode: Some(pmode),
                expected_mode: Some(0o700),
                detail: format!(
                    "adbkey parent directory {} has overly permissive permissions {:04o} (expected 0700)",
                    parent.display(),
                    pmode
                ),
                fix_command: Some(cmd),
                fix_hint: None,
            });
        }
    }
    None
}

fn inspect_adb_key_file(path: &Path, require_exists: bool) -> Option<AdbKeyStorageIssue> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if !require_exists && err.kind() == io::ErrorKind::NotFound => return None,
        Err(err) => {
            return Some(AdbKeyStorageIssue {
                target: "key",
                path: path.to_path_buf(),
                actual_mode: None,
                expected_mode: Some(0o600),
                detail: format!("failed to inspect adbkey at {}: {err}", path.display()),
                fix_command: None,
                fix_hint: Some(format!(
                    "ensure {} is a readable owner-only regular file (0600)",
                    format_shell_path(path)
                )),
            });
        }
    };
    if meta.file_type().is_symlink() {
        return Some(AdbKeyStorageIssue {
            target: "key",
            path: path.to_path_buf(),
            actual_mode: None,
            expected_mode: Some(0o600),
            detail: format!(
                "refusing to load adbkey symlink at {} (expected regular 0600 file)",
                path.display()
            ),
            fix_command: None,
            fix_hint: Some(format!(
                "replace {} with a regular owner-only file (`chmod 600 {}`)",
                format_shell_path(path),
                format_shell_path(path)
            )),
        });
    }
    if !meta.file_type().is_file() {
        return Some(AdbKeyStorageIssue {
            target: "key",
            path: path.to_path_buf(),
            actual_mode: None,
            expected_mode: Some(0o600),
            detail: format!(
                "adbkey at {} is not a regular file (expected 0600 file)",
                path.display()
            ),
            fix_command: None,
            fix_hint: Some(format!(
                "replace {} with a regular owner-only file (`chmod 600 {}`)",
                format_shell_path(path),
                format_shell_path(path)
            )),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            let cmd = format!("chmod 600 {}", format_shell_path(path));
            return Some(AdbKeyStorageIssue {
                target: "key",
                path: path.to_path_buf(),
                actual_mode: Some(mode),
                expected_mode: Some(0o600),
                detail: format!(
                    "adbkey at {} has overly permissive permissions {:04o} (expected 0600)",
                    path.display(),
                    mode
                ),
                fix_command: Some(cmd),
                fix_hint: None,
            });
        }
    }
    None
}

/// Read-only probe of Direct ADB key storage (`~/.android` expected `0700`, `~/.android/adbkey`
/// expected `0600`, no symlinks).
///
/// Missing paths are treated as clean because Direct ADB creates them with owner-only permissions
/// on first use. Never creates or modifies files or directories.
#[must_use]
pub fn probe_adb_key_storage(key_path: &Path) -> Vec<AdbKeyStorageIssue> {
    let mut issues = Vec::new();
    if let Some(parent) = key_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if let Some(issue) = inspect_adb_key_dir(parent, false) {
            issues.push(issue);
        }
    }
    if let Some(issue) = inspect_adb_key_file(key_path, false) {
        issues.push(issue);
    }
    issues
}

fn verify_private_key_path(path: &Path) -> Result<(), DirectAdbError> {
    if let Some(issue) = inspect_adb_key_file(path, true) {
        return Err(DirectAdbError::Key(issue.to_error_message()));
    }
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if let Some(issue) = inspect_adb_key_dir(parent, true) {
            return Err(DirectAdbError::Key(issue.to_error_message()));
        }
    }
    Ok(())
}

fn default_adb_key_label() -> String {
    let user = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .unwrap_or_else(|_| "phone".to_string());
    let sanitized: String = user
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(32)
        .collect();
    if sanitized.is_empty() {
        "phone@phone-cli".to_string()
    } else {
        format!("{sanitized}@phone-cli")
    }
}

/// Ensures `dir` exists with owner-only `0700` permissions on Unix.
pub(crate) fn ensure_owner_only_dir(dir: &Path) -> Result<(), DirectAdbError> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Encodes a 2048-bit [`RsaPublicKey`] into Android's 524-byte `RSAPublicKey` binary layout.
///
/// Layout (all little-endian):
/// - `modulus_size_words: u32` (`64`),
/// - `n0inv: u32` (`-n[0]^-1 mod 2^32`),
/// - `n: [u8; 256]` (modulus little-endian),
/// - `rr: [u8; 256]` (`2^4096 mod n` little-endian),
/// - `exponent: u32` (typically `65537`).
///
/// # Errors
///
/// Returns [`DirectAdbError::Key`] when the modulus is not 2048 bits or the exponent exceeds `u32`.
pub fn encode_android_rsa_pubkey(pub_key: &RsaPublicKey) -> Result<Vec<u8>, DirectAdbError> {
    let n = pub_key.n();
    let e = pub_key.e();
    let n_raw = n.to_bytes_le();
    if n_raw.len() != 256 {
        return Err(DirectAdbError::Key(format!(
            "Android ADB requires 2048-bit RSA modulus (got {} bytes)",
            n_raw.len()
        )));
    }
    let e_bytes = e.to_bytes_le();
    if e_bytes.is_empty() || e_bytes.len() > 4 {
        return Err(DirectAdbError::Key(
            "RSA exponent does not fit in u32".to_string(),
        ));
    }
    let mut e_padded = [0u8; 4];
    e_padded[..e_bytes.len()].copy_from_slice(&e_bytes);
    let exponent = u32::from_le_bytes(e_padded);

    let n0 = u32::from_le_bytes([n_raw[0], n_raw[1], n_raw[2], n_raw[3]]);
    if n0 & 1 == 0 {
        return Err(DirectAdbError::Key("RSA modulus must be odd".to_string()));
    }
    let n0inv = mod_neg_inverse_u32(n0);

    // rr = (2^2048)^2 mod n = 2^4096 mod n
    let r = BigUint::from(1u8) << 2048usize;
    let rr = (&r * &r) % n;
    let mut rr_le = rr.to_bytes_le();
    if rr_le.len() > 256 {
        return Err(DirectAdbError::Key(
            "computed R^2 mod N exceeds 256 bytes".to_string(),
        ));
    }
    rr_le.resize(256, 0);

    let mut out = Vec::with_capacity(ANDROID_RSA_PUBKEY_STRUCT_BYTES);
    out.extend_from_slice(&64u32.to_le_bytes());
    out.extend_from_slice(&n0inv.to_le_bytes());
    out.extend_from_slice(&n_raw);
    out.extend_from_slice(&rr_le);
    out.extend_from_slice(&exponent.to_le_bytes());
    debug_assert_eq!(out.len(), ANDROID_RSA_PUBKEY_STRUCT_BYTES);
    Ok(out)
}

/// Computes `-n0^-1 mod 2^32` for an odd `n0` using 5 Newton-Raphson iterations.
const fn mod_neg_inverse_u32(n0: u32) -> u32 {
    let mut inv = 1u32;
    let mut i = 0;
    while i < 5 {
        inv = inv.wrapping_mul(2u32.wrapping_sub(n0.wrapping_mul(inv)));
        i += 1;
    }
    0u32.wrapping_sub(inv)
}

/// Decodes a base64 Android ADB public key line (`<base64> [label]`) and returns its 524-byte struct.
///
/// # Errors
///
/// Returns [`DirectAdbError::Key`] when base64 decoding or structure checks fail.
pub fn decode_android_rsa_pubkey_line(line: &str) -> Result<Vec<u8>, DirectAdbError> {
    let b64 = line
        .trim_end_matches('\0')
        .split_whitespace()
        .next()
        .unwrap_or("");
    let raw = decode_base64(b64)
        .map_err(|err| DirectAdbError::Key(format!("invalid adb pubkey base64: {err}")))?;
    if raw.len() != ANDROID_RSA_PUBKEY_STRUCT_BYTES {
        return Err(DirectAdbError::Key(format!(
            "invalid Android RSAPublicKey struct length: got {}, expected {ANDROID_RSA_PUBKEY_STRUCT_BYTES}",
            raw.len()
        )));
    }
    let words = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
    if words != 64 {
        return Err(DirectAdbError::Key(format!(
            "unsupported Android RSAPublicKey word count {words} (expected 64)"
        )));
    }
    Ok(raw)
}

fn der_tlv(tag: u8, value: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + 5 + value.len());
    out.push(tag);
    let len = value.len();
    if len < 0x80 {
        #[allow(clippy::cast_possible_truncation)]
        out.push(len as u8);
    } else if len <= 0xFF {
        out.push(0x81);
        #[allow(clippy::cast_possible_truncation)]
        out.push(len as u8);
    } else if len <= 0xFFFF {
        out.push(0x82);
        #[allow(clippy::cast_possible_truncation)]
        out.push((len >> 8) as u8);
        #[allow(clippy::cast_possible_truncation)]
        out.push(len as u8);
    } else {
        out.push(0x83);
        #[allow(clippy::cast_possible_truncation)]
        out.push((len >> 16) as u8);
        #[allow(clippy::cast_possible_truncation)]
        out.push((len >> 8) as u8);
        #[allow(clippy::cast_possible_truncation)]
        out.push(len as u8);
    }
    out.extend_from_slice(value);
    out
}

fn der_integer(unsigned_be: &[u8]) -> Vec<u8> {
    let stripped = unsigned_be
        .iter()
        .position(|&b| b != 0)
        .map_or(&[0u8][..], |idx| &unsigned_be[idx..]);
    if stripped[0] & 0x80 != 0 {
        let mut buf = Vec::with_capacity(stripped.len() + 1);
        buf.push(0);
        buf.extend_from_slice(stripped);
        der_tlv(0x02, &buf)
    } else {
        der_tlv(0x02, stripped)
    }
}

fn der_sha256_rsa_algorithm_id() -> Vec<u8> {
    // OID 1.2.840.113549.1.1.11 (sha256WithRSAEncryption) + NULL
    let oid = der_tlv(
        0x06,
        &[0x2A, 0x86, 0x48, 0x86, 0xF7, 0x0D, 0x01, 0x01, 0x0B],
    );
    let null = der_tlv(0x05, &[]);
    let mut seq = Vec::with_capacity(oid.len() + null.len());
    seq.extend_from_slice(&oid);
    seq.extend_from_slice(&null);
    der_tlv(0x30, &seq)
}

fn der_rdn(oid_bytes: &[u8], tag: u8, val: &[u8]) -> Vec<u8> {
    let mut atv = Vec::new();
    atv.extend_from_slice(&der_tlv(0x06, oid_bytes));
    atv.extend_from_slice(&der_tlv(tag, val));
    let seq = der_tlv(0x30, &atv);
    der_tlv(0x31, &seq)
}

fn der_adb_x509_name() -> Vec<u8> {
    let mut seq = Vec::new();
    // C=US (2.5.4.6, PrintableString 0x13)
    seq.extend_from_slice(&der_rdn(&[0x55, 0x04, 0x06], 0x13, b"US"));
    // O=Android (2.5.4.10, UTF8String 0x0C)
    seq.extend_from_slice(&der_rdn(&[0x55, 0x04, 0x0A], 0x0C, b"Android"));
    // CN=Adb (2.5.4.3, UTF8String 0x0C)
    seq.extend_from_slice(&der_rdn(&[0x55, 0x04, 0x03], 0x0C, b"Adb"));
    der_tlv(0x30, &seq)
}

fn der_adb_x509_validity() -> Vec<u8> {
    // UTCTime (0x17) valid 2020-01-01 to 2045-01-01 per RFC 5280.
    let mut seq = Vec::new();
    seq.extend_from_slice(&der_tlv(0x17, b"200101000000Z"));
    seq.extend_from_slice(&der_tlv(0x17, b"450101000000Z"));
    der_tlv(0x30, &seq)
}

#[derive(Debug)]
struct AcceptAnyAdbServerCert {
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for AcceptAnyAdbServerCert {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if end_entity.as_ref().is_empty() {
            return Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::BadEncoding,
            ));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[derive(Debug)]
struct PinnedAdbServerCertVerifier {
    provider: Arc<CryptoProvider>,
    expected_sha256: [u8; 32],
}

impl ServerCertVerifier for PinnedAdbServerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if end_entity.as_ref().is_empty() {
            return Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::BadEncoding,
            ));
        }
        let actual: [u8; 32] = Sha256::digest(end_entity.as_ref()).into();
        let mut diff = 0u8;
        for (a, b) in actual.iter().zip(self.expected_sha256.iter()) {
            diff |= a ^ b;
        }
        if diff != 0 {
            return Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::Other(rustls::OtherError(Arc::new(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "Wireless Debugging TLS certificate fingerprint mismatch: expected {}, got {}",
                        format_sha256_hex(&self.expected_sha256),
                        format_sha256_hex(&actual),
                    ),
                )))),
            ));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Computes the lowercase hex SHA-256 fingerprint of a DER-encoded X.509 certificate.
#[must_use]
pub fn cert_sha256_hex(der: &[u8]) -> String {
    let digest: [u8; 32] = Sha256::digest(der).into();
    format_sha256_hex(&digest)
}

fn format_sha256_hex(digest: &[u8; 32]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(64);
    for b in digest {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Parses a 64-hex-character SHA-256 fingerprint (optional `sha256:` prefix and `:` separators).
///
/// # Errors
///
/// Returns [`DirectAdbError::InvalidInput`] if the digest is not valid 32-byte hex.
pub fn parse_sha256_hex(raw: &str) -> Result<[u8; 32], DirectAdbError> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("sha256:")
        .or_else(|| trimmed.strip_prefix("SHA256:"))
        .unwrap_or(trimmed);
    let compact: String = stripped.chars().filter(|&c| c != ':').collect();
    if compact.len() != 64 || !compact.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(DirectAdbError::InvalidInput(
            "expected a 64-hex-character SHA-256 certificate fingerprint".to_string(),
        ));
    }
    let mut out = [0u8; 32];
    for (i, slot) in out.iter_mut().enumerate() {
        let byte = u8::from_str_radix(&compact[i * 2..i * 2 + 2], 16).map_err(|_| {
            DirectAdbError::InvalidInput("invalid hex in SHA-256 fingerprint".to_string())
        })?;
        *slot = byte;
    }
    Ok(out)
}

/// Normalizes the host portion of a Wireless ADB `host:port` target for certificate pinning.
///
/// # Errors
///
/// Returns [`DirectAdbError::InvalidInput`] if `host_port` is not a valid `host:port` target.
pub fn normalize_wireless_host(host_port: &str) -> Result<String, DirectAdbError> {
    let trimmed = host_port.trim();
    if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
        return Err(DirectAdbError::InvalidInput(
            "host:port must be non-empty without control characters".to_string(),
        ));
    }
    if let Ok(addr) = trimmed.parse::<SocketAddr>() {
        return Ok(addr.ip().to_string());
    }
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some((host, port)) = rest.split_once("]:") {
            if !host.is_empty() && port.parse::<u16>().is_ok() {
                return Ok(host.to_ascii_lowercase());
            }
        }
    }
    if let Some((host, port)) = trimmed.rsplit_once(':') {
        if !host.is_empty() && port.parse::<u16>().is_ok() {
            return Ok(host.to_ascii_lowercase());
        }
    }
    Err(DirectAdbError::InvalidInput(format!(
        "invalid wireless ADB target \"{trimmed}\"; expected host:port"
    )))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
struct WirelessKnownDevicesFile {
    devices: BTreeMap<String, KnownWirelessDevice>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct KnownWirelessDevice {
    cert_sha256: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    device_guid: Option<String>,
}

fn default_known_devices_path(key: &AdbKeyPair) -> Result<PathBuf, DirectAdbError> {
    let key_path = match key.source_path() {
        Some(path) => path.to_path_buf(),
        None => AdbKeyPair::default_path()?,
    };
    let parent = key_path.parent().unwrap_or_else(|| Path::new("."));
    Ok(parent.join(KNOWN_DEVICES_FILENAME))
}

fn load_known_devices(path: &Path) -> Result<WirelessKnownDevicesFile, DirectAdbError> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(WirelessKnownDevicesFile::default());
        }
        Err(err) => {
            return Err(DirectAdbError::Tls(format!(
                "failed to inspect known wireless devices file {}: {err}",
                path.display()
            )));
        }
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(DirectAdbError::Tls(format!(
            "refusing non-regular or symlink known wireless devices file at {}",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(DirectAdbError::Tls(format!(
                "known wireless devices file {} has overly permissive permissions {:04o}; run `chmod 600 {}`",
                path.display(),
                mode,
                path.display()
            )));
        }
    }
    let file = fs::File::open(path).map_err(|err| {
        DirectAdbError::Tls(format!(
            "failed to open known wireless devices file {}: {err}",
            path.display()
        ))
    })?;
    let mut raw = Vec::new();
    file.take(MAX_KNOWN_DEVICES_FILE_BYTES + 1)
        .read_to_end(&mut raw)
        .map_err(|err| {
            DirectAdbError::Tls(format!(
                "failed to read known wireless devices file {}: {err}",
                path.display()
            ))
        })?;
    if raw.len() as u64 > MAX_KNOWN_DEVICES_FILE_BYTES {
        return Err(DirectAdbError::Tls(format!(
            "known wireless devices file {} exceeds maximum size ({MAX_KNOWN_DEVICES_FILE_BYTES} bytes)",
            path.display()
        )));
    }
    serde_json::from_slice(&raw).map_err(|err| {
        DirectAdbError::Tls(format!(
            "failed to parse known wireless devices file {}: {err}",
            path.display()
        ))
    })
}

fn save_known_device_pin(
    path: &Path,
    host: &str,
    cert_sha256: &str,
    device_guid: Option<&str>,
) -> Result<(), DirectAdbError> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        ensure_owner_only_dir(parent)?;
    }
    let mut store = load_known_devices(path)?;
    store.devices.insert(
        host.to_string(),
        KnownWirelessDevice {
            cert_sha256: cert_sha256.to_string(),
            device_guid: device_guid.map(ToString::to_string),
        },
    );
    let encoded = serde_json::to_vec_pretty(&store).map_err(|err| {
        DirectAdbError::Tls(format!("failed to encode known wireless devices: {err}"))
    })?;
    write_private_file_atomic(path, &encoded).map_err(|err| {
        DirectAdbError::Tls(format!(
            "failed to save known wireless devices at {}: {}",
            path.display(),
            err.message
        ))
    })
}

fn lookup_known_device_pin(path: &Path, host: &str) -> Result<Option<[u8; 32]>, DirectAdbError> {
    let store = load_known_devices(path)?;
    match store.devices.get(host) {
        Some(entry) => parse_sha256_hex(&entry.cert_sha256).map(Some),
        None => Ok(None),
    }
}

/// Role in the BoringSSL-compatible Ed25519 SPAKE2 handshake.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Spake2Role {
    /// Pairing client (`adb pair client`).
    Alice,
    /// Pairing server (`adb pair server`).
    Bob,
}

/// Clean-room BoringSSL-compatible Ed25519 SPAKE2 state machine.
///
/// Implements the exact point constants (`M`, `N`), cofactor-cleared password scalar derivation,
/// and length-prefixed SHA-512 transcript hashing used by AOSP Wireless ADB pairing.
pub struct Spake2Context {
    role: Spake2Role,
    my_name: Vec<u8>,
    their_name: Vec<u8>,
    private_r: Option<Scalar>,
    password_t: Option<Scalar>,
    password_hash: [u8; 64],
    my_msg: [u8; 32],
    state: Spake2State,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Spake2State {
    Init,
    MsgGenerated,
    Done,
}

impl fmt::Debug for Spake2Context {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Spake2Context")
            .field("role", &self.role)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl Spake2Context {
    /// Creates a new single-use SPAKE2 context for `role`, `my_name`, and `their_name`.
    #[must_use]
    pub fn new(role: Spake2Role, my_name: &[u8], their_name: &[u8]) -> Self {
        Self {
            role,
            my_name: my_name.to_vec(),
            their_name: their_name.to_vec(),
            private_r: None,
            password_t: None,
            password_hash: [0u8; 64],
            my_msg: [0u8; 32],
            state: Spake2State::Init,
        }
    }

    /// Generates this side's 32-byte SPAKE2 message from `password` (random ephemeral scalar).
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::Pairing`] if called out of order or randomness fails.
    pub fn generate_msg(&mut self, password: &[u8]) -> Result<[u8; 32], DirectAdbError> {
        let mut rand_bytes = [0u8; 64];
        fill_random(&mut rand_bytes)?;
        self.generate_msg_with_random(password, &rand_bytes)
    }

    /// Deterministic variant of [`Self::generate_msg`] accepting caller-provided 64-byte entropy.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::Pairing`] if called out of order or curve points fail to decode.
    pub fn generate_msg_with_random(
        &mut self,
        password: &[u8],
        random_64: &[u8; 64],
    ) -> Result<[u8; 32], DirectAdbError> {
        if self.state != Spake2State::Init {
            return Err(DirectAdbError::Pairing(
                "SPAKE2 generate_msg called twice".to_string(),
            ));
        }

        let private_r = Scalar::from_bytes_mod_order_wide(random_64);
        // INVARIANT: (8 * r) * B matches BoringSSL's left_shift_3(x25519_sc_reduce(rand)) * B.
        let p_pub = (private_r * ED25519_BASEPOINT_POINT).mul_by_cofactor();

        let pw_digest = Sha512::digest(password);
        self.password_hash.copy_from_slice(&pw_digest);
        let w = Scalar::from_bytes_mod_order_wide(&self.password_hash);
        // INVARIANT: BoringSSL lifts w mod L to unique s in [0, 8L-1] with s == 0 (mod 8);
        // writing s = 8*t gives t = w * 8^-1 (mod L), so s * P = t * (8 * P) on Ed25519.
        let inv8 = Scalar::from(8u8).invert();
        let password_t = w * inv8;

        let mask_base = match self.role {
            Spake2Role::Alice => decode_spake2_point(&SPAKE2_M_COMPRESSED)?,
            Spake2Role::Bob => decode_spake2_point(&SPAKE2_N_COMPRESSED)?,
        };
        let mask = password_t * mask_base.mul_by_cofactor();
        let p_star = p_pub + mask;
        let msg = p_star.compress().to_bytes();

        self.private_r = Some(private_r);
        self.password_t = Some(password_t);
        self.my_msg = msg;
        self.state = Spake2State::MsgGenerated;
        Ok(msg)
    }

    /// Processes the peer's 32-byte SPAKE2 message and derives the 64-byte shared key.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::Pairing`] if called out of order or `their_msg` is not a valid
    /// Ed25519 point.
    pub fn process_msg(&mut self, their_msg: &[u8]) -> Result<[u8; 64], DirectAdbError> {
        if self.state != Spake2State::MsgGenerated {
            return Err(DirectAdbError::Pairing(
                "SPAKE2 process_msg called out of order".to_string(),
            ));
        }
        let their_arr: [u8; 32] = their_msg.try_into().map_err(|_| {
            DirectAdbError::Pairing(format!(
                "invalid SPAKE2 peer message length: got {}, expected 32",
                their_msg.len()
            ))
        })?;
        let q_star = CompressedEdwardsY(their_arr).decompress().ok_or_else(|| {
            DirectAdbError::Pairing("peer SPAKE2 message is not on Ed25519".to_string())
        })?;

        let private_r = self
            .private_r
            .ok_or_else(|| DirectAdbError::Pairing("missing SPAKE2 private scalar".to_string()))?;
        let password_t = self
            .password_t
            .ok_or_else(|| DirectAdbError::Pairing("missing SPAKE2 password scalar".to_string()))?;

        let peer_base = match self.role {
            Spake2Role::Alice => decode_spake2_point(&SPAKE2_N_COMPRESSED)?,
            Spake2Role::Bob => decode_spake2_point(&SPAKE2_M_COMPRESSED)?,
        };
        let peer_mask = password_t * peer_base.mul_by_cofactor();
        let q_ext = q_star - peer_mask;
        let dh_shared = (private_r * q_ext.mul_by_cofactor()).compress().to_bytes();

        let mut sha = Sha512::new();
        match self.role {
            Spake2Role::Alice => {
                update_len_prefixed(&mut sha, &self.my_name);
                update_len_prefixed(&mut sha, &self.their_name);
                update_len_prefixed(&mut sha, &self.my_msg);
                update_len_prefixed(&mut sha, &their_arr);
            }
            Spake2Role::Bob => {
                update_len_prefixed(&mut sha, &self.their_name);
                update_len_prefixed(&mut sha, &self.my_name);
                update_len_prefixed(&mut sha, &their_arr);
                update_len_prefixed(&mut sha, &self.my_msg);
            }
        }
        update_len_prefixed(&mut sha, &dh_shared);
        update_len_prefixed(&mut sha, &self.password_hash);

        let digest = sha.finalize();
        let mut key = [0u8; 64];
        key.copy_from_slice(&digest);
        self.state = Spake2State::Done;
        Ok(key)
    }
}

fn decode_spake2_point(bytes: &[u8; 32]) -> Result<EdwardsPoint, DirectAdbError> {
    CompressedEdwardsY(*bytes)
        .decompress()
        .ok_or_else(|| DirectAdbError::Pairing("invalid SPAKE2 constant point".to_string()))
}

fn update_len_prefixed(sha: &mut Sha512, data: &[u8]) {
    let len_le = (data.len() as u64).to_le_bytes();
    sha.update(len_le);
    sha.update(data);
}

struct Aes128KeyLen;

impl KeyType for Aes128KeyLen {
    fn len(&self) -> usize {
        16
    }
}

/// HKDF-SHA256 + AES-128-GCM sequential cipher used for AOSP `pairing_auth` `PeerInfo` exchange.
pub struct PairingCipher {
    key: LessSafeKey,
    enc_seq: u64,
    dec_seq: u64,
}

impl fmt::Debug for PairingCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairingCipher")
            .field("enc_seq", &self.enc_seq)
            .field("dec_seq", &self.dec_seq)
            .finish_non_exhaustive()
    }
}

impl PairingCipher {
    /// Derives the 16-byte AES-128-GCM key from SPAKE2 output via HKDF-SHA256.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::Pairing`] if HKDF expansion or AEAD initialization fails.
    pub fn from_spake2_key(spake2_key: &[u8]) -> Result<Self, DirectAdbError> {
        if spake2_key.is_empty() {
            return Err(DirectAdbError::Pairing(
                "empty SPAKE2 key material".to_string(),
            ));
        }
        let prk = Salt::new(HKDF_SHA256, &[]).extract(spake2_key);
        let okm = prk
            .expand(&[PAIRING_HKDF_INFO], Aes128KeyLen)
            .map_err(|_| DirectAdbError::Pairing("HKDF-SHA256 expand failed".to_string()))?;
        let mut raw_key = [0u8; 16];
        okm.fill(&mut raw_key)
            .map_err(|_| DirectAdbError::Pairing("HKDF-SHA256 fill failed".to_string()))?;
        let unbound = UnboundKey::new(&AES_128_GCM, &raw_key)
            .map_err(|_| DirectAdbError::Pairing("AES-128-GCM key init failed".to_string()))?;
        Ok(Self {
            key: LessSafeKey::new(unbound),
            enc_seq: 0,
            dec_seq: 0,
        })
    }

    fn nonce_for(seq: u64) -> Nonce {
        let mut raw = [0u8; 12];
        raw[0..8].copy_from_slice(&seq.to_le_bytes());
        Nonce::assume_unique_for_key(raw)
    }

    /// Encrypts `plaintext` with the next outgoing sequence nonce, returning `ciphertext || tag`.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::Pairing`] if AEAD sealing fails.
    pub fn encrypt(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, DirectAdbError> {
        let nonce = Self::nonce_for(self.enc_seq);
        let mut buf = plaintext.to_vec();
        self.key
            .seal_in_place_append_tag(nonce, Aad::empty(), &mut buf)
            .map_err(|_| DirectAdbError::Pairing("AES-128-GCM encryption failed".to_string()))?;
        self.enc_seq = self.enc_seq.wrapping_add(1);
        Ok(buf)
    }

    /// Decrypts `ciphertext_and_tag` with the next incoming sequence nonce.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::Pairing`] on authentication failure (e.g. wrong pairing code).
    pub fn decrypt(&mut self, ciphertext_and_tag: &[u8]) -> Result<Vec<u8>, DirectAdbError> {
        let nonce = Self::nonce_for(self.dec_seq);
        let mut buf = ciphertext_and_tag.to_vec();
        let plain_len = self
            .key
            .open_in_place(nonce, Aad::empty(), &mut buf)
            .map_err(|_| {
                DirectAdbError::Pairing(
                    "wireless pairing authentication failed (verify the pairing code and retry)"
                        .to_string(),
                )
            })?
            .len();
        buf.truncate(plain_len);
        self.dec_seq = self.dec_seq.wrapping_add(1);
        Ok(buf)
    }
}

/// 6-byte AOSP Wireless ADB `PairingPacketHeader`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairingPacketHeader {
    /// Protocol version (`1`).
    pub version: u8,
    /// Packet type (`0 = SPAKE2_MSG`, `1 = PEER_INFO`).
    pub packet_type: u8,
    /// Payload length in bytes (`1..=16384`).
    pub payload_size: u32,
}

impl PairingPacketHeader {
    /// Encodes the 6-byte big-endian pairing header.
    #[must_use]
    pub fn encode(&self) -> [u8; 6] {
        let mut out = [0u8; 6];
        out[0] = self.version;
        out[1] = self.packet_type;
        out[2..6].copy_from_slice(&self.payload_size.to_be_bytes());
        out
    }

    /// Decodes and validates a 6-byte pairing header.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::Pairing`] on bad version, unknown packet type, or invalid size.
    pub fn decode(bytes: &[u8; 6]) -> Result<Self, DirectAdbError> {
        let version = bytes[0];
        let packet_type = bytes[1];
        let payload_size = u32::from_be_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]);
        if version != PAIRING_PACKET_VERSION {
            return Err(DirectAdbError::Pairing(format!(
                "unsupported pairing packet version {version} (expected {PAIRING_PACKET_VERSION})"
            )));
        }
        if !matches!(
            packet_type,
            PAIRING_PACKET_SPAKE2_MSG | PAIRING_PACKET_PEER_INFO
        ) {
            return Err(DirectAdbError::Pairing(format!(
                "unknown pairing packet type {packet_type}"
            )));
        }
        if payload_size == 0 || (payload_size as usize) > PAIRING_MAX_PAYLOAD_SIZE {
            return Err(DirectAdbError::Pairing(format!(
                "invalid pairing payload size {payload_size}"
            )));
        }
        Ok(Self {
            version,
            packet_type,
            payload_size,
        })
    }
}

/// Encodes an 8192-byte AOSP `PeerInfo` payload (`type` + zero-padded NUL-terminated string).
///
/// # Errors
///
/// Returns [`DirectAdbError::Pairing`] if `data` exceeds 8190 bytes.
pub fn encode_peer_info(info_type: u8, data: &[u8]) -> Result<Vec<u8>, DirectAdbError> {
    if data.len() > PAIRING_PEER_INFO_SIZE - 2 {
        return Err(DirectAdbError::Pairing(
            "PeerInfo payload exceeds 8190-byte limit".to_string(),
        ));
    }
    let mut out = vec![0u8; PAIRING_PEER_INFO_SIZE];
    out[0] = info_type;
    out[1..=data.len()].copy_from_slice(data);
    Ok(out)
}

/// Decodes an 8192-byte AOSP `PeerInfo` payload into `(info_type, nul_trimmed_utf8)`.
///
/// # Errors
///
/// Returns [`DirectAdbError::Pairing`] when length != 8192 or payload is not UTF-8.
pub fn decode_peer_info(raw: &[u8]) -> Result<(u8, String), DirectAdbError> {
    if raw.len() != PAIRING_PEER_INFO_SIZE {
        return Err(DirectAdbError::Pairing(format!(
            "invalid PeerInfo length: got {}, expected {PAIRING_PEER_INFO_SIZE}",
            raw.len()
        )));
    }
    let info_type = raw[0];
    let body = &raw[1..];
    let nul_pos = body.iter().position(|&b| b == 0).unwrap_or(body.len());
    let text = String::from_utf8(body[..nul_pos].to_vec())
        .map_err(|_| DirectAdbError::Pairing("PeerInfo payload is not valid UTF-8".to_string()))?;
    Ok((info_type, text))
}

fn write_pairing_packet<W: Write>(
    writer: &mut W,
    packet_type: u8,
    payload: &[u8],
) -> Result<(), DirectAdbError> {
    let payload_size = u32::try_from(payload.len())
        .map_err(|_| DirectAdbError::Pairing("pairing payload too large".to_string()))?;
    let hdr = PairingPacketHeader {
        version: PAIRING_PACKET_VERSION,
        packet_type,
        payload_size,
    };
    writer.write_all(&hdr.encode())?;
    writer.write_all(payload)?;
    writer.flush()?;
    Ok(())
}

fn read_pairing_packet<R: Read>(
    reader: &mut R,
    expected_type: u8,
) -> Result<Vec<u8>, DirectAdbError> {
    let mut hdr_buf = [0u8; 6];
    reader.read_exact(&mut hdr_buf)?;
    let hdr = PairingPacketHeader::decode(&hdr_buf)?;
    if hdr.packet_type != expected_type {
        return Err(DirectAdbError::Pairing(format!(
            "unexpected pairing packet type {} (expected {expected_type})",
            hdr.packet_type
        )));
    }
    let mut payload = vec![0u8; hdr.payload_size as usize];
    reader.read_exact(&mut payload)?;
    Ok(payload)
}

/// Successful outcome of AOSP Wireless ADB SPAKE2 pairing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WirelessPairResult {
    /// Target `host:port` that was paired.
    pub host_port: String,
    /// Android device GUID returned in encrypted `PeerInfo` (type `ADB_DEVICE_GUID`).
    pub device_guid: String,
    /// Path to the ADB key pair whose public key was registered, if persisted.
    pub key_path: Option<PathBuf>,
    /// Lowercase hex SHA-256 fingerprint of the paired device's TLS leaf certificate.
    pub cert_sha256: String,
}

/// Pairs this host's [`AdbKeyPair`] with an Android device's Wireless Debugging pairing port.
///
/// Saves the paired device's SHA-256 TLS certificate fingerprint into the user-owned known-devices
/// store when `key` is file-backed. Never echoes or logs `pairing_code` in output or error
/// messages.
///
/// # Errors
///
/// Returns [`DirectAdbError`] on invalid address/code, network failure, TLS 1.3 error, or
/// SPAKE2/AES-128-GCM authentication failure.
pub fn pair_wireless(
    host_port: &str,
    pairing_code: &str,
    key: &AdbKeyPair,
) -> Result<WirelessPairResult, DirectAdbError> {
    pair_wireless_with_timeout(host_port, pairing_code, key, DEFAULT_PAIR_TIMEOUT)
}

/// Pairs with an Android device's Wireless Debugging pairing port using an explicit timeout.
///
/// # Errors
///
/// Returns [`DirectAdbError`] on validation, network, TLS 1.3, SPAKE2, or AEAD failure.
pub fn pair_wireless_with_timeout(
    host_port: &str,
    pairing_code: &str,
    key: &AdbKeyPair,
    timeout: Duration,
) -> Result<WirelessPairResult, DirectAdbError> {
    let store_path = if key.source_path().is_some() {
        Some(default_known_devices_path(key)?)
    } else {
        None
    };
    pair_wireless_with_known_devices(host_port, pairing_code, key, timeout, store_path.as_deref())
}

/// Pairs with an Android device's Wireless Debugging pairing port and records the device's
/// SHA-256 TLS certificate fingerprint in `known_devices_path` when supplied.
///
/// # Errors
///
/// Returns [`DirectAdbError`] on validation, network, TLS 1.3, SPAKE2, AEAD, or pin-store failure.
pub fn pair_wireless_with_known_devices(
    host_port: &str,
    pairing_code: &str,
    key: &AdbKeyPair,
    timeout: Duration,
    known_devices_path: Option<&Path>,
) -> Result<WirelessPairResult, DirectAdbError> {
    let trimmed_addr = host_port.trim();
    let normalized_host = normalize_wireless_host(trimmed_addr)?;
    let trimmed_code = pairing_code.trim();
    if trimmed_code.is_empty() || trimmed_code.chars().any(char::is_control) {
        return Err(DirectAdbError::InvalidInput(
            "pairing code must be non-empty".to_string(),
        ));
    }
    let addr = resolve_socket_addr(trimmed_addr)?;
    let tcp = TcpStream::connect_timeout(&addr, timeout)?;
    let _ = tcp.set_nodelay(true);
    let _ = tcp.set_read_timeout(Some(timeout));
    let _ = tcp.set_write_timeout(Some(timeout));

    let tls_cfg = key.tls_client_config_for_pairing()?;
    let server_name = ServerName::try_from("adb".to_string())
        .map_err(|err| DirectAdbError::Tls(format!("invalid TLS server name: {err}")))?;
    let client_conn = ClientConnection::new(tls_cfg, server_name)
        .map_err(|err| DirectAdbError::Tls(format!("TLS client init failed: {err}")))?;
    let mut tls = StreamOwned::new(client_conn, tcp);
    complete_tls_handshake(&mut tls)?;

    let mut exported = [0u8; PAIRING_TLS_EXPORTER_LEN];
    tls.conn
        .export_keying_material(&mut exported, PAIRING_TLS_EXPORTER_LABEL, None)
        .map_err(|err| DirectAdbError::Tls(format!("TLS EKM export failed: {err}")))?;

    let mut password = Vec::with_capacity(trimmed_code.len() + exported.len());
    password.extend_from_slice(trimmed_code.as_bytes());
    password.extend_from_slice(&exported);

    let mut spake = Spake2Context::new(Spake2Role::Alice, PAIRING_CLIENT_NAME, PAIRING_SERVER_NAME);
    let my_msg = spake.generate_msg(&password)?;
    write_pairing_packet(&mut tls, PAIRING_PACKET_SPAKE2_MSG, &my_msg)?;
    let their_msg = read_pairing_packet(&mut tls, PAIRING_PACKET_SPAKE2_MSG)?;
    let shared_key = spake.process_msg(&their_msg)?;

    let mut cipher = PairingCipher::from_spake2_key(&shared_key)?;
    let pubkey_line = key.android_pubkey_line()?;
    let peer_info = encode_peer_info(PEER_INFO_ADB_RSA_PUB_KEY, pubkey_line.as_bytes())?;
    let sealed = cipher.encrypt(&peer_info)?;
    write_pairing_packet(&mut tls, PAIRING_PACKET_PEER_INFO, &sealed)?;

    let their_sealed = read_pairing_packet(&mut tls, PAIRING_PACKET_PEER_INFO)?;
    let their_plain = cipher.decrypt(&their_sealed)?;
    let (info_type, device_guid) = decode_peer_info(&their_plain)?;
    if info_type != PEER_INFO_ADB_DEVICE_GUID {
        return Err(DirectAdbError::Pairing(format!(
            "unexpected PeerInfo type {info_type} from device (expected ADB_DEVICE_GUID)"
        )));
    }

    let peer_cert = tls
        .conn
        .peer_certificates()
        .and_then(|certs| certs.first())
        .ok_or_else(|| {
            DirectAdbError::Tls("peer presented no TLS certificate during pairing".to_string())
        })?;
    let cert_sha256 = cert_sha256_hex(peer_cert.as_ref());
    if let Some(store_path) = known_devices_path {
        save_known_device_pin(
            store_path,
            &normalized_host,
            &cert_sha256,
            Some(&device_guid),
        )?;
    }

    Ok(WirelessPairResult {
        host_port: trimmed_addr.to_string(),
        device_guid,
        key_path: key.source_path().map(Path::to_path_buf),
        cert_sha256,
    })
}

fn complete_tls_handshake(
    tls: &mut StreamOwned<ClientConnection, TcpStream>,
) -> Result<(), DirectAdbError> {
    while tls.conn.is_handshaking() {
        tls.conn
            .complete_io(&mut tls.sock)
            .map_err(|err| DirectAdbError::Tls(format!("TLS 1.3 handshake failed: {err}")))?;
    }
    Ok(())
}

fn resolve_socket_addr(host_port: &str) -> Result<SocketAddr, DirectAdbError> {
    if let Ok(addr) = host_port.parse::<SocketAddr>() {
        return Ok(addr);
    }
    host_port
        .to_socket_addrs()
        .map_err(|err| {
            DirectAdbError::InvalidInput(format!("failed to resolve \"{host_port}\": {err}"))
        })?
        .next()
        .ok_or_else(|| {
            DirectAdbError::InvalidInput(format!(
                "no socket addresses resolved for \"{host_port}\""
            ))
        })
}

/// Low-level packet transport abstraction implemented by USB bulk, TCP/TLS, and mock transports.
pub trait AdbPacketTransport: Send {
    /// Sends one ADB packet over the underlying transport.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] on framing, USB, TCP, or TLS failure.
    fn send_packet(&mut self, packet: &AdbPacket) -> Result<(), DirectAdbError>;

    /// Reads one ADB packet from the underlying transport.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] on EOF, framing, checksum, USB, TCP, or TLS failure.
    fn recv_packet(&mut self, verify_checksum: bool) -> Result<AdbPacket, DirectAdbError>;

    /// Reads one ADB packet from the underlying transport with an explicit timeout override.
    ///
    /// Transports that do not support per-call timeout overrides fall back to
    /// [`Self::recv_packet`].
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] on timeout, EOF, framing, checksum, USB, TCP, or TLS failure.
    fn recv_packet_with_timeout(
        &mut self,
        verify_checksum: bool,
        _timeout: Duration,
    ) -> Result<AdbPacket, DirectAdbError> {
        self.recv_packet(verify_checksum)
    }

    /// Returns the transport category (`Usb`, `Tcp`, `WirelessTls`, `Mock`).
    fn transport_kind(&self) -> DirectAdbTransportKind;

    /// Upgrades the underlying transport to TLS 1.3 after `STLS` negotiation according to
    /// `tls_cert_policy`, presenting the paired ADB client certificate when TLS is allowed.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::Tls`] if the transport does not support TLS, `tls_cert_policy`
    /// is [`TlsServerCertPolicy::Refuse`], or the TLS handshake / explicit certificate pin check
    /// fails.
    fn upgrade_to_tls(
        &mut self,
        _key: &AdbKeyPair,
        _tls_cert_policy: TlsServerCertPolicy,
    ) -> Result<(), DirectAdbError> {
        Err(DirectAdbError::Tls(
            "TLS upgrade is only supported on TCP ADB transports".to_string(),
        ))
    }
}

/// Metadata for a USB-attached Android device advertising the ADB USB interface (`0xFF/0x42/0x01`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectUsbAdbDevice {
    /// USB serial number string (matches `adb devices` serial when present).
    pub serial: String,
    /// USB Vendor ID.
    pub vendor_id: u16,
    /// USB Product ID.
    pub product_id: u16,
    /// USB manufacturer string when reported.
    pub manufacturer: Option<String>,
    /// USB product name string when reported.
    pub product: Option<String>,
    /// OS bus identifier string.
    pub bus_id: String,
    /// USB device address on the bus.
    pub device_address: u8,
    /// Claimed ADB interface number.
    pub interface_number: u8,
    /// Bulk IN endpoint address (bit 7 set).
    pub bulk_in: u8,
    /// Bulk OUT endpoint address (bit 7 clear).
    pub bulk_out: u8,
    /// Bulk endpoint maximum packet size (typically 64, 512, or 1024).
    pub max_packet_size: usize,
}

/// Result of a non-intrusive passive USB Direct ADB readiness probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectUsbReadiness {
    /// Verified ADB state (`Device`, `Unauthorized`, `NoPermissions`, or `Other("detected")`).
    pub state: AdbDeviceState,
    /// Optional `CNXN` banner metadata when the device replied with `CNXN`.
    pub banner: Option<AdbBannerInfo>,
}

impl DirectUsbReadiness {
    /// Fallback state when a USB ADB interface is detected but readiness could not be confirmed.
    #[must_use]
    pub fn detected() -> Self {
        Self {
            state: AdbDeviceState::Other("detected".to_string()),
            banner: None,
        }
    }
}

impl DirectUsbAdbDevice {
    /// Converts this discovered USB descriptor into an [`AdbDevice`] summary.
    ///
    /// USB interface enumeration alone does not prove ADB authorization, so this reports
    /// `detected` rather than `device` until an ADB handshake succeeds.
    #[must_use]
    pub fn to_adb_device(&self) -> AdbDevice {
        self.to_adb_device_with_state(AdbDeviceState::Other("detected".to_string()), None)
    }

    /// Converts this discovered USB descriptor into an [`AdbDevice`] with an explicit
    /// verified [`AdbDeviceState`] and optional `CNXN` banner metadata.
    #[must_use]
    pub fn to_adb_device_with_state(
        &self,
        state: AdbDeviceState,
        banner: Option<&AdbBannerInfo>,
    ) -> AdbDevice {
        let model = banner
            .and_then(|b| b.model.clone())
            .or_else(|| self.product.clone());
        let product = banner
            .and_then(|b| b.product.clone())
            .or_else(|| self.product.clone());
        let device = banner.and_then(|b| b.device.clone());
        AdbDevice {
            serial: self.serial.clone(),
            state,
            connection: AdbConnection::Usb,
            model,
            product,
            device,
            transport_id: None,
            form_factor: Some(FormFactor::Phone),
            device_os: Some(DeviceOs::Android),
        }
    }
}

fn has_adb_usb_interface(info: &nusb::DeviceInfo) -> bool {
    info.interfaces().any(|intf| {
        intf.class() == ADB_USB_CLASS
            && intf.subclass() == ADB_USB_SUBCLASS
            && intf.protocol() == ADB_USB_PROTOCOL
    })
}

fn usb_device_serial(info: &nusb::DeviceInfo) -> String {
    info.serial_number()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map_or_else(
            || {
                format!(
                    "usb-{:04x}-{:04x}-{}-{}",
                    info.vendor_id(),
                    info.product_id(),
                    info.bus_id(),
                    info.device_address()
                )
            },
            ToString::to_string,
        )
}

/// Enumerates connected USB Android devices exposing the ADB interface (`0xFF/0x42/0x01`).
///
/// # Errors
///
/// Returns [`DirectAdbError::Usb`] if OS USB enumeration itself fails.
pub fn list_usb_devices() -> Result<Vec<DirectUsbAdbDevice>, DirectAdbError> {
    let devices = nusb::list_devices()
        .wait()
        .map_err(|err| DirectAdbError::Usb(format!("USB enumeration failed: {err}")))?;
    let mut found = Vec::new();
    for info in devices {
        if !has_adb_usb_interface(&info) {
            continue;
        }
        let serial = usb_device_serial(&info);

        let (interface_number, bulk_in, bulk_out, max_packet_size) =
            if let Ok(opened) = info.open().wait() {
                find_adb_usb_endpoints(&opened).unwrap_or((0, 0, 0, 512))
            } else {
                let intf_num = info
                    .interfaces()
                    .find(|i| {
                        i.class() == ADB_USB_CLASS
                            && i.subclass() == ADB_USB_SUBCLASS
                            && i.protocol() == ADB_USB_PROTOCOL
                    })
                    .map_or(0, nusb::InterfaceInfo::interface_number);
                (intf_num, 0, 0, 512)
            };

        found.push(DirectUsbAdbDevice {
            serial,
            vendor_id: info.vendor_id(),
            product_id: info.product_id(),
            manufacturer: info.manufacturer_string().map(ToString::to_string),
            product: info.product_string().map(ToString::to_string),
            bus_id: info.bus_id().to_string(),
            device_address: info.device_address(),
            interface_number,
            bulk_in,
            bulk_out,
            max_packet_size,
        });
    }
    Ok(found)
}

fn find_adb_usb_endpoints(device: &UsbDevice) -> Option<(u8, u8, u8, usize)> {
    let config = device
        .active_configuration()
        .ok()
        .or_else(|| device.configurations().next())?;
    for alt in config.interface_alt_settings() {
        if alt.class() == ADB_USB_CLASS
            && alt.subclass() == ADB_USB_SUBCLASS
            && alt.protocol() == ADB_USB_PROTOCOL
        {
            let mut bulk_in: Option<(u8, usize)> = None;
            let mut bulk_out: Option<(u8, usize)> = None;
            for ep in alt.endpoints() {
                if ep.transfer_type() != TransferType::Bulk {
                    continue;
                }
                match ep.direction() {
                    UsbDirection::In if bulk_in.is_none() => {
                        bulk_in = Some((ep.address(), ep.max_packet_size()));
                    }
                    UsbDirection::Out if bulk_out.is_none() => {
                        bulk_out = Some((ep.address(), ep.max_packet_size()));
                    }
                    _ => {}
                }
            }
            if let (Some((in_addr, in_mps)), Some((out_addr, out_mps))) = (bulk_in, bulk_out) {
                return Some((
                    alt.interface_number(),
                    in_addr,
                    out_addr,
                    in_mps.min(out_mps).max(64),
                ));
            }
        }
    }
    None
}

/// Pure-Rust `nusb` USB bulk transport for ADB packets.
pub struct UsbAdbTransport {
    // INVARIANT: drop bulk endpoints before releasing the USB interface and device handle.
    ep_in: Endpoint<Bulk, In>,
    ep_out: Endpoint<Bulk, Out>,
    _interface: UsbInterface,
    _device: UsbDevice,
    in_buf: VecDeque<u8>,
    timeout: Duration,
    serial: String,
}

impl Drop for UsbAdbTransport {
    fn drop(&mut self) {
        if self.ep_in.pending() > 0 {
            self.ep_in.cancel_all();
            while self.ep_in.pending() > 0
                && self
                    .ep_in
                    .wait_next_complete(USB_DROP_DRAIN_TIMEOUT)
                    .is_some()
            {}
        }
        if self.ep_out.pending() > 0 {
            self.ep_out.cancel_all();
            while self.ep_out.pending() > 0
                && self
                    .ep_out
                    .wait_next_complete(USB_DROP_DRAIN_TIMEOUT)
                    .is_some()
            {}
        }
    }
}

pub(crate) enum UsbProbeOpenOutcome {
    Opened(Box<dyn AdbPacketTransport>),
    Busy,
    PermissionDenied,
    Unavailable,
}

impl fmt::Debug for UsbAdbTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UsbAdbTransport")
            .field("serial", &self.serial)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl UsbAdbTransport {
    /// Opens an Android ADB USB device by optional serial number.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::DeviceNotFound`] or [`DirectAdbError::Usb`] when no matching
    /// device exists or the interface cannot be claimed.
    pub fn open(serial: Option<&str>, timeout: Duration) -> Result<Self, DirectAdbError> {
        let devices = nusb::list_devices()
            .wait()
            .map_err(|err| DirectAdbError::Usb(format!("USB enumeration failed: {err}")))?;

        let mut matching = Vec::new();
        for info in devices {
            if !has_adb_usb_interface(&info) {
                continue;
            }
            let dev_serial = usb_device_serial(&info);
            if serial.is_none() || serial == Some(dev_serial.as_str()) {
                matching.push((dev_serial, info));
            }
        }

        if matching.is_empty() {
            return Err(DirectAdbError::DeviceNotFound(match serial {
                Some(s) => format!("no USB ADB device with serial \"{s}\""),
                None => "no USB ADB devices connected".to_string(),
            }));
        }
        if serial.is_none() && matching.len() > 1 {
            return Err(DirectAdbError::InvalidInput(format!(
                "multiple USB ADB devices connected ({}); pass --device <serial>",
                matching.len()
            )));
        }

        let (resolved_serial, info) = matching.remove(0);
        let device = info.open().wait().map_err(|err| {
            DirectAdbError::Usb(format!(
                "failed to open USB ADB device \"{resolved_serial}\": {err} (on Linux, check udev permissions for /dev/bus/usb)"
            ))
        })?;
        let Some((intf_num, bulk_in, bulk_out, _mps)) = find_adb_usb_endpoints(&device) else {
            return Err(DirectAdbError::Usb(format!(
                "USB device \"{resolved_serial}\" has no valid ADB bulk IN/OUT endpoints"
            )));
        };

        let interface = device
            .detach_and_claim_interface(intf_num)
            .wait()
            .or_else(|_| device.claim_interface(intf_num).wait())
            .map_err(|err| {
                DirectAdbError::Usb(format!(
                    "failed to claim USB ADB interface {intf_num} on \"{resolved_serial}\": {err} (stop any running `adb` daemon holding the USB interface)"
                ))
            })?;

        let mut ep_in = interface.endpoint::<Bulk, In>(bulk_in).map_err(|err| {
            DirectAdbError::Usb(format!("failed to open bulk IN 0x{bulk_in:02x}: {err}"))
        })?;
        let mut ep_out = interface.endpoint::<Bulk, Out>(bulk_out).map_err(|err| {
            DirectAdbError::Usb(format!("failed to open bulk OUT 0x{bulk_out:02x}: {err}"))
        })?;

        // INVARIANT: clear endpoint halt to resynchronize host/device USB data toggles before CNXN.
        let _ = ep_in.clear_halt().wait();
        let _ = ep_out.clear_halt().wait();

        Ok(Self {
            ep_in,
            ep_out,
            _interface: interface,
            _device: device,
            in_buf: VecDeque::new(),
            timeout,
            serial: resolved_serial,
        })
    }

    fn open_for_probe(serial: &str, timeout: Duration) -> UsbProbeOpenOutcome {
        let Ok(devices) = nusb::list_devices().wait() else {
            return UsbProbeOpenOutcome::Unavailable;
        };
        let Some((resolved_serial, info)) = devices
            .into_iter()
            .filter(has_adb_usb_interface)
            .map(|info| (usb_device_serial(&info), info))
            .find(|(dev_serial, _)| dev_serial == serial)
        else {
            return UsbProbeOpenOutcome::Unavailable;
        };

        let device = match info.open().wait() {
            Ok(device) => device,
            Err(err) if err.kind() == UsbErrorKind::PermissionDenied => {
                return UsbProbeOpenOutcome::PermissionDenied;
            }
            Err(err) if err.kind() == UsbErrorKind::Busy => return UsbProbeOpenOutcome::Busy,
            Err(_) => return UsbProbeOpenOutcome::Unavailable,
        };
        let Some((intf_num, bulk_in, bulk_out, _mps)) = find_adb_usb_endpoints(&device) else {
            return UsbProbeOpenOutcome::Unavailable;
        };
        let interface = match device.claim_interface(intf_num).wait() {
            Ok(interface) => interface,
            Err(err) if err.kind() == UsbErrorKind::Busy => return UsbProbeOpenOutcome::Busy,
            Err(err) if err.kind() == UsbErrorKind::PermissionDenied => {
                return UsbProbeOpenOutcome::PermissionDenied;
            }
            Err(_) => return UsbProbeOpenOutcome::Unavailable,
        };
        let (Ok(mut ep_in), Ok(mut ep_out)) = (
            interface.endpoint::<Bulk, In>(bulk_in),
            interface.endpoint::<Bulk, Out>(bulk_out),
        ) else {
            return UsbProbeOpenOutcome::Unavailable;
        };

        let _ = ep_in.clear_halt().wait();
        let _ = ep_out.clear_halt().wait();

        UsbProbeOpenOutcome::Opened(Box::new(Self {
            ep_in,
            ep_out,
            _interface: interface,
            _device: device,
            in_buf: VecDeque::new(),
            timeout,
            serial: resolved_serial,
        }))
    }

    /// Returns the resolved USB serial number.
    #[must_use]
    pub fn serial(&self) -> &str {
        &self.serial
    }

    fn write_bulk_with_zlp(&mut self, bytes: &[u8]) -> Result<(), DirectAdbError> {
        let mps = self.ep_out.max_packet_size().max(64);
        if let Err(err) = self
            .ep_out
            .transfer_blocking(Buffer::from(bytes.to_vec()), self.timeout)
            .into_result()
        {
            if matches!(err, TransferError::Stall | TransferError::Fault) {
                let _ = self.ep_out.clear_halt().wait();
            }
            return Err(DirectAdbError::Usb(format!("USB bulk OUT failed: {err}")));
        }
        if !bytes.is_empty() && bytes.len().is_multiple_of(mps) {
            if let Err(err) = self
                .ep_out
                .transfer_blocking(Buffer::from(Vec::<u8>::new()), self.timeout)
                .into_result()
            {
                if matches!(err, TransferError::Stall | TransferError::Fault) {
                    let _ = self.ep_out.clear_halt().wait();
                }
                return Err(DirectAdbError::Usb(format!(
                    "USB bulk ZLP OUT failed: {err}"
                )));
            }
        }
        Ok(())
    }

    fn read_exact_usb_with_timeout(
        &mut self,
        dest: &mut [u8],
        timeout: Duration,
    ) -> Result<(), DirectAdbError> {
        let mps = self.ep_in.max_packet_size().max(64);
        let deadline = Instant::now() + timeout;
        let mut filled = 0usize;
        while filled < dest.len() {
            if let Some(b) = self.in_buf.pop_front() {
                dest[filled] = b;
                filled += 1;
                continue;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(DirectAdbError::Timeout(format!(
                    "USB bulk IN timed out after {}ms",
                    timeout.as_millis()
                )));
            }
            let remaining_bytes = dest.len() - filled;
            let chunk = round_up_to_multiple(remaining_bytes.clamp(mps, 16 * 1024), mps);
            let completion = self.ep_in.transfer_blocking(Buffer::new(chunk), remaining);
            let buf = match completion.into_result() {
                Ok(buf) => buf,
                Err(err) => {
                    if matches!(err, TransferError::Cancelled) && Instant::now() >= deadline {
                        return Err(DirectAdbError::Timeout(format!(
                            "USB bulk IN timed out after {}ms",
                            timeout.as_millis()
                        )));
                    }
                    if matches!(err, TransferError::Stall | TransferError::Fault) {
                        let _ = self.ep_in.clear_halt().wait();
                    }
                    return Err(DirectAdbError::Usb(format!("USB bulk IN failed: {err}")));
                }
            };
            if buf.is_empty() {
                continue;
            }
            let take = buf.len().min(dest.len() - filled);
            dest[filled..filled + take].copy_from_slice(&buf[..take]);
            filled += take;
            if take < buf.len() {
                self.in_buf.extend(&buf[take..]);
            }
        }
        Ok(())
    }
}

/// Returns `true` when `err` is a transient USB bulk transfer fault or stall.
#[must_use]
pub(crate) fn is_transient_usb_transfer_error(err: &DirectAdbError) -> bool {
    let DirectAdbError::Usb(msg) = err else {
        return false;
    };
    let lower = msg.to_ascii_lowercase();
    if lower.contains("permission denied")
        || lower.contains("access denied")
        || lower.contains("eacces")
        || lower.contains("eperm")
        || lower.contains("disconnected")
        || lower.contains("no such device")
        || lower.contains("enodev")
        || lower.contains("invalid or unsupported argument")
        || lower.contains("no valid adb bulk")
    {
        return false;
    }
    lower.contains("hardware fault")
        || lower.contains("protocol violation")
        || lower.contains("fault")
        || lower.contains("stall")
        || lower.contains("cancelled")
        || lower.contains("eproto")
        || lower.contains("epipe")
        || lower.contains("eio")
}

/// Returns `true` when `err` is a transient USB open/handshake error that may recover after
/// a brief settle and endpoint data-toggle reset across back-to-back non-daemon CLI calls.
#[must_use]
pub(crate) fn is_transient_usb_handshake_error(err: &DirectAdbError) -> bool {
    if is_transient_usb_transfer_error(err) {
        return true;
    }
    let DirectAdbError::Usb(msg) = err else {
        return false;
    };
    let lower = msg.to_ascii_lowercase();
    lower.contains("busy") || lower.contains("ebusy")
}

/// Performs a passive, non-intrusive ADB readiness probe (`CNXN` + signature-only `AUTH`).
///
/// Never sends `AUTH(RSAPUBLICKEY)` so unauthorized phones are never prompted during
/// `phone devices` enumeration.
pub(crate) fn probe_readiness_over_transport(
    transport: &mut dyn AdbPacketTransport,
    key: Option<&AdbKeyPair>,
) -> Result<DirectUsbReadiness, DirectAdbError> {
    let host_banner = "host::features=shell_v2,cmd,stat_v2,ls_v2,fixed_push_mkdir,apex,abb";
    transport.send_packet(&AdbPacket::cnxn(
        A_VERSION_SKIP_CHECKSUM,
        DEFAULT_ADB_MAXDATA,
        host_banner,
    ))?;

    let mut sent_signature = false;
    for _ in 0..8 {
        let pkt = transport.recv_packet(false)?;
        match pkt.command {
            A_CNXN => {
                let banner = AdbBannerInfo::parse(&pkt.data);
                return Ok(DirectUsbReadiness {
                    state: AdbDeviceState::Device,
                    banner: Some(banner),
                });
            }
            A_AUTH => {
                if pkt.arg0 != ADB_AUTH_TOKEN {
                    return Ok(DirectUsbReadiness::detected());
                }
                if sent_signature {
                    return Ok(DirectUsbReadiness {
                        state: AdbDeviceState::Unauthorized,
                        banner: None,
                    });
                }
                let Some(adb_key) = key else {
                    return Ok(DirectUsbReadiness {
                        state: AdbDeviceState::Unauthorized,
                        banner: None,
                    });
                };
                let sig = adb_key.sign_auth_token(&pkt.data)?;
                transport.send_packet(&AdbPacket::auth_signature(sig))?;
                sent_signature = true;
            }
            A_CLSE => {}
            _ => return Ok(DirectUsbReadiness::detected()),
        }
    }
    Ok(DirectUsbReadiness::detected())
}

pub(crate) fn probe_usb_readiness_with_opener<F>(
    key: Option<&AdbKeyPair>,
    retry_settle: Duration,
    mut open_probe: F,
) -> DirectUsbReadiness
where
    F: FnMut() -> UsbProbeOpenOutcome,
{
    match open_probe() {
        UsbProbeOpenOutcome::Opened(mut transport) => {
            match probe_readiness_over_transport(transport.as_mut(), key) {
                Ok(readiness) => readiness,
                Err(err) if is_transient_usb_transfer_error(&err) => {
                    drop(transport);
                    if !retry_settle.is_zero() {
                        std::thread::sleep(retry_settle);
                    }
                    match open_probe() {
                        UsbProbeOpenOutcome::Opened(mut retry_transport) => {
                            probe_readiness_over_transport(retry_transport.as_mut(), key)
                                .unwrap_or_else(|_| DirectUsbReadiness::detected())
                        }
                        UsbProbeOpenOutcome::PermissionDenied => DirectUsbReadiness {
                            state: AdbDeviceState::NoPermissions,
                            banner: None,
                        },
                        UsbProbeOpenOutcome::Busy | UsbProbeOpenOutcome::Unavailable => {
                            DirectUsbReadiness::detected()
                        }
                    }
                }
                Err(_) => DirectUsbReadiness::detected(),
            }
        }
        UsbProbeOpenOutcome::PermissionDenied => DirectUsbReadiness {
            state: AdbDeviceState::NoPermissions,
            banner: None,
        },
        UsbProbeOpenOutcome::Busy | UsbProbeOpenOutcome::Unavailable => {
            DirectUsbReadiness::detected()
        }
    }
}

/// Probes USB Direct ADB authorization readiness using a short bounded timeout without sending
/// `AUTH(RSAPUBLICKEY)` or disrupting an already-claimed interface.
#[must_use]
pub fn probe_usb_readiness(serial: &str, key: Option<&AdbKeyPair>) -> DirectUsbReadiness {
    probe_usb_readiness_with_timeout(serial, key, USB_READINESS_PROBE_TIMEOUT)
}

/// Probes USB Direct ADB authorization readiness with an explicit I/O timeout.
#[must_use]
pub fn probe_usb_readiness_with_timeout(
    serial: &str,
    key: Option<&AdbKeyPair>,
    timeout: Duration,
) -> DirectUsbReadiness {
    probe_usb_readiness_with_opener(key, USB_HANDSHAKE_RETRY_SETTLE, || {
        UsbAdbTransport::open_for_probe(serial, timeout)
    })
}

const fn round_up_to_multiple(value: usize, multiple: usize) -> usize {
    if multiple == 0 {
        return value;
    }
    let rem = value % multiple;
    if rem == 0 {
        value
    } else {
        value + (multiple - rem)
    }
}

impl AdbPacketTransport for UsbAdbTransport {
    fn send_packet(&mut self, packet: &AdbPacket) -> Result<(), DirectAdbError> {
        let hdr = packet.header()?;
        self.write_bulk_with_zlp(&hdr.encode())?;
        if !packet.data.is_empty() {
            self.write_bulk_with_zlp(&packet.data)?;
        }
        Ok(())
    }

    fn recv_packet(&mut self, verify_checksum: bool) -> Result<AdbPacket, DirectAdbError> {
        self.recv_packet_with_timeout(verify_checksum, self.timeout)
    }

    fn recv_packet_with_timeout(
        &mut self,
        verify_checksum: bool,
        timeout: Duration,
    ) -> Result<AdbPacket, DirectAdbError> {
        let deadline = Instant::now() + timeout;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(DirectAdbError::Timeout(format!(
                "USB ADB read timed out after {}ms",
                timeout.as_millis()
            )));
        }
        let mut hdr_buf = [0u8; ADB_HEADER_LEN];
        self.read_exact_usb_with_timeout(&mut hdr_buf, remaining)?;
        let hdr = AdbPacketHeader::decode(&hdr_buf)?;
        let mut data = vec![0u8; hdr.data_length as usize];
        if !data.is_empty() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(DirectAdbError::Timeout(format!(
                    "USB ADB read timed out after {}ms",
                    timeout.as_millis()
                )));
            }
            self.read_exact_usb_with_timeout(&mut data, remaining)?;
        }
        if verify_checksum {
            let actual = adb_payload_checksum(&data);
            if actual != hdr.data_crc32 {
                return Err(DirectAdbError::Protocol(format!(
                    "USB ADB checksum mismatch: got 0x{actual:08x}, expected 0x{:08x}",
                    hdr.data_crc32
                )));
            }
        }
        Ok(AdbPacket {
            command: hdr.command,
            arg0: hdr.arg0,
            arg1: hdr.arg1,
            data,
        })
    }

    fn transport_kind(&self) -> DirectAdbTransportKind {
        DirectAdbTransportKind::Usb
    }
}

enum TcpOrTlsStream {
    Plain(TcpStream),
    Tls(Box<StreamOwned<ClientConnection, TcpStream>>),
    Transitioning,
}

impl TcpOrTlsStream {
    fn write_all_and_flush(&mut self, data: &[u8]) -> Result<(), DirectAdbError> {
        match self {
            Self::Plain(sock) => {
                sock.write_all(data)?;
                sock.flush()?;
                Ok(())
            }
            Self::Tls(tls) => {
                tls.write_all(data)?;
                tls.flush()?;
                Ok(())
            }
            Self::Transitioning => Err(DirectAdbError::Tls(
                "TCP stream in invalid transition state".to_string(),
            )),
        }
    }

    fn read_exact_bytes(&mut self, buf: &mut [u8]) -> Result<(), DirectAdbError> {
        match self {
            Self::Plain(sock) => {
                sock.read_exact(buf)?;
                Ok(())
            }
            Self::Tls(tls) => {
                tls.read_exact(buf)?;
                Ok(())
            }
            Self::Transitioning => Err(DirectAdbError::Tls(
                "TCP stream in invalid transition state".to_string(),
            )),
        }
    }

    fn read_timeout(&self) -> Option<Duration> {
        match self {
            Self::Plain(sock) => sock.read_timeout().ok().flatten(),
            Self::Tls(tls) => tls.get_ref().read_timeout().ok().flatten(),
            Self::Transitioning => None,
        }
    }

    fn set_read_timeout(&self, timeout: Option<Duration>) {
        match self {
            Self::Plain(sock) => {
                let _ = sock.set_read_timeout(timeout);
            }
            Self::Tls(tls) => {
                let _ = tls.get_ref().set_read_timeout(timeout);
            }
            Self::Transitioning => {}
        }
    }
}

fn map_tcp_read_timeout(err: DirectAdbError, timeout: Duration) -> DirectAdbError {
    if let DirectAdbError::Io(ref io_err) = err {
        if matches!(
            io_err.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ) {
            return DirectAdbError::Timeout(format!(
                "TCP ADB read timed out after {}ms",
                timeout.as_millis()
            ));
        }
    }
    err
}

/// TCP and Wireless ADB TLS 1.3 (`STLS`) packet transport.
pub struct TcpAdbTransport {
    stream: TcpOrTlsStream,
    peer: String,
}

impl fmt::Debug for TcpAdbTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TcpAdbTransport")
            .field("peer", &self.peer)
            .field("kind", &self.transport_kind())
            .finish_non_exhaustive()
    }
}

impl TcpAdbTransport {
    /// Connects to an ADB TCP/Wireless Debugging endpoint (`host:port`).
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] if the address is invalid or TCP connection fails.
    pub fn connect(host_port: &str, timeout: Duration) -> Result<Self, DirectAdbError> {
        let addr = resolve_socket_addr(host_port.trim())?;
        let sock = TcpStream::connect_timeout(&addr, timeout)?;
        let _ = sock.set_nodelay(true);
        let _ = sock.set_read_timeout(Some(timeout));
        let _ = sock.set_write_timeout(Some(timeout));
        Ok(Self {
            stream: TcpOrTlsStream::Plain(sock),
            peer: host_port.trim().to_string(),
        })
    }

    /// Wraps an already-connected [`TcpStream`].
    #[must_use]
    pub fn from_stream(sock: TcpStream, peer: String) -> Self {
        let _ = sock.set_nodelay(true);
        Self {
            stream: TcpOrTlsStream::Plain(sock),
            peer,
        }
    }
}

impl AdbPacketTransport for TcpAdbTransport {
    fn send_packet(&mut self, packet: &AdbPacket) -> Result<(), DirectAdbError> {
        let encoded = packet.encode()?;
        self.stream.write_all_and_flush(&encoded)
    }

    fn recv_packet(&mut self, verify_checksum: bool) -> Result<AdbPacket, DirectAdbError> {
        let mut hdr_buf = [0u8; ADB_HEADER_LEN];
        self.stream.read_exact_bytes(&mut hdr_buf)?;
        let hdr = AdbPacketHeader::decode(&hdr_buf)?;
        let mut data = vec![0u8; hdr.data_length as usize];
        if !data.is_empty() {
            self.stream.read_exact_bytes(&mut data)?;
        }
        if verify_checksum {
            let actual = adb_payload_checksum(&data);
            if actual != hdr.data_crc32 {
                return Err(DirectAdbError::Protocol(format!(
                    "TCP ADB checksum mismatch: got 0x{actual:08x}, expected 0x{:08x}",
                    hdr.data_crc32
                )));
            }
        }
        Ok(AdbPacket {
            command: hdr.command,
            arg0: hdr.arg0,
            arg1: hdr.arg1,
            data,
        })
    }

    fn recv_packet_with_timeout(
        &mut self,
        verify_checksum: bool,
        timeout: Duration,
    ) -> Result<AdbPacket, DirectAdbError> {
        let prev_timeout = self.stream.read_timeout();
        let deadline = Instant::now() + timeout;
        let res = (|| {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(DirectAdbError::Timeout(format!(
                    "TCP ADB read timed out after {}ms",
                    timeout.as_millis()
                )));
            }
            self.stream.set_read_timeout(Some(remaining));
            let mut hdr_buf = [0u8; ADB_HEADER_LEN];
            self.stream
                .read_exact_bytes(&mut hdr_buf)
                .map_err(|err| map_tcp_read_timeout(err, timeout))?;
            let hdr = AdbPacketHeader::decode(&hdr_buf)?;
            let mut data = vec![0u8; hdr.data_length as usize];
            if !data.is_empty() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(DirectAdbError::Timeout(format!(
                        "TCP ADB read timed out after {}ms",
                        timeout.as_millis()
                    )));
                }
                self.stream.set_read_timeout(Some(remaining));
                self.stream
                    .read_exact_bytes(&mut data)
                    .map_err(|err| map_tcp_read_timeout(err, timeout))?;
            }
            if verify_checksum {
                let actual = adb_payload_checksum(&data);
                if actual != hdr.data_crc32 {
                    return Err(DirectAdbError::Protocol(format!(
                        "TCP ADB checksum mismatch: got 0x{actual:08x}, expected 0x{:08x}",
                        hdr.data_crc32
                    )));
                }
            }
            Ok(AdbPacket {
                command: hdr.command,
                arg0: hdr.arg0,
                arg1: hdr.arg1,
                data,
            })
        })();
        self.stream.set_read_timeout(prev_timeout);
        res
    }

    fn transport_kind(&self) -> DirectAdbTransportKind {
        match self.stream {
            TcpOrTlsStream::Plain(_) | TcpOrTlsStream::Transitioning => DirectAdbTransportKind::Tcp,
            TcpOrTlsStream::Tls(_) => DirectAdbTransportKind::WirelessTls,
        }
    }

    fn upgrade_to_tls(
        &mut self,
        key: &AdbKeyPair,
        tls_cert_policy: TlsServerCertPolicy,
    ) -> Result<(), DirectAdbError> {
        let tls_cfg = match tls_cert_policy {
            TlsServerCertPolicy::Refuse => {
                return Err(DirectAdbError::Tls(UNCONFIGURED_STLS_REFUSAL.to_string()));
            }
            TlsServerCertPolicy::PairedEphemeral => key.tls_client_config_for_wireless()?,
            TlsServerCertPolicy::Pinned(pin) => key.tls_client_config_pinned(pin)?,
        };
        let plain = match std::mem::replace(&mut self.stream, TcpOrTlsStream::Transitioning) {
            TcpOrTlsStream::Plain(sock) => sock,
            TcpOrTlsStream::Tls(tls) => {
                self.stream = TcpOrTlsStream::Tls(tls);
                return Ok(());
            }
            TcpOrTlsStream::Transitioning => {
                return Err(DirectAdbError::Tls(
                    "TCP stream already closed during TLS upgrade".to_string(),
                ));
            }
        };
        let server_name = ServerName::try_from("adb".to_string())
            .map_err(|err| DirectAdbError::Tls(format!("invalid TLS server name: {err}")))?;
        let conn = ClientConnection::new(tls_cfg, server_name)
            .map_err(|err| DirectAdbError::Tls(format!("TLS client init failed: {err}")))?;
        let mut tls = StreamOwned::new(conn, plain);
        complete_tls_handshake(&mut tls)?;
        self.stream = TcpOrTlsStream::Tls(Box::new(tls));
        Ok(())
    }
}

/// Device properties parsed from the remote `CNXN` banner (`device::ro.product.model=...`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AdbBannerInfo {
    /// Raw remote banner string (trimmed of trailing NUL).
    pub raw: String,
    /// `ro.product.model` when present.
    pub model: Option<String>,
    /// `ro.product.name` when present.
    pub product: Option<String>,
    /// `ro.product.device` when present.
    pub device: Option<String>,
    /// Advertised ADB feature flags.
    pub features: Vec<String>,
}

impl AdbBannerInfo {
    /// Parses an ADB `CNXN` banner payload such as
    /// `device::ro.product.name=foo;ro.product.model=Pixel_9;ro.product.device=bar;features=shell_v2,cmd`.
    #[must_use]
    pub fn parse(raw_bytes: &[u8]) -> Self {
        let raw = String::from_utf8_lossy(raw_bytes)
            .trim_end_matches('\0')
            .to_string();
        let mut info = Self {
            raw: raw.clone(),
            ..Self::default()
        };
        let props_str = raw.split_once("::").map_or(raw.as_str(), |(_, rest)| rest);
        for field in props_str.split(';') {
            let Some((k, v)) = field.split_once('=') else {
                continue;
            };
            let val = v.trim();
            if val.is_empty() {
                continue;
            }
            match k.trim() {
                "ro.product.model" => info.model = Some(val.to_string()),
                "ro.product.name" => info.product = Some(val.to_string()),
                "ro.product.device" => info.device = Some(val.to_string()),
                "features" => {
                    info.features = val
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .collect();
                }
                _ => {}
            }
        }
        info
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CachedSdkLevel {
    Unprobed,
    Probed(Option<u32>),
}

/// Authenticated serverless Direct ADB session over USB bulk, TCP, or Wireless TLS 1.3.
pub struct DirectAdbSession {
    transport: Box<dyn AdbPacketTransport>,
    serial: String,
    peer_version: u32,
    maxdata: usize,
    banner: AdbBannerInfo,
    next_local_id: u32,
    sdk_level: CachedSdkLevel,
}

impl fmt::Debug for DirectAdbSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DirectAdbSession")
            .field("serial", &self.serial)
            .field("transport", &self.transport.transport_kind())
            .field("peer_version", &self.peer_version)
            .field("maxdata", &self.maxdata)
            .finish_non_exhaustive()
    }
}

const UNCONFIGURED_STLS_REFUSAL: &str =
    "refusing unconfigured Wireless Debugging TLS upgrade; pair with `phone android pair` first";

/// Policy controlling how `STLS` TLS 1.3 upgrades verify the remote `adbd` server certificate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TlsServerCertPolicy {
    /// Refuse any `STLS` TLS upgrade (default for USB, mock, and legacy plaintext TCP sessions).
    #[default]
    Refuse,
    /// Accept Android `adbd`'s ephemeral per-connection TLS 1.3 server certificate after the host
    /// has been verified in the paired known-devices store, while authenticating the client with
    /// its paired ADB key certificate.
    PairedEphemeral,
    /// Pin the peer's TLS 1.3 leaf certificate to an explicit SHA-256 fingerprint.
    Pinned([u8; 32]),
}

/// Handshake TLS policy for [`DirectAdbSession`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HandshakePolicy {
    /// Require `STLS` TLS 1.3 upgrade before accepting `CNXN` or `AUTH`.
    pub require_tls: bool,
    /// Policy governing `STLS` TLS 1.3 server certificate handling.
    pub tls_cert_policy: TlsServerCertPolicy,
}

fn parse_env_tls_pin(raw: Option<&std::ffi::OsStr>) -> Result<Option<[u8; 32]>, DirectAdbError> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let env_pin = raw.to_str().ok_or_else(|| {
        DirectAdbError::InvalidInput(format!(
            "{ADB_TLS_PIN_SHA256_ENV} must be valid UTF-8 64-hex-character SHA-256 fingerprint"
        ))
    })?;
    if env_pin.trim().is_empty() {
        return Ok(None);
    }
    parse_sha256_hex(env_pin).map(Some)
}

impl DirectAdbSession {
    /// Connects to a USB-attached Android device via pure-Rust `nusb` bulk transfers and runs
    /// the ADB `CNXN`/`AUTH` handshake, performing one bounded retry on transient USB faults.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] on USB, auth, or protocol failure.
    pub fn connect_usb(serial: Option<&str>, key: &AdbKeyPair) -> Result<Self, DirectAdbError> {
        Self::connect_usb_with_retry(serial, key, USB_HANDSHAKE_RETRY_SETTLE, |target| {
            let usb = UsbAdbTransport::open(target, DEFAULT_IO_TIMEOUT)?;
            let resolved_serial = usb.serial().to_string();
            Ok((
                Box::new(usb) as Box<dyn AdbPacketTransport>,
                resolved_serial,
            ))
        })
    }

    pub(crate) fn connect_usb_with_retry<F>(
        serial: Option<&str>,
        key: &AdbKeyPair,
        retry_settle: Duration,
        mut open_transport: F,
    ) -> Result<Self, DirectAdbError>
    where
        F: FnMut(Option<&str>) -> Result<(Box<dyn AdbPacketTransport>, String), DirectAdbError>,
    {
        let first = open_transport(serial).and_then(|(transport, resolved_serial)| {
            Self::handshake(transport, resolved_serial, key)
        });
        match first {
            Ok(session) => Ok(session),
            Err(err) if is_transient_usb_handshake_error(&err) => {
                if !retry_settle.is_zero() {
                    std::thread::sleep(retry_settle);
                }
                let (transport, resolved_serial) = open_transport(serial)?;
                Self::handshake(transport, resolved_serial, key)
            }
            Err(err) => Err(err),
        }
    }

    /// Connects to an Android device over Wireless Debugging (`STLS` -> TLS 1.3), requiring TLS
    /// and verifying either an explicit SHA-256 pin from `PHONE_CLI_ADB_TLS_PIN_SHA256` or that
    /// the host is paired in the user-owned known-devices store (accepting `adbd`'s ephemeral
    /// per-connection TLS 1.3 server certificate).
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] on unpaired host, mismatched explicit certificate pin,
    /// plaintext downgrade, TCP, TLS 1.3, auth, or protocol failure.
    pub fn connect_wireless(host_port: &str, key: &AdbKeyPair) -> Result<Self, DirectAdbError> {
        let env_pin = std::env::var_os(ADB_TLS_PIN_SHA256_ENV);
        if let Some(pin) = parse_env_tls_pin(env_pin.as_deref())? {
            return Self::connect_wireless_pinned(host_port, key, pin);
        }
        let store_path = default_known_devices_path(key)?;
        Self::connect_wireless_with_known_devices(host_port, key, &store_path)
    }

    /// Connects over Wireless Debugging (`STLS` -> TLS 1.3) using an explicit known-devices file.
    ///
    /// Verifies the host is recorded as paired in `known_devices_path`, enforces `STLS` TLS 1.3
    /// with the paired client certificate, and accepts Android `adbd`'s ephemeral per-connection
    /// TLS 1.3 server certificate.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] if the host is not paired in `known_devices_path`, the peer
    /// attempts a plaintext downgrade, or TCP/TLS/auth fails.
    pub fn connect_wireless_with_known_devices(
        host_port: &str,
        key: &AdbKeyPair,
        known_devices_path: &Path,
    ) -> Result<Self, DirectAdbError> {
        let host = normalize_wireless_host(host_port)?;
        let _ = lookup_known_device_pin(known_devices_path, &host)?.ok_or_else(|| {
            DirectAdbError::Tls(format!(
                "host {host} is not paired for Wireless Debugging; run `phone android pair <host:port> <code>` first"
            ))
        })?;
        let tcp = TcpAdbTransport::connect(host_port, DEFAULT_CONNECT_TIMEOUT)?;
        Self::handshake_with_policy(
            Box::new(tcp),
            host_port.trim().to_string(),
            key,
            HandshakePolicy {
                require_tls: true,
                tls_cert_policy: TlsServerCertPolicy::PairedEphemeral,
            },
        )
    }

    /// Connects over Wireless Debugging (`STLS` -> TLS 1.3) enforcing TLS and pinning the peer's
    /// leaf certificate to `expected_cert_sha256`.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] on plaintext downgrade, certificate mismatch, TCP, TLS, or auth
    /// failure.
    pub fn connect_wireless_pinned(
        host_port: &str,
        key: &AdbKeyPair,
        expected_cert_sha256: [u8; 32],
    ) -> Result<Self, DirectAdbError> {
        let tcp = TcpAdbTransport::connect(host_port, DEFAULT_CONNECT_TIMEOUT)?;
        Self::handshake_with_policy(
            Box::new(tcp),
            host_port.trim().to_string(),
            key,
            HandshakePolicy {
                require_tls: true,
                tls_cert_policy: TlsServerCertPolicy::Pinned(expected_cert_sha256),
            },
        )
    }

    /// Connects to an explicit legacy plaintext TCP ADB target (such as an emulator or
    /// `adb tcpip 5555`). Never used by default for Wireless Debugging.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] on TCP, auth, or protocol failure.
    pub fn connect_tcp_plaintext(
        host_port: &str,
        key: &AdbKeyPair,
    ) -> Result<Self, DirectAdbError> {
        let tcp = TcpAdbTransport::connect(host_port, DEFAULT_CONNECT_TIMEOUT)?;
        Self::handshake_with_policy(
            Box::new(tcp),
            host_port.trim().to_string(),
            key,
            HandshakePolicy {
                require_tls: false,
                tls_cert_policy: TlsServerCertPolicy::Refuse,
            },
        )
    }

    /// Connects to either a Wireless `host:port` target or a USB serial automatically.
    ///
    /// Wireless `host:port` targets require TLS 1.3 (`STLS`) and a paired host entry (or explicit
    /// `PHONE_CLI_ADB_TLS_PIN_SHA256` pin) unless legacy plaintext TCP is explicitly opted in via
    /// `PHONE_CLI_ADB_ALLOW_PLAINTEXT_TCP=1`.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] on connection or handshake failure.
    pub fn connect_auto(
        serial_or_addr: Option<&str>,
        key: &AdbKeyPair,
    ) -> Result<Self, DirectAdbError> {
        if let Some(target) = serial_or_addr {
            if is_wireless_adb_target(target) {
                if allow_plaintext_tcp_env_enabled() {
                    return Self::connect_tcp_plaintext(target, key);
                }
                return Self::connect_wireless(target, key);
            }
        }
        Self::connect_usb(serial_or_addr, key)
    }

    /// Runs the ADB `CNXN` / `AUTH` handshake over a non-TLS transport (such as USB or mock).
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] if authentication is rejected or the peer violates the protocol.
    pub fn handshake(
        transport: Box<dyn AdbPacketTransport>,
        serial: String,
        key: &AdbKeyPair,
    ) -> Result<Self, DirectAdbError> {
        Self::handshake_with_policy(transport, serial, key, HandshakePolicy::default())
    }

    /// Runs the ADB `CNXN` / `STLS` / `AUTH` handshake enforcing `policy`.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] if TLS is required and refused, certificate pinning fails,
    /// authentication is rejected, or the peer violates the protocol.
    pub fn handshake_with_policy(
        mut transport: Box<dyn AdbPacketTransport>,
        serial: String,
        key: &AdbKeyPair,
        policy: HandshakePolicy,
    ) -> Result<Self, DirectAdbError> {
        let host_banner = "host::features=shell_v2,cmd,stat_v2,ls_v2,fixed_push_mkdir,apex,abb";
        transport.send_packet(&AdbPacket::cnxn(
            A_VERSION_SKIP_CHECKSUM,
            DEFAULT_ADB_MAXDATA,
            host_banner,
        ))?;

        let mut sent_signature = false;
        let mut sent_pubkey = false;
        let mut upgraded_tls = false;

        for _ in 0..8 {
            let pkt = transport.recv_packet(false)?;
            match pkt.command {
                A_CNXN => {
                    if policy.require_tls && !upgraded_tls {
                        return Err(DirectAdbError::Tls(
                            "Wireless Debugging peer attempted plaintext CNXN without STLS TLS 1.3 upgrade; refusing downgrade (set PHONE_CLI_ADB_ALLOW_PLAINTEXT_TCP=1 only for legacy plaintext TCP targets)"
                                .to_string(),
                        ));
                    }
                    let peer_version = pkt.arg0;
                    let maxdata = (pkt.arg1 as usize).clamp(4096, MAX_ADB_PACKET_PAYLOAD);
                    let banner = AdbBannerInfo::parse(&pkt.data);
                    return Ok(Self {
                        transport,
                        serial,
                        peer_version,
                        maxdata,
                        banner,
                        next_local_id: 1,
                        sdk_level: CachedSdkLevel::Unprobed,
                    });
                }
                A_STLS => {
                    if upgraded_tls {
                        return Err(DirectAdbError::Protocol(
                            "peer requested duplicate STLS upgrade".to_string(),
                        ));
                    }
                    if matches!(policy.tls_cert_policy, TlsServerCertPolicy::Refuse) {
                        return Err(DirectAdbError::Tls(UNCONFIGURED_STLS_REFUSAL.to_string()));
                    }
                    transport.send_packet(&AdbPacket::stls())?;
                    transport.upgrade_to_tls(key, policy.tls_cert_policy)?;
                    upgraded_tls = true;
                }
                A_AUTH => {
                    if policy.require_tls && !upgraded_tls {
                        return Err(DirectAdbError::Tls(
                            "Wireless Debugging peer attempted plaintext AUTH without STLS TLS 1.3 upgrade; refusing downgrade"
                                .to_string(),
                        ));
                    }
                    if pkt.arg0 != ADB_AUTH_TOKEN {
                        return Err(DirectAdbError::Auth(format!(
                            "unexpected AUTH subtype {} from device",
                            pkt.arg0
                        )));
                    }
                    if !sent_signature {
                        let sig = key.sign_auth_token(&pkt.data)?;
                        transport.send_packet(&AdbPacket::auth_signature(sig))?;
                        sent_signature = true;
                    } else if !sent_pubkey {
                        let pubkey_line = key.android_pubkey_line()?;
                        transport.send_packet(&AdbPacket::auth_pubkey(&pubkey_line))?;
                        sent_pubkey = true;
                    } else {
                        return Err(DirectAdbError::Auth(
                            "device rejected ADB public key; tap Allow USB Debugging on the phone"
                                .to_string(),
                        ));
                    }
                }
                A_CLSE => {
                    // Stale CLSE from a previous session on USB bulk endpoints can arrive before CNXN.
                }
                other => {
                    return Err(DirectAdbError::Protocol(format!(
                        "unexpected ADB command 0x{other:08x} during handshake"
                    )));
                }
            }
        }

        Err(DirectAdbError::Auth(
            "ADB handshake did not complete within expected message exchanges".to_string(),
        ))
    }

    /// Returns the device serial or `host:port`.
    #[must_use]
    pub fn serial(&self) -> &str {
        &self.serial
    }

    /// Returns the active transport kind.
    #[must_use]
    pub fn transport_kind(&self) -> DirectAdbTransportKind {
        self.transport.transport_kind()
    }

    /// Returns the parsed remote `CNXN` banner properties.
    #[must_use]
    pub const fn banner(&self) -> &AdbBannerInfo {
        &self.banner
    }

    /// Returns whether payload checksums should be verified on incoming packets.
    #[must_use]
    const fn verify_incoming_checksum(&self) -> bool {
        self.peer_version < A_VERSION_SKIP_CHECKSUM
    }

    /// Opens a raw multiplexed stream and returns `(local_id, remote_id)` for callers that
    /// manage the session lifecycle directly (such as [`crate::android_dex`]).
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] if the destination is invalid or refused by the device.
    pub fn open_raw_stream(&mut self, destination: &str) -> Result<(u32, u32), DirectAdbError> {
        if destination.is_empty() || destination.contains('\0') {
            return Err(DirectAdbError::InvalidInput(
                "ADB stream destination must be non-empty without NUL bytes".to_string(),
            ));
        }
        let local_id = self.next_local_id;
        self.next_local_id = self.next_local_id.wrapping_add(1).max(1);
        self.transport
            .send_packet(&AdbPacket::open(local_id, destination))?;

        let verify = self.verify_incoming_checksum();
        loop {
            let pkt = self.transport.recv_packet(verify)?;
            match pkt.command {
                A_OKAY if pkt.arg1 == local_id => return Ok((local_id, pkt.arg0)),
                A_CLSE if pkt.arg1 == local_id => {
                    return Err(DirectAdbError::StreamClosed(format!(
                        "device refused ADB stream \"{destination}\""
                    )));
                }
                A_CLSE | A_OKAY => {}
                other => {
                    return Err(DirectAdbError::Protocol(format!(
                        "unexpected ADB command 0x{other:08x} while opening \"{destination}\""
                    )));
                }
            }
        }
    }

    /// Writes `data` onto an open raw stream `(local_id, remote_id)` with `WRTE`/`OKAY` framing.
    ///
    /// # Errors
    ///
    /// Returns `(DirectAdbError, send_attempted)` where `send_attempted` is `true` once any
    /// frame has entered the underlying transport so callers never replay mutations when
    /// delivery is uncertain.
    pub fn write_raw_stream(
        &mut self,
        local_id: u32,
        remote_id: u32,
        data: &[u8],
    ) -> Result<(), (DirectAdbError, bool)> {
        let chunk_limit = self.maxdata.max(4096);
        let verify = self.verify_incoming_checksum();
        for chunk in data.chunks(chunk_limit) {
            let pkt = AdbPacket::wrte(local_id, remote_id, chunk.to_vec());
            if let Err(err) = self.transport.send_packet(&pkt) {
                return Err((err, true));
            }
            loop {
                match self.transport.recv_packet(verify) {
                    Ok(pkt) if pkt.command == A_OKAY && pkt.arg1 == local_id => break,
                    Ok(pkt) if pkt.command == A_CLSE && pkt.arg1 == local_id => {
                        return Err((
                            DirectAdbError::StreamClosed(
                                "remote closed ADB stream during write".to_string(),
                            ),
                            true,
                        ));
                    }
                    Ok(pkt) if pkt.command == A_WRTE && pkt.arg1 == local_id => {
                        let _ = self
                            .transport
                            .send_packet(&AdbPacket::okay(local_id, pkt.arg0));
                    }
                    Ok(_) => {}
                    Err(err) => return Err((err, true)),
                }
            }
        }
        Ok(())
    }

    /// Reads one `WRTE` payload chunk from an open raw stream `(local_id, remote_id)`.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] on protocol or transport failure.
    pub fn read_raw_stream_chunk(
        &mut self,
        local_id: u32,
        remote_id: u32,
    ) -> Result<Option<Vec<u8>>, DirectAdbError> {
        let verify = self.verify_incoming_checksum();
        loop {
            let pkt = self.transport.recv_packet(verify)?;
            match pkt.command {
                A_WRTE if pkt.arg1 == local_id => {
                    self.transport
                        .send_packet(&AdbPacket::okay(local_id, pkt.arg0))?;
                    return Ok(Some(pkt.data));
                }
                A_CLSE if pkt.arg1 == local_id => {
                    let _ = self
                        .transport
                        .send_packet(&AdbPacket::clse(local_id, remote_id));
                    return Ok(None);
                }
                A_OKAY | A_CLSE => {}
                other => {
                    return Err(DirectAdbError::Protocol(format!(
                        "unexpected ADB command 0x{other:08x} on open stream"
                    )));
                }
            }
        }
    }

    /// Reads one `WRTE` payload chunk from an open raw stream `(local_id, remote_id)` within
    /// `timeout`.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::Timeout`] if no chunk arrives before `timeout` elapses, or
    /// [`DirectAdbError`] on protocol or transport failure.
    pub fn read_raw_stream_chunk_with_timeout(
        &mut self,
        local_id: u32,
        remote_id: u32,
        timeout: Duration,
    ) -> Result<Option<Vec<u8>>, DirectAdbError> {
        let verify = self.verify_incoming_checksum();
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(DirectAdbError::Timeout(format!(
                    "direct-adb stream read timed out after {}ms",
                    timeout.as_millis()
                )));
            }
            let pkt = self.transport.recv_packet_with_timeout(verify, remaining)?;
            match pkt.command {
                A_WRTE if pkt.arg1 == local_id => {
                    self.transport
                        .send_packet(&AdbPacket::okay(local_id, pkt.arg0))?;
                    return Ok(Some(pkt.data));
                }
                A_CLSE if pkt.arg1 == local_id => {
                    let _ = self
                        .transport
                        .send_packet(&AdbPacket::clse(local_id, remote_id));
                    return Ok(None);
                }
                A_OKAY | A_CLSE => {}
                other => {
                    return Err(DirectAdbError::Protocol(format!(
                        "unexpected ADB command 0x{other:08x} on open stream"
                    )));
                }
            }
        }
    }

    /// Sends `CLSE` for a raw stream `(local_id, remote_id)`.
    pub fn close_raw_stream(&mut self, local_id: u32, remote_id: u32) {
        let _ = self
            .transport
            .send_packet(&AdbPacket::clse(local_id, remote_id));
    }

    /// Opens a bidirectional ADB stream to `destination` (for example `shell:id`,
    /// `exec:screencap -p`, `localabstract:<name>`, or `sync:`).
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] if the device refuses the stream or closes before `OKAY`.
    pub fn open_stream(
        &mut self,
        destination: &str,
    ) -> Result<DirectAdbStream<'_>, DirectAdbError> {
        let (local_id, remote_id) = self.open_raw_stream(destination)?;
        Ok(DirectAdbStream {
            session: self,
            local_id,
            remote_id,
            closed: false,
        })
    }

    /// Executes a shell command (`shell:<command>`) and returns its UTF-8 output.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] on stream or transport failure.
    pub fn shell(&mut self, command: &str) -> Result<String, DirectAdbError> {
        let dest = format!("shell:{command}");
        let mut stream = self.open_stream(&dest)?;
        let bytes = stream.read_to_end(MAX_ADB_STREAM_OUTPUT_BYTES)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Reads the current foreground Android package and activity via [`ANDROID_FOREGROUND_COMMAND`].
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] on stream or transport failure.
    pub fn foreground_app(&mut self) -> Result<Option<(String, Option<String>)>, DirectAdbError> {
        let stdout = self.shell(ANDROID_FOREGROUND_COMMAND)?;
        let Some(package) = parse_foreground_package(&stdout) else {
            return Ok(None);
        };
        let activity = parse_foreground_activity(&stdout);
        Ok(Some((package, activity)))
    }

    /// Refuses bare untargeted typing when an Android permission prompt is in the foreground.
    ///
    /// Fails open (`Ok(())`) when the foreground app cannot be read or is not a permission prompt.
    /// Call only from bare untargeted `type` paths, never from [`Self::text`].
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::PermissionPrompt`] if [`Self::foreground_app`] reports an active
    /// Android permission prompt.
    pub fn guard_untargeted_type(&mut self) -> Result<(), DirectAdbError> {
        let Ok(Some((package, activity))) = self.foreground_app() else {
            return Ok(());
        };
        if is_android_permission_prompt(&package, activity.as_deref()) {
            return Err(DirectAdbError::PermissionPrompt { package });
        }
        Ok(())
    }

    /// Executes a binary-clean command (`exec:<command>`) and returns raw stdout bytes.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] on stream or transport failure.
    pub fn exec_bytes(&mut self, command: &str) -> Result<Vec<u8>, DirectAdbError> {
        let dest = format!("exec:{command}");
        let mut stream = self.open_stream(&dest)?;
        stream.read_to_end(MAX_ADB_STREAM_OUTPUT_BYTES)
    }

    /// Pushes a local file to `remote_path` with Unix `mode` (e.g. `0o644`) via ADB `sync:`.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] on local read error or `sync:` protocol failure.
    pub fn push_file(
        &mut self,
        local_path: &Path,
        remote_path: &str,
        mode: u32,
    ) -> Result<(), DirectAdbError> {
        const SYNC_DATA_CHUNK: usize = 64 * 1024;
        if remote_path.is_empty() || remote_path.contains('\0') {
            return Err(DirectAdbError::InvalidInput(
                "invalid remote path for sync push".to_string(),
            ));
        }
        let payload = fs::read(local_path)?;
        let mut stream = self.open_stream("sync:")?;

        let spec = format!("{remote_path},{mode}");
        let spec_len = u32::try_from(spec.len())
            .map_err(|_| DirectAdbError::InvalidInput("remote path too long".to_string()))?;
        let mut send_hdr = Vec::with_capacity(8 + spec.len());
        send_hdr.extend_from_slice(b"SEND");
        send_hdr.extend_from_slice(&spec_len.to_le_bytes());
        send_hdr.extend_from_slice(spec.as_bytes());
        stream.write_all(&send_hdr)?;

        for chunk in payload.chunks(SYNC_DATA_CHUNK) {
            let chunk_len = u32::try_from(chunk.len())
                .map_err(|_| DirectAdbError::Protocol("sync chunk length overflow".to_string()))?;
            let mut frame = Vec::with_capacity(8 + chunk.len());
            frame.extend_from_slice(b"DATA");
            frame.extend_from_slice(&chunk_len.to_le_bytes());
            frame.extend_from_slice(chunk);
            stream.write_all(&frame)?;
        }

        #[allow(clippy::cast_possible_truncation)]
        let mtime = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0u32, |d| d.as_secs() as u32);
        let mut done = [0u8; 8];
        done[0..4].copy_from_slice(b"DONE");
        done[4..8].copy_from_slice(&mtime.to_le_bytes());
        stream.write_all(&done)?;

        let mut reply = Vec::new();
        while reply.len() < 8 {
            match stream.read_chunk()? {
                Some(chunk) => reply.extend_from_slice(&chunk),
                None => break,
            }
        }
        let _ = stream.write_all(b"QUIT\0\0\0\0");
        let _ = stream.close();

        if reply.len() >= 4 && &reply[0..4] == b"OKAY" {
            return Ok(());
        }
        if reply.len() >= 8 && &reply[0..4] == b"FAIL" {
            let msg_len = u32::from_le_bytes([reply[4], reply[5], reply[6], reply[7]]) as usize;
            let msg = if reply.len() >= 8 + msg_len {
                String::from_utf8_lossy(&reply[8..8 + msg_len]).into_owned()
            } else {
                String::from_utf8_lossy(&reply[8..]).into_owned()
            };
            return Err(DirectAdbError::Protocol(format!("sync push failed: {msg}")));
        }
        Err(DirectAdbError::Protocol(
            "unexpected reply from ADB sync service".to_string(),
        ))
    }

    /// Captures a PNG screenshot directly via `exec:screencap -p`.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] if the stream fails or the device does not return PNG bytes.
    pub fn screencap_png(&mut self) -> Result<Vec<u8>, DirectAdbError> {
        let bytes = self.exec_bytes("screencap -p")?;
        if !bytes.starts_with(&PNG_SIGNATURE) {
            return Err(DirectAdbError::Protocol(
                "direct-adb screencap returned non-PNG output".to_string(),
            ));
        }
        Ok(bytes)
    }

    /// Reads the physical/override display dimensions via `wm size`.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] if `wm size` fails or cannot be parsed.
    pub fn wm_size(&mut self) -> Result<ScreenSize, DirectAdbError> {
        let out = self.shell("wm size")?;
        parse_wm_size_output(&out).ok_or_else(|| {
            DirectAdbError::Protocol(format!("failed to parse `wm size` output: {}", out.trim()))
        })
    }

    /// Reads the default display size in its current orientation, falling back to [`Self::wm_size`].
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] on stream failure or when neither reply has a usable size.
    pub fn current_display_size(&mut self) -> Result<ScreenSize, DirectAdbError> {
        let out = self.shell(ANDROID_DISPLAY_SIZE_COMMAND)?;
        parse_current_display_size(&out).map_or_else(|| self.wm_size(), Ok)
    }

    /// Probes Android device form factor and OS variant over shell.
    #[must_use]
    pub fn probe_form_factor(&mut self) -> (FormFactor, DeviceOs) {
        let Ok(out) = self.shell(FORM_FACTOR_PROBE_CMD) else {
            return (FormFactor::Phone, DeviceOs::Android);
        };
        let mut characteristics: Option<String> = None;
        let mut manufacturer: Option<String> = None;
        let mut model: Option<String> = None;
        let mut features: Vec<String> = Vec::new();
        for line in out.lines() {
            let trimmed = line.trim();
            if let Some(val) = trimmed.strip_prefix("ch=") {
                if !val.is_empty() {
                    characteristics = Some(val.to_string());
                }
            } else if let Some(val) = trimmed.strip_prefix("mf=") {
                if !val.is_empty() {
                    manufacturer = Some(val.to_string());
                }
            } else if let Some(val) = trimmed.strip_prefix("md=") {
                if !val.is_empty() {
                    model = Some(val.to_string());
                }
            } else if let Some(feat) = trimmed.strip_prefix("feature:") {
                let f = feat.trim();
                if !f.is_empty() {
                    features.push(f.to_string());
                }
            }
        }
        let feature_refs: Vec<&str> = features.iter().map(String::as_str).collect();
        classify_android_form_factor(
            characteristics.as_deref().unwrap_or(""),
            manufacturer.as_deref().unwrap_or(""),
            model
                .as_deref()
                .or(self.banner.model.as_deref())
                .unwrap_or(""),
            &feature_refs,
        )
    }

    /// Captures the current Android UI hierarchy via `uiautomator dump` over Direct ADB.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] if dumping or parsing the UI hierarchy fails.
    pub fn capture_ui(&mut self) -> Result<RawScreen, DirectAdbError> {
        let size = self.wm_size().unwrap_or(ScreenSize {
            width: 1080,
            height: 2400,
        });
        // A failed dump can still exit 0, so remove the last file or `cat` would return an old screen.
        let xml = self.shell(
            "rm -f /sdcard/window_dump.xml; uiautomator dump /sdcard/window_dump.xml && cat /sdcard/window_dump.xml",
        )?;
        let Some(xml_start) = xml.find("<?xml").or_else(|| xml.find("<hierarchy")) else {
            return Err(DirectAdbError::Protocol(format!(
                "uiautomator dump did not emit XML hierarchy: {}",
                xml.trim().lines().next().unwrap_or("no output")
            )));
        };
        Ok(parse_uiautomator_snapshot(&xml[xml_start..], Some(size)))
    }

    fn shell_checked(&mut self, command: &str, label: &str) -> Result<String, DirectAdbError> {
        let out = self.shell(command)?;
        if has_android_shell_error(&out) {
            return Err(DirectAdbError::Protocol(format!(
                "{label} failed: {}",
                first_diagnostic_line(&out)
            )));
        }
        Ok(out)
    }

    fn android_sdk_level(&mut self) -> Result<Option<u32>, DirectAdbError> {
        if let CachedSdkLevel::Probed(cached) = self.sdk_level {
            return Ok(cached);
        }
        let out = self.shell("getprop ro.build.version.sdk")?;
        let level = parse_android_sdk_level(&out);
        self.sdk_level = CachedSdkLevel::Probed(level);
        Ok(level)
    }

    fn ctrl_combination(&mut self, keycode: u32) -> Result<bool, DirectAdbError> {
        let out = self.shell(&format!(
            "input keycombination {KEYCODE_CTRL_LEFT} {keycode}"
        ))?;
        let lower = out.to_ascii_lowercase();
        Ok(!has_android_shell_error(&out)
            && !lower.contains("unknown command")
            && !lower.contains("usage:"))
    }

    fn paste(&mut self) -> Result<(), DirectAdbError> {
        if let Some(sdk) = self.android_sdk_level()? {
            if sdk < ANDROID_KEYCOMBINATION_MIN_SDK {
                return self.keyevent(KEYCODE_PASTE);
            }
        }
        if self.ctrl_combination(KEYCODE_V)? {
            return Ok(());
        }
        self.keyevent(KEYCODE_PASTE)
    }

    fn type_ascii_chunks(&mut self, line: &str) -> Result<(), DirectAdbError> {
        let chunks = encode_adb_text_args(line);
        for (idx, chunk) in chunks.iter().enumerate() {
            if idx > 0 {
                std::thread::sleep(INPUT_TEXT_CHUNK_PACING);
            }
            self.shell_checked(&format!("input text {chunk}"), "shell input text")?;
        }
        Ok(())
    }

    fn set_clipboard_text(&mut self, line: &str) -> Result<(), DirectAdbError> {
        let quoted = single_quote_sh(line);
        let out = self.shell(&format!("cmd clipboard set-text {quoted}"))?;
        if let Some(reason) = clipboard_unsupported_reason(&out, "") {
            return Err(DirectAdbError::Protocol(format!(
                "clipboard input is unsupported on this device ({reason}); refusing to paste stale clipboard"
            )));
        }
        if has_android_shell_error(&out) {
            return Err(DirectAdbError::Protocol(format!(
                "shell cmd clipboard set-text failed: {}",
                first_diagnostic_line(&out)
            )));
        }
        Ok(())
    }

    /// Taps screen pixel coordinates `(x, y)` via `input tap`.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] if coordinates are negative or shell fails.
    pub fn tap(&mut self, x: i32, y: i32) -> Result<(), DirectAdbError> {
        if x < 0 || y < 0 {
            return Err(DirectAdbError::InvalidInput(format!(
                "tap coordinates must be non-negative (got {x}, {y})"
            )));
        }
        self.shell_checked(&format!("input tap {x} {y}"), "shell input tap")?;
        Ok(())
    }

    /// Swipes from `(x1, y1)` to `(x2, y2)` over `duration_ms` via `input swipe`.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] if coordinates are negative or shell fails.
    pub fn swipe(
        &mut self,
        x1: i32,
        y1: i32,
        x2: i32,
        y2: i32,
        duration_ms: u32,
    ) -> Result<(), DirectAdbError> {
        if x1 < 0 || y1 < 0 || x2 < 0 || y2 < 0 {
            return Err(DirectAdbError::InvalidInput(
                "swipe coordinates must be non-negative".to_string(),
            ));
        }
        self.shell_checked(
            &format!("input swipe {x1} {y1} {x2} {y2} {duration_ms}"),
            "shell input swipe",
        )?;
        Ok(())
    }

    /// Dispatches a continuous curved touch path via `input motionevent DOWN / MOVE* / UP`,
    /// falling back cleanly to `input swipe` on older Android devices without `motionevent`.
    ///
    /// Returns `Ok(true)` when `motionevent` executed, or `Ok(false)` when the device fell
    /// back to straight 2-point `input swipe`.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] on invalid coordinates or shell failure.
    pub fn swipe_waypoints(
        &mut self,
        waypoints: &[lusor_drivers::humanize::SwipeWaypoint],
        fallback_duration_ms: u32,
    ) -> Result<bool, DirectAdbError> {
        let Some(first) = waypoints.first() else {
            return Ok(true);
        };
        let Some(last) = waypoints.last() else {
            return Ok(true);
        };
        let Some(script) = lusor_drivers::humanize::build_android_motionevent_script(waypoints)
        else {
            self.swipe(
                first.point.x,
                first.point.y,
                last.point.x,
                last.point.y,
                fallback_duration_ms,
            )?;
            return Ok(false);
        };
        let cmd = wrap_android_motionevent_status_command(&script);
        let out = self.shell(&cmd)?;
        match classify_motionevent_shell_output(&out) {
            MotioneventShellStatus::Succeeded => Ok(true),
            MotioneventShellStatus::Unsupported => {
                self.swipe(
                    first.point.x,
                    first.point.y,
                    last.point.x,
                    last.point.y,
                    fallback_duration_ms,
                )?;
                Ok(false)
            }
            MotioneventShellStatus::Failed => Err(DirectAdbError::Protocol(format!(
                "direct-adb motionevent failed: {}",
                out.lines().next().unwrap_or("unknown error")
            ))),
        }
    }

    fn try_media_session_dispatch(&mut self, cmd: &str) -> Result<bool, DirectAdbError> {
        let out = self.shell(&format!("cmd media_session dispatch {cmd}; echo __RC=$?"))?;
        let rc_ok = out
            .lines()
            .rev()
            .find_map(|line| line.trim().strip_prefix("__RC="))
            == Some("0");
        Ok(rc_ok && !media_session_dispatch_failed(&out, ""))
    }

    /// Sends an Android keycode, preferring `cmd media_session dispatch` for media
    /// transport keys with automatic fallback to `input keyevent`.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] on shell failure.
    pub fn keyevent(&mut self, keycode: u32) -> Result<(), DirectAdbError> {
        if let Some(cmd) = android_media_session_dispatch_cmd(keycode) {
            if self.try_media_session_dispatch(cmd)? {
                return Ok(());
            }
        }
        self.shell_checked(&format!("input keyevent {keycode}"), "shell input keyevent")?;
        Ok(())
    }

    /// Clears the currently focused Android text input.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] on shell failure.
    pub fn clear_focused(&mut self) -> Result<(), DirectAdbError> {
        let _ = self.shell("input keycombination 113 29 && input keyevent 67")?;
        Ok(())
    }

    /// Types text into the currently focused Android field.
    ///
    /// Short ASCII lines use paced `input text` chunks of at most
    /// [`lusor_drivers::adb::MAX_INPUT_TEXT_CHARS`] characters encoded via [`encode_adb_text_args`]. ASCII lines of at least
    /// [`ASCII_CLIPBOARD_PASTE_MIN_CHARS`] characters prefer `cmd clipboard set-text` plus paste,
    /// falling back to paced `input text` chunks when clipboard paste is unsupported or fails
    /// (except on transport or timeout errors). Non-ASCII lines require `cmd clipboard set-text`
    /// plus paste and return an error without pasting stale clipboard contents when unsupported.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] if text validation or shell execution fails.
    pub fn text(&mut self, text: &str) -> Result<(), DirectAdbError> {
        validate_android_text(text).map_err(|err| DirectAdbError::InvalidInput(err.to_string()))?;

        for (idx, line) in text.split('\n').enumerate() {
            let line = line.strip_suffix('\r').unwrap_or(line);
            if idx > 0 {
                self.keyevent(KEYCODE_ENTER)?;
            }
            if line.is_empty() {
                continue;
            }
            if line.is_ascii() {
                if line.len() >= ASCII_CLIPBOARD_PASTE_MIN_CHARS {
                    match self.set_clipboard_text(line) {
                        Ok(()) => match self.paste() {
                            Ok(()) => continue,
                            Err(err) if is_direct_adb_transport_or_timeout(&err) => {
                                return Err(err);
                            }
                            Err(_) => {}
                        },
                        Err(err) if is_direct_adb_transport_or_timeout(&err) => return Err(err),
                        Err(_) => {}
                    }
                }
                self.type_ascii_chunks(line)?;
            } else {
                self.set_clipboard_text(line)?;
                self.paste()?;
            }
        }
        Ok(())
    }

    /// Opens an Android package (or package/activity) via `monkey` or `am start`.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] if package validation or shell fails.
    pub fn am_start(&mut self, app: &str, activity: Option<&str>) -> Result<(), DirectAdbError> {
        let trimmed = app.trim();
        if trimmed.is_empty()
            || !trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'/'))
        {
            return Err(DirectAdbError::InvalidInput(format!(
                "invalid Android package identifier \"{app}\""
            )));
        }
        let cmd = if let Some(act) = activity {
            let act_trimmed = act.trim();
            if act_trimmed.is_empty()
                || !act_trimmed
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'$'))
            {
                return Err(DirectAdbError::InvalidInput(format!(
                    "invalid Android activity \"{act}\""
                )));
            }
            format!("am start -n {trimmed}/{act_trimmed}")
        } else if trimmed.contains('/') {
            format!("am start -n {trimmed}")
        } else {
            format!("monkey -p {trimmed} -c android.intent.category.LAUNCHER 1")
        };
        let _ = self.shell(&cmd)?;
        Ok(())
    }

    /// Opens a URL via `am start -a android.intent.action.VIEW -d <url>`.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] if URL validation or shell fails.
    pub fn open_url(&mut self, url: &str) -> Result<(), DirectAdbError> {
        if url.contains('\0') || url.chars().any(char::is_control) {
            return Err(DirectAdbError::InvalidInput(
                "URL contains invalid control characters".to_string(),
            ));
        }
        validate_open_url(url).map_err(|err| DirectAdbError::InvalidInput(err.to_string()))?;
        let _ = self.shell(&format!(
            "am start -a android.intent.action.VIEW -d {}",
            single_quote_sh(url)
        ))?;
        Ok(())
    }

    /// Checks whether an Android package is installed via language-independent `pm path`.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] if package validation or the shell stream fails.
    pub fn is_package_installed(&mut self, package: &str) -> Result<bool, DirectAdbError> {
        validate_package_name(package)
            .map_err(|err| DirectAdbError::InvalidInput(err.to_string()))?;
        let out = self.shell(&format!("pm path {}", single_quote_sh(package)))?;
        if parse_pm_path_installed(&out) {
            return Ok(true);
        }
        let lower = out.to_ascii_lowercase();
        if lower.contains("exception") || lower.contains("error:") {
            return Err(DirectAdbError::Protocol(out.trim().to_string()));
        }
        Ok(false)
    }

    /// Opens Android Settings App Info for `package` via `APPLICATION_DETAILS_SETTINGS`.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] if package validation or `am start` fails.
    pub fn open_app_info(&mut self, package: &str) -> Result<(), DirectAdbError> {
        validate_package_name(package)
            .map_err(|err| DirectAdbError::InvalidInput(err.to_string()))?;
        let data_uri = format!("package:{package}");
        let out = self.shell(&format!(
            "am start -W -a android.settings.APPLICATION_DETAILS_SETTINGS -d {}",
            single_quote_sh(&data_uri)
        ))?;
        let lower = out.to_ascii_lowercase();
        if lower.contains("error:") || lower.contains("exception") {
            return Err(DirectAdbError::Protocol(out.trim().to_string()));
        }
        Ok(())
    }

    /// Uninstalls an Android package directly via `pm uninstall` (falling back to
    /// `pm uninstall --user 0`).
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] if package validation or uninstallation fails.
    pub fn uninstall_package(&mut self, package: &str) -> Result<(), DirectAdbError> {
        validate_package_name(package)
            .map_err(|err| DirectAdbError::InvalidInput(err.to_string()))?;
        let quoted = single_quote_sh(package);
        let out = self.shell(&format!("pm uninstall {quoted}"))?;
        if parse_pm_uninstall_succeeded(&out) {
            return Ok(());
        }
        let user_out = self.shell(&format!("pm uninstall --user 0 {quoted}"))?;
        if parse_pm_uninstall_succeeded(&user_out) {
            return Ok(());
        }
        Err(DirectAdbError::Protocol(format!(
            "pm uninstall failed: {}; pm uninstall --user 0: {}",
            out.trim(),
            user_out.trim()
        )))
    }
}

/// Wraps an Android `motionevent` shell script in a subshell so inner `exit 42` / `exit $rc`
/// statements terminate only the subshell and the outer shell always prints `__RC=$?`.
pub(crate) fn wrap_android_motionevent_status_command(script: &str) -> String {
    format!("({script}); echo __RC=$?")
}

/// Classification of the shell output from [`wrap_android_motionevent_status_command`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MotioneventShellStatus {
    /// `motionevent` completed cleanly (`__RC=0`).
    Succeeded,
    /// Device does not support `input motionevent` (`__RC=42`, unknown command, or usage text).
    Unsupported,
    /// `motionevent` failed mid-gesture or produced no success status marker.
    Failed,
}

/// Classifies captured Direct ADB shell output for a wrapped `motionevent` script.
pub(crate) fn classify_motionevent_shell_output(out: &str) -> MotioneventShellStatus {
    let has_rc = |marker: &str| out.lines().any(|line| line.trim() == marker);
    let lower = out.to_ascii_lowercase();
    if has_rc("__RC=42") || lower.contains("unknown command") || lower.contains("usage:") {
        MotioneventShellStatus::Unsupported
    } else if has_rc("__RC=0") {
        MotioneventShellStatus::Succeeded
    } else {
        MotioneventShellStatus::Failed
    }
}

/// Active multiplexed ADB stream (`OPEN` -> `WRTE`/`OKAY` -> `CLSE`).
pub struct DirectAdbStream<'a> {
    session: &'a mut DirectAdbSession,
    local_id: u32,
    remote_id: u32,
    closed: bool,
}

impl DirectAdbStream<'_> {
    /// Writes `data` across one or more `WRTE` packets respecting the peer's `maxdata`, waiting
    /// for `OKAY` flow-control acknowledgments between chunks.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] if the stream closes or transport fails.
    pub fn write_all(&mut self, data: &[u8]) -> Result<(), DirectAdbError> {
        if self.closed {
            return Err(DirectAdbError::StreamClosed(
                "cannot write to closed ADB stream".to_string(),
            ));
        }
        let chunk_limit = self.session.maxdata.max(4096);
        let verify = self.session.verify_incoming_checksum();
        for chunk in data.chunks(chunk_limit) {
            self.session.transport.send_packet(&AdbPacket::wrte(
                self.local_id,
                self.remote_id,
                chunk.to_vec(),
            ))?;
            loop {
                let pkt = self.session.transport.recv_packet(verify)?;
                match pkt.command {
                    A_OKAY if pkt.arg1 == self.local_id => break,
                    A_CLSE if pkt.arg1 == self.local_id => {
                        self.closed = true;
                        return Err(DirectAdbError::StreamClosed(
                            "remote closed ADB stream during write".to_string(),
                        ));
                    }
                    A_WRTE if pkt.arg1 == self.local_id => {
                        self.session
                            .transport
                            .send_packet(&AdbPacket::okay(self.local_id, pkt.arg0))?;
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }

    /// Reads the next incoming `WRTE` payload chunk, acknowledging with `OKAY`.
    ///
    /// Returns `Ok(None)` cleanly when the remote closes the stream (`CLSE`).
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] on protocol or transport failure.
    pub fn read_chunk(&mut self) -> Result<Option<Vec<u8>>, DirectAdbError> {
        if self.closed {
            return Ok(None);
        }
        let verify = self.session.verify_incoming_checksum();
        loop {
            let pkt = self.session.transport.recv_packet(verify)?;
            match pkt.command {
                A_WRTE if pkt.arg1 == self.local_id => {
                    self.session
                        .transport
                        .send_packet(&AdbPacket::okay(self.local_id, pkt.arg0))?;
                    return Ok(Some(pkt.data));
                }
                A_CLSE if pkt.arg1 == self.local_id => {
                    self.closed = true;
                    let _ = self
                        .session
                        .transport
                        .send_packet(&AdbPacket::clse(self.local_id, self.remote_id));
                    return Ok(None);
                }
                A_OKAY | A_CLSE => {}
                other => {
                    return Err(DirectAdbError::Protocol(format!(
                        "unexpected ADB command 0x{other:08x} on open stream"
                    )));
                }
            }
        }
    }

    /// Reads all chunks until remote `CLSE`, enforcing `max_bytes`.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError::Protocol`] if output exceeds `max_bytes`, or transport errors.
    pub fn read_to_end(&mut self, max_bytes: usize) -> Result<Vec<u8>, DirectAdbError> {
        let mut out = Vec::new();
        while let Some(chunk) = self.read_chunk()? {
            if out.len().saturating_add(chunk.len()) > max_bytes {
                let _ = self.close();
                return Err(DirectAdbError::Protocol(format!(
                    "ADB stream output exceeded {max_bytes}-byte limit"
                )));
            }
            out.extend_from_slice(&chunk);
        }
        Ok(out)
    }

    /// Sends `CLSE` if the stream is not already closed.
    ///
    /// # Errors
    ///
    /// Returns [`DirectAdbError`] if sending `CLSE` fails.
    pub fn close(&mut self) -> Result<(), DirectAdbError> {
        if !self.closed {
            self.closed = true;
            self.session
                .transport
                .send_packet(&AdbPacket::clse(self.local_id, self.remote_id))?;
        }
        Ok(())
    }
}

impl Drop for DirectAdbStream<'_> {
    fn drop(&mut self) {
        if !self.closed {
            self.closed = true;
            let _ = self
                .session
                .transport
                .send_packet(&AdbPacket::clse(self.local_id, self.remote_id));
        }
    }
}

fn parse_wm_size_output(out: &str) -> Option<ScreenSize> {
    let mut best: Option<ScreenSize> = None;
    for line in out.lines() {
        let trimmed = line.trim();
        let Some((_, rhs)) = trimmed.split_once(':') else {
            continue;
        };
        let Some((w_str, h_str)) = rhs.trim().split_once('x') else {
            continue;
        };
        if let (Ok(width), Ok(height)) = (w_str.trim().parse::<u32>(), h_str.trim().parse::<u32>())
        {
            if width > 0 && height > 0 {
                best = Some(ScreenSize { width, height });
            }
        }
    }
    best
}

fn has_android_shell_error(output: &str) -> bool {
    output.contains("monkey aborted")
        || output
            .to_ascii_lowercase()
            .contains("failure calling service")
        || output
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| word.ends_with("Exception") || word == "Error")
}

fn first_diagnostic_line(output: &str) -> String {
    let mut lines = output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let Some(first) = lines.next() else {
        return "unknown error".to_string();
    };
    let is_header =
        first.starts_with("Exception occurred while executing '") && first.ends_with("':");
    match lines.next() {
        Some(reason) if is_header => {
            let hint = if reason.contains("INJECT_EVENTS") {
                " The phone is blocking simulated input from adb. On Xiaomi phones, check that \"USB debugging (Security settings)\" is on in Developer options."
            } else {
                ""
            };
            format!("{first} {reason}{hint}")
        }
        _ => first.to_string(),
    }
}

fn parse_android_sdk_level(stdout: &str) -> Option<u32> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    trimmed.parse::<u32>().ok().filter(|&sdk| sdk > 0)
}

const fn is_direct_adb_transport_or_timeout(err: &DirectAdbError) -> bool {
    matches!(
        err,
        DirectAdbError::Io(_)
            | DirectAdbError::Usb(_)
            | DirectAdbError::Tls(_)
            | DirectAdbError::Timeout(_)
            | DirectAdbError::StreamClosed(_)
    )
}

/// Diagnostic readiness snapshot for serverless Direct ADB (`phone doctor`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirectAdbDoctorReport {
    /// Whether `nusb` USB enumeration succeeded.
    pub usb_available: bool,
    /// Optional USB enumeration error detail.
    pub usb_error: Option<String>,
    /// USB Android devices discovered via `nusb`.
    pub usb_devices: Vec<DirectUsbAdbDevice>,
    /// Path to `~/.android/adbkey` when resolved.
    pub key_path: Option<PathBuf>,
    /// Whether an existing `~/.android/adbkey` is already present on disk.
    pub key_present: bool,
    /// Permission or symlink issues detected in `~/.android` / `~/.android/adbkey`.
    pub key_storage_issues: Vec<AdbKeyStorageIssue>,
}

/// Probes serverless Direct ADB readiness without modifying files or opening devices.
#[must_use]
pub fn probe_direct_adb_doctor() -> DirectAdbDoctorReport {
    let (usb_available, usb_devices, usb_error) = match list_usb_devices() {
        Ok(devs) => (true, devs, None),
        Err(err) => (false, Vec::new(), Some(err.to_string())),
    };
    let key_path = AdbKeyPair::default_path().ok();
    let key_present = key_path
        .as_deref()
        .is_some_and(|p| fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_file()));
    let key_storage_issues = key_path
        .as_deref()
        .map(probe_adb_key_storage)
        .unwrap_or_default();
    DirectAdbDoctorReport {
        usb_available,
        usb_error,
        usb_devices,
        key_path,
        key_present,
        key_storage_issues,
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
    use rustls::{DistinguishedName, ServerConfig, ServerConnection};

    #[derive(Debug)]
    struct AcceptAnyAdbClientCert {
        provider: Arc<CryptoProvider>,
    }

    impl ClientCertVerifier for AcceptAnyAdbClientCert {
        fn root_hint_subjects(&self) -> &[DistinguishedName] {
            &[]
        }

        fn verify_client_cert(
            &self,
            end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _now: UnixTime,
        ) -> Result<ClientCertVerified, rustls::Error> {
            if end_entity.as_ref().is_empty() {
                return Err(rustls::Error::InvalidCertificate(
                    rustls::CertificateError::BadEncoding,
                ));
            }
            Ok(ClientCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            verify_tls12_signature(
                message,
                cert,
                dss,
                &self.provider.signature_verification_algorithms,
            )
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, rustls::Error> {
            verify_tls13_signature(
                message,
                cert,
                dss,
                &self.provider.signature_verification_algorithms,
            )
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            self.provider
                .signature_verification_algorithms
                .supported_schemes()
        }
    }

    pub(crate) fn tls_server_config(key: &AdbKeyPair) -> Result<Arc<ServerConfig>, DirectAdbError> {
        let cert_der = CertificateDer::from(key.self_signed_x509_der()?);
        let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.private_key_pkcs8_der()?));
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let client_verifier = Arc::new(AcceptAnyAdbClientCert {
            provider: Arc::clone(&provider),
        });
        let cfg = ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&[&TLS13])
            .map_err(|err| DirectAdbError::Tls(format!("TLS 1.3 server config failed: {err}")))?
            .with_client_cert_verifier(client_verifier)
            .with_single_cert(vec![cert_der], key_der)
            .map_err(|err| DirectAdbError::Tls(format!("server cert setup failed: {err}")))?;
        Ok(Arc::new(cfg))
    }

    /// Runs one AOSP Wireless ADB pairing server exchange (Bob) over `sock` for loopback tests.
    pub(crate) fn run_pairing_server_once(
        sock: TcpStream,
        pairing_code: &str,
        device_guid: &str,
        server_key: &AdbKeyPair,
    ) -> Result<String, DirectAdbError> {
        let cfg = tls_server_config(server_key)?;
        run_pairing_server_once_with_cfg(sock, pairing_code, device_guid, cfg)
    }

    pub(crate) fn run_pairing_server_once_with_cfg(
        sock: TcpStream,
        pairing_code: &str,
        device_guid: &str,
        cfg: Arc<ServerConfig>,
    ) -> Result<String, DirectAdbError> {
        let conn = ServerConnection::new(cfg)
            .map_err(|err| DirectAdbError::Tls(format!("server TLS init failed: {err}")))?;
        let mut tls = StreamOwned::new(conn, sock);
        while tls.conn.is_handshaking() {
            tls.conn.complete_io(&mut tls.sock).map_err(|err| {
                DirectAdbError::Tls(format!("server TLS handshake failed: {err}"))
            })?;
        }

        let mut exported = [0u8; PAIRING_TLS_EXPORTER_LEN];
        tls.conn
            .export_keying_material(&mut exported, PAIRING_TLS_EXPORTER_LABEL, None)
            .map_err(|err| DirectAdbError::Tls(format!("server EKM failed: {err}")))?;

        let mut password = Vec::with_capacity(pairing_code.len() + exported.len());
        password.extend_from_slice(pairing_code.as_bytes());
        password.extend_from_slice(&exported);

        let mut spake =
            Spake2Context::new(Spake2Role::Bob, PAIRING_SERVER_NAME, PAIRING_CLIENT_NAME);
        let my_msg = spake.generate_msg(&password)?;
        let their_msg = read_pairing_packet(&mut tls, PAIRING_PACKET_SPAKE2_MSG)?;
        write_pairing_packet(&mut tls, PAIRING_PACKET_SPAKE2_MSG, &my_msg)?;
        let shared_key = spake.process_msg(&their_msg)?;

        let mut cipher = PairingCipher::from_spake2_key(&shared_key)?;
        let their_sealed = read_pairing_packet(&mut tls, PAIRING_PACKET_PEER_INFO)?;
        let their_plain = cipher.decrypt(&their_sealed)?;
        let (info_type, client_pubkey) = decode_peer_info(&their_plain)?;
        if info_type != PEER_INFO_ADB_RSA_PUB_KEY {
            return Err(DirectAdbError::Pairing(
                "client did not send ADB_RSA_PUB_KEY".to_string(),
            ));
        }

        let reply_info = encode_peer_info(PEER_INFO_ADB_DEVICE_GUID, device_guid.as_bytes())?;
        let reply_sealed = cipher.encrypt(&reply_info)?;
        write_pairing_packet(&mut tls, PAIRING_PACKET_PEER_INFO, &reply_sealed)?;
        Ok(client_pubkey)
    }

    /// Runs one Wireless ADB `STLS` server exchange over `sock` for loopback tests.
    pub(crate) fn run_stls_server_once(
        sock: TcpStream,
        server_key: &AdbKeyPair,
        banner: &str,
        shell_reply: &str,
    ) -> Result<String, DirectAdbError> {
        let cfg = tls_server_config(server_key)?;
        run_stls_server_once_with_cfg(sock, cfg, banner, shell_reply)
    }

    pub(crate) fn run_stls_server_once_with_cfg(
        mut sock: TcpStream,
        cfg: Arc<ServerConfig>,
        banner: &str,
        shell_reply: &str,
    ) -> Result<String, DirectAdbError> {
        let mut hdr_buf = [0u8; ADB_HEADER_LEN];
        sock.read_exact(&mut hdr_buf)?;
        let hdr = AdbPacketHeader::decode(&hdr_buf)?;
        let mut body = vec![0u8; hdr.data_length as usize];
        sock.read_exact(&mut body)?;
        if hdr.command != A_CNXN {
            return Err(DirectAdbError::Protocol("expected CNXN".to_string()));
        }

        sock.write_all(&AdbPacket::stls().encode()?)?;
        sock.flush()?;

        sock.read_exact(&mut hdr_buf)?;
        let stls_hdr = AdbPacketHeader::decode(&hdr_buf)?;
        if stls_hdr.command != A_STLS {
            return Err(DirectAdbError::Protocol("expected STLS ack".to_string()));
        }

        let conn = ServerConnection::new(cfg)
            .map_err(|err| DirectAdbError::Tls(format!("server TLS init failed: {err}")))?;
        let mut tls = StreamOwned::new(conn, sock);
        while tls.conn.is_handshaking() {
            tls.conn.complete_io(&mut tls.sock).map_err(|err| {
                DirectAdbError::Tls(format!("server TLS handshake failed: {err}"))
            })?;
        }

        tls.write_all(&AdbPacket::cnxn(A_VERSION_SKIP_CHECKSUM, 65536, banner).encode()?)?;
        tls.flush()?;

        // Serve one OPEN -> OKAY -> WRTE -> OKAY -> CLSE shell exchange.
        tls.read_exact(&mut hdr_buf)?;
        let open_hdr = AdbPacketHeader::decode(&hdr_buf)?;
        let mut open_body = vec![0u8; open_hdr.data_length as usize];
        tls.read_exact(&mut open_body)?;
        if open_hdr.command != A_OPEN {
            return Err(DirectAdbError::Protocol(
                "expected OPEN over TLS".to_string(),
            ));
        }
        let dest = String::from_utf8_lossy(&open_body)
            .trim_end_matches('\0')
            .to_string();
        let client_local_id = open_hdr.arg0;
        let server_local_id = 42u32;

        tls.write_all(&AdbPacket::okay(server_local_id, client_local_id).encode()?)?;
        tls.write_all(
            &AdbPacket::wrte(
                server_local_id,
                client_local_id,
                shell_reply.as_bytes().to_vec(),
            )
            .encode()?,
        )?;
        tls.flush()?;

        tls.read_exact(&mut hdr_buf)?;
        let _ = AdbPacketHeader::decode(&hdr_buf)?;
        tls.write_all(&AdbPacket::clse(server_local_id, client_local_id).encode()?)?;
        tls.flush()?;
        Ok(dest)
    }

    struct ChannelTransport {
        tx: std::sync::mpsc::Sender<AdbPacket>,
        rx: std::sync::mpsc::Receiver<AdbPacket>,
    }

    impl AdbPacketTransport for ChannelTransport {
        fn send_packet(&mut self, packet: &AdbPacket) -> Result<(), DirectAdbError> {
            self.tx
                .send(packet.clone())
                .map_err(|_| DirectAdbError::StreamClosed("mock peer closed".to_string()))
        }

        fn recv_packet(&mut self, verify_checksum: bool) -> Result<AdbPacket, DirectAdbError> {
            self.recv_packet_with_timeout(verify_checksum, Duration::from_secs(5))
        }

        fn recv_packet_with_timeout(
            &mut self,
            _verify_checksum: bool,
            timeout: Duration,
        ) -> Result<AdbPacket, DirectAdbError> {
            self.rx.recv_timeout(timeout).map_err(|err| match err {
                std::sync::mpsc::RecvTimeoutError::Timeout => {
                    DirectAdbError::Timeout("mock recv timed out".to_string())
                }
                std::sync::mpsc::RecvTimeoutError::Disconnected => {
                    DirectAdbError::StreamClosed("mock peer closed".to_string())
                }
            })
        }

        fn transport_kind(&self) -> DirectAdbTransportKind {
            DirectAdbTransportKind::Mock
        }
    }

    /// Spawns a mock [`DirectAdbSession`] backed by an in-memory ADB packet channel.
    ///
    /// `handler` receives each `OPEN` destination string (for example `shell:...`) and returns
    /// `Some(response_bytes)` to reply with `OKAY` + `WRTE` + `CLSE`, or `None` to reply with
    /// `CLSE` (simulating a refused/failed stream).
    pub(crate) fn mock_shell_session<F>(
        serial: &str,
        mut handler: F,
    ) -> (DirectAdbSession, std::thread::JoinHandle<()>)
    where
        F: FnMut(&str) -> Option<Vec<u8>> + Send + 'static,
    {
        let key = AdbKeyPair::generate_in_memory().expect("mock adb key");
        let (c2s_tx, c2s_rx) = std::sync::mpsc::channel::<AdbPacket>();
        let (s2c_tx, s2c_rx) = std::sync::mpsc::channel::<AdbPacket>();

        let server = std::thread::spawn(move || {
            let Ok(cnxn) = c2s_rx.recv() else {
                return;
            };
            assert_eq!(cnxn.command, A_CNXN);
            if s2c_tx
                .send(AdbPacket::cnxn(
                    A_VERSION_SKIP_CHECKSUM,
                    65536,
                    "device::ro.product.model=MockPixel;features=shell_v2,cmd",
                ))
                .is_err()
            {
                return;
            }
            let mut next_remote_id = 10u32;
            while let Ok(pkt) = c2s_rx.recv() {
                if pkt.command != A_OPEN {
                    continue;
                }
                let dest = String::from_utf8_lossy(&pkt.data)
                    .trim_end_matches('\0')
                    .to_string();
                let remote_id = next_remote_id;
                next_remote_id = next_remote_id.wrapping_add(1).max(1);
                match handler(&dest) {
                    Some(reply) => {
                        if s2c_tx.send(AdbPacket::okay(remote_id, pkt.arg0)).is_err() {
                            break;
                        }
                        if !reply.is_empty() {
                            if s2c_tx
                                .send(AdbPacket::wrte(remote_id, pkt.arg0, reply))
                                .is_err()
                            {
                                break;
                            }
                            let _ = c2s_rx.recv();
                        }
                        if s2c_tx.send(AdbPacket::clse(remote_id, pkt.arg0)).is_err() {
                            break;
                        }
                        let _ = c2s_rx.recv();
                    }
                    None => {
                        let _ = s2c_tx.send(AdbPacket::clse(0, pkt.arg0));
                    }
                }
            }
        });

        let transport = ChannelTransport {
            tx: c2s_tx,
            rx: s2c_rx,
        };
        let session = DirectAdbSession::handshake(Box::new(transport), serial.to_string(), &key)
            .expect("mock direct-adb handshake");
        (session, server)
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{
        run_pairing_server_once, run_pairing_server_once_with_cfg, run_stls_server_once,
        run_stls_server_once_with_cfg, tls_server_config,
    };
    use super::*;
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    struct MockAdbTransport {
        tx: mpsc::Sender<AdbPacket>,
        rx: mpsc::Receiver<AdbPacket>,
    }

    impl AdbPacketTransport for MockAdbTransport {
        fn send_packet(&mut self, packet: &AdbPacket) -> Result<(), DirectAdbError> {
            self.tx
                .send(packet.clone())
                .map_err(|_| DirectAdbError::StreamClosed("mock peer closed".to_string()))
        }

        fn recv_packet(&mut self, _verify_checksum: bool) -> Result<AdbPacket, DirectAdbError> {
            self.rx
                .recv_timeout(Duration::from_secs(5))
                .map_err(|_| DirectAdbError::Timeout("mock recv timed out".to_string()))
        }

        fn transport_kind(&self) -> DirectAdbTransportKind {
            DirectAdbTransportKind::Mock
        }
    }

    fn mock_transport_pair() -> (
        MockAdbTransport,
        mpsc::Sender<AdbPacket>,
        mpsc::Receiver<AdbPacket>,
    ) {
        let (c2s_tx, c2s_rx) = mpsc::channel();
        let (s2c_tx, s2c_rx) = mpsc::channel();
        (
            MockAdbTransport {
                tx: c2s_tx,
                rx: s2c_rx,
            },
            s2c_tx,
            c2s_rx,
        )
    }

    #[test]
    fn adb_packet_header_and_checksum_roundtrip_and_reject_corruption() {
        let payload = b"host::features=shell_v2\0".to_vec();
        let pkt = AdbPacket::new(A_CNXN, A_VERSION_SKIP_CHECKSUM, 65536, payload.clone());
        let encoded = pkt.encode().expect("encode packet");
        assert_eq!(encoded.len(), ADB_HEADER_LEN + payload.len());

        let hdr = AdbPacketHeader::decode(&encoded[..ADB_HEADER_LEN].try_into().unwrap())
            .expect("decode valid header");
        assert_eq!(hdr.command, A_CNXN);
        assert_eq!(hdr.magic, A_CNXN ^ 0xFFFF_FFFF);
        assert_eq!(hdr.data_crc32, adb_payload_checksum(&payload));

        let decoded = AdbPacket::decode(&encoded, true).expect("decode with checksum");
        assert_eq!(decoded, pkt);

        let mut bad_magic = encoded.clone();
        bad_magic[20] ^= 0x01;
        assert!(AdbPacket::decode(&bad_magic, false).is_err());

        let mut bad_crc = encoded;
        bad_crc[16] ^= 0x01;
        assert!(AdbPacket::decode(&bad_crc, true).is_err());
        assert!(AdbPacket::decode(&bad_crc, false).is_ok());

        let mut oversized = [0u8; ADB_HEADER_LEN];
        oversized[0..4].copy_from_slice(&A_WRTE.to_le_bytes());
        let oversized_len = u32::try_from(MAX_ADB_PACKET_PAYLOAD).unwrap() + 1;
        oversized[12..16].copy_from_slice(&oversized_len.to_le_bytes());
        oversized[20..24].copy_from_slice(&(A_WRTE ^ 0xFFFF_FFFF).to_le_bytes());
        assert!(AdbPacketHeader::decode(&oversized).is_err());
    }

    #[test]
    fn adb_keypair_generation_permissions_redaction_and_android_pubkey_encoding() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let key_dir = tmp.path().join(".android");
        let key_path = key_dir.join("adbkey");

        let generated = AdbKeyPair::load_or_generate(&key_path).expect("generate adbkey");
        assert!(key_path.is_file());
        assert!(PathBuf::from(format!("{}.pub", key_path.display())).is_file());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(&key_dir).unwrap().permissions().mode() & 0o777;
            let file_mode = fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700, "adbkey dir must be 0700");
            assert_eq!(file_mode, 0o600, "adbkey file must be 0600");
        }

        let dbg = format!("{generated:?}");
        assert!(dbg.contains("[redacted]"));
        assert!(!dbg.contains("BEGIN PRIVATE KEY"));

        let reloaded = AdbKeyPair::load_or_generate(&key_path).expect("reload adbkey");
        let raw_struct = generated.android_pubkey_struct().expect("pubkey struct");
        assert_eq!(raw_struct.len(), ANDROID_RSA_PUBKEY_STRUCT_BYTES);
        assert_eq!(
            raw_struct,
            reloaded.android_pubkey_struct().expect("reloaded struct")
        );

        let words =
            u32::from_le_bytes([raw_struct[0], raw_struct[1], raw_struct[2], raw_struct[3]]);
        let n0inv =
            u32::from_le_bytes([raw_struct[4], raw_struct[5], raw_struct[6], raw_struct[7]]);
        let n0 = u32::from_le_bytes([raw_struct[8], raw_struct[9], raw_struct[10], raw_struct[11]]);
        let exponent = u32::from_le_bytes([
            raw_struct[520],
            raw_struct[521],
            raw_struct[522],
            raw_struct[523],
        ]);
        assert_eq!(words, 64);
        assert_eq!(exponent, 65537);
        assert_eq!(
            n0.wrapping_mul(n0inv).wrapping_add(1),
            0,
            "n0 * n0inv must equal -1 mod 2^32"
        );

        let line = generated.android_pubkey_line().expect("pubkey line");
        let decoded = decode_android_rsa_pubkey_line(&line).expect("decode pubkey line");
        assert_eq!(decoded, raw_struct);

        let token = [0x42u8; 20];
        let sig = generated.sign_auth_token(&token).expect("sign token");
        assert_eq!(sig.len(), 256);
        reloaded
            .verify_auth_token(&token, &sig)
            .expect("verify signature");
        let mut bad_sig = sig;
        bad_sig[0] ^= 0xFF;
        assert!(reloaded.verify_auth_token(&token, &bad_sig).is_err());
    }

    #[test]
    fn mock_adb_auth_handshake_shell_exec_png_and_sync_push() {
        let key = AdbKeyPair::generate_in_memory().expect("key");
        let expected_key = key.clone();
        let (transport, s2c, c2s) = mock_transport_pair();

        let server = thread::spawn(move || {
            let cnxn = c2s.recv().unwrap();
            assert_eq!(cnxn.command, A_CNXN);

            let tok1 = vec![0x11u8; 20];
            s2c.send(AdbPacket::new(A_AUTH, ADB_AUTH_TOKEN, 0, tok1.clone()))
                .unwrap();

            let sig_pkt = c2s.recv().unwrap();
            assert_eq!(sig_pkt.command, A_AUTH);
            assert_eq!(sig_pkt.arg0, ADB_AUTH_SIGNATURE);
            expected_key
                .verify_auth_token(&tok1, &sig_pkt.data)
                .expect("valid RSA SHA-1 token signature");

            let tok2 = vec![0x22u8; 20];
            s2c.send(AdbPacket::new(A_AUTH, ADB_AUTH_TOKEN, 0, tok2))
                .unwrap();
            let pub_pkt = c2s.recv().unwrap();
            assert_eq!(pub_pkt.command, A_AUTH);
            assert_eq!(pub_pkt.arg0, ADB_AUTH_RSAPUBLICKEY);
            let pub_str = String::from_utf8(pub_pkt.data).unwrap();
            decode_android_rsa_pubkey_line(&pub_str).expect("valid Android pubkey");

            s2c.send(AdbPacket::cnxn(
                A_VERSION_SKIP_CHECKSUM,
                65536,
                "device::ro.product.model=Pixel_9;ro.product.device=tokay;features=shell_v2,cmd",
            ))
            .unwrap();

            let open1 = c2s.recv().unwrap();
            assert_eq!(open1.command, A_OPEN);
            assert_eq!(
                String::from_utf8_lossy(&open1.data).trim_end_matches('\0'),
                "shell:echo hello"
            );
            s2c.send(AdbPacket::okay(10, open1.arg0)).unwrap();
            s2c.send(AdbPacket::wrte(10, open1.arg0, b"hello\n".to_vec()))
                .unwrap();
            let ack1 = c2s.recv().unwrap();
            assert_eq!(ack1.command, A_OKAY);
            s2c.send(AdbPacket::clse(10, open1.arg0)).unwrap();
            let _ = c2s.recv().unwrap();

            let open2 = c2s.recv().unwrap();
            assert_eq!(open2.command, A_OPEN);
            assert_eq!(
                String::from_utf8_lossy(&open2.data).trim_end_matches('\0'),
                "exec:screencap -p"
            );
            let mut png = PNG_SIGNATURE.to_vec();
            png.extend_from_slice(&[0x00, 0x01, 0x02, 0x03]);
            s2c.send(AdbPacket::okay(11, open2.arg0)).unwrap();
            s2c.send(AdbPacket::wrte(11, open2.arg0, png)).unwrap();
            let _ = c2s.recv().unwrap();
            s2c.send(AdbPacket::clse(11, open2.arg0)).unwrap();
            let _ = c2s.recv().unwrap();

            let open3 = c2s.recv().unwrap();
            assert_eq!(open3.command, A_OPEN);
            assert_eq!(
                String::from_utf8_lossy(&open3.data).trim_end_matches('\0'),
                "sync:"
            );
            s2c.send(AdbPacket::okay(12, open3.arg0)).unwrap();
            let mut sync_bytes = Vec::new();
            loop {
                let pkt = c2s.recv().unwrap();
                if pkt.command == A_WRTE {
                    sync_bytes.extend_from_slice(&pkt.data);
                    s2c.send(AdbPacket::okay(12, open3.arg0)).unwrap();
                    if sync_bytes.windows(4).any(|w| w == b"DONE") {
                        s2c.send(AdbPacket::wrte(12, open3.arg0, b"OKAY\0\0\0\0".to_vec()))
                            .unwrap();
                        break;
                    }
                }
            }
            let _ = c2s.recv().unwrap(); // OKAY for our WRTE
            let _ = c2s.recv(); // QUIT WRTE
            let _ = s2c.send(AdbPacket::okay(12, open3.arg0));
            let _ = c2s.recv(); // CLSE
            assert!(sync_bytes.starts_with(b"SEND"));
            assert!(sync_bytes.windows(7).any(|w| w == b"dexdata"));
        });

        let mut session =
            DirectAdbSession::handshake(Box::new(transport), "MOCK123".to_string(), &key)
                .expect("handshake");
        assert_eq!(session.banner().model.as_deref(), Some("Pixel_9"));
        assert_eq!(session.shell("echo hello").expect("shell"), "hello\n");

        let png = session.screencap_png().expect("screencap");
        assert!(png.starts_with(&PNG_SIGNATURE));

        let tmp = tempfile::tempdir().unwrap();
        let dex_file = tmp.path().join("classes.dex");
        fs::write(&dex_file, b"dexdata").unwrap();
        session
            .push_file(&dex_file, "/data/local/tmp/test.dex", 0o644)
            .expect("sync push");

        server.join().expect("mock server thread");
    }

    #[test]
    fn spake2_boringssl_compat_agreement_wrong_password_and_scalar_identity() {
        let mut alice =
            Spake2Context::new(Spake2Role::Alice, PAIRING_CLIENT_NAME, PAIRING_SERVER_NAME);
        let mut bob = Spake2Context::new(Spake2Role::Bob, PAIRING_SERVER_NAME, PAIRING_CLIENT_NAME);

        let pw = b"123456-shared-secret";
        let a_msg = alice.generate_msg(pw).expect("alice msg");
        let b_msg = bob.generate_msg(pw).expect("bob msg");
        let a_key = alice.process_msg(&b_msg).expect("alice key");
        let b_key = bob.process_msg(&a_msg).expect("bob key");
        assert_eq!(a_key, b_key);

        // Wrong password yields mismatched keys.
        let mut wrong_pw_a =
            Spake2Context::new(Spake2Role::Alice, PAIRING_CLIENT_NAME, PAIRING_SERVER_NAME);
        let mut wrong_pw_b =
            Spake2Context::new(Spake2Role::Bob, PAIRING_SERVER_NAME, PAIRING_CLIENT_NAME);
        let wp_alice_msg = wrong_pw_a.generate_msg(b"111111").unwrap();
        let wp_bob_msg = wrong_pw_b.generate_msg(b"999999").unwrap();
        assert_ne!(
            wrong_pw_a.process_msg(&wp_bob_msg).unwrap(),
            wrong_pw_b.process_msg(&wp_alice_msg).unwrap()
        );

        // Wrong role names yield mismatched keys.
        let mut role_a = Spake2Context::new(Spake2Role::Alice, b"alice", b"bob");
        let mut role_b = Spake2Context::new(Spake2Role::Bob, b"bob", b"eve");
        let msg_role_a = role_a.generate_msg(pw).unwrap();
        let msg_role_b = role_b.generate_msg(pw).unwrap();
        assert_ne!(
            role_a.process_msg(&msg_role_b).unwrap(),
            role_b.process_msg(&msg_role_a).unwrap()
        );

        // Verify BoringSSL's explicit 256-bit cofactor-clearing password_scalar hack
        // (s = w + b0*L + b1*2L + b2*4L, s % 8 == 0) equals (w * 8^-1 mod L) * (8 * M).
        let digest = Sha512::digest(b"boringssl-vector-test");
        let mut hash_bytes = [0u8; 64];
        hash_bytes.copy_from_slice(&digest);
        let w = Scalar::from_bytes_mod_order_wide(&hash_bytes);
        let w_big = BigUint::from_bytes_le(w.as_bytes());
        // Ed25519 subgroup order L = 2^252 + 27742317777372353535851937790883648493
        let l_bytes: [u8; 32] = [
            0xed, 0xd3, 0xf5, 0x5c, 0x1a, 0x63, 0x12, 0x58, 0xd6, 0x9c, 0xf7, 0xa2, 0xde, 0xf9,
            0xde, 0x14, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x10,
        ];
        let l_big = BigUint::from_bytes_le(&l_bytes);
        let mut s_big = w_big;
        for bit in 0..3usize {
            let mask = BigUint::from(1u8) << bit;
            if (&s_big & &mask) != BigUint::from(0u8) {
                s_big += &l_big << bit;
            }
        }
        assert_eq!(&s_big & BigUint::from(7u8), BigUint::from(0u8));

        let m_point = decode_spake2_point(&SPAKE2_M_COMPRESSED).unwrap();
        let mut explicit_acc = EdwardsPoint::default();
        let mut base_pow = m_point;
        let s_le = s_big.to_bytes_le();
        for byte in s_le {
            for bit in 0..8 {
                if (byte >> bit) & 1 == 1 {
                    explicit_acc += base_pow;
                }
                base_pow += base_pow;
            }
        }
        let fast = (w * Scalar::from(8u8).invert()) * m_point.mul_by_cofactor();
        assert_eq!(
            explicit_acc.compress().to_bytes(),
            fast.compress().to_bytes(),
            "SPAKE2 password scalar multiplication must match BoringSSL bit-for-bit"
        );
    }

    #[test]
    fn wireless_adb_spake2_pairing_loopback_roundtrip_and_wrong_code_redaction() {
        let client_key = AdbKeyPair::generate_in_memory().expect("client key");
        let server_key = AdbKeyPair::generate_in_memory().expect("server key");
        let expected_pubkey = client_key.android_pubkey_line().expect("pubkey");

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().unwrap();
        let sk = server_key.clone();
        let srv = thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            run_pairing_server_once(sock, "482913", "adb-pixel9-guid-01", &sk)
                .expect("server pairing")
        });

        let res = pair_wireless(&addr.to_string(), "482913", &client_key).expect("client pairing");
        let received_pubkey = srv.join().expect("server join");
        assert_eq!(res.device_guid, "adb-pixel9-guid-01");
        assert_eq!(received_pubkey, expected_pubkey);

        // Wrong code must fail cleanly and never echo the pairing code in errors.
        let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let secret_wrong_code = "991827";
        let srv2 = thread::spawn(move || {
            let (sock, _) = listener2.accept().unwrap();
            let _ = run_pairing_server_once(sock, "111222", "adb-guid", &server_key);
        });
        let err = pair_wireless(&addr2.to_string(), secret_wrong_code, &client_key)
            .expect_err("wrong pairing code must fail");
        let _ = srv2.join();
        assert!(
            !err.to_string().contains(secret_wrong_code),
            "error must never leak pairing code: {err}"
        );
    }

    #[test]
    fn wireless_adb_stls_tls13_loopback_handshake_and_shell() {
        let client_key = AdbKeyPair::generate_in_memory().expect("client key");
        let pair_server_key = AdbKeyPair::generate_in_memory().expect("pair server key");
        let connect_server_key_1 = AdbKeyPair::generate_in_memory().expect("ephemeral key 1");
        let connect_server_key_2 = AdbKeyPair::generate_in_memory().expect("ephemeral key 2");
        let pair_server_cfg = tls_server_config(&pair_server_key).expect("pair server tls cfg");
        let connect_server_cfg_1 =
            tls_server_config(&connect_server_key_1).expect("connect server tls cfg 1");
        let connect_server_cfg_2 =
            tls_server_config(&connect_server_key_2).expect("connect server tls cfg 2");
        let tmp = tempfile::tempdir().expect("tempdir");
        let known_devices_path = tmp.path().join("android").join("known-devices.json");

        // Pair first to record the paired host in 0700/0600 storage.
        let pair_listener = TcpListener::bind("127.0.0.1:0").expect("bind pair");
        let pair_addr = pair_listener.local_addr().unwrap();
        let pair_srv = thread::spawn(move || {
            let (sock, _) = pair_listener.accept().unwrap();
            run_pairing_server_once_with_cfg(sock, "482913", "adb-pixel9-guid-01", pair_server_cfg)
                .expect("server pairing")
        });
        let pair_res = pair_wireless_with_known_devices(
            &pair_addr.to_string(),
            "482913",
            &client_key,
            DEFAULT_PAIR_TIMEOUT,
            Some(&known_devices_path),
        )
        .expect("pair with known devices");
        let _ = pair_srv.join().expect("pair server join");
        assert_eq!(pair_res.cert_sha256.len(), 64);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&known_devices_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "known-devices file must be 0600");
        }

        // Real Android adbd generates a fresh ephemeral self-signed X.509 certificate for every
        // Wireless Debugging connect handshake; verify two consecutive rotating server certs.
        for (cfg, model_banner, reply) in [
            (
                connect_server_cfg_1,
                "device::ro.product.model=Pixel_9_Pro;features=shell_v2",
                "Pixel 9 Pro\n",
            ),
            (
                connect_server_cfg_2,
                "device::ro.product.model=Pixel_9_Pro;features=shell_v2",
                "Pixel 9 Pro\n",
            ),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
            let addr = listener.local_addr().unwrap();
            let srv = thread::spawn(move || {
                let (sock, _) = listener.accept().unwrap();
                run_stls_server_once_with_cfg(sock, cfg, model_banner, reply).expect("stls server")
            });

            let mut session = DirectAdbSession::connect_wireless_with_known_devices(
                &addr.to_string(),
                &client_key,
                &known_devices_path,
            )
            .expect("stls connect with rotating ephemeral adbd cert");
            assert_eq!(
                session.transport_kind(),
                DirectAdbTransportKind::WirelessTls
            );
            assert_eq!(session.banner().model.as_deref(), Some("Pixel_9_Pro"));
            let out = session
                .shell("getprop ro.product.model")
                .expect("shell over tls");
            assert_eq!(out, reply);

            let dest = srv.join().expect("server join");
            assert_eq!(dest, "shell:getprop ro.product.model");
        }
    }

    #[test]
    fn direct_adb_types_long_text_in_short_calls_when_clipboard_unsupported() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let calls_c = Arc::clone(&calls);
        let (mut session, server) =
            super::test_support::mock_shell_session("DIRECT", move |dest| {
                calls_c.lock().expect("calls").push(dest.to_string());
                if dest.starts_with("shell:cmd clipboard set-text ") {
                    Some(b"No shell command implementation.\n".to_vec())
                } else {
                    Some(Vec::new())
                }
            });
        let text = "x".repeat(2 * lusor_drivers::adb::MAX_INPUT_TEXT_CHARS + 1);
        session.text(&text).expect("type text");
        drop(session);
        server.join().expect("mock phone");

        let calls = calls.lock().expect("calls").clone();
        assert_eq!(calls[0], format!("shell:cmd clipboard set-text '{text}'"));
        let typed: Vec<&str> = calls[1..]
            .iter()
            .map(|call| {
                call.strip_prefix("shell:input text ")
                    .expect("input text call")
            })
            .collect();
        assert_eq!(typed.concat(), text);
        assert!(
            typed
                .iter()
                .all(|t| t.len() <= lusor_drivers::adb::MAX_INPUT_TEXT_CHARS),
            "{typed:?}"
        );
    }

    #[test]
    fn direct_adb_types_long_ascii_via_clipboard_and_caches_sdk_level() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let calls_c = Arc::clone(&calls);
        let (mut session, server) =
            super::test_support::mock_shell_session("DIRECT", move |dest| {
                calls_c.lock().expect("calls").push(dest.to_string());
                if dest == "shell:getprop ro.build.version.sdk" {
                    Some(b"34\n".to_vec())
                } else {
                    Some(Vec::new())
                }
            });
        let text = "abcdefghijklmnop";
        assert!(text.len() >= ASCII_CLIPBOARD_PASTE_MIN_CHARS);
        session.text(text).expect("first long ascii paste");
        session.text(text).expect("second long ascii paste");
        drop(session);
        server.join().expect("mock phone");

        let calls = calls.lock().expect("calls").clone();
        assert_eq!(
            calls,
            vec![
                format!("shell:cmd clipboard set-text '{text}'"),
                "shell:getprop ro.build.version.sdk".to_string(),
                "shell:input keycombination 113 50".to_string(),
                format!("shell:cmd clipboard set-text '{text}'"),
                "shell:input keycombination 113 50".to_string(),
            ]
        );
    }

    #[test]
    fn direct_adb_types_ascii_splits_percent_s_and_encodes_spaces() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let calls_c = Arc::clone(&calls);
        let (mut session, server) =
            super::test_support::mock_shell_session("DIRECT", move |dest| {
                calls_c.lock().expect("calls").push(dest.to_string());
                Some(Vec::new())
            });
        session.text("100%safe").expect("type %s literal");
        session.text("hi world").expect("type space");
        drop(session);
        server.join().expect("mock phone");

        let calls = calls.lock().expect("calls").clone();
        assert_eq!(
            calls,
            vec![
                r"shell:input text 100\%".to_string(),
                "shell:input text safe".to_string(),
                "shell:input text hi%sworld".to_string(),
            ]
        );
    }

    #[test]
    fn direct_adb_types_non_ascii_via_clipboard_and_refuses_when_unsupported() {
        // API 34 uses Ctrl+V keycombination.
        let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let calls_c = Arc::clone(&calls);
        let (mut session, server) =
            super::test_support::mock_shell_session("DIRECT", move |dest| {
                calls_c.lock().expect("calls").push(dest.to_string());
                if dest == "shell:getprop ro.build.version.sdk" {
                    Some(b"34\n".to_vec())
                } else {
                    Some(Vec::new())
                }
            });
        session.text("café 🚀").expect("non-ascii paste on API 34");
        drop(session);
        server.join().expect("mock phone");
        assert_eq!(
            *calls.lock().expect("calls"),
            vec![
                "shell:cmd clipboard set-text 'café 🚀'".to_string(),
                "shell:getprop ro.build.version.sdk".to_string(),
                "shell:input keycombination 113 50".to_string(),
            ]
        );

        // API 32 skips keycombination and sends KEYCODE_PASTE directly.
        let calls_32 = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let calls_32_c = Arc::clone(&calls_32);
        let (mut session_32, server_32) =
            super::test_support::mock_shell_session("DIRECT", move |dest| {
                calls_32_c.lock().expect("calls").push(dest.to_string());
                if dest == "shell:getprop ro.build.version.sdk" {
                    Some(b"32\n".to_vec())
                } else {
                    Some(Vec::new())
                }
            });
        session_32.text("한글").expect("non-ascii paste on API 32");
        drop(session_32);
        server_32.join().expect("mock phone");
        assert_eq!(
            *calls_32.lock().expect("calls"),
            vec![
                "shell:cmd clipboard set-text '한글'".to_string(),
                "shell:getprop ro.build.version.sdk".to_string(),
                "shell:input keyevent 279".to_string(),
            ]
        );

        // Unsupported clipboard refuses non-ASCII without pasting stale clipboard or falling back to input text.
        let calls_err = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let calls_err_c = Arc::clone(&calls_err);
        let (mut session_err, server_err) =
            super::test_support::mock_shell_session("DIRECT", move |dest| {
                calls_err_c.lock().expect("calls").push(dest.to_string());
                Some(b"No shell command implementation.\n".to_vec())
            });
        let err = session_err
            .text("café")
            .expect_err("non-ascii must fail when clipboard unsupported");
        drop(session_err);
        server_err.join().expect("mock phone");
        assert!(
            matches!(err, DirectAdbError::Protocol(_))
                && err
                    .to_string()
                    .contains("refusing to paste stale clipboard"),
            "unexpected error: {err}"
        );
        assert_eq!(
            *calls_err.lock().expect("calls"),
            vec!["shell:cmd clipboard set-text 'café'".to_string()]
        );
    }

    #[test]
    fn direct_adb_refuses_binder_failure_calling_service_on_clipboard_without_pasting() {
        let calls_non_ascii = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let calls_non_ascii_c = Arc::clone(&calls_non_ascii);
        let (mut session_non_ascii, server_non_ascii) =
            super::test_support::mock_shell_session("DIRECT", move |dest| {
                calls_non_ascii_c
                    .lock()
                    .expect("calls")
                    .push(dest.to_string());
                Some(b"cmd: Failure calling service clipboard: Broken pipe (-32)\n".to_vec())
            });
        let err = session_non_ascii
            .text("café")
            .expect_err("Binder failure on cmd clipboard set-text must not paste stale clipboard");
        drop(session_non_ascii);
        server_non_ascii.join().expect("mock phone");
        assert!(
            matches!(err, DirectAdbError::Protocol(_))
                && err.to_string().contains("Failure calling service"),
            "unexpected error: {err}"
        );
        assert_eq!(
            *calls_non_ascii.lock().expect("calls"),
            vec!["shell:cmd clipboard set-text 'café'".to_string()]
        );

        let long_ascii = "a".repeat(ASCII_CLIPBOARD_PASTE_MIN_CHARS);
        let calls_ascii = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let calls_ascii_c = Arc::clone(&calls_ascii);
        let (mut session_ascii, server_ascii) =
            super::test_support::mock_shell_session("DIRECT", move |dest| {
                calls_ascii_c.lock().expect("calls").push(dest.to_string());
                if dest.starts_with("shell:cmd clipboard set-text ") {
                    Some(
                        b"Failure calling service clipboard: Failed transaction (2147483646)\n"
                            .to_vec(),
                    )
                } else {
                    Some(Vec::new())
                }
            });
        session_ascii
            .text(&long_ascii)
            .expect("long ASCII falls back to paced input text chunks without pasting");
        drop(session_ascii);
        server_ascii.join().expect("mock phone");
        let recorded = calls_ascii.lock().expect("calls");
        assert_eq!(
            recorded[0],
            format!("shell:cmd clipboard set-text '{long_ascii}'")
        );
        assert!(
            !recorded.iter().any(|cmd| cmd.contains("keycombination")
                || cmd.contains("keyevent 279")
                || cmd.contains("getprop ro.build.version.sdk")),
            "must never paste stale clipboard after Binder failure: {recorded:?}"
        );
        assert!(
            recorded
                .iter()
                .skip(1)
                .all(|cmd| cmd.starts_with("shell:input text ")),
            "expected paced input text fallback chunks: {recorded:?}"
        );
    }

    #[test]
    fn direct_adb_types_multiline_with_enter_and_strips_cr() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let calls_c = Arc::clone(&calls);
        let (mut session, server) =
            super::test_support::mock_shell_session("DIRECT", move |dest| {
                calls_c.lock().expect("calls").push(dest.to_string());
                if dest == "shell:getprop ro.build.version.sdk" {
                    Some(b"34\n".to_vec())
                } else {
                    Some(Vec::new())
                }
            });
        session.text("hi\r\ncafé").expect("multiline text");
        drop(session);
        server.join().expect("mock phone");
        assert_eq!(
            *calls.lock().expect("calls"),
            vec![
                "shell:input text hi".to_string(),
                "shell:input keyevent 66".to_string(),
                "shell:cmd clipboard set-text 'café'".to_string(),
                "shell:getprop ro.build.version.sdk".to_string(),
                "shell:input keycombination 113 50".to_string(),
            ]
        );
    }

    #[test]
    fn direct_adb_checks_shell_errors_on_input_commands() {
        let (mut session, server) = super::test_support::mock_shell_session(
            "DIRECT",
            move |dest| {
                if dest.starts_with("shell:input tap ") {
                    Some(
                        b"Exception occurred while executing 'tap':\njava.lang.SecurityException: Injecting input events requires INJECT_EVENTS\n"
                            .to_vec(),
                    )
                } else if dest.starts_with("shell:input swipe ") {
                    Some(b"Error: failed to inject swipe\n".to_vec())
                } else if dest.starts_with("shell:input keyevent ") {
                    Some(b"java.lang.SecurityException: denied\n".to_vec())
                } else if dest.starts_with("shell:input text ") {
                    Some(
                        b"Exception occurred while executing 'text':\njava.lang.NullPointerException: Attempt to get length of null array\n"
                            .to_vec(),
                    )
                } else {
                    Some(Vec::new())
                }
            },
        );

        let tap_err = session.tap(10, 20).expect_err("tap shell error");
        assert!(
            tap_err.to_string().contains("INJECT_EVENTS")
                && tap_err
                    .to_string()
                    .contains("USB debugging (Security settings)"),
            "unexpected tap error: {tap_err}"
        );

        let swipe_err = session
            .swipe(1, 2, 3, 4, 200)
            .expect_err("swipe shell error");
        assert!(
            swipe_err
                .to_string()
                .contains("Error: failed to inject swipe"),
            "unexpected swipe error: {swipe_err}"
        );

        let key_err = session.keyevent(66).expect_err("keyevent shell error");
        assert!(
            key_err.to_string().contains("SecurityException"),
            "unexpected keyevent error: {key_err}"
        );

        let text_err = session.text("hi").expect_err("text shell error");
        assert!(
            text_err
                .to_string()
                .contains("NullPointerException: Attempt to get length of null array"),
            "unexpected text error: {text_err}"
        );

        drop(session);
        server.join().expect("mock phone");
    }

    #[test]
    fn direct_adb_failed_dump_reports_the_reason_not_an_old_screen() {
        let (mut session, server) = super::test_support::mock_shell_session("DIRECT", |dest| {
            // The phone still holds an earlier dump, and the new one fails with exit code 0.
            let file = if dest.contains("rm -f /sdcard/window_dump.xml;") {
                "cat: /sdcard/window_dump.xml: No such file or directory"
            } else {
                "<hierarchy rotation=\"0\"></hierarchy>"
            };
            Some(format!("ERROR: could not get idle state.\n{file}\n").into_bytes())
        });
        let err = session.capture_ui().expect_err("old screen returned");
        assert!(
            err.to_string()
                .ends_with("ERROR: could not get idle state."),
            "{err}"
        );
        drop(session);
        server.join().expect("mock phone");
    }

    #[test]
    fn wireless_adb_refuses_plaintext_cnxn_downgrade_and_mismatched_cert_pin() {
        let client_key = AdbKeyPair::generate_in_memory().expect("client key");
        let server_key = AdbKeyPair::generate_in_memory().expect("server key");
        let wrong_server_key = AdbKeyPair::generate_in_memory().expect("wrong server key");

        // 1. Plaintext CNXN without STLS must be refused on the Wireless Debugging route.
        let plain_listener = TcpListener::bind("127.0.0.1:0").expect("bind plain");
        let plain_addr = plain_listener.local_addr().unwrap();
        let plain_srv = thread::spawn(move || {
            let (mut sock, _) = plain_listener.accept().unwrap();
            let mut hdr = [0u8; ADB_HEADER_LEN];
            sock.read_exact(&mut hdr).unwrap();
            let decoded = AdbPacketHeader::decode(&hdr).unwrap();
            let mut body = vec![0u8; decoded.data_length as usize];
            sock.read_exact(&mut body).unwrap();
            let cnxn = AdbPacket::cnxn(
                A_VERSION_SKIP_CHECKSUM,
                65536,
                "device::ro.product.model=Fake",
            )
            .encode()
            .unwrap();
            sock.write_all(&cnxn).unwrap();
            sock.flush().unwrap();
        });
        let expected_pin = parse_sha256_hex(&cert_sha256_hex(
            &server_key.self_signed_x509_der().unwrap(),
        ))
        .unwrap();
        let err = DirectAdbSession::connect_wireless_pinned(
            &plain_addr.to_string(),
            &client_key,
            expected_pin,
        )
        .expect_err("wireless route must refuse plaintext CNXN downgrade");
        let _ = plain_srv.join();
        assert!(
            matches!(err, DirectAdbError::Tls(_)) && err.to_string().contains("plaintext"),
            "expected plaintext downgrade TLS error, got: {err}"
        );

        // 2. Explicit legacy plaintext TCP opt-in succeeds against the same plaintext peer.
        let plain_listener2 = TcpListener::bind("127.0.0.1:0").expect("bind plain2");
        let plain_addr2 = plain_listener2.local_addr().unwrap();
        let plain_srv2 = thread::spawn(move || {
            let (mut sock, _) = plain_listener2.accept().unwrap();
            let mut hdr = [0u8; ADB_HEADER_LEN];
            sock.read_exact(&mut hdr).unwrap();
            let decoded = AdbPacketHeader::decode(&hdr).unwrap();
            let mut body = vec![0u8; decoded.data_length as usize];
            sock.read_exact(&mut body).unwrap();
            let cnxn = AdbPacket::cnxn(
                A_VERSION_SKIP_CHECKSUM,
                65536,
                "device::ro.product.model=Emu",
            )
            .encode()
            .unwrap();
            sock.write_all(&cnxn).unwrap();
            sock.flush().unwrap();
        });
        let plain_sess =
            DirectAdbSession::connect_tcp_plaintext(&plain_addr2.to_string(), &client_key)
                .expect("explicit plaintext TCP opt-in should succeed");
        let _ = plain_srv2.join();
        assert_eq!(plain_sess.transport_kind(), DirectAdbTransportKind::Tcp);

        // 3. Mismatched TLS certificate fingerprint must be rejected.
        let stls_listener = TcpListener::bind("127.0.0.1:0").expect("bind stls");
        let stls_addr = stls_listener.local_addr().unwrap();
        let sk_mismatch = server_key.clone();
        let stls_srv = thread::spawn(move || {
            let (sock, _) = stls_listener.accept().unwrap();
            let _ = run_stls_server_once(sock, &sk_mismatch, "device::ro.product.model=X", "");
        });
        let wrong_pin = parse_sha256_hex(&cert_sha256_hex(
            &wrong_server_key.self_signed_x509_der().unwrap(),
        ))
        .unwrap();
        let err = DirectAdbSession::connect_wireless_pinned(
            &stls_addr.to_string(),
            &client_key,
            wrong_pin,
        )
        .expect_err("mismatched pinned cert must be rejected");
        let _ = stls_srv.join();
        assert!(
            matches!(err, DirectAdbError::Tls(_)),
            "expected TLS pin mismatch error, got: {err}"
        );

        // 4. Unpaired host in known-devices store must be rejected.
        let tmp = tempfile::tempdir().unwrap();
        let empty_store = tmp.path().join("known-devices.json");
        let err = DirectAdbSession::connect_wireless_with_known_devices(
            "127.0.0.1:5555",
            &client_key,
            &empty_store,
        )
        .expect_err("unpaired host must be rejected");
        assert!(
            matches!(err, DirectAdbError::Tls(_)) && err.to_string().contains("pair"),
            "expected pairing-required TLS error, got: {err}"
        );
    }

    #[test]
    fn wireless_adb_paired_refuses_downgrade_and_explicit_pin_accepts_match() {
        let client_key = AdbKeyPair::generate_in_memory().expect("client key");
        let server_key = AdbKeyPair::generate_in_memory().expect("server key");

        // Paired host in known-devices store still refuses plaintext CNXN and AUTH downgrades.
        let tmp = tempfile::tempdir().unwrap();
        let paired_store = tmp.path().join("paired-known-devices.json");
        let dummy_fp = cert_sha256_hex(&server_key.self_signed_x509_der().unwrap());
        save_known_device_pin(&paired_store, "127.0.0.1", &dummy_fp, Some("guid-01"))
            .expect("seed paired host");

        for downgrade_pkt in [
            AdbPacket::cnxn(
                A_VERSION_SKIP_CHECKSUM,
                65536,
                "device::ro.product.model=Fake",
            )
            .encode()
            .unwrap(),
            AdbPacket::new(A_AUTH, ADB_AUTH_TOKEN, 0, vec![0x42; 20])
                .encode()
                .unwrap(),
        ] {
            let dg_listener = TcpListener::bind("127.0.0.1:0").expect("bind downgrade");
            let dg_addr = dg_listener.local_addr().unwrap();
            let dg_srv = thread::spawn(move || {
                let (mut sock, _) = dg_listener.accept().unwrap();
                let mut hdr = [0u8; ADB_HEADER_LEN];
                sock.read_exact(&mut hdr).unwrap();
                let decoded = AdbPacketHeader::decode(&hdr).unwrap();
                let mut body = vec![0u8; decoded.data_length as usize];
                sock.read_exact(&mut body).unwrap();
                sock.write_all(&downgrade_pkt).unwrap();
                sock.flush().unwrap();
            });
            let err = DirectAdbSession::connect_wireless_with_known_devices(
                &dg_addr.to_string(),
                &client_key,
                &paired_store,
            )
            .expect_err("paired wireless route must refuse plaintext downgrade");
            let _ = dg_srv.join();
            assert!(
                matches!(err, DirectAdbError::Tls(_)) && err.to_string().contains("plaintext"),
                "expected plaintext downgrade TLS error, got: {err}"
            );
        }

        // Explicit pin succeeds when the server certificate matches the pin.
        let matching_listener = TcpListener::bind("127.0.0.1:0").expect("bind matching pin");
        let matching_addr = matching_listener.local_addr().unwrap();
        let matching_cert_der = server_key.self_signed_x509_der().expect("matching cert");
        let matching_pin = parse_sha256_hex(&cert_sha256_hex(&matching_cert_der)).unwrap();
        let matching_provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let matching_cfg = Arc::new(
            rustls::ServerConfig::builder_with_provider(Arc::clone(&matching_provider))
                .with_protocol_versions(&[&TLS13])
                .expect("tls13")
                .with_no_client_auth()
                .with_single_cert(
                    vec![CertificateDer::from(matching_cert_der)],
                    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
                        server_key.private_key_pkcs8_der().expect("server key"),
                    )),
                )
                .expect("matching server cfg"),
        );
        let matching_srv = thread::spawn(move || {
            let (sock, _) = matching_listener.accept().unwrap();
            run_stls_server_once_with_cfg(
                sock,
                matching_cfg,
                "device::ro.product.model=Pinned_Pixel;features=shell_v2",
                "ok\n",
            )
            .expect("matching pinned stls server")
        });
        let mut pinned_sess = DirectAdbSession::connect_wireless_pinned(
            &matching_addr.to_string(),
            &client_key,
            matching_pin,
        )
        .expect("matching explicit pin should succeed");
        assert_eq!(
            pinned_sess.transport_kind(),
            DirectAdbTransportKind::WirelessTls
        );
        assert_eq!(pinned_sess.shell("echo ok").expect("shell"), "ok\n");
        let _ = matching_srv.join().expect("matching server join");
    }

    #[test]
    fn wireless_adb_unconfigured_and_plaintext_refuse_stls_upgrade() {
        let client_key = AdbKeyPair::generate_in_memory().expect("client key");
        let server_key = AdbKeyPair::generate_in_memory().expect("server key");

        // 1. connect_tcp_plaintext refuses a peer that requests an STLS TLS upgrade.
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stls peer");
        let addr = listener.local_addr().unwrap();
        let sk_plain = server_key.clone();
        let srv = thread::spawn(move || {
            let (sock, _) = listener.accept().unwrap();
            let _ = run_stls_server_once(sock, &sk_plain, "device::ro.product.model=X", "");
        });
        let err = DirectAdbSession::connect_tcp_plaintext(&addr.to_string(), &client_key)
            .expect_err("connect_tcp_plaintext must refuse STLS upgrade");
        let _ = srv.join();
        assert!(
            matches!(err, DirectAdbError::Tls(_))
                && err
                    .to_string()
                    .contains("refusing unconfigured Wireless Debugging TLS upgrade"),
            "expected unconfigured STLS refusal, got: {err}"
        );

        // 2. HandshakePolicy::default() refuses a peer that requests an STLS TLS upgrade.
        assert_eq!(
            HandshakePolicy::default().tls_cert_policy,
            TlsServerCertPolicy::Refuse
        );
        let listener2 = TcpListener::bind("127.0.0.1:0").expect("bind stls peer 2");
        let addr2 = listener2.local_addr().unwrap();
        let srv2 = thread::spawn(move || {
            let (sock, _) = listener2.accept().unwrap();
            let _ = run_stls_server_once(sock, &server_key, "device::ro.product.model=X", "");
        });
        let tcp = TcpAdbTransport::connect(&addr2.to_string(), DEFAULT_CONNECT_TIMEOUT)
            .expect("tcp connect");
        let err = DirectAdbSession::handshake_with_policy(
            Box::new(tcp),
            addr2.to_string(),
            &client_key,
            HandshakePolicy::default(),
        )
        .expect_err("HandshakePolicy::default() must refuse STLS upgrade");
        let _ = srv2.join();
        assert!(
            matches!(err, DirectAdbError::Tls(_))
                && err
                    .to_string()
                    .contains("refusing unconfigured Wireless Debugging TLS upgrade"),
            "expected unconfigured STLS refusal, got: {err}"
        );
    }

    #[test]
    fn wireless_adb_env_pin_parser_fails_closed_on_invalid_or_non_utf8_values() {
        assert_eq!(parse_env_tls_pin(None).expect("absent pin"), None);
        assert_eq!(
            parse_env_tls_pin(Some(std::ffi::OsStr::new("   "))).expect("blank pin"),
            None
        );

        let valid_hex = "a".repeat(64);
        let parsed = parse_env_tls_pin(Some(std::ffi::OsStr::new(&valid_hex)))
            .expect("valid hex pin")
            .expect("some pin");
        assert_eq!(parsed, [0xaa; 32]);

        let bad_hex = parse_env_tls_pin(Some(std::ffi::OsStr::new("not-a-pin")))
            .expect_err("malformed hex must fail closed");
        assert!(matches!(bad_hex, DirectAdbError::InvalidInput(_)));

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            let non_utf8 = std::ffi::OsStr::from_bytes(&[0xff, 0xfe]);
            let err =
                parse_env_tls_pin(Some(non_utf8)).expect_err("non-UTF-8 pin must fail closed");
            assert!(
                matches!(err, DirectAdbError::InvalidInput(_))
                    && err.to_string().contains(ADB_TLS_PIN_SHA256_ENV),
                "expected invalid UTF-8 pin error, got: {err}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn adbkey_rejects_symlink_and_overly_permissive_file_or_parent() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let tmp = tempfile::tempdir().unwrap();
        let key_dir = tmp.path().join("adb-keys");
        let key_path = key_dir.join("adbkey");

        let generated = AdbKeyPair::load_or_generate(&key_path).expect("generate key");
        let loaded = AdbKeyPair::load_from_path(&key_path).expect("load 0600 key in 0700 dir");
        assert_eq!(
            generated.android_pubkey_line().unwrap(),
            loaded.android_pubkey_line().unwrap()
        );

        // Overly permissive key file (0644) must fail with chmod 600 remediation.
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o644)).unwrap();
        let err = AdbKeyPair::load_from_path(&key_path).expect_err("0644 adbkey must be rejected");
        assert!(err.to_string().contains("chmod 600"), "got: {err}");
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600)).unwrap();

        // Overly permissive parent directory (0755) must fail with chmod 700 remediation.
        fs::set_permissions(&key_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let err =
            AdbKeyPair::load_from_path(&key_path).expect_err("0755 parent dir must be rejected");
        assert!(err.to_string().contains("chmod 700"), "got: {err}");
        fs::set_permissions(&key_dir, fs::Permissions::from_mode(0o700)).unwrap();

        // Symlink key path must be rejected by both load_from_path and load_or_generate.
        let link_path = key_dir.join("adbkey-link");
        symlink(&key_path, &link_path).unwrap();
        let err =
            AdbKeyPair::load_from_path(&link_path).expect_err("symlink adbkey must be rejected");
        assert!(err.to_string().contains("symlink"), "got: {err}");
        let err2 = AdbKeyPair::load_or_generate(&link_path)
            .expect_err("load_or_generate must reject symlink");
        assert!(err2.to_string().contains("symlink"), "got: {err2}");
    }

    #[cfg(unix)]
    #[test]
    fn probe_adb_key_storage_is_read_only_and_detects_modes_and_symlinks() {
        use std::os::unix::fs::{symlink, PermissionsExt};

        let tmp = tempfile::tempdir().unwrap();
        let missing_dir = tmp.path().join("missing-android");
        let missing_key = missing_dir.join("adbkey");
        assert!(
            probe_adb_key_storage(&missing_key).is_empty(),
            "missing ~/.android should be clean"
        );
        assert!(
            !missing_dir.exists(),
            "read-only probe must not create missing ~/.android directory"
        );

        let android_dir = tmp.path().join(".android");
        fs::create_dir(&android_dir).unwrap();
        fs::set_permissions(&android_dir, fs::Permissions::from_mode(0o750)).unwrap();
        let key_path = android_dir.join("adbkey");

        let dir_only_issues = probe_adb_key_storage(&key_path);
        assert_eq!(dir_only_issues.len(), 1);
        assert_eq!(dir_only_issues[0].target, "dir");
        assert_eq!(dir_only_issues[0].actual_mode, Some(0o750));
        assert_eq!(dir_only_issues[0].expected_mode, Some(0o700));
        assert!(dir_only_issues[0].detail.contains("0750"));
        assert!(dir_only_issues[0].detail.contains("0700"));
        assert!(dir_only_issues[0]
            .fix_command
            .as_deref()
            .is_some_and(|cmd| cmd.starts_with("chmod 700 ")));
        assert_eq!(
            fs::symlink_metadata(&android_dir)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o750,
            "read-only probe must not modify directory permissions"
        );

        fs::write(&key_path, b"dummy").unwrap();
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o644)).unwrap();
        let both_issues = probe_adb_key_storage(&key_path);
        assert_eq!(both_issues.len(), 2);
        assert_eq!(both_issues[0].target, "dir");
        assert_eq!(both_issues[1].target, "key");
        assert_eq!(both_issues[1].actual_mode, Some(0o644));
        assert_eq!(both_issues[1].expected_mode, Some(0o600));
        assert!(both_issues[1].detail.contains("0644"));
        assert!(both_issues[1].detail.contains("0600"));
        assert!(both_issues[1]
            .fix_command
            .as_deref()
            .is_some_and(|cmd| cmd.starts_with("chmod 600 ")));
        assert_eq!(
            fs::symlink_metadata(&key_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o644,
            "read-only probe must not modify key file permissions"
        );

        fs::set_permissions(&android_dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600)).unwrap();
        assert!(
            probe_adb_key_storage(&key_path).is_empty(),
            "0700 dir and 0600 adbkey should be clean"
        );

        let key_link = android_dir.join("adbkey-link");
        symlink(&key_path, &key_link).unwrap();
        let link_issues = probe_adb_key_storage(&key_link);
        assert_eq!(link_issues.len(), 1);
        assert_eq!(link_issues[0].target, "key");
        assert!(link_issues[0].detail.contains("symlink"));

        let dir_link = tmp.path().join("android-dir-link");
        symlink(&android_dir, &dir_link).unwrap();
        let dir_link_issues = probe_adb_key_storage(&dir_link.join("adbkey"));
        assert!(dir_link_issues
            .iter()
            .any(|issue| issue.target == "dir" && issue.detail.contains("symlink")));
    }

    #[test]
    fn direct_usb_device_reports_detected_not_authorized() {
        let dev = DirectUsbAdbDevice {
            serial: "R5CR123456".to_string(),
            vendor_id: 0x18d1,
            product_id: 0x4ee7,
            manufacturer: Some("Google".to_string()),
            product: Some("Pixel 9".to_string()),
            bus_id: "1".to_string(),
            device_address: 4,
            interface_number: 1,
            bulk_in: 0x81,
            bulk_out: 0x01,
            max_packet_size: 512,
        };
        let adb_dev = dev.to_adb_device();
        assert_eq!(adb_dev.state, AdbDeviceState::Other("detected".to_string()));
        assert!(!adb_dev.state.is_authorized());
        let unified = crate::backend::UnifiedDevice::from_adb(adb_dev);
        assert_eq!(unified.state, "detected");
        assert!(!unified.ready);
    }

    struct FailingRecvTransport {
        recv_error: String,
    }

    impl AdbPacketTransport for FailingRecvTransport {
        fn send_packet(&mut self, _packet: &AdbPacket) -> Result<(), DirectAdbError> {
            Ok(())
        }

        fn recv_packet(&mut self, _verify_checksum: bool) -> Result<AdbPacket, DirectAdbError> {
            Err(DirectAdbError::Usb(self.recv_error.clone()))
        }

        fn transport_kind(&self) -> DirectAdbTransportKind {
            DirectAdbTransportKind::Usb
        }
    }

    #[test]
    fn connect_usb_retries_once_on_transient_bulk_in_fault_and_succeeds() {
        let key = AdbKeyPair::generate_in_memory().expect("key");
        let expected_key = key.clone();
        let (retry_transport, s2c, c2s) = mock_transport_pair();
        let server = thread::spawn(move || {
            let cnxn = c2s.recv().expect("client CNXN");
            assert_eq!(cnxn.command, A_CNXN);

            let token = vec![0x5Au8; 20];
            s2c.send(AdbPacket::new(A_AUTH, ADB_AUTH_TOKEN, 0, token.clone()))
                .expect("send token");

            let sig = c2s.recv().expect("client signature");
            assert_eq!(sig.command, A_AUTH);
            assert_eq!(sig.arg0, ADB_AUTH_SIGNATURE);
            expected_key
                .verify_auth_token(&token, &sig.data)
                .expect("signature valid");

            s2c.send(AdbPacket::cnxn(
                A_VERSION_SKIP_CHECKSUM,
                65536,
                "device::ro.product.model=Pixel_9;ro.product.device=tokay",
            ))
            .expect("send CNXN");
        });

        let mut retry_transport = Some(retry_transport);
        let mut attempts = 0usize;
        let session = DirectAdbSession::connect_usb_with_retry(
            Some("R5CR123456"),
            &key,
            Duration::ZERO,
            |serial| {
                attempts += 1;
                assert_eq!(serial, Some("R5CR123456"));
                if attempts == 1 {
                    Ok((
                        Box::new(FailingRecvTransport {
                            recv_error: "USB bulk IN failed: hardware fault or protocol violation"
                                .to_string(),
                        }) as Box<dyn AdbPacketTransport>,
                        "R5CR123456".to_string(),
                    ))
                } else {
                    let transport = retry_transport.take().expect("second transport");
                    Ok((
                        Box::new(transport) as Box<dyn AdbPacketTransport>,
                        "R5CR123456".to_string(),
                    ))
                }
            },
        )
        .expect("transient USB bulk IN fault should recover on single retry");
        server.join().expect("server thread");

        assert_eq!(attempts, 2);
        assert_eq!(session.serial(), "R5CR123456");
        assert_eq!(session.banner().model.as_deref(), Some("Pixel_9"));
    }

    #[test]
    fn connect_usb_does_not_retry_non_transient_errors_and_bounds_transient_retries() {
        let key = AdbKeyPair::generate_in_memory().expect("key");

        for make_err in [
            || DirectAdbError::DeviceNotFound("no USB ADB devices connected".to_string()),
            || {
                DirectAdbError::Usb(
                    "failed to open USB ADB device \"ABC\": permission denied (errno 13)"
                        .to_string(),
                )
            },
            || DirectAdbError::Usb("USB bulk IN failed: device disconnected".to_string()),
            || DirectAdbError::InvalidInput("multiple USB ADB devices connected".to_string()),
        ] {
            let mut attempts = 0usize;
            let err =
                DirectAdbSession::connect_usb_with_retry(Some("ABC"), &key, Duration::ZERO, |_| {
                    attempts += 1;
                    Err(make_err())
                })
                .expect_err("non-transient error must fail");
            assert_eq!(attempts, 1, "must not retry non-transient error: {err}");
        }

        // Persistent transient fault retries at most once (2 total attempts) and never loops.
        let mut attempts = 0usize;
        let err =
            DirectAdbSession::connect_usb_with_retry(Some("ABC"), &key, Duration::ZERO, |_| {
                attempts += 1;
                Ok((
                    Box::new(FailingRecvTransport {
                        recv_error: "USB bulk IN failed: hardware fault or protocol violation"
                            .to_string(),
                    }) as Box<dyn AdbPacketTransport>,
                    "ABC".to_string(),
                ))
            })
            .expect_err("repeated fault must fail after single retry");
        assert_eq!(attempts, 2);
        assert!(err.to_string().contains("hardware fault"));
    }

    #[test]
    fn passive_readiness_probe_accepts_direct_cnxn_and_signature_auth() {
        let key = AdbKeyPair::generate_in_memory().expect("key");

        // 1. Direct CNXN response without AUTH.
        let (mut transport1, s2c1, c2s1) = mock_transport_pair();
        let srv1 = thread::spawn(move || {
            let cnxn = c2s1.recv().expect("CNXN");
            assert_eq!(cnxn.command, A_CNXN);
            s2c1.send(AdbPacket::cnxn(
                A_VERSION_SKIP_CHECKSUM,
                65536,
                "device::ro.product.model=Pixel_9_Pro;ro.product.device=caiman",
            ))
            .expect("reply CNXN");
        });
        let res1 =
            probe_readiness_over_transport(&mut transport1, Some(&key)).expect("direct CNXN probe");
        srv1.join().expect("srv1");
        assert_eq!(res1.state, AdbDeviceState::Device);
        assert_eq!(
            res1.banner.as_ref().and_then(|b| b.model.as_deref()),
            Some("Pixel_9_Pro")
        );

        // 2. Stale CLSE followed by AUTH(TOKEN) -> AUTH(SIGNATURE) -> CNXN (never sends pubkey).
        let expected_key = key.clone();
        let (mut transport2, s2c2, c2s2) = mock_transport_pair();
        let srv2 = thread::spawn(move || {
            let cnxn = c2s2.recv().expect("CNXN");
            assert_eq!(cnxn.command, A_CNXN);
            s2c2.send(AdbPacket::clse(99, 1)).expect("stale CLSE");
            let token = vec![0x33u8; 20];
            s2c2.send(AdbPacket::new(A_AUTH, ADB_AUTH_TOKEN, 0, token.clone()))
                .expect("send token");
            let sig = c2s2.recv().expect("signature packet");
            assert_eq!(sig.command, A_AUTH);
            assert_eq!(sig.arg0, ADB_AUTH_SIGNATURE);
            expected_key
                .verify_auth_token(&token, &sig.data)
                .expect("valid signature");
            s2c2.send(AdbPacket::cnxn(
                A_VERSION_SKIP_CHECKSUM,
                65536,
                "device::ro.product.model=Pixel_10;ro.product.name=frankel",
            ))
            .expect("reply CNXN");
        });
        let res2 = probe_readiness_over_transport(&mut transport2, Some(&key))
            .expect("signature auth probe");
        srv2.join().expect("srv2");
        assert_eq!(res2.state, AdbDeviceState::Device);
        assert_eq!(
            res2.banner.as_ref().and_then(|b| b.model.as_deref()),
            Some("Pixel_10")
        );
    }

    #[test]
    fn passive_readiness_probe_reports_unauthorized_without_sending_pubkey() {
        let key = AdbKeyPair::generate_in_memory().expect("key");

        // 1. With local key: signature rejected -> second AUTH(TOKEN) -> Unauthorized, NO pubkey.
        let (mut transport, s2c, c2s) = mock_transport_pair();
        let srv = thread::spawn(move || {
            let cnxn = c2s.recv().expect("CNXN");
            assert_eq!(cnxn.command, A_CNXN);
            s2c.send(AdbPacket::new(A_AUTH, ADB_AUTH_TOKEN, 0, vec![0x11; 20]))
                .expect("token 1");
            let sig = c2s.recv().expect("signature");
            assert_eq!(sig.command, A_AUTH);
            assert_eq!(sig.arg0, ADB_AUTH_SIGNATURE);
            s2c.send(AdbPacket::new(A_AUTH, ADB_AUTH_TOKEN, 0, vec![0x22; 20]))
                .expect("token 2");

            // Client must disconnect cleanly without ever sending AUTH(RSAPUBLICKEY).
            assert!(
                c2s.recv_timeout(Duration::from_millis(200)).is_err(),
                "passive readiness probe must never send AUTH(RSAPUBLICKEY)"
            );
        });
        let res =
            probe_readiness_over_transport(&mut transport, Some(&key)).expect("unauthorized probe");
        drop(transport);
        srv.join().expect("srv");
        assert_eq!(res.state, AdbDeviceState::Unauthorized);
        assert!(res.banner.is_none());

        // 2. Without any local key: first AUTH(TOKEN) -> Unauthorized immediately, no AUTH sent.
        let (mut transport_no_key, s2c2, c2s2) = mock_transport_pair();
        let srv2 = thread::spawn(move || {
            let cnxn = c2s2.recv().expect("CNXN");
            assert_eq!(cnxn.command, A_CNXN);
            s2c2.send(AdbPacket::new(A_AUTH, ADB_AUTH_TOKEN, 0, vec![0x44; 20]))
                .expect("token");
            assert!(
                c2s2.recv_timeout(Duration::from_millis(200)).is_err(),
                "passive readiness probe without key must not send AUTH packets"
            );
        });
        let res_no_key = probe_readiness_over_transport(&mut transport_no_key, None)
            .expect("no-key unauthorized probe");
        drop(transport_no_key);
        srv2.join().expect("srv2");
        assert_eq!(res_no_key.state, AdbDeviceState::Unauthorized);
        assert!(res_no_key.banner.is_none());
    }

    #[test]
    fn passive_readiness_probe_handles_busy_permissions_and_transient_fault_retry() {
        let key = AdbKeyPair::generate_in_memory().expect("key");

        // Busy interface must return detected immediately without retrying.
        let mut busy_attempts = 0usize;
        let busy = probe_usb_readiness_with_opener(Some(&key), Duration::ZERO, || {
            busy_attempts += 1;
            UsbProbeOpenOutcome::Busy
        });
        assert_eq!(busy_attempts, 1);
        assert_eq!(busy.state, AdbDeviceState::Other("detected".to_string()));

        // Permission denied maps to NoPermissions without retrying.
        let mut perm_attempts = 0usize;
        let perm = probe_usb_readiness_with_opener(Some(&key), Duration::ZERO, || {
            perm_attempts += 1;
            UsbProbeOpenOutcome::PermissionDenied
        });
        assert_eq!(perm_attempts, 1);
        assert_eq!(perm.state, AdbDeviceState::NoPermissions);

        // Transient bulk IN fault during probe retries once and recovers to Device.
        let (retry_transport, s2c, c2s) = mock_transport_pair();
        let srv = thread::spawn(move || {
            let cnxn = c2s.recv().expect("CNXN");
            assert_eq!(cnxn.command, A_CNXN);
            s2c.send(AdbPacket::cnxn(
                A_VERSION_SKIP_CHECKSUM,
                65536,
                "device::ro.product.model=Pixel_9",
            ))
            .expect("reply CNXN");
        });
        let mut retry_transport = Some(retry_transport);
        let mut fault_attempts = 0usize;
        let recovered = probe_usb_readiness_with_opener(Some(&key), Duration::ZERO, || {
            fault_attempts += 1;
            if fault_attempts == 1 {
                UsbProbeOpenOutcome::Opened(Box::new(FailingRecvTransport {
                    recv_error: "USB bulk IN failed: hardware fault or protocol violation"
                        .to_string(),
                }))
            } else {
                UsbProbeOpenOutcome::Opened(Box::new(
                    retry_transport.take().expect("retry transport"),
                ))
            }
        });
        srv.join().expect("srv");
        assert_eq!(fault_attempts, 2);
        assert_eq!(recovered.state, AdbDeviceState::Device);
        assert_eq!(
            recovered.banner.as_ref().and_then(|b| b.model.as_deref()),
            Some("Pixel_9")
        );
    }

    #[test]
    fn direct_usb_devices_readiness_and_devices_json_serialization() {
        let make_usb = |serial: &str, product: &str| DirectUsbAdbDevice {
            serial: serial.to_string(),
            vendor_id: 0x18d1,
            product_id: 0x4ee7,
            manufacturer: Some("Google".to_string()),
            product: Some(product.to_string()),
            bus_id: "1".to_string(),
            device_address: 4,
            interface_number: 1,
            bulk_in: 0x81,
            bulk_out: 0x01,
            max_packet_size: 512,
        };

        let devices = vec![
            make_usb("DAEMON_HELD", "Pixel 8"),
            make_usb("AUTH_USB", "USB Device"),
            make_usb("UNAUTH_USB", "Pixel 9"),
            make_usb("BUSY_USB", "Pixel 7"),
        ];
        let mut daemon_serials = std::collections::HashSet::new();
        daemon_serials.insert("DAEMON_HELD".to_string());

        let mut probed_serials = Vec::new();
        let resolved = crate::backend::direct_usb_devices_with_readiness(
            devices.clone(),
            &daemon_serials,
            true,
            |serial| {
                probed_serials.push(serial.to_string());
                match serial {
                    "AUTH_USB" => DirectUsbReadiness {
                        state: AdbDeviceState::Device,
                        banner: Some(AdbBannerInfo::parse(
                            b"device::ro.product.model=Pixel_9_Pro;ro.product.device=caiman",
                        )),
                    },
                    "UNAUTH_USB" => DirectUsbReadiness {
                        state: AdbDeviceState::Unauthorized,
                        banner: None,
                    },
                    _ => DirectUsbReadiness::detected(),
                }
            },
        );

        // Daemon-held serial must never be probed over USB.
        assert_eq!(probed_serials, vec!["AUTH_USB", "UNAUTH_USB", "BUSY_USB"]);

        let unified: Vec<crate::backend::UnifiedDevice> = resolved
            .into_iter()
            .map(|dev| {
                let mut u = crate::backend::UnifiedDevice::from_adb(dev);
                u.driver = "direct-adb".to_string();
                u
            })
            .collect();
        let serialized: Vec<serde_json::Value> = unified
            .iter()
            .map(|u| serde_json::to_value(u).expect("serialize UnifiedDevice"))
            .collect();

        // Daemon-held device: ready=true, state="device", no recoveryHint.
        assert_eq!(serialized[0]["id"], "DAEMON_HELD");
        assert_eq!(serialized[0]["driver"], "direct-adb");
        assert_eq!(serialized[0]["state"], "device");
        assert_eq!(serialized[0]["ready"], true);
        assert!(serialized[0].get("recoveryHint").is_none());

        // Probed authorized device: ready=true, state="device", model from CNXN banner, no recoveryHint.
        assert_eq!(serialized[1]["id"], "AUTH_USB");
        assert_eq!(serialized[1]["driver"], "direct-adb");
        assert_eq!(serialized[1]["state"], "device");
        assert_eq!(serialized[1]["ready"], true);
        assert_eq!(serialized[1]["model"], "Pixel_9_Pro");
        assert!(serialized[1].get("recoveryHint").is_none());

        // Unauthorized device: ready=false, state="unauthorized", accurate recoveryHint.
        assert_eq!(serialized[2]["id"], "UNAUTH_USB");
        assert_eq!(serialized[2]["driver"], "direct-adb");
        assert_eq!(serialized[2]["state"], "unauthorized");
        assert_eq!(serialized[2]["ready"], false);
        assert!(serialized[2]["recoveryHint"]
            .as_str()
            .is_some_and(|h| h.contains("authorization")));

        // Busy/unprobed device: ready=false, state="detected".
        assert_eq!(serialized[3]["id"], "BUSY_USB");
        assert_eq!(serialized[3]["driver"], "direct-adb");
        assert_eq!(serialized[3]["state"], "detected");
        assert_eq!(serialized[3]["ready"], false);

        // Non-detailed mode skips USB probing entirely.
        let mut fast_probed = 0usize;
        let fast = crate::backend::direct_usb_devices_with_readiness(
            devices,
            &std::collections::HashSet::new(),
            false,
            |_| {
                fast_probed += 1;
                DirectUsbReadiness::detected()
            },
        );
        assert_eq!(fast_probed, 0);
        assert!(fast
            .iter()
            .all(|d| d.state == AdbDeviceState::Other("detected".to_string())));
    }

    #[test]
    fn direct_adb_media_keyevent_uses_cmd_media_session_dispatch_without_keyevent() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let calls_c = Arc::clone(&calls);
        let (mut session, server) = super::test_support::mock_shell_session(
            "DIRECT",
            move |dest| {
                calls_c.lock().expect("calls").push(dest.to_string());
                Some(
                    b"Dispatching media key KeyEvent { action=ACTION_DOWN, keyCode=KEYCODE_MEDIA_PAUSE }\n__RC=0\n"
                        .to_vec(),
                )
            },
        );

        let expected = [
            (85u32, "play-pause"),
            (126, "play"),
            (127, "pause"),
            (87, "next"),
            (88, "previous"),
            (89, "rewind"),
            (90, "fast-forward"),
        ];
        for (code, _) in expected {
            session
                .keyevent(code)
                .expect("direct-adb media_session dispatch succeeds");
        }
        drop(session);
        server.join().expect("mock phone");

        let recorded = calls.lock().expect("calls");
        let expected_cmds: Vec<String> = expected
            .iter()
            .map(|(_, cmd)| format!("shell:cmd media_session dispatch {cmd}; echo __RC=$?"))
            .collect();
        assert_eq!(*recorded, expected_cmds);
        assert!(
            !recorded.iter().any(|cmd| cmd.contains("input keyevent")),
            "must not call input keyevent on successful media_session dispatch: {recorded:?}"
        );
    }

    #[test]
    fn direct_adb_media_keyevent_falls_back_to_input_keyevent_on_errors() {
        let cases: &[(&str, &[u8])] = &[
            (
                "failure calling service",
                b"cmd: Failure calling service media_session: Broken pipe (-32)\n__RC=0\n",
            ),
            (
                "cant find service",
                b"cmd: Can't find service: media_session\n__RC=20\n",
            ),
            ("unknown command", b"Unknown command: dispatch\n__RC=0\n"),
            (
                "no shell command implementation",
                b"No shell command implementation.\n__RC=0\n",
            ),
            ("error output", b"Error: failed to dispatch\n__RC=0\n"),
            (
                "security exception",
                b"java.lang.SecurityException: denied\n__RC=0\n",
            ),
            ("nonzero silent", b"__RC=1\n"),
        ];

        for (label, response) in cases {
            let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let calls_c = Arc::clone(&calls);
            let resp = response.to_vec();
            let (mut session, server) =
                super::test_support::mock_shell_session("DIRECT", move |dest| {
                    calls_c.lock().expect("calls").push(dest.to_string());
                    if dest.starts_with("shell:cmd media_session dispatch ") {
                        Some(resp.clone())
                    } else {
                        Some(Vec::new())
                    }
                });

            session
                .keyevent(127)
                .expect("direct-adb media fallback to input keyevent succeeds");
            drop(session);
            server.join().expect("mock phone");

            assert_eq!(
                *calls.lock().expect("calls"),
                vec![
                    "shell:cmd media_session dispatch pause; echo __RC=$?".to_string(),
                    "shell:input keyevent 127".to_string(),
                ],
                "case: {label}"
            );
        }
    }

    #[test]
    fn direct_adb_non_media_keyevent_skips_media_session_dispatch() {
        let calls = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let calls_c = Arc::clone(&calls);
        let (mut session, server) =
            super::test_support::mock_shell_session("DIRECT", move |dest| {
                calls_c.lock().expect("calls").push(dest.to_string());
                Some(Vec::new())
            });

        for code in [3u32, 4, 66] {
            session
                .keyevent(code)
                .expect("non-media direct-adb keyevent succeeds");
        }
        drop(session);
        server.join().expect("mock phone");

        assert_eq!(
            *calls.lock().expect("calls"),
            vec![
                "shell:input keyevent 3".to_string(),
                "shell:input keyevent 4".to_string(),
                "shell:input keyevent 66".to_string(),
            ]
        );
    }
}
