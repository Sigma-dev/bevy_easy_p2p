#[cfg(target_arch = "wasm32")]
mod wasm_impl {
    use super::super::structs::{FirestoreMapValue, FirestoreStringValue};
    use super::super::{
        FirestoreConfig, FirestoreRoomDoc, ensure_room_exists, firestore_patch_url,
        http_fetch_json, now_ms, read_room,
    };
    use bevy::prelude::*;
    use bevy::tasks::futures_lite::future::yield_now;
    use js_sys::Promise;
    use matchbox_socket::async_trait::async_trait;
    use matchbox_socket::{
        PeerEvent, PeerId, PeerRequest, PeerSignal, SignalingError, Signaller, SignallerBuilder,
    };
    use serde::{Deserialize, Serialize};
    use std::collections::{HashSet, VecDeque};
    use wasm_bindgen::prelude::*;
    use wasm_bindgen_futures::JsFuture;
    use web_sys::window;

    #[derive(Debug, Clone)]
    pub struct FirestoreSignallerBuilder {
        cfg: FirestoreConfig,
        is_host: bool,
        allow_poll: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl FirestoreSignallerBuilder {
        pub fn new(
            cfg: FirestoreConfig,
            is_host: bool,
            allow_poll: std::sync::Arc<std::sync::atomic::AtomicBool>,
        ) -> Self {
            Self {
                cfg,
                is_host,
                allow_poll,
            }
        }
    }

    #[derive(Debug)]
    struct FirestoreSignaller {
        cfg: FirestoreConfig,
        room: String,
        peer_id: PeerId,
        is_host: bool,
        id_sent: bool,
        next_poll_at_ms: f64,
        allow_poll: std::sync::Arc<std::sync::atomic::AtomicBool>,
        pending_events: VecDeque<PeerEvent>,
        seen_signals: HashSet<String>,
        kicked: bool,
        host_id: Option<String>,
        host_offer_sent: bool,
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    struct SignalEntry {
        sender: String,
        receiver: String,
        data: PeerSignal,
    }

    #[async_trait(?Send)]
    impl SignallerBuilder for FirestoreSignallerBuilder {
        async fn new_signaller(
            &self,
            _attempts: Option<u16>,
            room_url: String,
        ) -> Result<Box<dyn Signaller>, SignalingError> {
            let peer_id = PeerId(uuid::Uuid::new_v4());
            let mut signaller = FirestoreSignaller {
                cfg: self.cfg.clone(),
                room: room_url,
                peer_id,
                is_host: self.is_host,
                id_sent: false,
                next_poll_at_ms: 0.0,
                allow_poll: self.allow_poll.clone(),
                pending_events: VecDeque::new(),
                seen_signals: HashSet::new(),
                kicked: false,
                host_id: None,
                host_offer_sent: false,
            };

            if signaller.is_host {
                ensure_room_exists(&signaller.cfg, &signaller.room).await;
                signaller.write_host_id().await?;
            }
            Ok(Box::new(signaller))
        }
    }

    #[async_trait(?Send)]
    impl Signaller for FirestoreSignaller {
        async fn send(&mut self, request: PeerRequest) -> Result<(), SignalingError> {
            match request {
                PeerRequest::Signal { receiver, data } => {
                    self.write_signal(receiver, data).await?;
                }
                PeerRequest::KeepAlive => {
                    // No-op: we don't write presence updates anymore.
                }
            }
            Ok(())
        }

        async fn next_message(&mut self) -> Result<PeerEvent, SignalingError> {
            loop {
                if self.kicked {
                    return Err(SignalingError::UserImplementationError(
                        "kicked".to_string(),
                    ));
                }

                if let Some(event) = self.pending_events.pop_front() {
                    return Ok(event);
                }

                if !self.allow_poll.load(std::sync::atomic::Ordering::Relaxed) {
                    wait_until(now_ms() + self.cfg.poll_interval_ms).await;
                    continue;
                }

                self.poll_room().await?;

                if self.pending_events.is_empty() {
                    wait_until(self.next_poll_at_ms).await;
                }
            }
        }
    }

    impl FirestoreSignaller {
        async fn poll_room(&mut self) -> Result<(), SignalingError> {
            let now = now_ms();
            if !self.allow_poll.load(std::sync::atomic::Ordering::Relaxed) {
                return Ok(());
            }

            if now < self.next_poll_at_ms {
                return Ok(());
            }

            self.next_poll_at_ms = now + self.cfg.poll_interval_ms;
            let Some(doc) = read_room(&self.cfg, &self.room).await else {
                return Ok(());
            };

            self.handle_doc(doc);

            Ok(())
        }

