use bevy::prelude::*;
use matchbox_socket::{
    ChannelConfig, ChannelError, PeerId, PeerState, WebRtcSocket, WebRtcSocketBuilder,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::sync::Arc;

use crate::ClientId;
use crate::transports::api::{
    EasyP2PTransportIo, EasyP2PTransportRequest, EasyP2PTransportUpdate, Reliability,
};

#[cfg(target_arch = "wasm32")]
use super::write_kick;
use super::{
    FirestoreConfig, FirestoreSignallerBuilder, FirestoreTransportState, generate_room_code,
    spawn_message_loop,
};
use std::sync::atomic::{AtomicBool, Ordering};

const RELIABLE_CHANNEL: usize = 0;
const UNRELIABLE_CHANNEL: usize = 1;

fn cleanup_transport(state: &mut FirestoreTransportState) {
    if let Some(socket) = state.socket.as_mut() {
        socket.close();
    }
    state.socket = None;
    state.room_code.clear();
    state.is_host = false;
    state.client_emitted_join = false;
    state.host_peer_id = None;
    state.polling_control = None;
}

pub(crate) fn handle_transport_requests<Packet>(
    mut io: EasyP2PTransportIo<Packet>,
    mut state: ResMut<FirestoreTransportState>,
    cfg: Res<FirestoreConfig>,
) where
    Packet: Send + Sync + 'static + Serialize + DeserializeOwned,
{
    let mut updates = Vec::new();
    for req in io.take_requests() {
        match req {
            EasyP2PTransportRequest::CreateLobby => {
                cleanup_transport(&mut state);
                let room = generate_room_code();
                let allow_poll = std::sync::Arc::new(AtomicBool::new(cfg.host_accepting_joins));
                let signaller =
                    FirestoreSignallerBuilder::new(cfg.clone(), true, allow_poll.clone());
                let (socket, loop_fut) = WebRtcSocketBuilder::new(room.clone())
                    .signaller_builder(Arc::new(signaller))
                    .add_channel(ChannelConfig::reliable())
                    .add_channel(ChannelConfig::unreliable())
                    .build();
                spawn_message_loop(loop_fut);

                state.room_code = room.clone();
                state.is_host = true;
                state.socket = Some(socket);
                state.polling_control = Some(allow_poll);
                updates.push(EasyP2PTransportUpdate::LobbyCreated(room));
            }
            EasyP2PTransportRequest::JoinLobby(room) => {
                cleanup_transport(&mut state);
                let allow_poll = std::sync::Arc::new(AtomicBool::new(true));
                let signaller =
                    FirestoreSignallerBuilder::new(cfg.clone(), false, allow_poll.clone());
                let (socket, loop_fut) = WebRtcSocketBuilder::new(room.clone())
                    .signaller_builder(Arc::new(signaller))
                    .add_channel(ChannelConfig::reliable())
                    .add_channel(ChannelConfig::unreliable())
                    .build();
                spawn_message_loop(loop_fut);

                state.room_code = room.clone();
                state.is_host = false;
                state.socket = Some(socket);
                state.client_emitted_join = false;
                state.host_peer_id = None;
                state.polling_control = Some(allow_poll);
            }
            EasyP2PTransportRequest::SendToAll(packet, reliability) => {
                if let Some(socket) = state.socket.as_mut() {
                    if let Ok(data) = bincode::serialize(packet) {
                        let channel = channel_index(reliability);
                        let peers: Vec<PeerId> = socket.connected_peers().collect();
                        for peer in peers {
                            socket
                                .channel_mut(channel)
                                .send(data.clone().into_boxed_slice(), peer);
                        }
                    }
                }
            }
            EasyP2PTransportRequest::SendToHost(packet, reliability) => {
                if state.is_host {
                    continue;
                }
                let host_peer = state.host_peer_id;
                if let Some(socket) = state.socket.as_mut() {
                    if let Ok(data) = bincode::serialize(packet) {
                        let peer = host_peer.or_else(|| socket.connected_peers().next());
                        if let Some(peer) = peer {
                            let channel = channel_index(reliability);
                            socket
                                .channel_mut(channel)
                                .send(data.into_boxed_slice(), peer);
                        }
                    }
                }
            }
            EasyP2PTransportRequest::SendToClient(client_id, packet, reliability) => {
                if !state.is_host {
                    continue;
                }
                if let Some(socket) = state.socket.as_mut() {
                    if let Ok(data) = bincode::serialize(packet) {
                        if let Some(peer) = peer_by_client_id(socket, *client_id) {
                            let channel = channel_index(reliability);
                            socket
                                .channel_mut(channel)
                                .send(data.into_boxed_slice(), peer);
                        }
                    }
                }
            }
            EasyP2PTransportRequest::SendToAllExcept(except_cid, packet, reliability) => {
                if !state.is_host {
                    continue;
                }
                if let Some(socket) = state.socket.as_mut() {
                    if let Ok(data) = bincode::serialize(packet) {
                        let channel = channel_index(reliability);
                        let peers: Vec<PeerId> = socket.connected_peers().collect();
                        for peer in peers {
                            if peer_to_client_id(peer) == *except_cid {
                                continue;
                            }
                            socket
                                .channel_mut(channel)
                                .send(data.clone().into_boxed_slice(), peer);
                        }
                    }
                }
            }
            EasyP2PTransportRequest::Kick(client_id) => {
                if !state.is_host {
                    continue;
                }
                let room = state.room_code.clone();
                let Some(socket) = state.socket.as_mut() else {
                    continue;
                };
                if let Some(peer) = peer_by_client_id(socket, *client_id) {
                    let cfg = cfg.clone();
                    spawn_kick(cfg, room, peer);

                    let roster: Vec<ClientId> = socket
                        .connected_peers()
                        .filter(|p| peer_to_client_id(*p) != *client_id)
                        .map(peer_to_client_id)
                        .collect();
                    updates.push(EasyP2PTransportUpdate::RosterUpdated(roster));
                }
            }
            EasyP2PTransportRequest::ExitLobby => {
                cleanup_transport(&mut state);
                updates.push(EasyP2PTransportUpdate::LobbyExited);
            }
        }
    }

    for update in updates {
        io.emit_update(update);
    }
}

pub(crate) fn handle_webrtc_events<Packet>(
    mut io: EasyP2PTransportIo<Packet>,
    mut state: ResMut<FirestoreTransportState>,
    cfg: Res<FirestoreConfig>,
) where
    Packet: Send + Sync + 'static + Serialize + DeserializeOwned,
{
    let room = state.room_code.clone();
    let is_host = state.is_host;
    let mut client_emitted_join = state.client_emitted_join;
    let mut host_peer_id = state.host_peer_id;
    let mut exit_lobby = false;
    let polling_control = state.polling_control.clone();

    {
        let Some(socket) = state.socket.as_mut() else {
            return;
        };
        if let Some(control) = polling_control.as_ref() {
            if is_host {
                control.store(cfg.host_accepting_joins, Ordering::Relaxed);
            }
        }

        let changes = match socket.try_update_peers() {
            Ok(changes) => changes,
            Err(ChannelError::Closed) => {
                exit_lobby = true;
                Vec::new()
            }
            Err(_) => return,
        };

        let mut roster_dirty = false;
        for (peer, status) in changes {
            if is_host {
                roster_dirty = true;
            }
            if !is_host {
                match status {
                    PeerState::Connected => {
                        if !client_emitted_join {
                            client_emitted_join = true;
                            host_peer_id = Some(peer);
                            info!("matchbox: client connected to host");
                            io.emit_update(EasyP2PTransportUpdate::LobbyJoined(room.clone()));
                            if let Some(control) = polling_control.as_ref() {
                                control.store(false, Ordering::Relaxed);
                            }
                        }
                    }
                    PeerState::Disconnected => {
                        exit_lobby = true;
                    }
                }
            }
        }

        if roster_dirty && is_host {
            let roster: Vec<ClientId> = socket.connected_peers().map(peer_to_client_id).collect();
            info!("matchbox: host roster updated ({} peers)", roster.len());
            io.emit_update(EasyP2PTransportUpdate::RosterUpdated(roster));
        }

        for channel in [RELIABLE_CHANNEL, UNRELIABLE_CHANNEL] {
            let mut messages = socket.channel_mut(channel).receive();
            for (peer, data) in messages.drain(..) {
                if let Ok(packet) = bincode::deserialize::<Packet>(&data) {
                    if is_host {
                        io.emit_update(EasyP2PTransportUpdate::MessageReceivedFromClient(
                            peer_to_client_id(peer),
                            packet,
                        ));
                    } else {
                        io.emit_update(EasyP2PTransportUpdate::MessageReceivedFromHost(packet));
                    }
                } else {
                    warn!("Failed to deserialize packet (len={})", data.len());
                }
            }
        }
    }

    state.client_emitted_join = client_emitted_join;
    state.host_peer_id = host_peer_id;

    if exit_lobby {
        cleanup_transport(&mut state);
        io.emit_update(EasyP2PTransportUpdate::LobbyExited);
    }
}

fn peer_to_client_id(peer: PeerId) -> ClientId {
    peer.0.as_u128() as u64
}

fn peer_by_client_id(socket: &WebRtcSocket, target: ClientId) -> Option<PeerId> {
    socket
        .connected_peers()
        .find(|peer| peer_to_client_id(*peer) == target)
}

fn channel_index(reliability: &Reliability) -> usize {
    match reliability {
        Reliability::Reliable => RELIABLE_CHANNEL,
        Reliability::Unreliable => UNRELIABLE_CHANNEL,
    }
}

fn spawn_kick(cfg: FirestoreConfig, room: String, peer: PeerId) {
    #[cfg(target_arch = "wasm32")]
    {
        wasm_bindgen_futures::spawn_local(async move {
            let _ = write_kick(&cfg, &room, peer).await;
        });
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = (cfg, room, peer);
    }
}
