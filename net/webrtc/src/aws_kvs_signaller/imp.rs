// SPDX-License-Identifier: MPL-2.0

use super::protocol as p;
use crate::RUNTIME;
use crate::signaller::{Signallable, SignallableImpl};
use crate::utils::create_tls_connector;
use anyhow::{Error, anyhow};
use async_tungstenite::tungstenite::Message as WsMessage;
use futures::channel::mpsc;
use futures::prelude::*;
use gst::glib;
use gst::glib::prelude::*;
use gst::subclass::prelude::*;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::sync::{Arc, Mutex};
use tokio::task;

use aws_config::default_provider::credentials::DefaultCredentialsChain;
use aws_credential_types::{
    Credentials,
    provider::{ProvideCredentials, SharedCredentialsProvider},
};
use aws_sdk_kinesisvideo::{
    Client,
    types::{ChannelProtocol, ChannelRole, SingleMasterChannelEndpointConfiguration},
};
use aws_sdk_kinesisvideosignaling::{Client as SignalingClient, types::IceServer};
use aws_sigv4::http_request::{
    SignableBody, SignableRequest, SignatureLocation, SigningSettings, sign,
};
use aws_sigv4::sign::v4;
use data_encoding::BASE64;
use http::Uri;
use std::time::{Duration, SystemTime};

const DEFAULT_AWS_REGION: &str = "us-east-1";
const DEFAULT_PING_TIMEOUT: i32 = 30;
/// How long stop() waits for the websocket to be closed by the server before giving up on it.
const STOP_RECEIVE_TIMEOUT: Duration = Duration::from_secs(5);
/// KVS TURN credentials are documented as valid for a fixed 300 s; used if a response omits the TTL.
const DEFAULT_ICE_SERVER_TTL: Duration = Duration::from_secs(300);
/// Refresh the TURN credentials this long (in seconds) before they expire, so a consumer that starts
/// just before a refresh still gets credentials with enough time left to allocate a relay.
const DEFAULT_ICE_SERVER_REFRESH_MARGIN: u32 = 60;
/// First retry delay (in seconds) after a failed refresh, and the shortest interval between refreshes.
const DEFAULT_ICE_SERVER_RETRY_INTERVAL: u32 = 10;
/// Longest delay (in seconds) between retries; the delay doubles after each failure up to this.
const DEFAULT_ICE_SERVER_MAX_RETRY_INTERVAL: u32 = 300;

pub static AWS_BEHAVIOR_VERSION: LazyLock<aws_config::BehaviorVersion> =
    LazyLock::new(aws_config::BehaviorVersion::v2026_01_12);

static CAT: LazyLock<gst::DebugCategory> = LazyLock::new(|| {
    gst::DebugCategory::new(
        "webrtc-aws-kvs-signaller",
        gst::DebugColorFlags::empty(),
        Some("WebRTC AWS KVS signaller"),
    )
});

/// Everything a running connection owns. Dropping it asks all of it to stop, without waiting, so a
/// `connect()` that is aborted or fails doesn't leak tasks or signal handlers. The websocket send
/// task ends on its own once the channel is closed, unless it is blocked in the websocket itself.
struct Connection {
    /// Weak, since the signaller owns this connection
    obj: glib::WeakRef<super::AwsKvsSignaller>,
    /// Sender for the websocket messages
    websocket_sender: Option<mpsc::Sender<p::OutgoingMessage>>,
    send_task_handle: Option<task::JoinHandle<Result<(), Error>>>,
    receive_task_handle: Option<task::JoinHandle<()>>,
    /// Periodically re-fetches the ICE server configuration before its credentials expire
    ice_refresh_task_handle: Option<task::JoinHandle<()>>,
    webrtcbin_ready_handler: Option<glib::SignalHandlerId>,
}

impl Connection {
    fn new(obj: &super::AwsKvsSignaller) -> Self {
        Self {
            obj: obj.downgrade(),
            websocket_sender: None,
            send_task_handle: None,
            receive_task_handle: None,
            ice_refresh_task_handle: None,
            webrtcbin_ready_handler: None,
        }
    }

    fn sender(&self) -> Option<mpsc::Sender<p::OutgoingMessage>> {
        self.websocket_sender.clone()
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(handle) = self.ice_refresh_task_handle.take() {
            handle.abort();
        }
        if let Some(handler) = self.webrtcbin_ready_handler.take()
            && let Some(obj) = self.obj.upgrade()
        {
            obj.disconnect(handler);
        }
        if let Some(mut sender) = self.websocket_sender.take() {
            // Closing the channel ends the send task, which closes the websocket.
            sender.close_channel();
        }
        if let Some(handle) = self.receive_task_handle.take() {
            handle.abort();
        }
    }
}

#[derive(Default)]
struct State {
    connection: Option<Connection>,
    connect_task_handle: Option<task::JoinHandle<()>>,
}

