use std::{
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context as TaskContext, Poll},
};

use anyhow::{Context, Result};
use ironrdp_cliprdr::CliprdrClient;
use ironrdp_connector::{self as connector, ConnectionResult, Credentials, DesktopSize};
use ironrdp_displaycontrol::client::DisplayControlClient;
use ironrdp_dvc::DrdynvcClient;
use ironrdp_egfx::decode::{
    DecodeStatus, DecodedFrame, DecodedPicture, DecoderError, DecoderResult, H264Decoder,
    Yuv420Frame,
};
use ironrdp_pdu::{
    mcs::decode_send_data_indication,
    nego::{ConnectionConfirm, SecurityProtocol},
    rdp::{
        capability_sets::{
            CapabilitySet, CodecProperty, MajorPlatformType, RailSupportLevel,
            client_codecs_capabilities,
        },
        client_info::{CompressionType, PerformanceFlags, TimezoneInfo},
        headers::{ShareControlPdu, decode_share_control},
    },
    x224::X224,
};
use ironrdp_tokio::reqwest::ReqwestNetworkClient;
use openh264::formats::YUVSource as _;
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
};
use tracing::{debug, info, warn};

use crate::{
    audio::{AudioCaptureBackend, AudioState},
    cert::CertPolicy,
    clipboard::{ClipboardBackend, ClipboardState},
    gfx::HeadlessGfxHandler,
};

pub(crate) type ErasedStream = Box<dyn AsyncReadWrite + Unpin + Send + Sync>;
pub(crate) type UpgradedFramed = ironrdp_tokio::TokioFramed<ErasedStream>;

pub(crate) trait AsyncReadWrite: AsyncRead + AsyncWrite {}
impl<T: AsyncRead + AsyncWrite> AsyncReadWrite for T {}

pub(crate) struct ConnectResult {
    pub connection_result: ConnectionResult,
    pub framed: UpgradedFramed,
    pub egfx_framebuffer: Arc<Mutex<crate::gfx::Framebuffer>>,
    pub egfx_has_content: Arc<AtomicBool>,
    pub egfx_negotiated: Arc<AtomicBool>,
    pub egfx_caps: Arc<Mutex<Option<String>>>,
    pub egfx_frame_count: Arc<AtomicU64>,
    pub gfx_trace: Arc<Mutex<crate::gfx_trace::GfxTrace>>,
    pub clipboard_state: Arc<Mutex<ClipboardState>>,
    pub audio_state: Arc<Mutex<AudioState>>,
    pub observed: ObservedCapabilities,
}

/// Server-side capabilities observed while completing a connection, used by the
/// `report` (rdpsee) and `info` (rdpdo) capability reports. Everything here is
/// read from the real negotiation, not assumed.
#[derive(Debug, Clone, Default)]
pub(crate) struct ObservedCapabilities {
    /// Security label derived from the handshake we performed (CredSSP/NLA or TLS).
    pub security: String,
    /// Static channels the connection actually joined (e.g. drdynvc, cliprdr, rdpsnd).
    pub channels: Vec<String>,
    /// Negotiated bulk compression, if any.
    pub compression: Option<String>,
    /// Server's confirmed color depth (bits per pixel) from the Demand Active caps.
    pub color_depth: Option<u16>,
    /// Main-channel bitmap codecs the server advertised (`RemoteFX`, `NSCodec`).
    pub codecs: Vec<String>,
}

/// Read-side stream wrapper that records server-to-client bytes during the
/// connection-activation phase. The recorded buffer is parsed afterward to
/// recover the Server Demand Active capability sets, which `connect_finalize`
/// consumes and does not expose on `ConnectionResult`. Recording is bounded and
/// switched off once the connection is established, so the active session does
/// not accumulate bytes.
struct RecordingStream<S> {
    inner: S,
    log: Arc<Mutex<Vec<u8>>>,
    recording: Arc<AtomicBool>,
}

/// Cap on recorded bytes: the Demand Active PDU arrives early, well within this.
const MAX_RECORD: usize = 512 * 1024;

