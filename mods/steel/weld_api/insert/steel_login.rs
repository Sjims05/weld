//! Weld's module in steel-login (inserted by the `weld_api` mod): the server side of the handshake
//! with Weld Client (design, phase2 §3, "Weld Client v1"). The messages and settings are in
//! `steel_core::mods::weld_api::companion`; this is the part that talks to the connection, which
//! lives here, out of the core crate's reach.
//!
//! Hooks (see `weld_api`'s `mod.toml`):
//! - `send_hello`: an async `before` on the finish in `handle_select_known_packs`: sends
//!   `weld:hello` and a ping instead of finishing configuration.
//! - `on_config`: an async `head` on `handle_config`: the reply, the pong, our other channels,
//!   and an early finish acknowledgement.
//!
//! Every action runs on the connection's incoming-packet task, before any player exists. The
//! state's lock is never held across an `.await` (the futures must be `Send`, so it can't be).

use std::io::{self, Cursor, Write};
use std::sync::OnceLock;

use steel_core::mods::weld_api::bundle::{self, Bundle};
use steel_core::mods::weld_api::companion::{self, Status};
use steel_protocol::packet_traits::{ClientPacket, EncodedPacket, ServerPacket as _};
use steel_protocol::packets::common::SCustomPayload;
use steel_protocol::packets::config::CFinishConfiguration;
use steel_protocol::utils::{ConnectionProtocol, PacketError, RawPacket};
use steel_registry::packets::config;
use steel_utils::locks::SyncMutex;
use steel_utils::serial::WriteTo;
use text_components::TextComponent;
use tokio::time::timeout;

use crate::tcp_client::{ConnectionAction, JavaTcpClient, LoginDeadline};

/// Where one connection is in the handshake (a field on `JavaTcpClient`).
#[derive(Debug, Default)]
pub struct Handshake {
    state: SyncMutex<State>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum State {
    /// No hello sent: configuration finishes the normal way.
    #[default]
    Off,
    /// Hello and ping sent; waiting for the reply (Weld Client) or the pong (anything else).
    Waiting { ping: i32 },
    /// The reply came; its pong will follow and is expected.
    Replied { ping: i32 },
    /// Allowed to finish configuration.
    Done { ping: i32 },
}

impl Handshake {
    fn get(&self) -> State {
        *self.state.lock()
    }

    fn set(&self, state: State) {
        *self.state.lock() = state;
    }
}

/// A configuration packet written as-is: an id and its body. Our payloads go through this so that
/// they aren't length-prefixed (`SteelMC`'s `CCustomPayload` prefixes them, unlike vanilla).
struct RawConfigPacket {
    id: i32,
    body: Vec<u8>,
}

impl WriteTo for RawConfigPacket {
    fn write(&self, writer: &mut impl Write) -> io::Result<()> {
        writer.write_all(&self.body)
    }
}

impl ClientPacket for RawConfigPacket {
    fn get_id(&self, protocol: ConnectionProtocol) -> Option<i32> {
        (protocol == ConnectionProtocol::Config).then_some(self.id)
    }
}

fn payload(channel: &str, bytes: &[u8]) -> RawConfigPacket {
    RawConfigPacket { id: config::C_CUSTOM_PAYLOAD, body: companion::custom_payload(channel, bytes) }
}

/// Whether to hold this connection to the handshake: there's content and the owner requires it.
fn active() -> Option<&'static Bundle> {
    if !companion::settings().require_companion {
        return None;
    }
    bundle::bundle()
}

/// `before` the finish in `handle_select_known_packs`: send hello and a ping, and don't finish yet.
pub(crate) async fn send_hello(c: &JavaTcpClient) -> Option<()> {
    let bundle = active()?;
    let ping = i32::from_ne_bytes(c.id.to_ne_bytes()[..4].try_into().unwrap_or_default()) | 1;
    c.weld_handshake.set(State::Waiting { ping });
    c.send_bare_packet_now(payload(companion::HELLO, &companion::hello(bundle))).await;
    c.send_bare_packet_now(RawConfigPacket { id: config::C_PING, body: ping.to_be_bytes().to_vec() }).await;
    Some(())
}