#[derive(Clone)]
struct Settings {
    address: Option<String>,
    cafile: Option<PathBuf>,
    access_key: Option<String>,
    secret_access_key: Option<String>,
    session_token: Option<String>,
    channel_name: Option<String>,
    ping_timeout: i32,
    ice_server_refresh_margin: u32,
    ice_server_retry_interval: u32,
    ice_server_max_retry_interval: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            address: Some("ws://127.0.0.1:8443".to_string()),
            cafile: None,
            access_key: None,
            secret_access_key: None,
            session_token: None,
            channel_name: None,
            ping_timeout: DEFAULT_PING_TIMEOUT,
            ice_server_refresh_margin: DEFAULT_ICE_SERVER_REFRESH_MARGIN,
            ice_server_retry_interval: DEFAULT_ICE_SERVER_RETRY_INTERVAL,
            ice_server_max_retry_interval: DEFAULT_ICE_SERVER_MAX_RETRY_INTERVAL,
        }
    }
}

/// When to re-fetch the ICE server configuration.
#[derive(Clone, Copy, Debug)]
struct IceRefreshTimings {
    margin: Duration,
    retry_interval: Duration,
    max_retry_interval: Duration,
}

impl IceRefreshTimings {
    fn from_settings(settings: &Settings) -> Self {
        let retry_interval = Duration::from_secs(settings.ice_server_retry_interval.into());
        Self {
            margin: Duration::from_secs(settings.ice_server_refresh_margin.into()),
            retry_interval,
            max_retry_interval: Duration::from_secs(settings.ice_server_max_retry_interval.into())
                .max(retry_interval),
        }
    }

    /// How long to wait before refreshing credentials that are valid for `ttl`.
    fn refresh_interval(&self, ttl: Duration) -> Duration {
        ttl.saturating_sub(self.margin).max(self.retry_interval)
    }

    /// The delay before the next retry, doubling from `retry_interval` up to `max_retry_interval`.
    fn next_retry(&self, previous: Option<Duration>) -> Duration {
        previous
            .map_or(self.retry_interval, |previous| previous.saturating_mul(2))
            .min(self.max_retry_interval)
    }
}

#[derive(Default)]
pub struct Signaller {
    state: Mutex<State>,
    settings: Mutex<Settings>,
    /// TURN server URIs, including credentials, handed to each new consumer's webrtcbin
    ice_servers: Arc<Mutex<Vec<String>>>,
}

impl Signaller {
    fn handle_message(&self, msg: async_tungstenite::tungstenite::Utf8Bytes) {
        if let Ok(msg) = serde_json::from_str::<p::IncomingMessage>(&msg) {
            match BASE64.decode(&msg.message_payload.into_bytes()) {
                Ok(payload) => {
                    let payload = String::from_utf8_lossy(&payload);
                    match msg.message_type.as_str() {
                        "SDP_OFFER" => {
                            if let Ok(sdp_msg) = serde_json::from_str::<p::SdpOffer>(&payload) {
                                gst::log!(
                                    CAT,
                                    "Consumer {} got SDP offer: {}",
                                    msg.sender_client_id,
                                    sdp_msg.sdp
                                );
                                self.obj().emit_by_name::<()>(
                                    "session-requested",
                                    &[
                                        &msg.sender_client_id,
                                        &msg.sender_client_id,
                                        &Some(gst_webrtc::WebRTCSessionDescription::new(
                                            gst_webrtc::WebRTCSDPType::Offer,
                                            gst_sdp::SDPMessage::parse_buffer(
                                                sdp_msg.sdp.as_bytes(),
                                            )
                                            .unwrap(),
                                        )),
                                    ],
                                );
                            } else {
                                gst::warning!(
                                    CAT,
                                    imp = self,
                                    "Failed to parse SDP_OFFER: {payload}"
                                );
                            }
                        }
                        "ICE_CANDIDATE" => {
                            if let Ok(ice_msg) = serde_json::from_str::<p::IceCandidate>(&payload) {
                                gst::log!(
                                    CAT,
                                    "Consumer {} got candidate {} for m_line {} and mid {}",
                                    msg.sender_client_id,
                                    ice_msg.candidate,
                                    ice_msg.sdp_m_line_index,
                                    ice_msg.sdp_mid
                                );
                                self.obj().emit_by_name::<()>(
                                    "handle-ice",
                                    &[
                                        &msg.sender_client_id,
                                        &ice_msg.sdp_m_line_index,
                                        &Some(ice_msg.sdp_mid),
                                        &ice_msg.candidate,
                                    ],
                                );
                            } else {
                                gst::warning!(
                                    CAT,
                                    imp = self,
                                    "Failed to parse ICE_CANDIDATE: {payload}"
                                );
                            }
                        }
                        _ => {
                            gst::log!(
                                CAT,
                                imp = self,
                                "Ignoring unsupported message type {}",
                                msg.message_type
                            );
                        }
                    }
                }
                Err(e) => {
                    gst::error!(
                        CAT,
                        imp = self,
                        "Failed to decode message payload from server: {e}"
                    );
                    self.obj().emit_by_name::<()>(
                        "error",
                        &[&format!(
                            "{:?}",
                            anyhow!("Failed to decode message payload from server: {e}")
                        )],
                    );
                }
            }
        } else {
            gst::log!(CAT, imp = self, "Unknown message from server: [{msg}]");
        }
    }