impl<S: AsyncRead + Unpin> AsyncRead for RecordingStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let before = buf.filled().len();
        let result = Pin::new(&mut this.inner).poll_read(cx, buf);
        if this.recording.load(Ordering::Relaxed) {
            let fresh = &buf.filled()[before..];
            if !fresh.is_empty() {
                let mut log = this.log.lock().expect("record log mutex poisoned");
                if log.len() < MAX_RECORD {
                    let take = fresh.len().min(MAX_RECORD - log.len());
                    log.extend_from_slice(&fresh[..take]);
                }
            }
        }
        result
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for RecordingStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// Walk the recorded server-to-client stream for the Server Demand Active PDU and
/// extract its color depth and main-channel bitmap codecs. Returns
/// `(color_depth, codecs)`; both empty when the PDU is not found (e.g. the buffer
/// filled before it arrived).
///
/// The recorded bytes may begin mid-stream (after the `CredSSP` exchange, which
/// is not `TPKT`-framed), so we scan for a `TPKT` header and try `IronRDP`'s own
/// decoders at each candidate position rather than assuming frame alignment.
fn parse_demand_active(buf: &[u8]) -> (Option<u16>, Vec<String>) {
    let mut i = 0usize;
    while i + 4 <= buf.len() {
        // TPKT header: version 0x03, reserved 0x00, then a 16-bit big-endian length.
        if buf[i] == 0x03 && buf[i + 1] == 0x00 {
            let len = usize::from(u16::from_be_bytes([buf[i + 2], buf[i + 3]]));
            if (7..=buf.len() - i).contains(&len) {
                let frame = &buf[i..i + len];
                if let Ok(sdi) = decode_send_data_indication(frame)
                    && let Ok(share) = decode_share_control(sdi)
                    && let ShareControlPdu::ServerDemandActive(demand) = share.pdu
                {
                    return extract_caps(&demand.pdu.capability_sets);
                }
            }
        }
        i += 1;
    }
    (None, Vec::new())
}

/// Read the server's selected security protocol from the recorded pre-TLS
/// negotiation response, as a human label. `None` if the confirm is absent or the
/// server rejected negotiation.
fn parse_selected_protocol(buf: &[u8]) -> Option<String> {
    let mut i = 0usize;
    while i + 4 <= buf.len() {
        if buf[i] == 0x03 && buf[i + 1] == 0x00 {
            let len = usize::from(u16::from_be_bytes([buf[i + 2], buf[i + 3]]));
            if (7..=buf.len() - i).contains(&len)
                && let Ok(confirm) =
                    ironrdp_core::decode::<X224<ConnectionConfirm>>(&buf[i..i + len])
            {
                return match confirm.0 {
                    ConnectionConfirm::Response { protocol, .. } => Some(security_label(protocol)),
                    ConnectionConfirm::Failure { .. } => None,
                };
            }
        }
        i += 1;
    }
    None
}

/// Human label for a selected security protocol.
fn security_label(protocol: SecurityProtocol) -> String {
    if protocol.contains(SecurityProtocol::HYBRID_EX) {
        "CredSSP/NLA (HYBRID_EX)".to_owned()
    } else if protocol.contains(SecurityProtocol::HYBRID) {
        "CredSSP/NLA".to_owned()
    } else if protocol.contains(SecurityProtocol::SSL) {
        "TLS".to_owned()
    } else {
        "Standard RDP".to_owned()
    }
}

/// Pull color depth and bitmap codecs out of the Demand Active capability sets.
fn extract_caps(caps: &[CapabilitySet]) -> (Option<u16>, Vec<String>) {
    let mut color_depth = None;
    let mut codecs = Vec::new();
    for cap in caps {
        match cap {
            CapabilitySet::Bitmap(bitmap) => color_depth = Some(bitmap.pref_bits_per_pix),
            CapabilitySet::BitmapCodecs(bitmap_codecs) => {
                for codec in &bitmap_codecs.0 {
                    let name = match codec.property {
                        CodecProperty::RemoteFx(_) => Some("RemoteFX"),
                        CodecProperty::ImageRemoteFx(_) => Some("RemoteFX (image)"),
                        CodecProperty::NsCodec(_) => Some("NSCodec"),
                        _ => None,
                    };
                    if let Some(name) = name {
                        codecs.push(name.to_owned());
                    }
                }
            }
            _ => {}
        }
    }
    (color_depth, codecs)
}

/// Human label for a negotiated bulk-compression type.
fn compression_label(compression: CompressionType) -> String {
    match compression {
        CompressionType::K8 => "8K",
        CompressionType::K64 => "64K",
        CompressionType::Rdp6 => "RDP6",
        CompressionType::Rdp61 => "RDP6.1",
    }
    .to_owned()
}

