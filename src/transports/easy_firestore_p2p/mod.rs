use crate::schedules::{TransportHydrate, TransportProcess};
use bevy::prelude::*;
use matchbox_socket::MessageLoopFuture;
use serde::Serialize;
use serde::de::DeserializeOwned;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;
use web_sys::{Headers, Request, RequestInit, RequestMode, Response};

mod signaller;
mod structs;
mod systems;
pub(crate) use signaller::FirestoreSignallerBuilder;
#[cfg(target_arch = "wasm32")]
pub(crate) use signaller::write_kick;
use structs::*;

#[derive(Resource, Clone, Debug)]
pub struct FirestoreConfig {
    pub project_id: String,
    pub poll_interval_ms: f64,
    pub host_accepting_joins: bool,
}

impl Default for FirestoreConfig {
    fn default() -> Self {
        Self {
            project_id: "p2p-relay".to_string(),
            poll_interval_ms: 500.0,
            host_accepting_joins: true,
        }
    }
}

#[derive(Resource, Default)]
pub(crate) struct FirestoreTransportState {
    pub room_code: String,
    pub is_host: bool,
    pub client_emitted_join: bool,
    pub host_peer_id: Option<matchbox_socket::PeerId>,
    pub socket: Option<matchbox_socket::WebRtcSocket>,
    pub polling_control: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

pub struct FirestoreP2PPlugin<Packet>(std::marker::PhantomData<Packet>);

impl<Packet> Default for FirestoreP2PPlugin<Packet> {
    fn default() -> Self {
        Self(std::marker::PhantomData)
    }
}

impl<Packet> Plugin for FirestoreP2PPlugin<Packet>
where
    Packet: Send + Sync + 'static + Serialize + DeserializeOwned,
{
    fn build(&self, app: &mut App) {
        app.init_resource::<FirestoreConfig>()
            .init_resource::<FirestoreTransportState>()
            .add_systems(TransportHydrate, systems::handle_webrtc_events::<Packet>)
            .add_systems(
                TransportProcess,
                systems::handle_transport_requests::<Packet>,
            );
    }
}

pub(crate) fn generate_room_code() -> String {
    const ALPHABET: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    let code_length = 4;
    let mut out = String::with_capacity(code_length);
    for _ in 0..code_length {
        let r = (js_sys::Math::random() * (ALPHABET.len() as f64)).floor() as usize;
        out.push(ALPHABET.as_bytes()[r] as char);
    }
    out
}

#[allow(dead_code)]
pub(crate) fn firestore_room_doc_url(cfg: &FirestoreConfig, room: &str) -> String {
    format!(
        "https://firestore.googleapis.com/v1/projects/{}/databases/(default)/documents/rooms/{}",
        cfg.project_id, room
    )
}

#[allow(dead_code)]
pub(crate) fn firestore_patch_url(cfg: &FirestoreConfig, room: &str, mask: &str) -> String {
    let encoded = js_sys::encode_uri_component(mask)
        .as_string()
        .unwrap_or_else(|| mask.to_string());
    format!(
        "{}?updateMask.fieldPaths={}",
        firestore_room_doc_url(cfg, room),
        encoded
    )
}

#[allow(dead_code)]
pub(crate) async fn http_fetch_json<B: Serialize, R: DeserializeOwned>(
    method: &str,
    url: &str,
    body: Option<&B>,
) -> Option<R> {
    let window = web_sys::window()?;
    let init = RequestInit::new();
    init.set_method(method);
    init.set_mode(RequestMode::Cors);
    if let Some(b) = body {
        let headers = Headers::new().ok()?;
        headers.set("Content-Type", "application/json").ok()?;
        init.set_headers(&headers);
        let body_str = serde_json::to_string(b).ok()?;
        init.set_body(&JsValue::from_str(&body_str));
    }
    let request = Request::new_with_str_and_init(url, &init).ok()?;
    let resp_value = JsFuture::from(window.fetch_with_request(&request))
        .await
        .ok()?;
    let resp: Response = resp_value.dyn_into().ok()?;
    if !resp.ok() {
        warn!("Fetch failed: {} {}", resp.status(), resp.status_text());
        return None;
    }
    let json = JsFuture::from(resp.json().ok()?).await.ok()?;
    match serde_wasm_bindgen::from_value(json) {
        Ok(val) => Some(val),
        Err(e) => {
            warn!("Deserialization failed: {:?}", e);
            None
        }
    }
}

#[allow(dead_code)]
pub(crate) async fn ensure_room_exists(cfg: &FirestoreConfig, room: &str) {
    let url = firestore_room_doc_url(cfg, room);
    let body = FirestoreRoomDoc {
        fields: FirestoreRoomFields::default(),
    };
    // We just use generic Value for the response here since we don't care about it
    let _ = http_fetch_json::<_, serde_json::Value>("PATCH", &url, Some(&body)).await;
}

#[allow(dead_code)]
pub(crate) async fn read_room(cfg: &FirestoreConfig, room: &str) -> Option<FirestoreRoomDoc> {
    http_fetch_json::<(), FirestoreRoomDoc>("GET", &firestore_room_doc_url(cfg, room), None).await
}

#[allow(dead_code)]
pub(crate) fn now_ms() -> f64 {
    js_sys::Date::now()
}

pub(crate) fn spawn_message_loop(fut: MessageLoopFuture) {
    #[cfg(target_arch = "wasm32")]
    {
        wasm_bindgen_futures::spawn_local(async move {
            let _ = fut.await;
        });
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        bevy::tasks::IoTaskPool::get()
            .spawn(async move {
                let _ = fut.await;
            })
            .detach();
    }
}