/// `head` of `handle_config`: our packets; `None` leaves everything else to `SteelMC`.
pub(crate) async fn on_config(
    c: &JavaTcpClient,
    packet: &mut RawPacket,
) -> Option<Result<ConnectionAction, PacketError>> {
    let state = c.weld_handshake.get();
    if state == State::Off {
        return None;
    }
    match packet.id {
        config::S_CUSTOM_PAYLOAD => {
            let mut data = Cursor::new(packet.payload());
            let Ok(p) = SCustomPayload::read_packet(&mut data) else { return None };
            if p.identifier.namespace != "weld" {
                return None;
            }
            Some(Ok(on_weld_payload(c, state, &p.identifier.path, &p.payload.0).await))
        }
        config::S_PONG => {
            let id = <[u8; 4]>::try_from(packet.payload()).map(i32::from_be_bytes).ok();
            Some(Ok(on_pong(c, state, id).await))
        }
        config::S_FINISH_CONFIGURATION if !matches!(state, State::Done { .. }) => {
            log::warn!("Client {} tried to finish configuration before the Weld handshake", c.id);
            Some(Ok(kick(c, "Finished configuration too early".into()).await))
        }
        _ => None,
    }
}

async fn on_weld_payload(c: &JavaTcpClient, state: State, channel: &str, bytes: &[u8]) -> ConnectionAction {
    let State::Waiting { ping } = state else {
        return kick(c, format!("Unexpected weld:{channel}")).await;
    };
    if channel != companion::HELLO_REPLY {
        return kick(c, format!("Unexpected weld:{channel}")).await;
    }
    let reply = match companion::read_reply(bytes) {
        Ok(r) => r,
        Err(e) => return kick(c, format!("Malformed Weld Client reply: {e}")).await,
    };
    if reply.protocol != companion::PROTOCOL {
        let s = companion::settings();
        return kick(
            c,
            format!("Your Weld Client speaks handshake {}, this server {}. Update it: {}", reply.protocol, companion::PROTOCOL, s.install_link),
        )
        .await;
    }
    c.weld_handshake.set(State::Replied { ping });
    let Some(bundle) = active() else { return ConnectionAction::none() };
    match reply.status {
        Status::Ready => {
            log::info!("Client {} has Weld Client {} with this server's content", c.id, reply.client_version);
            c.weld_handshake.set(State::Done { ping });
            c.send_bare_packet_now(CFinishConfiguration {}).await;
        }
        Status::Need => {
            log::info!("Client {}: sending the content bundle ({} bytes)", c.id, bundle.bytes.len());
            send_bundle(c, bundle).await;
        }
        Status::Cached => {
            log::info!("Client {} has this server's content and restarts to use it", c.id);
        }
        Status::Mismatch(reason) => {
            let s = companion::settings();
            return kick(c, format!("Weld Client can't use this server's content: {reason} ({})", s.install_link)).await;
        }
    }
    ConnectionAction::none()
}

async fn on_pong(c: &JavaTcpClient, state: State, id: Option<i32>) -> ConnectionAction {
    match state {
        State::Waiting { ping } if id == Some(ping) => {
            log::info!("Client {} has no Weld Client", c.id);
            kick(c, companion::install_message(companion::settings())).await
        }
        State::Replied { ping } | State::Done { ping } if id == Some(ping) => ConnectionAction::none(),
        _ => kick(c, "Unexpected pong".into()).await,
    }
}

/// Sends the bundle outside the login deadline (a large one on a slow line would outlast it), under
/// a time limit of its own, then starts a fresh deadline so a client that doesn't leave is dropped.
async fn send_bundle(c: &JavaTcpClient, bundle: &'static Bundle) {
    c.login_deadline.store(None);
    let send = async {
        for packet in encoded_chunks(c, bundle) {
            c.send_packet_now(packet).await;
        }
        c.send_bare_packet_now(payload(companion::BUNDLE_END, &[])).await;
    };
    if timeout(companion::download_time_limit(bundle), send).await.is_err() {
        // Cancelled mid-write: the connection can't carry a message any more.
        log::warn!("Client {}: the content download took too long", c.id);
        c.close();
        return;
    }
    c.login_deadline.store(Some(LoginDeadline::from_start_tick(c.server.current_tick())));
}

/// The bundle's payloads, encoded once per server (compression is the same for every connection).
fn encoded_chunks(c: &JavaTcpClient, bundle: &Bundle) -> &'static [EncodedPacket] {
    static CHUNKS: OnceLock<Vec<EncodedPacket>> = OnceLock::new();
    CHUNKS.get_or_init(|| {
        companion::bundle_chunks(bundle)
            .iter()
            .filter_map(|chunk| {
                EncodedPacket::from_bare(payload(companion::BUNDLE, chunk), c.compression.load(), ConnectionProtocol::Config)
                    .map_err(|e| log::error!("Couldn't encode the content bundle: {e}"))
                    .ok()
            })
            .collect()
    })
}

async fn kick(c: &JavaTcpClient, message: String) -> ConnectionAction {
    c.kick(TextComponent::plain(message)).await;
    ConnectionAction::none()
}