/// Assemble the observed-capability snapshot from a completed connection and the
/// recorded activation stream.
fn observed_from(
    connection_result: &ConnectionResult,
    security: String,
    log: &[u8],
) -> ObservedCapabilities {
    let (color_depth, codecs) = parse_demand_active(log);
    let channels = connection_result
        .static_channels
        .values()
        .filter_map(|channel| channel.channel_name().as_str().map(str::to_owned))
        .collect();

    ObservedCapabilities {
        security,
        channels,
        compression: connection_result.compression_type.map(compression_label),
        color_depth,
        codecs,
    }
}

/// Server destination with optional port (default 3389).
#[derive(Debug, Clone)]
pub struct Destination {
    pub name: String,
    pub port: u16,
}

impl Destination {
    pub fn addr_string(&self) -> String {
        format!("{}:{}", self.name, self.port)
    }
}

impl std::str::FromStr for Destination {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        const RDP_DEFAULT_PORT: u16 = 3389;

        // Try as a full socket address first (handles IPv6 with port)
        if let Ok(sock_addr) = s.parse::<std::net::SocketAddr>() {
            return Ok(Self {
                name: sock_addr.ip().to_string(),
                port: sock_addr.port(),
            });
        }

        // Try host:port split
        if let Some((host, port_str)) = s.rsplit_once(':')
            && let Ok(port) = port_str.parse::<u16>()
        {
            return Ok(Self {
                name: host.to_owned(),
                port,
            });
        }

        // Bare hostname or IP
        Ok(Self {
            name: s.to_owned(),
            port: RDP_DEFAULT_PORT,
        })
    }
}

impl From<&Destination> for ironrdp_connector::ServerName {
    fn from(dest: &Destination) -> Self {
        Self::new(&dest.name)
    }
}

/// Build a `connector::Config` from the given parameters.
#[expect(
    deprecated,
    reason = "Config::enable_audio_playback is still a field of the struct, and audio_playback_mode beside it decides"
)]
pub(crate) fn build_connector_config(
    username: Option<&str>,
    password: Option<&str>,
    no_auth: bool,
    no_nla: bool,
    width: u16,
    height: u16,
) -> connector::Config {
    let credentials = match (username, password) {
        (Some(user), Some(pass)) => Credentials::UsernamePassword {
            username: user.to_owned(),
            password: pass.to_owned(),
        },
        _ => Credentials::UsernamePassword {
            username: String::new(),
            password: String::new(),
        },
    };

    let (enable_tls, enable_credssp) = if no_auth || no_nla {
        (true, false)
    } else {
        (true, true)
    };

    connector::Config {
        credentials,
        domain: None,
        enable_tls,
        enable_credssp,
        enable_standard_rdp_security: false,
        keyboard_type: ironrdp_pdu::gcc::KeyboardType::IBM_ENHANCED,
        keyboard_subtype: 0,
        keyboard_layout: 0,
        keyboard_functional_keys_count: 12,
        connection_type: ironrdp_pdu::gcc::ConnectionType::Lan,
        ime_file_name: String::new(),
        dig_product_id: String::new(),
        desktop_size: DesktopSize { width, height },
        // Connector 0.12 made these settings. Left unset they send what 0.11 sent:
        // Zero physical size, orientation from the desktop size, no extended monitor
        // data, and RDP 5+ without relative mouse input.
        desktop_physical_size: None,
        desktop_orientation: None,
        device_scale_factor: None,
        monitor_extended_layout: None,
        relative_mouse_input: false,
        monitor_layout: None,
        desktop_scale_factor: 0,
        bitmap: Some(connector::BitmapConfig {
            color_depth: 32,
            lossy_compression: true,
            codecs: client_codecs_capabilities(&[]).expect("default codecs"),
            // rdpdo paints what the graphics pipeline and the bitmap updates carry, and
            // has no renderer for drawing orders.
            drawing_orders: false,
        }),
        client_build: 0,
        client_name: hostname(),
        client_dir: "C:\\Windows\\System32\\mstscax.dll".to_owned(),
        platform: MajorPlatformType::UNIX,
        hardware_id: None,
        license_cache: None,
        enable_server_pointer: true,
        autologon: no_auth,
        enable_audio_playback: true,
        // Connector 0.13 and 0.14 made these settings. They send what 0.12 sent: Audio
        // played on the client through one device, the time zone rules of
        // `timezone_info`, and RDP 5+ in the core data.
        audio_playback_mode: Some(connector::AudioPlaybackMode::Client),
        redirect_multiple_audio_devices: false,
        dynamic_time_zone: None,
        rdp_version: ironrdp_pdu::gcc::RdpVersion::V5_PLUS,
        enable_audio_capture: false,
        request_data: None,
        pointer_software_rendering: false,
        multitransport_flags: None,
        compression_type: None,
        performance_flags: PerformanceFlags::default(),
        timezone_info: TimezoneInfo::default(),
        alternate_shell: String::new(),
        work_dir: String::new(),
        remote_application_mode: false,
        rail_support_level: RailSupportLevel::empty(),
        // MS-RDPEGFX 1.5.1 has an EGFX client set this, and gnome-remote-desktop closes
        // the connection of a client that doesn't. build_connector always registers the
        // EGFX client, and the connector answers the network characteristics detection
        // that MS-RDPBCGR 2.2.1.3.2 requires along with it. lamco-rdp-server ignores it.
        support_dyn_vc_gfx_protocol: true,
    }
}