        fn handle_doc(&mut self, doc: FirestoreRoomDoc) {
            if !self.id_sent {
                self.pending_events
                    .push_back(PeerEvent::IdAssigned(self.peer_id));
                self.id_sent = true;
            }

            let host_id = doc.fields.host_id.string_value.trim();
            if !host_id.is_empty() {
                self.host_id = Some(host_id.to_string());
            }

            let my_id = peer_id_to_string(self.peer_id);
            if doc.fields.kicks.map_value.fields.contains_key(&my_id) {
                self.kicked = true;
                return;
            }

            if !self.is_host {
                if let Some(host_id) = self.host_id.as_deref() {
                    if !self.host_offer_sent {
                        if let Some(peer_uuid) = peer_id_from_string(host_id) {
                            info!("matchbox: client creating offer -> host {}", host_id);
                            self.pending_events.push_back(PeerEvent::NewPeer(peer_uuid));
                            self.host_offer_sent = true;
                        } else {
                            warn!("matchbox: invalid host_id '{}'", host_id);
                        }
                    }
                }
            }

            for (signal_id, raw) in doc.fields.signals.map_value.fields.iter() {
                if self.seen_signals.contains(signal_id) {
                    continue;
                }
                let entry = match parse_signal_entry(raw) {
                    Some(entry) => entry,
                    None => continue,
                };
                self.seen_signals.insert(signal_id.clone());
                if entry.receiver != my_id {
                    continue;
                }
                if let Some(sender) = peer_id_from_string(&entry.sender) {
                    match &entry.data {
                        PeerSignal::Offer(_) => {
                            info!("matchbox: received offer from {}", entry.sender);
                        }
                        PeerSignal::Answer(_) => {
                            info!("matchbox: received answer from {}", entry.sender);
                        }
                        PeerSignal::IceCandidate(_) => {
                            info!("matchbox: received ice candidate from {}", entry.sender);
                        }
                    }
                    self.pending_events.push_back(PeerEvent::Signal {
                        sender,
                        data: entry.data,
                    });
                }
            }
        }

        async fn write_host_id(&mut self) -> Result<(), SignalingError> {
            let host_id = peer_id_to_string(self.peer_id);
            let body = serde_json::json!({
                "fields": {
                    "hostId": { "stringValue": host_id }
                }
            });
            let url = firestore_patch_url(&self.cfg, &self.room, "hostId");
            let _ = http_fetch_json::<_, serde_json::Value>("PATCH", &url, Some(&body)).await;
            Ok(())
        }

        async fn write_signal(
            &mut self,
            receiver: PeerId,
            data: PeerSignal,
        ) -> Result<(), SignalingError> {
            let signal_id = uuid::Uuid::new_v4().to_string();
            let receiver_str = peer_id_to_string(receiver);
            let entry = SignalEntry {
                sender: peer_id_to_string(self.peer_id),
                receiver: receiver_str.clone(),
                data,
            };
            match &entry.data {
                PeerSignal::Offer(_) => {
                    info!("matchbox: writing offer -> {}", receiver_str);
                }
                PeerSignal::Answer(_) => {
                    info!("matchbox: writing answer -> {}", receiver_str);
                }
                PeerSignal::IceCandidate(_) => {
                    info!("matchbox: writing ice candidate -> {}", receiver_str);
                }
            }
            let body = signal_body(&signal_id, &entry)?;
            let mask = format!("signals.{}", escape_field_path(&signal_id));
            let url = firestore_patch_url(&self.cfg, &self.room, &mask);
            let _ = http_fetch_json::<_, serde_json::Value>("PATCH", &url, Some(&body)).await;
            Ok(())
        }
    }

    pub(crate) async fn write_kick(
        cfg: &FirestoreConfig,
        room: &str,
        peer_id: PeerId,
    ) -> Result<(), SignalingError> {
        let peer_id = peer_id_to_string(peer_id);
        let mask_peer_id = peer_id.clone();
        let body = serde_json::json!({
            "fields": {
                "kicks": {
                    "mapValue": {
                        "fields": {
                            peer_id: {
                                "stringValue": "true"
                            }
                        }
                    }
                }
            }
        });
        let mask = format!("kicks.{}", escape_field_path(&mask_peer_id));
        let url = firestore_patch_url(cfg, room, &mask);
        let _ = http_fetch_json::<_, serde_json::Value>("PATCH", &url, Some(&body)).await;
        Ok(())
    }