    async fn connect(&self) -> Result<(), Error> {
        let settings = self.settings.lock().unwrap().clone();
        let ice_refresh_timings = IceRefreshTimings::from_settings(&settings);
        let mut connection = Connection::new(&self.obj());

        let connector = create_tls_connector(settings.cafile.as_ref(), false)
            .map_ok(Some)
            .await?;

        let region = aws_config::meta::region::RegionProviderChain::default_provider()
            .or_else(DEFAULT_AWS_REGION)
            .region()
            .await
            .unwrap();
        let access_key = settings.access_key.as_ref();
        let secret_access_key = settings.secret_access_key.as_ref();
        let session_token = settings.session_token.clone();

        let credentials = match (access_key, secret_access_key) {
            (Some(key), Some(secret_key)) => {
                gst::debug!(
                    CAT,
                    imp = self,
                    "Using provided access and secret access key"
                );
                let credentials =
                    Credentials::new(key.clone(), secret_key.clone(), session_token, None, "kvs");
                Ok((
                    credentials.clone(),
                    SharedCredentialsProvider::new(credentials),
                ))
            }
            _ => {
                gst::debug!(CAT, imp = self, "Using default AWS credentials");
                let cred = DefaultCredentialsChain::builder()
                    .region(region.clone())
                    .build()
                    .await;
                // Keep the chain as the provider so the SDK renews temporary credentials for the
                // periodic ICE server refresh. The snapshot is only used during connect(): for the
                // KVS client below and to sign the websocket URL.
                cred.provide_credentials()
                    .await
                    .map(|credentials| (credentials, SharedCredentialsProvider::new(cred)))
            }
        };

        let (credentials, credentials_provider) = match credentials {
            Err(e) => {
                anyhow::bail!("Failed to retrieve credentials with error {e}");
            }
            Ok(credentials) => credentials,
        };

        let Some(channel_name) = settings.channel_name else {
            anyhow::bail!("Channel name cannot be None!");
        };

        let client = Client::new(
            &aws_config::defaults(*AWS_BEHAVIOR_VERSION)
                .credentials_provider(credentials.clone())
                .load()
                .await,
        );

        let resp = client
            .describe_signaling_channel()
            .set_channel_name(Some(channel_name.clone()))
            .send()
            .await?;

        let Some(cinfo) = resp.channel_info() else {
            anyhow::bail!("No description found for {channel_name}");
        };

        gst::debug!(CAT, "Channel description: {cinfo:?}");

        let Some(channel_arn) = cinfo.channel_arn() else {
            anyhow::bail!("No channel ARN found for {channel_name}");
        };

        let config = SingleMasterChannelEndpointConfiguration::builder()
            .set_protocols(Some(vec![ChannelProtocol::Wss, ChannelProtocol::Https]))
            .set_role(Some(ChannelRole::Master))
            .build();

        let resp = client
            .get_signaling_channel_endpoint()
            .set_channel_arn(Some(channel_arn.to_string()))
            .set_single_master_channel_endpoint_configuration(Some(config))
            .send()
            .await?;

        gst::debug!(CAT, "Endpoints: {:?}", resp.resource_endpoint_list());

        let endpoint_wss_uri = match resp.resource_endpoint_list().iter().find_map(|endpoint| {
            if endpoint.protocol == Some(ChannelProtocol::Wss) {
                Some(endpoint.resource_endpoint().unwrap().to_owned())
            } else {
                None
            }
        }) {
            Some(endpoint_uri_str) => Uri::from_maybe_shared(endpoint_uri_str).unwrap(),
            None => {
                anyhow::bail!("No WSS endpoint found for {channel_name}");
            }
        };

        let endpoint_https_uri = match resp.resource_endpoint_list().iter().find_map(|endpoint| {
            if endpoint.protocol == Some(ChannelProtocol::Https) {
                Some(endpoint.resource_endpoint().unwrap().to_owned())
            } else {
                None
            }
        }) {
            Some(endpoint_uri_str) => endpoint_uri_str,
            None => {
                anyhow::bail!("No HTTPS endpoint found for {channel_name}");
            }
        };

        gst::debug!(
            CAT,
            "Endpoints: {:?} {:?}",
            endpoint_wss_uri,
            endpoint_https_uri
        );

        let signaling_config = aws_sdk_kinesisvideosignaling::config::Builder::from(
            &aws_config::defaults(*AWS_BEHAVIOR_VERSION)
                .credentials_provider(credentials_provider)
                .load()
                .await,
        )
        .endpoint_url(endpoint_https_uri)
        .build();

        let signaling_client = SignalingClient::from_conf(signaling_config);

        let (ice_servers, ttl) = fetch_ice_servers(&signaling_client, channel_arn).await?;
        gst::info!(CAT, "Ice servers: {:?}, valid for {:?}", ice_servers, ttl);
        if ice_servers.is_empty() {
            gst::warning!(
                CAT,
                imp = self,
                "GetIceServerConfig returned no usable TURN servers"
            );
        }
        *self.ice_servers.lock().unwrap() = ice_servers;
        connection.ice_refresh_task_handle = Some(self.spawn_ice_server_refresh(
            signaling_client,
            channel_arn.to_string(),
            ttl,
            ice_refresh_timings,
        ));

        let ice_servers = self.ice_servers.clone();
        connection.webrtcbin_ready_handler = Some(self.obj().connect_closure(
            "webrtcbin-ready",
            false,
            glib::closure!(|_signaller: &super::AwsKvsSignaller,
                            _consumer_identifier: &str,
                            webrtcbin: &gst::Element| {
                webrtcbin.set_property(
                    "stun-server",
                    format!("stun://stun.kinesisvideo.{DEFAULT_AWS_REGION}.amazonaws.com:443"),
                );
                // Read the current list rather than a copy taken in connect(): the credentials
                // expire, and a consumer given expired ones can't allocate a TURN relay.
                let ice_servers = ice_servers.lock().unwrap().clone();
                for ice_server in &ice_servers {
                    let res = webrtcbin.emit_by_name::<bool>("add-turn-server", &[ice_server]);
                    gst::debug!(CAT, "Added ICE server {ice_server}, res: {res}");
                }
            }),
        ));

        let mut signing_settings = SigningSettings::default();
        signing_settings.signature_location = SignatureLocation::QueryParams;
        signing_settings.expires_in = Some(Duration::from_secs(5 * 60));
        let identity = credentials.clone().into();
        let region_string = region.to_string();
        let signing_params = v4::SigningParams::builder()
            .identity(&identity)
            .region(&region_string)
            .name("kinesisvideo")
            .time(SystemTime::now())
            .settings(signing_settings)
            .build()
            .unwrap()
            .into();
        let transcribe_uri = Uri::builder()
            .scheme("wss")
            .authority(endpoint_wss_uri.authority().unwrap().to_owned())
            .path_and_query(format!(
                "/?X-Amz-ChannelARN={}",
                aws_smithy_http::query::fmt_string(channel_arn)
            ))
            .build()
            .map_err(|err| {
                gst::error!(CAT, imp = self, "Failed to build HTTP request URI: {err}");
                anyhow!("Failed to build HTTP request URI: {err}")
            })?;

        // Convert the HTTP request into a signable request
        let signable_request = SignableRequest::new(
            "GET",
            transcribe_uri.to_string(),
            std::iter::empty(),
            SignableBody::Bytes(&[]),
        )
        .expect("signable request");

        let mut request = http::Request::builder()
            .uri(transcribe_uri)
            .body(aws_smithy_types::body::SdkBody::empty())
            .expect("Failed to build valid request");
        let (signing_instructions, _signature) =
            sign(signable_request, &signing_params)?.into_parts();
        signing_instructions.apply_to_request_http1x(&mut request);

        let url = request.uri().to_string();

        gst::debug!(CAT, "Signed URL: {url}");

        let (ws, _) =
            async_tungstenite::tokio::connect_async_with_tls_connector(url, connector).await?;

        gst::info!(CAT, imp = self, "connected");

        // Channel for asynchronously sending out websocket message
        let (mut ws_sink, mut ws_stream) = ws.split();

        // 1000 is completely arbitrary, we simply don't want infinite piling
        // up of messages as with unbounded
        let (websocket_sender, mut websocket_receiver) = mpsc::channel::<p::OutgoingMessage>(1000);
        let imp = self.downgrade();
        let ping_timeout = settings.ping_timeout;
        connection.websocket_sender = Some(websocket_sender);
        connection.send_task_handle = Some(task::spawn(async move {
            let mut res = Ok(());
            loop {
                match tokio::time::timeout(
                    std::time::Duration::from_secs(ping_timeout as u64),
                    websocket_receiver.next(),
                )
                .await
                {
                    Ok(Some(msg)) => {
                        if let Some(imp) = imp.upgrade() {
                            gst::trace!(
                                CAT,
                                imp = imp,
                                "Sending websocket message {}",
                                serde_json::to_string(&msg).unwrap()
                            );
                        }
                        res = ws_sink
                            .send(WsMessage::text(serde_json::to_string(&msg).unwrap()))
                            .await;
                    }
                    Ok(None) => {
                        break;
                    }
                    Err(_) => {
                        res = ws_sink.send(WsMessage::Ping(Default::default())).await;
                    }
                }

                if let Err(ref err) = res {
                    match imp.upgrade() {
                        Some(imp) => {
                            gst::error!(CAT, imp = imp, "Quitting send loop: {err}");
                        }
                        _ => {
                            gst::error!(CAT, "Quitting send loop: {err}");
                        }
                    }

                    break;
                }
            }

            match imp.upgrade() {
                Some(imp) => {
                    gst::debug!(CAT, imp = imp, "Done sending");
                }
                _ => {
                    gst::debug!(CAT, "Done sending");
                }
            }

            let _ = ws_sink.close(None).await;

            res.map_err(Into::into)
        }));

        let imp = self.downgrade();
        connection.receive_task_handle = Some(task::spawn(async move {
            while let Some(msg) = tokio_stream::StreamExt::next(&mut ws_stream).await {
                match imp.upgrade() {
                    Some(imp) => match msg {
                        Ok(WsMessage::Text(msg)) => {
                            gst::trace!(CAT, "received message [{msg}]");
                            imp.handle_message(msg);
                        }
                        Ok(WsMessage::Close(reason)) => {
                            gst::info!(CAT, imp = imp, "websocket connection closed: {:?}", reason);
                            imp.obj().emit_by_name::<()>("shutdown", &[]);
                            break;
                        }
                        Ok(_) => (),
                        Err(err) => {
                            imp.obj().emit_by_name::<()>(
                                "error",
                                &[&format!("{:?}", anyhow!("Error receiving: {err}"))],
                            );
                            break;
                        }
                    },
                    _ => {
                        break;
                    }
                }
            }

            if let Some(imp) = imp.upgrade() {
                gst::info!(CAT, imp = imp, "Stopped websocket receiving");
            }
        }));

        // stop() waits for this task to finish before it takes the connection, so it can't miss it.
        self.state.lock().unwrap().connection = Some(connection);

        Ok(())
    }