/// Assemble the static-channel stack (drdynvc with EGFX + display control,
/// cliprdr, rdpsnd) onto a connector, returning the connector plus the shared
/// backend states the session reads from.
fn build_connector(
    connector_config: connector::Config,
    client_addr: std::net::SocketAddr,
    gfx_handler: HeadlessGfxHandler,
    h264_decoder: Option<Box<dyn H264Decoder>>,
) -> (
    connector::ClientConnector,
    Arc<Mutex<ClipboardState>>,
    Arc<Mutex<AudioState>>,
) {
    let drdynvc = DrdynvcClient::new()
        .with_dynamic_channel(DisplayControlClient::new(|_| Ok(Vec::new())))
        .with_dynamic_channel(ironrdp_egfx::client::GraphicsPipelineClient::new(
            Box::new(gfx_handler),
            h264_decoder,
        ));

    let clipboard_backend = ClipboardBackend::new();
    let clipboard_state = clipboard_backend.state();
    let cliprdr = CliprdrClient::new(Box::new(clipboard_backend));

    let audio_backend = AudioCaptureBackend::new();
    let audio_state = audio_backend.state();
    let rdpsnd = ironrdp_rdpsnd::client::Rdpsnd::new(Box::new(audio_backend));

    // A Windows host sends nothing on RDPSND unless the client also advertises the RDPDR
    // static channel (MS-RDPEA, product behavior note <1> on section 2.1), so audio capture
    // from a Windows desktop got no wave packets at all. RDPDR is joined with no devices: it
    // redirects nothing.
    let rdpdr = ironrdp_rdpdr::Rdpdr::new(
        Box::new(ironrdp_rdpdr::NoopRdpdrBackend),
        "rdpdo".to_owned(),
    );

    let connector = connector::ClientConnector::new(connector_config, client_addr)
        .with_static_channel(drdynvc)
        .with_static_channel(cliprdr)
        .with_static_channel(rdpsnd)
        .with_static_channel(rdpdr);

    (connector, clipboard_state, audio_state)
}

