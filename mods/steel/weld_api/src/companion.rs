//! "Require the companion" (design, phase2 §3, "Weld Client v1"): the messages of the handshake
//! between the server and Weld Client, and the settings. The connection code that sends them lives
//! in `steel_login::weld` (inserted into steel-login, which this crate can't reach); it calls the
//! functions here.
//!
//! ```text
//! server: … registries, tags, weld:hello, ping            (instead of finishing configuration)
//! Weld Client: weld:hello_reply (sent inside its receiver, so always before its pong)
//! plain client: drops weld:hello, answers the ping        → kicked with the install message
//! ```
//!
//! Payloads are written raw (the rest of the packet), like vanilla's, with Minecraft's VarInts and
//! strings, so Weld Client reads them with a plain `FriendlyByteBuf`.

use std::io::{self, Cursor, Read as _, Write as _};
use std::sync::OnceLock;
use std::time::Duration;

use serde::Deserialize;
use steel_utils::codec::VarInt;
use steel_utils::serial::{ReadFrom as _, WriteTo as _};

use super::bundle::{BUNDLE_FORMAT, Bundle};
use super::weld;

/// The handshake's own version: both sides must speak the same one.
pub const PROTOCOL: i32 = 1;
/// Channels (namespace `weld`).
pub const HELLO: &str = "hello";
pub const HELLO_REPLY: &str = "hello_reply";
pub const BUNDLE: &str = "bundle";
pub const BUNDLE_END: &str = "bundle_end";
/// Bundle bytes per `weld:bundle` payload (vanilla's clientbound limit is 1 MiB).
pub const CHUNK: usize = 512 * 1024;
/// Vanilla's serverbound payload limit: a longer reply is refused.
pub const MAX_REPLY: usize = 32_767;

/// The settings, from `config/weld/weld_api.toml` (see the mod's `config.toml`).
#[derive(Deserialize, Debug)]
pub struct Settings {
    pub require_companion: bool,
    pub install_message: String,
    pub install_link: String,
    /// What happens when a mod fails while the server runs (see `hooks`).
    #[serde(default)]
    pub on_mod_failure: super::hooks::OnFailure,
    /// Each mod's time in its hooks per tick, in milliseconds: over it, a warning (see `hooks`).
    #[serde(default = "default_tick_budget_ms")]
    pub tick_budget_ms: u64,
    /// Over this in one tick: a failure.
    #[serde(default = "default_tick_limit_ms")]
    pub tick_limit_ms: u64,
    /// Over the budget this many ticks in a row: a failure.
    #[serde(default = "default_over_budget_ticks")]
    pub over_budget_ticks: u32,
}

const fn default_tick_budget_ms() -> u64 {
    20
}

const fn default_tick_limit_ms() -> u64 {
    1000
}

const fn default_over_budget_ticks() -> u32 {
    100
}

pub fn settings() -> &'static Settings {
    static SETTINGS: OnceLock<Settings> = OnceLock::new();
    SETTINGS.get_or_init(weld::config)
}

/// The message a player without Weld Client sees.
#[must_use]
pub fn install_message(s: &Settings) -> String {
    s.install_message.replace("{link}", &s.install_link)
}

/// `weld:hello`: what the client must have to join.
#[must_use]
pub fn hello(bundle: &Bundle) -> Vec<u8> {
    let mut out = Vec::new();
    write_varint(&mut out, PROTOCOL);
    write_varint(&mut out, i32::try_from(BUNDLE_FORMAT).unwrap_or(i32::MAX));
    out.extend_from_slice(&bundle.sha256);
    write_varint(&mut out, i32::try_from(bundle.bytes.len()).unwrap_or(i32::MAX));
    write_string(&mut out, steel_utils::MC_VERSION);
    out
}

/// What Weld Client says about the server's bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// Its active bundle is this one and registered cleanly: it can play.
    Ready,
    /// It has the bundle, but another one is active: it switches and leaves to restart.
    Cached,
    /// It doesn't have the bundle: send it.
    Need,
    /// It can't use this server's content; the reason says why.
    Mismatch(String),
}

/// `weld:hello_reply`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reply {
    pub protocol: i32,
    pub client_version: String,
    pub status: Status,
}

/// Reads a `weld:hello_reply` payload.
///
/// # Errors
/// When it's too long, cut short, has an unknown status or trailing bytes.
pub fn read_reply(bytes: &[u8]) -> io::Result<Reply> {
    if bytes.len() > MAX_REPLY {
        return Err(io::Error::other("reply too long"));
    }
    let mut data = Cursor::new(bytes);
    let protocol = read_varint(&mut data)?;
    let client_version = read_string(&mut data, 64)?;
    let status = match read_varint(&mut data)? {
        0 => Status::Ready,
        1 => Status::Cached,
        2 => Status::Need,
        3 => Status::Mismatch(read_string(&mut data, 1024)?),
        other => return Err(io::Error::other(format!("unknown status {other}"))),
    };
    if data.position() != bytes.len() as u64 {
        return Err(io::Error::other("trailing bytes"));
    }
    Ok(Reply { protocol, client_version, status })
}