    /// Re-fetch the ICE server configuration shortly before each set of credentials expires.
    fn spawn_ice_server_refresh(
        &self,
        signaling_client: SignalingClient,
        channel_arn: String,
        ttl: Duration,
        timings: IceRefreshTimings,
    ) -> task::JoinHandle<()> {
        let imp = self.downgrade();
        RUNTIME.spawn(async move {
            let mut wait = timings.refresh_interval(ttl);
            let mut retry = None;
            loop {
                tokio::time::sleep(wait).await;
                let res = fetch_ice_servers(&signaling_client, &channel_arn).await;
                let Some(imp) = imp.upgrade() else {
                    break;
                };
                let failure = match res {
                    Ok((ice_servers, ttl)) if !ice_servers.is_empty() => {
                        gst::debug!(
                            CAT,
                            imp = imp,
                            "Refreshed {} ICE servers, valid for {ttl:?}",
                            ice_servers.len()
                        );
                        *imp.ice_servers.lock().unwrap() = ice_servers;
                        retry = None;
                        wait = timings.refresh_interval(ttl);
                        continue;
                    }
                    // Keep the previous servers rather than leaving new consumers with none.
                    Ok(_) => "no usable TURN servers returned".to_string(),
                    Err(err) => format!("{err:?}"),
                };
                let next = timings.next_retry(retry);
                gst::warning!(
                    CAT,
                    imp = imp,
                    "Failed to refresh ICE servers, keeping the previous ones and retrying in {next:?}: {failure}"
                );
                retry = Some(next);
                wait = next;
            }
        })
    }
}