/// Establish a headless RDP connection.
pub(crate) async fn connect_headless(
    dest: &Destination,
    connector_config: connector::Config,
    cert_policy: CertPolicy,
) -> Result<ConnectResult> {
    let addr = dest.addr_string();

    let stream = TcpStream::connect(&addr)
        .await
        .with_context(|| format!("TCP connect to {addr}"))?;

    let client_addr = stream.local_addr().context("local socket address")?;

    // Record the pre-TLS negotiation so the server's *selected* security protocol
    // can be read back, rather than assuming the one we requested.
    let nego_log = Arc::new(Mutex::new(Vec::new()));
    let nego_recording = Arc::new(AtomicBool::new(true));
    let nego_stream = RecordingStream {
        inner: stream,
        log: Arc::clone(&nego_log),
        recording: Arc::clone(&nego_recording),
    };
    let mut framed = ironrdp_tokio::TokioFramed::new(nego_stream);

    let credssp_requested = connector_config.enable_credssp;
    let width = connector_config.desktop_size.width;
    let height = connector_config.desktop_size.height;

    // The handler advertises AVC420 only when this loads.
    let h264_decoder = load_h264_decoder();
    let gfx_handler = HeadlessGfxHandler::new(width, height, h264_decoder.is_some());
    let h264_decoder = h264_decoder.map(|decoder| {
        Box::new(TimedH264Decoder {
            decoder,
            clock: gfx_handler.decoder_clock(),
        }) as Box<dyn H264Decoder>
    });
    let egfx_framebuffer = gfx_handler.framebuffer();
    let egfx_has_content = gfx_handler.has_content();
    let egfx_negotiated = gfx_handler.negotiated();
    let egfx_caps = gfx_handler.egfx_caps();
    let egfx_frame_count = gfx_handler.frame_counter();
    let gfx_trace = gfx_handler.trace();

    let (mut connector, clipboard_state, audio_state) =
        build_connector(connector_config, client_addr, gfx_handler, h264_decoder);

    // Phase 1: X.224 negotiation
    info!("Starting X.224 negotiation");
    let should_upgrade = ironrdp_tokio::connect_begin(&mut framed, &mut connector).await?;

    // The negotiation response is now captured; read back the protocol the server
    // actually selected (it may differ from what we requested).
    nego_recording.store(false, Ordering::Relaxed);
    let security = {
        let log = nego_log.lock().expect("nego log mutex poisoned");
        parse_selected_protocol(&log).unwrap_or_else(|| {
            if credssp_requested {
                "CredSSP/NLA".to_owned()
            } else {
                "TLS".to_owned()
            }
        })
    };

    // Phase 2: TLS upgrade
    debug!("TLS upgrade");
    let (initial_stream, leftover) = framed.into_inner();
    let known = crate::known_certs::KnownCertificates::of_user();
    let (tls_stream, tls_cert) =
        crate::cert::upgrade_checked(initial_stream, dest, cert_policy, known.as_ref()).await?;

    let upgraded = ironrdp_tokio::mark_as_upgraded(should_upgrade, &mut connector);

    // Record server-to-client bytes through the activation phase so the Server
    // Demand Active capability sets can be recovered afterward.
    let record_log = Arc::new(Mutex::new(Vec::new()));
    let recording = Arc::new(AtomicBool::new(true));
    let recorded = RecordingStream {
        inner: tls_stream,
        log: Arc::clone(&record_log),
        recording: Arc::clone(&recording),
    };
    let erased: Box<dyn AsyncReadWrite + Unpin + Send + Sync> = Box::new(recorded);
    let mut upgraded_framed = ironrdp_tokio::TokioFramed::new_with_leftover(erased, leftover);

    // Phase 3: CredSSP (if NLA) + remaining connection sequence
    let server_public_key = ironrdp_tls::extract_tls_server_public_key(&tls_cert)
        .ok_or_else(|| connector::general_err!("unable to extract TLS server public key"))?;

    let connection_result = ironrdp_tokio::connect_finalize(
        upgraded,
        connector,
        &mut upgraded_framed,
        &mut ReqwestNetworkClient::new(),
        dest.into(),
        server_public_key.to_owned(),
        None,
    )
    .await?
    .into_connected()?;

    info!(
        width = connection_result.desktop_size.width,
        height = connection_result.desktop_size.height,
        "Connected"
    );

    // The activation phase is done; stop recording and recover the Demand Active
    // capabilities the connector parsed and dropped.
    recording.store(false, Ordering::Relaxed);
    let observed = {
        let log = record_log.lock().expect("record log mutex poisoned");
        observed_from(&connection_result, security, &log)
    };

    Ok(ConnectResult {
        connection_result,
        framed: upgraded_framed,
        egfx_framebuffer,
        egfx_has_content,
        egfx_negotiated,
        egfx_caps,
        egfx_frame_count,
        gfx_trace,
        clipboard_state,
        audio_state,
        observed,
    })
}

// ============================================================================
// H.264 Decoder Loading
// ============================================================================

/// Default filename of the Cisco `OpenH264` shared library for this platform.
#[cfg(windows)]
const OPENH264_LIB_NAME: &str = "openh264.dll";
#[cfg(target_os = "macos")]
const OPENH264_LIB_NAME: &str = "libopenh264.dylib";
#[cfg(not(any(windows, target_os = "macos")))]
const OPENH264_LIB_NAME: &str = "libopenh264.so";