/// The `weld:bundle` payloads: each the offset, then up to [`CHUNK`] bytes.
#[must_use]
pub fn bundle_chunks(bundle: &Bundle) -> Vec<Vec<u8>> {
    bundle
        .bytes
        .chunks(CHUNK)
        .enumerate()
        .map(|(i, part)| {
            let mut out = Vec::with_capacity(part.len() + 5);
            write_varint(&mut out, i32::try_from(i * CHUNK).unwrap_or(i32::MAX));
            out.extend_from_slice(part);
            out
        })
        .collect()
}

/// How long a download may take: generous for slow connections (64 KiB/s), at least 30 seconds.
#[must_use]
pub fn download_time_limit(bundle: &Bundle) -> Duration {
    Duration::from_secs(30 + (bundle.bytes.len() / (64 * 1024)) as u64)
}

/// A custom payload's packet body: the channel, then the payload as the rest of the packet.
#[must_use]
pub fn custom_payload(channel: &str, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len() + channel.len() + 8);
    write_string(&mut out, &format!("weld:{channel}"));
    out.extend_from_slice(payload);
    out
}

fn write_varint(out: &mut Vec<u8>, v: i32) {
    let _ = VarInt(v).write(out);
}

fn write_string(out: &mut Vec<u8>, s: &str) {
    write_varint(out, i32::try_from(s.len()).unwrap_or(i32::MAX));
    let _ = out.write_all(s.as_bytes());
}

fn read_varint(data: &mut Cursor<&[u8]>) -> io::Result<i32> {
    Ok(VarInt::read(data)?.0)
}

fn read_string(data: &mut Cursor<&[u8]>, max: usize) -> io::Result<String> {
    let len = usize::try_from(read_varint(data)?).map_err(|_| io::Error::other("negative length"))?;
    if len > max * 4 {
        return Err(io::Error::other("string too long"));
    }
    let mut bytes = vec![0; len];
    data.read_exact(&mut bytes)?;
    String::from_utf8(bytes).map_err(|_| io::Error::other("not UTF-8"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bundle(size: usize) -> Bundle {
        Bundle { bytes: (0..size).map(|i| i as u8).collect(), sha256: [7; 32] }
    }

    #[test]
    fn hello_is_laid_out_the_way_a_friendly_byte_buf_reads_it() {
        let hello = hello(&bundle(300));
        let mc = steel_utils::MC_VERSION;
        let mut expected = vec![1, 1]; // protocol, bundle format (VarInts)
        expected.extend([7; 32]); // sha256
        expected.extend([0xAC, 0x02]); // size 300 as a VarInt
        expected.push(u8::try_from(mc.len()).unwrap());
        expected.extend(mc.as_bytes());
        assert_eq!(hello, expected);
    }

    #[test]
    fn a_custom_payload_has_no_length_prefix_before_its_payload() {
        // Unlike SteelMC's CCustomPayload, which prefixes the payload with its length.
        let body = custom_payload("hello", &[1, 2, 3]);
        assert_eq!(body, [&[10][..], b"weld:hello", &[1, 2, 3]].concat());
    }

    #[test]
    fn replies_are_read_strictly() {
        let reply = |status: &[u8]| [&[1, 5][..], b"0.1.0", status].concat();
        let ready = read_reply(&reply(&[0])).unwrap();
        assert_eq!(ready, Reply { protocol: 1, client_version: "0.1.0".into(), status: Status::Ready });
        assert_eq!(read_reply(&reply(&[2])).unwrap().status, Status::Need);
        let mismatch = read_reply(&reply(&[3, 3, b'o', b'l', b'd'])).unwrap();
        assert_eq!(mismatch.status, Status::Mismatch("old".into()));

        assert!(read_reply(&reply(&[9])).is_err(), "unknown status");
        assert!(read_reply(&reply(&[0, 0])).is_err(), "trailing bytes");
        assert!(read_reply(&reply(&[3, 5, b'o'])).is_err(), "cut short");
        assert!(read_reply(&vec![0; MAX_REPLY + 1]).is_err(), "over vanilla's limit");
    }

    #[test]
    fn chunks_stay_under_vanillas_payload_limit_and_cover_the_bundle() {
        let b = bundle(CHUNK * 2 + 10);
        let chunks = bundle_chunks(&b);
        assert_eq!(chunks.len(), 3);
        let channel_and_header = 16;
        assert!(chunks.iter().all(|c| c.len() + channel_and_header < 1_048_576));
        let mut rebuilt = Vec::new();
        for c in &chunks {
            let mut data = Cursor::new(c.as_slice());
            assert_eq!(read_varint(&mut data).unwrap() as usize, rebuilt.len());
            rebuilt.extend_from_slice(&c[data.position() as usize..]);
        }
        assert_eq!(rebuilt, b.bytes);
    }

    #[test]
    fn the_install_message_names_the_link() {
        let s = Settings { require_companion: true, install_message: "Get it at {link}".into(), install_link: "https://x".into(), on_mod_failure: super::super::hooks::OnFailure::Stop, tick_budget_ms: 20, tick_limit_ms: 1000, over_budget_ticks: 100 };
        assert_eq!(install_message(&s), "Get it at https://x");
    }
}