async fn fetch_ice_servers(
    signaling_client: &SignalingClient,
    channel_arn: &str,
) -> Result<(Vec<String>, Duration), Error> {
    let resp = signaling_client
        .get_ice_server_config()
        .set_channel_arn(Some(channel_arn.to_string()))
        .send()
        .await?;

    Ok((
        ice_server_uris(resp.ice_server_list()),
        ice_server_ttl(resp.ice_server_list()),
    ))
}

/// Format the TURN servers as webrtcbin `add-turn-server` URIs with the credentials embedded.
fn ice_server_uris(ice_servers: &[IceServer]) -> Vec<String> {
    ice_servers
        .iter()
        .filter_map(|server| {
            Option::zip(server.username(), server.password())
                .map(|(username, password)| (username, password, server))
        })
        .flat_map(|(username, password, server)| {
            server.uris().iter().filter_map(move |uri| {
                let Some((protocol, host)) = uri.split_once(':') else {
                    gst::warning!(CAT, "Ignoring malformed TURN server URI {uri}");
                    return None;
                };
                let Some((timestamp, username)) = username.split_once(':') else {
                    gst::warning!(
                        CAT,
                        "Ignoring TURN server {uri}: username has no 'timestamp:' prefix"
                    );
                    return None;
                };

                Some(format!(
                    "{protocol}://{timestamp}%3A{encoded_user_name}:{encoded_password}@{host}",
                    encoded_user_name = url_escape::encode_userinfo(username),
                    encoded_password = url_escape::encode_userinfo(password),
                ))
            })
        })
        .collect()
}

/// The shortest credential lifetime among `ice_servers`, or the documented KVS value if none is given.
fn ice_server_ttl(ice_servers: &[IceServer]) -> Duration {
    ice_servers
        .iter()
        .filter_map(|server| server.ttl())
        .filter(|&ttl| ttl > 0)
        .min()
        .map_or(DEFAULT_ICE_SERVER_TTL, |ttl| {
            Duration::from_secs(ttl as u64)
        })
}

impl SignallableImpl for Signaller {
    fn start(&self) {
        let this = self.obj().clone();
        let imp = self.downgrade();
        let mut state = self.state.lock().unwrap();
        let connect_task_handle = RUNTIME.spawn(async move {
            if let Some(imp) = imp.upgrade()
                && let Err(err) = imp.connect().await
            {
                // Emitted from a task of its own, so that a handler that blocks this worker (such as
                // webrtcsink's workaround for setting the state to NULL from a tokio context) doesn't
                // keep stop() from joining this task.
                RUNTIME.spawn(async move {
                    this.emit_by_name::<()>("error", &[&format!("{:?}", anyhow!(err))]);
                });
            }
        });
        if let Some(handle) = state.connect_task_handle.replace(connect_task_handle) {
            handle.abort();
        }
    }

    fn send_sdp(&self, session_id: &str, sdp: &gst_webrtc::WebRTCSessionDescription) {
        let state = self.state.lock().unwrap();

        let msg = p::OutgoingMessage {
            action: "SDP_ANSWER".to_string(),
            message_payload: BASE64.encode(
                &serde_json::to_string(&p::SdpAnswer {
                    type_: "answer".to_string(),
                    sdp: sdp.sdp().as_text().unwrap(),
                })
                .unwrap()
                .into_bytes(),
            ),
            recipient_client_id: session_id.to_string(),
        };

        if let Some(mut sender) = state.connection.as_ref().and_then(Connection::sender) {
            let imp = self.downgrade();
            RUNTIME.spawn(async move {
                if let Err(err) = sender.send(msg).await
                    && let Some(imp) = imp.upgrade()
                {
                    imp.obj()
                        .emit_by_name::<()>("error", &[&format!("{:?}", anyhow!("Error: {err}"))]);
                }
            });
        }
    }