/// System search paths for the Cisco `OpenH264` shared library, per platform.
#[cfg(target_os = "linux")]
const OPENH264_SEARCH_PATHS: &[&str] = &[
    "/usr/lib/x86_64-linux-gnu/libopenh264.so",
    "/usr/lib/x86_64-linux-gnu/libopenh264.so.8",
    "/usr/lib/x86_64-linux-gnu/libopenh264.so.2.6.0",
    "/usr/lib64/libopenh264.so",
    "/usr/lib/libopenh264.so",
];
/// Homebrew on Apple Silicon installs under `/opt/homebrew`.
#[cfg(target_os = "macos")]
const OPENH264_SEARCH_PATHS: &[&str] = &["/opt/homebrew/lib/libopenh264.dylib"];
/// On Windows the library is found next to the executable or via the DLL search
/// order; a bare name also covers the working directory.
#[cfg(windows)]
const OPENH264_SEARCH_PATHS: &[&str] = &["openh264.dll"];
#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
const OPENH264_SEARCH_PATHS: &[&str] = &[];

/// Try to load an H.264 decoder.
///
/// Search order: the `OPENH264_LIBRARY_PATH` override, then the library next to our
/// own executable, then the per-platform system search paths. Each candidate is
/// loaded through `try_load_h264`. Returns `None` when none is found, in which case
/// AVC420 is not advertised and the server picks another codec.
fn load_h264_decoder() -> Option<Box<dyn H264Decoder>> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(path) = std::env::var("OPENH264_LIBRARY_PATH") {
        candidates.push(PathBuf::from(path));
    } else {
        if let Some(dir) = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
        {
            candidates.push(dir.join(OPENH264_LIB_NAME));
        }
        candidates.extend(OPENH264_SEARCH_PATHS.iter().map(PathBuf::from));
    }

    let mut found_but_failed = false;
    for path in &candidates {
        match try_load_h264(path) {
            LoadOutcome::Loaded(decoder) => return Some(decoder),
            LoadOutcome::Failed => found_but_failed = true,
            LoadOutcome::Missing => {}
        }
    }

    if found_but_failed {
        warn!(
            "H.264 decode unavailable: an OpenH264 library was found but failed to load (run with --verbose for the error)"
        );
    } else {
        warn!(
            "H.264 decode unavailable: OpenH264 library not found (place {OPENH264_LIB_NAME} next to the executable or set OPENH264_LIBRARY_PATH)"
        );
    }
    None
}

/// Outcome of attempting to load one `OpenH264` candidate path.
enum LoadOutcome {
    Loaded(Box<dyn H264Decoder>),
    /// A library file was present but neither loader tier could use it.
    Failed,
    /// No usable library at this path.
    Missing,
}

/// Load an H.264 decoder from one path, with a two-tier fallback: the upstream
/// hash-verified Cisco loader first, then unchecked loading for distro-repackaged
/// libraries.
fn try_load_h264(path: &Path) -> LoadOutcome {
    // A directory-qualified path that does not exist cannot load, so skip it. A bare
    // filename is left to the OS library search path (System32 and PATH on Windows,
    // the loader cache on Linux), so it is attempted even when it is not present in
    // the working directory.
    let names_dir = path
        .parent()
        .is_some_and(|parent| !parent.as_os_str().is_empty());
    let file_present = path.exists();
    if names_dir && !file_present {
        return LoadOutcome::Missing;
    }

    match Bt709H264Decoder::load_verified(path) {
        Ok(decoder) => {
            info!(path = %path.display(), "H.264 decode enabled (Cisco verified binary)");
            return LoadOutcome::Loaded(Box::new(decoder));
        }
        Err(e) => {
            debug!(path = %path.display(), error = %e, "Hash-verified load failed, trying unchecked");
        }
    }

    match Bt709H264Decoder::load_unchecked(path) {
        Ok(decoder) => {
            info!(path = %path.display(), "H.264 decode enabled (system library)");
            LoadOutcome::Loaded(Box::new(decoder))
        }
        Err(e) => {
            debug!(path = %path.display(), error = %e, "System library load failed");
            if file_present {
                LoadOutcome::Failed
            } else {
                LoadOutcome::Missing
            }
        }
    }
}

/// H.264 decoder that converts to RGB the way MS-RDPEGFX 3.3.8.3.1 requires.
///
/// AVC420 carries full-range BT.709, but `openh264`'s `write_rgba8` assumes
/// limited-range BT.601, which shifted every capture (green about 16 low on a
/// blue desktop) and skewed pixel assertions. The upstream `OpenH264Decoder` had the
/// same fault until `IronRDP` #1923 (`ironrdp-egfx` 0.4.0), but it only loads Cisco's
/// hash-verified binary, so both loader tiers keep using this decoder.
struct Bt709H264Decoder {
    decoder: openh264::decoder::Decoder,
    annex_b_buf: Vec<u8>,
}