    fn signal_body(
        signal_id: &str,
        entry: &SignalEntry,
    ) -> Result<serde_json::Value, SignalingError> {
        let data = serde_json::to_string(entry)
            .map_err(|e| SignalingError::UserImplementationError(e.to_string()))?;
        Ok(serde_json::json!({
            "fields": {
                "signals": {
                    "mapValue": {
                        "fields": {
                            signal_id: {
                                "mapValue": {
                                    "fields": {
                                        "data": { "stringValue": data }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }))
    }

    fn parse_signal_entry(raw: &FirestoreMapValue<FirestoreStringValue>) -> Option<SignalEntry> {
        let data = raw.map_value.fields.get("data")?.string_value.as_str();
        serde_json::from_str::<SignalEntry>(data).ok()
    }

    fn escape_field_path(value: &str) -> String {
        let needs_escape = value
            .bytes()
            .any(|c| !matches!(c, b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_'));
        if !needs_escape {
            return value.to_string();
        }
        let escaped = value.replace('`', "\\`");
        format!("`{escaped}`")
    }

    fn peer_id_to_string(peer: PeerId) -> String {
        peer.0.to_string()
    }

    fn peer_id_from_string(raw: &str) -> Option<PeerId> {
        uuid::Uuid::parse_str(raw).ok().map(PeerId)
    }

    async fn wait_until(target_ms: f64) {
        let now = now_ms();
        if target_ms <= now {
            yield_now().await;
            return;
        }
        let delay_ms = (target_ms - now).ceil();
        let delay_ms = if delay_ms > u32::MAX as f64 {
            u32::MAX as i32
        } else {
            delay_ms as i32
        };
        let promise = Promise::new(&mut |resolve, _reject| {
            let _ = window()
                .unwrap()
                .set_timeout_with_callback_and_timeout_and_arguments_0(
                    resolve.unchecked_ref(),
                    delay_ms,
                );
        });
        let _ = JsFuture::from(promise).await;
    }
}

#[cfg(target_arch = "wasm32")]
pub(crate) use wasm_impl::{FirestoreSignallerBuilder, write_kick};

#[cfg(not(target_arch = "wasm32"))]
mod native_stub {
    use super::super::FirestoreConfig;
    use matchbox_socket::async_trait::async_trait;
    use matchbox_socket::{PeerEvent, PeerRequest, SignalingError, Signaller, SignallerBuilder};

    #[derive(Debug, Clone)]
    pub struct FirestoreSignallerBuilder {
        _cfg: FirestoreConfig,
        _is_host: bool,
        _allow_poll: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl FirestoreSignallerBuilder {
        pub fn new(
            cfg: FirestoreConfig,
            is_host: bool,
            allow_poll: std::sync::Arc<std::sync::atomic::AtomicBool>,
        ) -> Self {
            Self {
                _cfg: cfg,
                _is_host: is_host,
                _allow_poll: allow_poll,
            }
        }
    }

    #[allow(dead_code)]
    struct StubSignaller;

    #[async_trait]
    impl SignallerBuilder for FirestoreSignallerBuilder {
        async fn new_signaller(
            &self,
            _attempts: Option<u16>,
            _room_url: String,
        ) -> Result<Box<dyn Signaller>, SignalingError> {
            Err(SignalingError::UserImplementationError(
                "Firestore signaller only supported on wasm32".to_string(),
            ))
        }
    }

    #[async_trait]
    impl Signaller for StubSignaller {
        async fn send(&mut self, _request: PeerRequest) -> Result<(), SignalingError> {
            Ok(())
        }

        async fn next_message(&mut self) -> Result<PeerEvent, SignalingError> {
            Err(SignalingError::UserImplementationError(
                "Firestore signaller only supported on wasm32".to_string(),
            ))
        }
    }

    #[allow(dead_code)]
    pub(crate) async fn write_kick(
        _cfg: &FirestoreConfig,
        _room: &str,
        _peer_id: matchbox_socket::PeerId,
    ) -> Result<(), SignalingError> {
        Err(SignalingError::UserImplementationError(
            "Firestore signaller only supported on wasm32".to_string(),
        ))
    }
}

#[cfg(not(target_arch = "wasm32"))]
#[allow(unused_imports)]
pub(crate) use native_stub::{FirestoreSignallerBuilder, write_kick};