    fn add_ice(
        &self,
        session_id: &str,
        candidate: &str,
        sdp_m_line_index: u32,
        _sdp_mid: Option<String>,
    ) {
        let state = self.state.lock().unwrap();

        let msg = p::OutgoingMessage {
            action: "ICE_CANDIDATE".to_string(),
            message_payload: BASE64.encode(
                &serde_json::to_string(&p::OutgoingIceCandidate {
                    candidate: candidate.to_string(),
                    sdp_mid: sdp_m_line_index.to_string(),
                    sdp_m_line_index,
                })
                .unwrap()
                .into_bytes(),
            ),
            recipient_client_id: session_id.to_string(),
        };

        if let Some(mut sender) = state.connection.as_ref().and_then(Connection::sender) {
            let imp = self.downgrade();
            RUNTIME.spawn(async move {
                if let Err(err) = sender.send(msg).await
                    && let Some(imp) = imp.upgrade()
                {
                    imp.obj()
                        .emit_by_name::<()>("error", &[&format!("{:?}", anyhow!("Error: {err}"))]);
                }
            });
        }
    }

    fn stop(&self) {
        gst::info!(CAT, imp = self, "Stopping now");

        // The state lock is not held while waiting for tasks: they may need it to finish.
        //
        // Abort a connect() that is still running and wait for it, so that it can't publish a
        // connection after we've stopped.
        let connect_task_handle = self.state.lock().unwrap().connect_task_handle.take();
        if let Some(handle) = connect_task_handle {
            handle.abort();
            if let Err(err) = RUNTIME.block_on(handle)
                && !err.is_cancelled()
            {
                gst::warning!(CAT, imp = self, "Error while joining connect task: {err}");
            }
        }

        let connection = self.state.lock().unwrap().connection.take();
        let Some(mut connection) = connection else {
            return;
        };
        // Wait for the connection's tasks to finish; dropping it stops the rest.
        let sender = connection.websocket_sender.take();
        let send_task_handle = connection.send_task_handle.take();
        let receive_task_handle = connection.receive_task_handle.take();
        let ice_refresh_task_handle = connection.ice_refresh_task_handle.take();
        drop(connection);
        if let Some(handle) = &ice_refresh_task_handle {
            handle.abort();
        }
        let imp = self.downgrade();
        RUNTIME.block_on(async move {
            if let Some(mut sender) = sender {
                sender.close_channel();
            }

            if let Some(handle) = ice_refresh_task_handle
                && let Err(err) = handle.await
                && !err.is_cancelled()
                && let Some(imp) = imp.upgrade()
            {
                gst::warning!(
                    CAT,
                    imp = imp,
                    "Error while joining ICE refresh task: {err}"
                );
            }

            if let Some(handle) = send_task_handle
                && let Err(err) = handle.await
                && let Some(imp) = imp.upgrade()
            {
                gst::warning!(CAT, imp = imp, "Error while joining send task: {err}");
            }

            // The receive task ends when the server answers our Close; don't wait forever if it
            // never does.
            if let Some(mut handle) = receive_task_handle {
                match tokio::time::timeout(STOP_RECEIVE_TIMEOUT, &mut handle).await {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => {
                        if let Some(imp) = imp.upgrade() {
                            gst::warning!(CAT, imp = imp, "Error while joining receive task: {err}");
                        }
                    }
                    Err(_) => {
                        if let Some(imp) = imp.upgrade() {
                            gst::warning!(
                                CAT,
                                imp = imp,
                                "Receive task didn't finish within {STOP_RECEIVE_TIMEOUT:?}, aborting it"
                            );
                        }
                        handle.abort();
                        let _ = handle.await;
                    }
                }
            }
        });
    }

    fn end_session(&self, session_id: &str) {
        gst::info!(CAT, imp = self, "Signalling session {session_id} ended");

        // We can seemingly not do anything beyond that
    }
}

#[glib::object_subclass]
impl ObjectSubclass for Signaller {
    const NAME: &'static str = "GstAwsKvsWebRTCSinkSignaller";
    type Type = super::AwsKvsSignaller;
    type ParentType = glib::Object;
    type Interfaces = (Signallable,);
}