impl Bt709H264Decoder {
    /// Load Cisco's binary, verified against its published SHA256 hashes.
    fn load_verified(library_path: &Path) -> Result<Self> {
        let api = openh264::OpenH264API::from_blob_path(library_path)
            .map_err(|e| anyhow::anyhow!("failed to load OpenH264: {e}"))?;
        Self::with_api(api)
    }

    /// # Safety rationale
    ///
    /// `from_blob_path_unchecked` loads the shared library without SHA256
    /// verification against known Cisco binaries. Distro-packaged libopenh264
    /// (Debian, Fedora) may be stripped or patched, changing the hash; we trust
    /// system-installed copies.
    #[expect(
        unsafe_code,
        reason = "from_blob_path_unchecked skips hash check for distro libraries"
    )]
    fn load_unchecked(library_path: &Path) -> Result<Self> {
        let api = unsafe { openh264::OpenH264API::from_blob_path_unchecked(library_path) }
            .map_err(|e| anyhow::anyhow!("failed to load OpenH264: {e}"))?;
        Self::with_api(api)
    }

    fn with_api(api: openh264::OpenH264API) -> Result<Self> {
        let decoder = openh264::decoder::Decoder::with_api_config(
            api,
            openh264::decoder::DecoderConfig::default(),
        )
        .map_err(|e| anyhow::anyhow!("failed to create decoder: {e}"))?;

        Ok(Self {
            decoder,
            annex_b_buf: Vec::new(),
        })
    }

    /// Convert AVC format (4-byte BE length prefix) to Annex B (start codes).
    ///
    /// RDP sends H.264 NAL units with 4-byte big-endian length prefixes (AVC format).
    /// `OpenH264` expects Annex B format (0x00000001 start code before each NAL).
    fn avc_to_annex_b(&mut self, data: &[u8]) {
        self.annex_b_buf.clear();
        let mut offset = 0;
        while offset + 4 <= data.len() {
            let nal_len = u32::from_be_bytes([
                data[offset],
                data[offset + 1],
                data[offset + 2],
                data[offset + 3],
            ]) as usize;
            offset += 4;
            let end = offset.saturating_add(nal_len);
            if end > data.len() {
                break;
            }
            self.annex_b_buf
                .extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
            self.annex_b_buf.extend_from_slice(&data[offset..end]);
            offset = end;
        }
    }
}

impl Bt709H264Decoder {
    /// The picture `data` carries. Servers send Annex B (start codes) or AVC
    /// format (4-byte length prefixes), and `OpenH264` reads only Annex B. The
    /// picture is the one for this call's data, which AVC444 relies on: it
    /// pairs each view with the sub-stream it passed in.
    fn decode_picture(&mut self, data: &[u8]) -> DecoderResult<openh264::decoder::DecodedYUV<'_>> {
        let is_annex_b = data.len() >= 4
            && data[0] == 0x00
            && data[1] == 0x00
            && (data[2] == 0x01 || (data[2] == 0x00 && data.len() >= 5 && data[3] == 0x01));

        if is_annex_b {
            self.annex_b_buf.clear();
            self.annex_b_buf.extend_from_slice(data);
        } else {
            self.avc_to_annex_b(data);
        }

        self.decoder
            .decode(&self.annex_b_buf)
            .map_err(|e| DecoderError::new("OpenH264 decode failed", e))?
            .ok_or_else(|| DecoderError::msg("OpenH264 returned no picture"))
    }
}

impl H264Decoder for Bt709H264Decoder {
    fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
        let yuv = self.decode_picture(data)?;