impl ObjectImpl for Signaller {
    fn properties() -> &'static [glib::ParamSpec] {
        static PROPERTIES: LazyLock<Vec<glib::ParamSpec>> = LazyLock::new(|| {
            vec![
                glib::ParamSpecBoolean::builder("manual-sdp-munging")
                    .nick("Manual SDP munging")
                    .blurb("Whether the signaller manages SDP munging itself")
                    .default_value(false)
                    .read_only()
                    .build(),
                glib::ParamSpecString::builder("address")
                    .nick("Address")
                    .blurb("Address of the signalling server")
                    .default_value("ws://127.0.0.1:8443")
                    .build(),
                glib::ParamSpecString::builder("cafile")
                    .nick("CA file")
                    .blurb("Path to a Certificate file to add to the set of roots the TLS connector will trust")
                    .build(),
                glib::ParamSpecString::builder("channel-name")
                    .nick("Channel name")
                    .blurb("Name of the channel to connect as master to")
                    .build(),
                glib::ParamSpecInt::builder("ping-timeout")
                    .nick("Ping Timeout")
                    .blurb("How often (in seconds) to send pings to keep the websocket alive")
                    .default_value(DEFAULT_PING_TIMEOUT)
                    .minimum(1)
                    .build(),
                glib::ParamSpecUInt::builder("ice-server-refresh-margin")
                    .nick("ICE server refresh margin")
                    .blurb("How long (in seconds) before the TURN credentials expire to fetch new ones; applies from the next start")
                    .default_value(DEFAULT_ICE_SERVER_REFRESH_MARGIN)
                    .build(),
                glib::ParamSpecUInt::builder("ice-server-retry-interval")
                    .nick("ICE server retry interval")
                    .blurb("Delay (in seconds) before retrying a failed ICE server refresh, doubling after each further failure; applies from the next start")
                    .default_value(DEFAULT_ICE_SERVER_RETRY_INTERVAL)
                    .minimum(1)
                    .build(),
                glib::ParamSpecUInt::builder("ice-server-max-retry-interval")
                    .nick("ICE server max retry interval")
                    .blurb("Longest delay (in seconds) between ICE server refresh retries; applies from the next start")
                    .default_value(DEFAULT_ICE_SERVER_MAX_RETRY_INTERVAL)
                    .minimum(1)
                    .build(),
            ]
        });

        PROPERTIES.as_ref()
    }

    fn set_property(&self, _id: usize, value: &glib::Value, pspec: &glib::ParamSpec) {
        match pspec.name() {
            "address" => {
                let address: Option<_> = value.get().unwrap();

                if let Some(address) = address {
                    gst::info!(CAT, "Signaller address set to {address}");

                    let mut settings = self.settings.lock().unwrap();
                    settings.address = Some(address);
                } else {
                    gst::error!(CAT, "address can't be None");
                }
            }
            "cafile" => {
                let value: String = value.get().unwrap();
                let mut settings = self.settings.lock().unwrap();
                settings.cafile = Some(value.into());
            }
            "access-key" => {
                let mut settings = self.settings.lock().unwrap();
                settings.access_key = value.get().unwrap();
            }
            "secret-access-key" => {
                let mut settings = self.settings.lock().unwrap();
                settings.secret_access_key = value.get().unwrap();
            }
            "session-token" => {
                let mut settings = self.settings.lock().unwrap();
                settings.session_token = value.get().unwrap();
            }
            "channel-name" => {
                let mut settings = self.settings.lock().unwrap();
                settings.channel_name = value.get().unwrap();
            }
            "ping-timeout" => {
                let mut settings = self.settings.lock().unwrap();
                settings.ping_timeout = value.get().unwrap();
            }
            "ice-server-refresh-margin" => {
                let mut settings = self.settings.lock().unwrap();
                settings.ice_server_refresh_margin = value.get().unwrap();
            }
            "ice-server-retry-interval" => {
                let mut settings = self.settings.lock().unwrap();
                settings.ice_server_retry_interval = value.get().unwrap();
            }
            "ice-server-max-retry-interval" => {
                let mut settings = self.settings.lock().unwrap();
                settings.ice_server_max_retry_interval = value.get().unwrap();
            }
            _ => unimplemented!(),
        }
    }

    fn property(&self, _id: usize, pspec: &glib::ParamSpec) -> glib::Value {
        match pspec.name() {
            "manual-sdp-munging" => false.to_value(),
            "address" => self.settings.lock().unwrap().address.to_value(),
            "cafile" => {
                let settings = self.settings.lock().unwrap();
                let cafile = settings.cafile.as_ref();
                cafile.and_then(|file| file.to_str()).to_value()
            }
            "access-key" => {
                let settings = self.settings.lock().unwrap();
                settings.access_key.to_value()
            }
            "secret-access-key" => {
                let settings = self.settings.lock().unwrap();
                settings.secret_access_key.to_value()
            }
            "session-token" => {
                let settings = self.settings.lock().unwrap();
                settings.session_token.to_value()
            }
            "channel-name" => self.settings.lock().unwrap().channel_name.to_value(),
            "ping-timeout" => self.settings.lock().unwrap().ping_timeout.to_value(),
            "ice-server-refresh-margin" => self
                .settings
                .lock()
                .unwrap()
                .ice_server_refresh_margin
                .to_value(),
            "ice-server-retry-interval" => self
                .settings
                .lock()
                .unwrap()
                .ice_server_retry_interval
                .to_value(),
            "ice-server-max-retry-interval" => self
                .settings
                .lock()
                .unwrap()
                .ice_server_max_retry_interval
                .to_value(),
            _ => unimplemented!(),
        }
    }

    fn dispose(&self) {
        // Dropping a JoinHandle doesn't stop its task, so don't leave these running if the
        // signaller is freed without stop().
        let mut state = self.state.lock().unwrap();
        if let Some(handle) = state.connect_task_handle.take() {
            handle.abort();
        }
        state.connection = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ice_server(uris: &[&str], username: &str, ttl: Option<i32>) -> IceServer {
        let mut builder = IceServer::builder()
            .username(username)
            .password("p@ss/word")
            .set_ttl(ttl);
        for uri in uris {
            builder = builder.uris(*uri);
        }
        builder.build()
    }

    #[test]
    fn ice_server_uris_embed_escaped_credentials_for_each_uri() {
        let servers = [ice_server(
            &[
                "turn:1.2.3.4:443?transport=udp",
                "turns:host.example:443?transport=tcp",
            ],
            "1793225000:user@channel",
            Some(300),
        )];

        assert_eq!(
            ice_server_uris(&servers),
            [
                "turn://1793225000%3Auser%40channel:p%40ss%2Fword@1.2.3.4:443?transport=udp",
                "turns://1793225000%3Auser%40channel:p%40ss%2Fword@host.example:443?transport=tcp",
            ]
        );
    }

    #[test]
    fn ice_server_uris_skip_servers_without_usable_credentials() {
        let without_timestamp = ice_server(&["turn:1.2.3.4:443"], "no-timestamp", Some(300));
        let without_password = IceServer::builder()
            .uris("turn:5.6.7.8:443")
            .username("1793225000:user")
            .build();

        assert!(ice_server_uris(&[without_timestamp, without_password]).is_empty());
    }

    #[test]
    fn ice_server_ttl_is_the_shortest_positive_ttl() {
        let servers = [
            ice_server(&["turn:a:443"], "1:u", Some(300)),
            ice_server(&["turn:b:443"], "1:u", Some(120)),
            ice_server(&["turn:c:443"], "1:u", Some(0)),
        ];

        assert_eq!(ice_server_ttl(&servers), Duration::from_secs(120));
    }

    #[test]
    fn ice_server_ttl_defaults_to_the_documented_kvs_ttl() {
        assert_eq!(ice_server_ttl(&[]), DEFAULT_ICE_SERVER_TTL);
        let servers = [ice_server(&["turn:a:443"], "1:u", None)];
        assert_eq!(ice_server_ttl(&servers), DEFAULT_ICE_SERVER_TTL);
    }

    fn timings(margin: u32, retry_interval: u32, max_retry_interval: u32) -> IceRefreshTimings {
        IceRefreshTimings::from_settings(&Settings {
            ice_server_refresh_margin: margin,
            ice_server_retry_interval: retry_interval,
            ice_server_max_retry_interval: max_retry_interval,
            ..Default::default()
        })
    }

    #[test]
    fn refresh_happens_the_margin_before_the_credentials_expire() {
        let defaults = IceRefreshTimings::from_settings(&Settings::default());
        assert_eq!(
            defaults.refresh_interval(Duration::from_secs(300)),
            Duration::from_secs(240)
        );
        assert_eq!(
            timings(120, 10, 300).refresh_interval(Duration::from_secs(300)),
            Duration::from_secs(180)
        );
    }

    #[test]
    fn refresh_waits_at_least_the_retry_interval() {
        // A TTL shorter than the margin still waits the minimum rather than spinning.
        assert_eq!(
            timings(60, 10, 300).refresh_interval(Duration::from_secs(30)),
            Duration::from_secs(10)
        );
    }

    #[test]
    fn retries_back_off_up_to_the_max_retry_interval() {
        let timings = timings(60, 10, 60);
        let mut retry = None;
        let delays: Vec<u64> = (0..5)
            .map(|_| {
                let next = timings.next_retry(retry);
                retry = Some(next);
                next.as_secs()
            })
            .collect();
        assert_eq!(delays, [10, 20, 40, 60, 60]);
    }

    #[test]
    fn ice_server_timings_are_properties_used_on_the_next_connect() {
        gst::init().unwrap();
        let signaller = glib::Object::new::<super::super::AwsKvsSignaller>();
        assert_eq!(
            signaller.property::<u32>("ice-server-refresh-margin"),
            DEFAULT_ICE_SERVER_REFRESH_MARGIN
        );
        assert_eq!(
            signaller.property::<u32>("ice-server-retry-interval"),
            DEFAULT_ICE_SERVER_RETRY_INTERVAL
        );
        assert_eq!(
            signaller.property::<u32>("ice-server-max-retry-interval"),
            DEFAULT_ICE_SERVER_MAX_RETRY_INTERVAL
        );

        signaller.set_property("ice-server-refresh-margin", 120u32);
        signaller.set_property("ice-server-retry-interval", 5u32);
        signaller.set_property("ice-server-max-retry-interval", 40u32);

        let timings = IceRefreshTimings::from_settings(&signaller.imp().settings.lock().unwrap());
        assert_eq!(timings.margin, Duration::from_secs(120));
        assert_eq!(timings.retry_interval, Duration::from_secs(5));
        assert_eq!(timings.max_retry_interval, Duration::from_secs(40));
    }

    #[test]
    fn max_retry_interval_below_the_retry_interval_is_raised_to_it() {
        let timings = timings(60, 30, 5);
        assert_eq!(timings.next_retry(None), Duration::from_secs(30));
        assert_eq!(
            timings.next_retry(Some(Duration::from_secs(30))),
            Duration::from_secs(30)
        );
    }
}