        let (width, height) = openh264::formats::YUVSource::dimensions(&yuv);
        let (y_stride, u_stride, v_stride) = openh264::formats::YUVSource::strides(&yuv);
        #[expect(
            clippy::as_conversions,
            clippy::cast_possible_truncation,
            reason = "H.264 frame dimensions and plane strides fit in u32"
        )]
        let [w32, h32, y_stride, u_stride, v_stride] = [
            width as u32,
            height as u32,
            y_stride as u32,
            u_stride as u32,
            v_stride as u32,
        ];

        let rgba_stride = w32
            .checked_mul(4)
            .ok_or_else(|| DecoderError::msg("frame dimensions overflow"))?;
        let rgba_size = width
            .checked_mul(height)
            .and_then(|s| s.checked_mul(4))
            .ok_or_else(|| DecoderError::msg("frame dimensions overflow"))?;
        let mut rgba = vec![0u8; rgba_size];

        // Real plane strides: openh264 pads planes to the macroblock grid.
        let planar = yuv::YuvPlanarImage {
            y_plane: yuv.y(),
            y_stride,
            u_plane: yuv.u(),
            u_stride,
            v_plane: yuv.v(),
            v_stride,
            width: w32,
            height: h32,
        };
        yuv::yuv420_to_rgba(
            &planar,
            &mut rgba,
            rgba_stride,
            yuv::YuvRange::Full,
            yuv::YuvStandardMatrix::Bt709,
        )
        .map_err(|e| DecoderError::new("failed to convert YUV420 to RGBA", e))?;

        Ok(DecodedFrame::new(rgba, w32, h32))
    }

    /// The planes as decoded, for ironrdp-egfx to convert with MS-RDPEGFX
    /// 3.3.8.3.1's matrix and, for AVC444 and `AVC444v2`, to recombine the two
    /// views of a frame into 4:4:4.
    fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        let yuv = self.decode_picture(data)?;

        let (width, height) = openh264::formats::YUVSource::dimensions(&yuv);
        let (y_stride, u_stride, v_stride) = openh264::formats::YUVSource::strides(&yuv);
        let (Ok(width), Ok(height)) = (u16::try_from(width), u16::try_from(height)) else {
            return Err(DecoderError::msg(
                "OpenH264 picture dimensions exceed 65535",
            ));
        };
        if u_stride != v_stride {
            return Err(DecoderError::msg(
                "OpenH264 chroma planes have different strides",
            ));
        }
        Yuv420Frame::new(
            width,
            height,
            yuv.y().to_vec(),
            y_stride,
            yuv.u().to_vec(),
            yuv.v().to_vec(),
            u_stride,
        )
    }

    fn supports_yuv420(&self) -> bool {
        true
    }

    fn reset(&mut self) {
        // OpenH264 handles SPS/PPS reset transparently on next I-frame.
        // In libloading mode we don't have the library path to recreate,
        // so reusing the existing decoder state is correct.
    }
}

/// Adds the time each decode takes to a clock the graphics handler reads, so a
/// picture's region can carry the time its decoder spent.
///
/// Every method of the trait is forwarded. One left to its default would answer for
/// this wrapper and not for the decoder inside it.
struct TimedH264Decoder {
    decoder: Box<dyn H264Decoder>,
    clock: crate::gfx_trace::DecoderClock,
}

impl H264Decoder for TimedH264Decoder {
    fn decode(&mut self, data: &[u8]) -> DecoderResult<DecodedFrame> {
        let started = std::time::Instant::now();
        let decoded = self.decoder.decode(data);
        self.clock.add(started.elapsed());
        decoded
    }

    fn submit(&mut self, data: &[u8]) -> DecoderResult<DecodeStatus> {
        let started = std::time::Instant::now();
        let status = self.decoder.submit(data);
        self.clock.add(started.elapsed());
        status
    }

    fn poll_decoded(&mut self) -> Option<DecoderResult<DecodedPicture>> {
        self.decoder.poll_decoded()
    }

    fn flush(&mut self) {
        self.decoder.flush();
    }

    fn decode_yuv420(&mut self, data: &[u8]) -> DecoderResult<Yuv420Frame> {
        let started = std::time::Instant::now();
        let decoded = self.decoder.decode_yuv420(data);
        self.clock.add(started.elapsed());
        decoded
    }

    fn decode_yuv420_into(&mut self, data: &[u8], out: &mut Yuv420Frame) -> DecoderResult<()> {
        let started = std::time::Instant::now();
        let decoded = self.decoder.decode_yuv420_into(data, out);
        self.clock.add(started.elapsed());
        decoded
    }

    fn supports_yuv420(&self) -> bool {
        self.decoder.supports_yuv420()
    }

    fn submit_returns_yuv420(&self) -> bool {
        self.decoder.submit_returns_yuv420()
    }

    fn wait_until_ready(&mut self) -> bool {
        self.decoder.wait_until_ready()
    }

    fn reset(&mut self) {
        self.decoder.reset();
    }

    fn discard_pending(&mut self) {
        self.decoder.discard_pending();
    }
}

fn hostname() -> String {
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .or_else(|_| std::fs::read_to_string("/etc/hostname").map(|s| s.trim().to_owned()))
        .unwrap_or_else(|_| "rdpdo".to_owned())
}
