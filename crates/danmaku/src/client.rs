//! Core danmaku client implementation.
//!
//! The [`DanmakuRecorder`] manages WebSocket connections, heartbeats,
//! message processing, and XML output for recording live stream chat.

use std::fs;
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
#[cfg(not(target_os = "android"))]
use rustls_platform_verifier::BuilderVerifierExt;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::time::{Instant, interval, interval_at, sleep_until};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
#[cfg(not(target_os = "android"))]
use tokio_tungstenite::Connector;
use tokio_tungstenite::connect_async_tls_with_config;
use tracing::{debug, error, info, warn};

use crate::error::{DanmakuError, Result};
use crate::message::DanmakuEvent;
use crate::output::xml::{XmlWriter, XmlWriterConfig};
use crate::protocols::{
    ConnectionInfo, ConnectionTransport, DEFAULT_WS_PONG_TIMEOUT, DecodeResult, HeartbeatData,
    Platform, PlatformContext, RecordingDecodeResult, RegistrationData, create_platform,
};

/// Default upper bound for room metadata resolution, single-endpoint TCP/WebSocket
/// connect & handshake, registration writes, and single HTTP poll requests.
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum time [`RecorderHandle::stop`] waits for the background task to flush and exit.
const STOP_TIMEOUT: Duration = Duration::from_secs(3);

const DEFAULT_RECONNECT_DELAY: Duration = Duration::from_secs(30);
const MAX_WS_MESSAGE_SIZE: usize = 16 * 1024 * 1024;
const MAX_WS_FRAME_SIZE: usize = 4 * 1024 * 1024;

/// Configuration for the danmaku recorder.
#[derive(Debug, Clone)]
pub struct RecorderConfig {
    /// The live stream URL.
    pub url: String,
    /// Output file path template.
    pub output_file: PathBuf,
    /// Platform-specific context.
    pub context: PlatformContext,
    /// Whether to save raw message data.
    pub save_raw: bool,
    /// Whether to save detailed info.
    pub save_detail: bool,
    /// Trusted XML fragment to embed in the finished recording.
    pub xml_preview: Option<&'static [u8]>,
    /// Optional live tee: every decoded event is also `send` to this broadcast channel
    /// (best effort — no subscribers or a full ring just drops the copy). Used by the
    /// web UI's live preview to overlay danmaku; never affects the XML recording.
    pub live_tx: Option<broadcast::Sender<DanmakuEvent>>,
    /// Per-endpoint connect/handshake/poll/write timeout.
    pub connect_timeout: Duration,
    /// Optional inbound read timeout override (falls back to platform `HeartbeatConfig`).
    pub read_timeout: Option<Duration>,
    /// Optional WebSocket `Ping` interval override (falls back to platform `HeartbeatConfig`).
    pub ws_ping_interval: Option<Duration>,
    /// Optional WebSocket `Pong` timeout override (falls back to platform `HeartbeatConfig`).
    pub ws_pong_timeout: Option<Duration>,
    /// Delay before reconnecting after a connection failure.
    pub reconnect_delay: Duration,
}

impl RecorderConfig {
    /// Create a new recorder config.
    pub fn new(url: impl Into<String>, output_file: impl AsRef<Path>) -> Self {
        Self {
            url: url.into(),
            output_file: output_file.as_ref().to_path_buf(),
            context: PlatformContext::new(),
            save_raw: false,
            save_detail: false,
            xml_preview: None,
            live_tx: None,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            read_timeout: None,
            ws_ping_interval: None,
            ws_pong_timeout: None,
            reconnect_delay: DEFAULT_RECONNECT_DELAY,
        }
    }

    /// Also broadcast every decoded event to `tx` (see [`RecorderConfig::live_tx`]).
    pub fn with_live_tx(mut self, tx: broadcast::Sender<DanmakuEvent>) -> Self {
        self.live_tx = Some(tx);
        self
    }

    /// Set the platform context.
    pub fn with_context(mut self, context: PlatformContext) -> Self {
        self.context = context;
        self
    }

    /// Enable raw data saving.
    pub fn with_raw(mut self, save_raw: bool) -> Self {
        self.save_raw = save_raw;
        self
    }

    /// Enable detailed info saving.
    pub fn with_detail(mut self, save_detail: bool) -> Self {
        self.save_detail = save_detail;
        self
    }

    /// Embed the browser preview in each finished XML file.
    pub fn with_xml_preview(mut self, xml_preview: Option<&'static [u8]>) -> Self {
        self.xml_preview = xml_preview;
        self
    }

    /// Override the per-endpoint connect/handshake/poll/write timeout.
    pub fn with_connect_timeout(mut self, connect_timeout: Duration) -> Self {
        self.connect_timeout = connect_timeout;
        self
    }

    /// Override the inbound read timeout.
    pub fn with_read_timeout(mut self, read_timeout: Duration) -> Self {
        self.read_timeout = Some(read_timeout);
        self
    }

    /// Override WebSocket `Ping` / `Pong` liveness intervals.
    pub fn with_ws_ping(mut self, interval: Duration, pong_timeout: Duration) -> Self {
        self.ws_ping_interval = Some(interval);
        self.ws_pong_timeout = Some(pong_timeout);
        self
    }

    /// Override the reconnect backoff delay.
    pub fn with_reconnect_delay(mut self, reconnect_delay: Duration) -> Self {
        self.reconnect_delay = reconnect_delay;
        self
    }
}

/// Commands that can be sent to the recorder.
#[derive(Debug)]
enum RecorderCommand {
    /// Save current file and optionally rename.
    Rolling {
        new_file_name: Option<PathBuf>,
        done: oneshot::Sender<Result<bool>>,
    },
    /// Stop recording.
    Stop,
}

/// Handle for controlling a running recorder.
#[derive(Clone)]
pub struct RecorderHandle {
    cmd_tx: mpsc::Sender<RecorderCommand>,
    stop_tx: watch::Sender<bool>,
    done_rx: watch::Receiver<bool>,
}

impl RecorderHandle {
    /// Stop the recorder and wait (bounded) for output finalization.
    pub async fn stop(&self) -> Result<()> {
        let _ = self.stop_tx.send(true);
        let _ = self.cmd_tx.try_send(RecorderCommand::Stop);
        let mut done_rx = self.done_rx.clone();
        let _ = tokio::time::timeout(STOP_TIMEOUT, done_rx.wait_for(|done| *done)).await;
        Ok(())
    }

    /// Save current recording and optionally rename the file.
    pub async fn rolling(&self, new_file_name: Option<PathBuf>) -> Result<bool> {
        self.enqueue_rolling(new_file_name).await
    }

    /// Enqueue a rolling command immediately when channel capacity allows and return
    /// a future that resolves once the XML rotation completes.
    pub fn enqueue_rolling(
        &self,
        new_file_name: Option<PathBuf>,
    ) -> impl Future<Output = Result<bool>> + Send + 'static {
        let (done, rx) = oneshot::channel();
        let command = RecorderCommand::Rolling {
            new_file_name,
            done,
        };
        let send_state = match self.cmd_tx.try_send(command) {
            Ok(()) => Ok(None),
            Err(mpsc::error::TrySendError::Full(cmd)) => Ok(Some((self.cmd_tx.clone(), cmd))),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(DanmakuError::ChannelSend),
        };
        async move {
            if let Some((cmd_tx, cmd)) = send_state? {
                cmd_tx
                    .send(cmd)
                    .await
                    .map_err(|_| DanmakuError::ChannelSend)?;
            }
            rx.await.map_err(|_| DanmakuError::ChannelSend)?
        }
    }
}

/// Danmaku recorder that manages the recording lifecycle.
pub struct DanmakuRecorder {
    config: RecorderConfig,
    platform: Arc<dyn Platform>,
}

impl DanmakuRecorder {
    /// Create a new recorder for the given URL.
    pub fn new(config: RecorderConfig) -> Result<Self> {
        let platform = create_platform(&config.url)?;
        Ok(Self::with_platform(config, Arc::from(platform)))
    }

    /// Create a new recorder with an explicit platform implementation.
    pub fn with_platform(config: RecorderConfig, platform: Arc<dyn Platform>) -> Self {
        Self { config, platform }
    }

    /// Tee one decoded event to the live broadcast, if configured. `send` never waits:
    /// with no receivers the copy is dropped, with a full ring the oldest is overwritten.
    fn emit_live(&self, event: &DanmakuEvent) {
        if let Some(tx) = &self.config.live_tx {
            let _ = tx.send(event.clone());
        }
    }

    /// Catch malformed input that would otherwise terminate the recorder task.
    fn decode_message_guarded(&self, data: &[u8]) -> Result<RecordingDecodeResult> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.platform.decode_recording_message(
                data,
                self.config.save_detail,
                self.config.save_raw,
            )
        }))
        .unwrap_or_else(|_| {
            error!(
                "{}: decoder panicked on a {}-byte message, skipping it",
                self.platform.name(),
                data.len()
            );
            Err(DanmakuError::Decode("decoder panicked".to_string()))
        })
    }

    fn write_decoded(&self, result: RecordingDecodeResult, writer: &mut XmlWriter) -> DecodeResult {
        let RecordingDecodeResult {
            mut decoded,
            notifications,
        } = result;
        for event in decoded.events.drain(..) {
            self.emit_live(&event);
            if let Err(e) = writer.write_event(&event) {
                warn!("Failed to write event: {}", e);
            }
        }
        for notification in notifications {
            if let Some(event) = &notification.event {
                self.emit_live(event);
            }
            if let Err(e) = writer.write_bilibili_notification(&notification) {
                warn!("Failed to write event: {}", e);
            }
        }
        decoded
    }

    /// Start recording in a background task.
    ///
    /// Returns a handle that can be used to control the recorder.
    pub fn start(self) -> RecorderHandle {
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (stop_tx, stop_rx) = watch::channel(false);
        let (done_tx, done_rx) = watch::channel(false);

        let handle = RecorderHandle {
            cmd_tx,
            stop_tx: stop_tx.clone(),
            done_rx,
        };

        tokio::spawn(async move {
            if let Err(e) = self.run(cmd_rx, stop_rx).await {
                error!("Recorder error: {}", e);
            }
            let _ = done_tx.send(true);
        });

        handle
    }

    /// Run the recorder loop.
    async fn run(
        self,
        mut cmd_rx: mpsc::Receiver<RecorderCommand>,
        mut stop_rx: watch::Receiver<bool>,
    ) -> Result<()> {
        let platform_name = self.platform.name();
        info!(
            "Starting danmaku recording for {} - {}",
            platform_name, self.config.url
        );

        // Create XML writer
        let xml_config = XmlWriterConfig {
            save_raw: self.config.save_raw,
            save_detail: self.config.save_detail,
            xml_preview: self.config.xml_preview,
            save_interval: if self.config.save_raw { 300 } else { 10 },
        };

        let output_path = format_output_path(&self.config.output_file);
        let mut xml_writer = XmlWriter::new(&output_path, xml_config.clone())?;

        // Retain polling continuations across temporary connection failures.
        let mut polling_context = self.config.context.clone();
        loop {
            if stop_requested(&stop_rx) {
                break;
            }

            let result = if is_polling_url(&self.config.url) {
                self.poll_and_run(
                    &mut cmd_rx,
                    &mut stop_rx,
                    &mut xml_writer,
                    &xml_config,
                    &mut polling_context,
                )
                .await
            } else {
                self.connect_and_run(&mut cmd_rx, &mut stop_rx, &mut xml_writer, &xml_config)
                    .await
            };
            match result {
                Ok(()) | Err(DanmakuError::Stopped) => break,
                Err(e) => {
                    warn!(
                        "{}: Connection error: {}. Reconnecting in {:?}...",
                        platform_name, e, self.config.reconnect_delay
                    );

                    let mut reconnect_sleep =
                        Box::pin(tokio::time::sleep(self.config.reconnect_delay));
                    let mut stop_now = false;
                    loop {
                        tokio::select! {
                            biased;
                            _ = stop_rx.changed() => {
                                if stop_requested(&stop_rx) {
                                    stop_now = true;
                                    break;
                                }
                            }
                            Some(command) = cmd_rx.recv() => {
                                if handle_command(command, &self.config.output_file, &mut xml_writer, &xml_config)? {
                                    stop_now = true;
                                    break;
                                }
                            }
                            _ = &mut reconnect_sleep => break,
                        }

                        if stop_requested(&stop_rx) {
                            stop_now = true;
                            break;
                        }
                    }
                    if stop_now {
                        break;
                    }
                }
            }
        }

        // Drain any Rolling commands queued right before stopping so final segment
        // rotation is never lost.
        while let Ok(command) = cmd_rx.try_recv() {
            if handle_command(
                command,
                &self.config.output_file,
                &mut xml_writer,
                &xml_config,
            )? {
                break;
            }
        }

        // Finish XML file
        let has_messages = xml_writer.has_messages();
        let final_path = xml_writer.finish()?;
        if !has_messages {
            let _ = fs::remove_file(&final_path);
        }
        info!(
            "{}: Recording finished. Output: {:?}",
            platform_name, final_path
        );

        Ok(())
    }

    /// Connect to WebSocket and process messages.
    async fn poll_and_run(
        &self,
        cmd_rx: &mut mpsc::Receiver<RecorderCommand>,
        stop_rx: &mut watch::Receiver<bool>,
        xml_writer: &mut XmlWriter,
        xml_config: &XmlWriterConfig,
        context: &mut PlatformContext,
    ) -> Result<()> {
        let platform_name = self.platform.name();
        let conn_info = run_with_control(
            with_timeout(
                self.config.connect_timeout,
                "polling connection setup timed out",
                self.platform.get_connection_info(&self.config.url, context),
            ),
            cmd_rx,
            stop_rx,
            &self.config.output_file,
            xml_writer,
            xml_config,
        )
        .await?;
        let continuation = conn_info
            .ws_url
            .strip_prefix("poll://youtube?continuation=")
            .ok_or_else(|| DanmakuError::Decode("Invalid polling connection info".to_string()))?;
        context
            .extra
            .insert("continuation".to_string(), continuation.to_string());

        let mut ticker = interval(self.platform.poll_interval());
        info!("{}: Started polling danmaku", platform_name);

        loop {
            tokio::select! {
                _ = stop_rx.changed() => {
                    if stop_requested(stop_rx) {
                        return Err(DanmakuError::Stopped);
                    }
                }

                Some(command) = cmd_rx.recv() => {
                    if handle_command(command, &self.config.output_file, xml_writer, xml_config)? {
                        return Err(DanmakuError::Stopped);
                    }
                }

                _ = ticker.tick() => {
                    let events = run_with_control(
                        with_timeout(
                            self.config.connect_timeout,
                            "polling danmaku messages timed out",
                            self.platform.poll_messages(&self.config.url, context),
                        ),
                        cmd_rx,
                        stop_rx,
                        &self.config.output_file,
                        xml_writer,
                        xml_config,
                    ).await?;
                    for event in events {
                        self.emit_live(&event);
                        if let Err(e) = xml_writer.write_event(&event) {
                            warn!("Failed to write event: {}", e);
                        }
                    }
                }
            }
        }
    }

    /// Connect to WebSocket and process messages.
    async fn connect_and_run(
        &self,
        cmd_rx: &mut mpsc::Receiver<RecorderCommand>,
        stop_rx: &mut watch::Receiver<bool>,
        xml_writer: &mut XmlWriter,
        xml_config: &XmlWriterConfig,
    ) -> Result<()> {
        let platform_name = self.platform.name();

        // Get connection info
        let conn_info = run_with_control(
            with_timeout(
                self.config.connect_timeout,
                "danmaku connection setup timed out",
                self.platform
                    .get_connection_info(&self.config.url, &self.config.context),
            ),
            cmd_rx,
            stop_rx,
            &self.config.output_file,
            xml_writer,
            xml_config,
        )
        .await?;

        match conn_info.transport {
            ConnectionTransport::WebSocket => {
                self.run_websocket_connection(
                    conn_info,
                    cmd_rx,
                    stop_rx,
                    xml_writer,
                    xml_config,
                    platform_name,
                )
                .await
            }
            ConnectionTransport::Tcp => {
                self.run_tcp_connection(
                    conn_info,
                    cmd_rx,
                    stop_rx,
                    xml_writer,
                    xml_config,
                    platform_name,
                )
                .await
            }
        }
    }

    async fn run_websocket_connection(
        &self,
        conn_info: ConnectionInfo,
        cmd_rx: &mut mpsc::Receiver<RecorderCommand>,
        stop_rx: &mut watch::Receiver<bool>,
        xml_writer: &mut XmlWriter,
        xml_config: &XmlWriterConfig,
        platform_name: &str,
    ) -> Result<()> {
        debug!("{}: Connecting to {}", platform_name, conn_info.ws_url);

        // Connect
        let ws_stream = run_with_control(
            connect_websocket(&conn_info, platform_name, self.config.connect_timeout),
            cmd_rx,
            stop_rx,
            &self.config.output_file,
            xml_writer,
            xml_config,
        )
        .await?;
        let (mut ws_sink, mut ws_stream) = ws_stream.split();

        info!("{}: Connected to WebSocket", platform_name);

        let write_timeout = self.config.connect_timeout;

        // Send registration data
        for reg_data in &conn_info.registration_data {
            let msg = match reg_data {
                RegistrationData::Text(text) => Message::Text(text.clone().into()),
                RegistrationData::Binary(data) => Message::Binary(data.clone().into()),
            };
            run_with_control(
                with_timeout(
                    write_timeout,
                    "WebSocket registration write timed out",
                    async { Ok(ws_sink.send(msg).await?) },
                ),
                cmd_rx,
                stop_rx,
                &self.config.output_file,
                xml_writer,
                xml_config,
            )
            .await?;
        }

        // Get heartbeat and liveness config
        let heartbeat_config = self.platform.heartbeat_config();
        let read_timeout = self.config.read_timeout.or(heartbeat_config.read_timeout);
        let ws_ping_interval = self
            .config
            .ws_ping_interval
            .or(heartbeat_config.ws_ping_interval);
        let ws_pong_timeout = self
            .config
            .ws_pong_timeout
            .or(heartbeat_config.ws_pong_timeout)
            .unwrap_or(DEFAULT_WS_PONG_TIMEOUT);

        let mut ws_ping_ticker =
            ws_ping_interval.map(|period| interval_at(Instant::now() + period, period));
        let mut last_inbound = Instant::now();
        let mut pong_deadline: Option<Instant> = None;

        // Create heartbeat receiver
        let mut heartbeat_rx = if let Some(ref hb_data) = heartbeat_config.data {
            let hb_data = hb_data.clone();
            let interval_duration = heartbeat_config.interval;
            let (hb_tx, hb_rx) = mpsc::channel::<Message>(1);

            tokio::spawn(async move {
                let mut ticker = interval(interval_duration);
                loop {
                    ticker.tick().await;
                    let msg = match &hb_data {
                        HeartbeatData::Text(text) => Message::Text(text.clone().into()),
                        HeartbeatData::Binary(data) => Message::Binary(data.clone().into()),
                    };
                    if hb_tx.send(msg).await.is_err() {
                        break;
                    }
                }
            });

            Some(hb_rx)
        } else {
            None
        };

        let mut consecutive_decode_errors = 0u64;

        // Main message loop
        loop {
            tokio::select! {
                // Check stop signal
                _ = stop_rx.changed() => {
                    if stop_requested(stop_rx) {
                        return Err(DanmakuError::Stopped);
                    }
                }

                // Handle application heartbeat
                hb_msg = async {
                    match heartbeat_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => futures::future::pending().await,
                    }
                } => {
                    if let Some(msg) = hb_msg {
                        run_with_control(
                            with_timeout(
                                write_timeout,
                                "WebSocket heartbeat write timed out",
                                async { Ok(ws_sink.send(msg).await?) },
                            ),
                            cmd_rx,
                            stop_rx,
                            &self.config.output_file,
                            xml_writer,
                            xml_config,
                        )
                        .await?;
                    }
                }

                // Active WebSocket Ping liveness probe
                _ = async {
                    match ws_ping_ticker.as_mut() {
                        Some(ticker) => {
                            ticker.tick().await;
                        }
                        None => futures::future::pending().await,
                    }
                } => {
                    run_with_control(
                        with_timeout(
                            write_timeout,
                            "WebSocket ping write timed out",
                            async { Ok(ws_sink.send(Message::Ping(Default::default())).await?) },
                        ),
                        cmd_rx,
                        stop_rx,
                        &self.config.output_file,
                        xml_writer,
                        xml_config,
                    )
                    .await?;
                    if pong_deadline.is_none() {
                        pong_deadline = Some(Instant::now() + ws_pong_timeout);
                    }
                }

                // Verify WebSocket Pong arrives within ws_pong_timeout
                _ = async {
                    match pong_deadline {
                        Some(deadline) => sleep_until(deadline).await,
                        None => futures::future::pending().await,
                    }
                } => {
                    warn!(
                        "{}: WebSocket Pong timeout ({:?}) elapsed; closing half-open connection",
                        platform_name, ws_pong_timeout
                    );
                    return Err(DanmakuError::Io(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "WebSocket Pong liveness check timed out",
                    )));
                }

                // Enforce inbound read timeout
                _ = async {
                    match read_timeout {
                        Some(timeout) => sleep_until(last_inbound + timeout).await,
                        None => futures::future::pending().await,
                    }
                } => {
                    warn!(
                        "{}: WebSocket read timeout ({:?}) elapsed without inbound frames; reconnecting",
                        platform_name,
                        read_timeout.unwrap_or_default()
                    );
                    return Err(DanmakuError::Io(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "WebSocket inbound read timed out",
                    )));
                }

                // Handle recorder commands
                Some(command) = cmd_rx.recv() => {
                    if handle_command(command, &self.config.output_file, xml_writer, xml_config)? {
                        return Err(DanmakuError::Stopped);
                    }
                }

                // Handle WebSocket message
                ws_msg = ws_stream.next() => {
                    match ws_msg {
                        Some(Ok(msg)) => {
                            last_inbound = Instant::now();
                            let data: &[u8] = match &msg {
                                Message::Text(text) => text.as_str().as_bytes(),
                                Message::Binary(data) => data.as_ref(),
                                Message::Ping(data) => {
                                    let pong_payload = data.clone();
                                    run_with_control(
                                        with_timeout(
                                            write_timeout,
                                            "WebSocket pong write timed out",
                                            async { Ok(ws_sink.send(Message::Pong(pong_payload)).await?) },
                                        ),
                                        cmd_rx,
                                        stop_rx,
                                        &self.config.output_file,
                                        xml_writer,
                                        xml_config,
                                    )
                                    .await?;
                                    continue;
                                }
                                Message::Pong(_) => {
                                    pong_deadline = None;
                                    continue;
                                }
                                Message::Close(_) => {
                                    return Err(DanmakuError::ConnectionClosed);
                                }
                                _ => continue,
                            };

                            // Decode message
                            match self.decode_message_guarded(data) {
                                Ok(result) => {
                                    consecutive_decode_errors = 0;
                                    let result = self.write_decoded(result, xml_writer);

                                    // Send ack if needed
                                    if let Some(ack) = result.ack {
                                        let ack_msg = if result.ack_is_text {
                                            let text = String::from_utf8(ack)
                                                .map_err(|e| DanmakuError::Decode(e.to_string()))?;
                                            Message::Text(text.into())
                                        } else {
                                            Message::Binary(ack.into())
                                        };
                                        run_with_control(
                                            with_timeout(
                                                write_timeout,
                                                "WebSocket ack write timed out",
                                                async { Ok(ws_sink.send(ack_msg).await?) },
                                            ),
                                            cmd_rx,
                                            stop_rx,
                                            &self.config.output_file,
                                            xml_writer,
                                            xml_config,
                                        )
                                        .await?;
                                    }
                                }
                                Err(e) => {
                                    if self.platform.should_disconnect_on_decode_error(&e) {
                                        warn!(
                                            platform = platform_name,
                                            error = %e,
                                            "Fatal danmaku protocol error; disconnecting to reconnect"
                                        );
                                        return Err(e);
                                    }
                                    consecutive_decode_errors += 1;
                                    if consecutive_decode_errors == 1
                                        || consecutive_decode_errors.is_multiple_of(100)
                                    {
                                        warn!(
                                            platform = platform_name,
                                            consecutive_decode_errors,
                                            error = %e,
                                            "Danmaku decode error"
                                        );
                                    } else {
                                        debug!("{}: Decode error: {}", platform_name, e);
                                    }
                                }
                            }
                        }
                        Some(Err(e)) => {
                            return Err(DanmakuError::WebSocket(e));
                        }
                        None => {
                            return Err(DanmakuError::ConnectionClosed);
                        }
                    }
                }
            }
        }
    }

    async fn run_tcp_connection(
        &self,
        conn_info: ConnectionInfo,
        cmd_rx: &mut mpsc::Receiver<RecorderCommand>,
        stop_rx: &mut watch::Receiver<bool>,
        xml_writer: &mut XmlWriter,
        xml_config: &XmlWriterConfig,
        platform_name: &str,
    ) -> Result<()> {
        debug!("{}: Connecting to {}", platform_name, conn_info.ws_url);

        let mut tcp_stream = run_with_control(
            connect_tcp(&conn_info, platform_name, self.config.connect_timeout),
            cmd_rx,
            stop_rx,
            &self.config.output_file,
            xml_writer,
            xml_config,
        )
        .await?;
        info!("{}: Connected to TCP danmaku endpoint", platform_name);

        let write_timeout = self.config.connect_timeout;

        for reg_data in &conn_info.registration_data {
            let bytes = match reg_data {
                RegistrationData::Text(text) => text.as_bytes(),
                RegistrationData::Binary(data) => data.as_slice(),
            };
            run_with_control(
                with_timeout(
                    write_timeout,
                    "TCP registration write timed out",
                    async { Ok(tcp_stream.write_all(bytes).await?) },
                ),
                cmd_rx,
                stop_rx,
                &self.config.output_file,
                xml_writer,
                xml_config,
            )
            .await?;
        }

        let heartbeat_config = self.platform.heartbeat_config();
        let read_timeout = self.config.read_timeout.or(heartbeat_config.read_timeout);
        let mut last_inbound = Instant::now();
        let mut heartbeat_rx = if let Some(ref hb_data) = heartbeat_config.data {
            let hb_data = hb_data.clone();
            let interval_duration = heartbeat_config.interval;
            let (hb_tx, hb_rx) = mpsc::channel::<Vec<u8>>(1);

            tokio::spawn(async move {
                let mut ticker = interval(interval_duration);
                loop {
                    ticker.tick().await;
                    let data = match &hb_data {
                        HeartbeatData::Text(text) => text.as_bytes().to_vec(),
                        HeartbeatData::Binary(data) => data.clone(),
                    };
                    if hb_tx.send(data).await.is_err() {
                        break;
                    }
                }
            });

            Some(hb_rx)
        } else {
            None
        };

        let (mut tcp_reader, mut tcp_writer) = tcp_stream.into_split();
        let mut frame_reader = TcpFrameReader::default();

        let mut consecutive_decode_errors = 0u64;
        loop {
            tokio::select! {
                _ = stop_rx.changed() => {
                    if stop_requested(stop_rx) {
                        return Err(DanmakuError::Stopped);
                    }
                }

                hb_data = async {
                    match heartbeat_rx.as_mut() {
                        Some(rx) => rx.recv().await,
                        None => futures::future::pending().await,
                    }
                } => {
                    if let Some(data) = hb_data {
                        run_with_control(
                            with_timeout(
                                write_timeout,
                                "TCP heartbeat write timed out",
                                async { Ok(tcp_writer.write_all(&data).await?) },
                            ),
                            cmd_rx,
                            stop_rx,
                            &self.config.output_file,
                            xml_writer,
                            xml_config,
                        )
                        .await?;
                    }
                }

                _ = async {
                    match read_timeout {
                        Some(timeout) => sleep_until(last_inbound + timeout).await,
                        None => futures::future::pending().await,
                    }
                } => {
                    warn!(
                        "{}: TCP read timeout ({:?}) elapsed without inbound frames; reconnecting",
                        platform_name,
                        read_timeout.unwrap_or_default()
                    );
                    return Err(DanmakuError::Io(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "TCP inbound read timed out",
                    )));
                }

                Some(command) = cmd_rx.recv() => {
                    if handle_command(command, &self.config.output_file, xml_writer, xml_config)? {
                        return Err(DanmakuError::Stopped);
                    }
                }

                frame = frame_reader.read_frame(&mut tcp_reader) => {
                    let frame = frame?;
                    last_inbound = Instant::now();
                    match self.decode_message_guarded(&frame) {
                        Ok(result) => {
                            consecutive_decode_errors = 0;
                            let result = self.write_decoded(result, xml_writer);

                            if let Some(ack) = result.ack {
                                run_with_control(
                                    with_timeout(
                                        write_timeout,
                                        "TCP ack write timed out",
                                        async { Ok(tcp_writer.write_all(&ack).await?) },
                                    ),
                                    cmd_rx,
                                    stop_rx,
                                    &self.config.output_file,
                                    xml_writer,
                                    xml_config,
                                )
                                .await?;
                            }
                        }
                        Err(e) => {
                            if self.platform.should_disconnect_on_decode_error(&e) {
                                warn!(
                                    platform = platform_name,
                                    error = %e,
                                    "Fatal danmaku TCP protocol error; disconnecting to reconnect"
                                );
                                return Err(e);
                            }
                            consecutive_decode_errors += 1;
                            if consecutive_decode_errors == 1
                                || consecutive_decode_errors.is_multiple_of(100)
                            {
                                warn!(
                                    platform = platform_name,
                                    consecutive_decode_errors,
                                    error = %e,
                                    "Danmaku decode error"
                                );
                            } else {
                                debug!("{}: Decode error: {}", platform_name, e);
                            }
                        }
                    }
                }
            }
        }
    }
}

async fn connect_tcp(
    conn_info: &ConnectionInfo,
    platform_name: &str,
    connect_timeout: Duration,
) -> Result<TcpStream> {
    let urls = std::iter::once(&conn_info.ws_url).chain(conn_info.fallback_ws_urls.iter());
    let mut last_error = None;

    for (index, tcp_url) in urls.enumerate() {
        let addr = parse_tcp_addr(tcp_url)?;
        debug!("{}: Connecting to {}", platform_name, tcp_url);

        match tokio::time::timeout(connect_timeout, TcpStream::connect(&addr)).await {
            Ok(Ok(stream)) => {
                if index > 0 {
                    warn!(
                        "{}: Primary TCP endpoint failed, fell back to {}",
                        platform_name, tcp_url
                    );
                }
                return Ok(stream);
            }
            Ok(Err(err)) => {
                warn!(
                    "{}: TCP connect to {} failed: {}",
                    platform_name, tcp_url, err
                );
                last_error = Some(err);
            }
            Err(_) => {
                let err = std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("TCP connect to {tcp_url} timed out"),
                );
                warn!(
                    "{}: TCP connect to {} timed out after {:?}",
                    platform_name, tcp_url, connect_timeout
                );
                last_error = Some(err);
            }
        }
    }

    Err(DanmakuError::Io(last_error.unwrap_or_else(|| {
        std::io::Error::other("no TCP endpoints configured")
    })))
}

fn parse_tcp_addr(url: &str) -> Result<String> {
    url.strip_prefix("tcp://")
        .filter(|addr| !addr.is_empty())
        .map(str::to_string)
        .ok_or_else(|| DanmakuError::Decode(format!("Invalid TCP endpoint: {url}")))
}

/// TCP 帧头：`u32 LE 长度 | u32 LE 长度 | u32 LE 类型`，长度不含自身的 4 字节。
const TCP_FRAME_HEADER_LEN: usize = 12;

/// 单帧长度上限。真实的斗鱼消息只有几百字节到几十 KB；长度字段是对端给的 u32，
/// 流一旦错位就是任意值，不能照着它缓冲/分配（最大可达 4 GiB）。
const MAX_TCP_FRAME_LEN: usize = 1 << 20;

/// 从 TCP 字节流中切出完整帧。
///
/// 读帧在 `select!` 里与心跳、命令分支竞争，随时可能被丢弃。`read_exact` 不是
/// 取消安全的：被抢先时已读进局部缓冲的半帧会丢失，之后的字节被当成帧头，整个
/// 流错位。这里把已读字节留在 `buf` 里，只在取消安全的 `read_buf` 上等待。
#[derive(Default)]
struct TcpFrameReader {
    buf: Vec<u8>,
}

impl TcpFrameReader {
    async fn read_frame<R: AsyncRead + Unpin>(&mut self, reader: &mut R) -> Result<Vec<u8>> {
        loop {
            if let Some(frame) = self.take_frame()? {
                return Ok(frame);
            }
            self.buf.reserve(8 * 1024);
            if reader.read_buf(&mut self.buf).await? == 0 {
                return Err(DanmakuError::ConnectionClosed);
            }
        }
    }

    /// 缓冲区里已有完整帧时取出它；帧还没收全时返回 `None`。
    fn take_frame(&mut self) -> Result<Option<Vec<u8>>> {
        if self.buf.len() < TCP_FRAME_HEADER_LEN {
            return Ok(None);
        }

        let length = u32::from_le_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]);
        let length = length as usize;
        if !(8..=MAX_TCP_FRAME_LEN).contains(&length) {
            return Err(DanmakuError::Decode(format!(
                "Invalid TCP frame length: {length}"
            )));
        }

        let total = 4 + length;
        if self.buf.len() < total {
            return Ok(None);
        }
        let rest = self.buf.split_off(total);
        Ok(Some(std::mem::replace(&mut self.buf, rest)))
    }
}

/// 是否应当停止录制。所有 [`RecorderHandle`] 都被丢弃（例如持有它的任务被 abort）
/// 后，`stop_rx.changed()` 每次都立即返回 `Err`，而 `borrow()` 仍是 `false`；
/// 只看 `borrow()` 会让 `select!` 循环在该分支上空转、永不让出线程。没有句柄就
/// 再也无法停止或滚动这个录制，按停止处理。
fn stop_requested(stop_rx: &watch::Receiver<bool>) -> bool {
    *stop_rx.borrow() || stop_rx.has_changed().is_err()
}

fn with_timeout<T>(
    timeout_duration: Duration,
    context: &'static str,
    operation: impl Future<Output = Result<T>>,
) -> impl Future<Output = Result<T>> {
    async move {
        match tokio::time::timeout(timeout_duration, operation).await {
            Ok(result) => result,
            Err(_) => Err(DanmakuError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                context,
            ))),
        }
    }
}

async fn run_with_control<T>(
    operation: impl Future<Output = Result<T>>,
    cmd_rx: &mut mpsc::Receiver<RecorderCommand>,
    stop_rx: &mut watch::Receiver<bool>,
    template: &Path,
    xml_writer: &mut XmlWriter,
    xml_config: &XmlWriterConfig,
) -> Result<T> {
    if stop_requested(stop_rx) {
        return Err(DanmakuError::Stopped);
    }
    tokio::pin!(operation);
    loop {
        tokio::select! {
            biased;
            _ = stop_rx.changed() => {
                if stop_requested(stop_rx) {
                    return Err(DanmakuError::Stopped);
                }
            }
            Some(command) = cmd_rx.recv() => {
                if handle_command(command, template, xml_writer, xml_config)? {
                    return Err(DanmakuError::Stopped);
                }
            }
            result = &mut operation => {
                return result;
            }
        }
    }
}

fn default_tls_crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

#[cfg(not(target_os = "android"))]
fn platform_tls_connector() -> Result<Connector> {
    let provider = default_tls_crypto_provider();
    let config = rustls::ClientConfig::builder_with_provider(provider.into())
        .with_safe_default_protocol_versions()
        .map_err(|e| DanmakuError::Decode(e.to_string()))?
        .with_platform_verifier()
        .map_err(|e| DanmakuError::Decode(e.to_string()))?
        .with_no_client_auth();
    Ok(Connector::Rustls(Arc::new(config)))
}

#[cfg(not(target_os = "android"))]
fn select_ws_tls_connector<F>(
    ws_url: &str,
    platform_name: &str,
    allow_default_tls_fallback: bool,
    build_platform_connector: F,
) -> Result<Option<Connector>>
where
    F: FnOnce() -> Result<Connector>,
{
    if !ws_url.starts_with("wss://") {
        return Ok(None);
    }
    match build_platform_connector() {
        Ok(connector) => Ok(Some(connector)),
        Err(err) if allow_default_tls_fallback => {
            warn!(
                "{}: Platform TLS verifier unavailable ({}), falling back to default rustls root verifier",
                platform_name, err
            );
            let _ = default_tls_crypto_provider().install_default();
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

async fn connect_websocket(
    conn_info: &ConnectionInfo,
    platform_name: &str,
    connect_timeout: Duration,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
> {
    let urls = std::iter::once(&conn_info.ws_url).chain(conn_info.fallback_ws_urls.iter());
    let mut last_error = None;
    let ws_config = WebSocketConfig::default()
        .max_message_size(Some(MAX_WS_MESSAGE_SIZE))
        .max_frame_size(Some(MAX_WS_FRAME_SIZE));

    for (index, ws_url) in urls.enumerate() {
        debug!("{}: Connecting to {}", platform_name, ws_url);

        let mut request = ws_url
            .as_str()
            .into_client_request()
            .map_err(|e| DanmakuError::Decode(e.to_string()))?;

        for (key, value) in conn_info.headers.iter() {
            request.headers_mut().insert(key.clone(), value.clone());
        }

        #[cfg(not(target_os = "android"))]
        let connector =
            select_ws_tls_connector(ws_url, platform_name, true, platform_tls_connector)?;
        #[cfg(target_os = "android")]
        let connector = {
            if ws_url.starts_with("wss://") {
                // Belt-and-suspenders on Android: let tokio-tungstenite use its
                // bundled `rustls-tls-webpki-roots` verifier and ensure the
                // default CryptoProvider is installed.
                let _ = default_tls_crypto_provider().install_default();
            }
            None
        };

        match tokio::time::timeout(
            connect_timeout,
            connect_async_tls_with_config(request, Some(ws_config), false, connector),
        )
        .await
        {
            Ok(Ok((ws_stream, _))) => {
                if index > 0 {
                    warn!(
                        "{}: Primary WebSocket failed, fell back to {}",
                        platform_name, ws_url
                    );
                }
                return Ok(ws_stream);
            }
            Ok(Err(err)) => {
                warn!(
                    "{}: WebSocket connect to {} failed: {}",
                    platform_name, ws_url, err
                );
                last_error = Some(err);
            }
            Err(_) => {
                let err = tokio_tungstenite::tungstenite::Error::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!("WebSocket connect/handshake to {ws_url} timed out"),
                ));
                warn!(
                    "{}: WebSocket connect to {} timed out after {:?}",
                    platform_name, ws_url, connect_timeout
                );
                last_error = Some(err);
            }
        }
    }

    Err(DanmakuError::WebSocket(last_error.unwrap_or_else(|| {
        tokio_tungstenite::tungstenite::Error::Io(std::io::Error::other(
            "no WebSocket endpoints configured",
        ))
    })))
}

fn is_polling_url(url: &str) -> bool {
    url.contains("youtube.com") || url.contains("youtu.be")
}

fn handle_command(
    command: RecorderCommand,
    template: &Path,
    xml_writer: &mut XmlWriter,
    xml_config: &XmlWriterConfig,
) -> Result<bool> {
    match command {
        RecorderCommand::Rolling {
            new_file_name,
            done,
        } => {
            let result = roll_writer(xml_writer, template, xml_config, new_file_name);
            let _ = done.send(result);
            Ok(false)
        }
        RecorderCommand::Stop => Ok(true),
    }
}

fn roll_writer(
    xml_writer: &mut XmlWriter,
    template: &Path,
    xml_config: &XmlWriterConfig,
    new_file_name: Option<PathBuf>,
) -> Result<bool> {
    let current_path = xml_writer.file_path().to_path_buf();
    xml_writer.finalize()?;
    let current_exists = current_path.exists();
    *xml_writer = XmlWriter::new(
        next_output_path(template, new_file_name.as_deref()),
        xml_config.clone(),
    )?;

    if !current_exists {
        return Ok(false);
    }

    if let Some(new_path) = new_file_name
        && !is_same_file(&current_path, &new_path)
    {
        if let Some(parent) = new_path.parent() {
            fs::create_dir_all(parent)?;
        }
        if new_path.exists() {
            fs::remove_file(&new_path)?;
        }
        fs::rename(current_path, new_path)?;
    }

    Ok(true)
}

/// `Path` 的相等比较保留开头的 `.`，`./x.xml` 和 `x.xml` 会被当成两个文件；
/// 这时 `roll_writer` 会把目标（其实就是当前文件）删掉，再改名就失败了。
fn is_same_file(a: &Path, b: &Path) -> bool {
    fn lexical(path: &Path) -> PathBuf {
        path.components()
            .filter(|component| !matches!(component, Component::CurDir))
            .collect()
    }

    if lexical(a) == lexical(b) {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn next_output_path(template: &Path, reserved: Option<&Path>) -> PathBuf {
    let is_taken = |candidate: &Path| {
        candidate.exists() || reserved.is_some_and(|res| is_same_file(candidate, res))
    };
    let output_path = format_output_path(template);
    if !is_taken(&output_path) {
        return output_path;
    }

    let parent = output_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_default();
    let stem = output_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "danmaku".to_string());

    for index in 1.. {
        let candidate = parent.join(format!("{stem}_{index}.xml"));
        if !is_taken(&candidate) {
            return candidate;
        }
    }

    unreachable!()
}

/// Format output path with timestamp substitution.
fn format_output_path(template: &Path) -> PathBuf {
    let now = chrono::Local::now();
    let path_str = template.to_string_lossy();

    // Replace strftime-like patterns
    let formatted = now.format(&path_str).to_string();

    PathBuf::from(formatted).with_extension("xml")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rolling_without_messages_renames_current_xml() {
        let dir = std::env::temp_dir().join(format!(
            "danmaku-roll-empty-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let template = dir.join("danmaku");
        let new_path = dir.join("segment.xml");
        let config = XmlWriterConfig::default();
        let mut writer = XmlWriter::new(format_output_path(&template), config.clone()).unwrap();
        let current_path = writer.file_path().to_path_buf();

        assert!(roll_writer(&mut writer, &template, &config, Some(new_path.clone())).unwrap());

        assert!(!current_path.exists());
        assert!(new_path.exists());
        let content = std::fs::read_to_string(&new_path).unwrap();
        // The recording origin is stored on the root element. Check the XML
        // structure rather than the old literal spelling of its opening tag.
        let mut reader = quick_xml::Reader::from_str(&content);
        let mut root_seen = false;
        let mut root_closed = false;
        loop {
            match reader.read_event().unwrap() {
                quick_xml::events::Event::Start(root) => {
                    assert_eq!(root.name().as_ref(), b"i");
                    assert!(!root_seen, "an empty segment must contain only its root");
                    let origin = root
                        .attributes()
                        .map(|attr| attr.unwrap())
                        .find(|attr| attr.key.as_ref() == b"recording_start_time_ms")
                        .expect("rolling preserves the XML clock origin");
                    assert!(origin.unescape_value().unwrap().parse::<i64>().unwrap() > 0);
                    root_seen = true;
                }
                quick_xml::events::Event::End(root) => {
                    assert_eq!(root.name().as_ref(), b"i");
                    root_closed = true;
                }
                quick_xml::events::Event::Eof => break,
                _ => {}
            }
        }
        assert!(root_seen && root_closed, "rolling finalizes the empty XML");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rolling_missing_current_xml_is_not_an_error() {
        let dir = std::env::temp_dir().join(format!(
            "danmaku-roll-missing-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let template = dir.join("danmaku");
        let new_path = dir.join("segment.xml");
        let config = XmlWriterConfig::default();
        let mut writer = XmlWriter::new(format_output_path(&template), config.clone()).unwrap();
        let current_path = writer.file_path().to_path_buf();
        std::fs::remove_file(&current_path).unwrap();

        assert!(roll_writer(&mut writer, &template, &config, Some(new_path.clone())).is_ok());

        assert!(!new_path.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn dot_prefixed_path_is_the_same_file() {
        assert!(is_same_file(Path::new("./x.xml"), Path::new("x.xml")));
        assert!(is_same_file(Path::new("x.xml"), Path::new("./x.xml")));
        assert!(is_same_file(Path::new("./a/x.xml"), Path::new("a/x.xml")));
        assert!(!is_same_file(Path::new("./x.xml"), Path::new("y.xml")));
        assert!(!is_same_file(Path::new("a/x.xml"), Path::new("b/x.xml")));
    }

    fn write_one_chat(writer: &mut XmlWriter) {
        let chat = crate::message::ChatMessage::new("hello".to_string()).with_name("user");
        writer.write_event(&DanmakuEvent::Chat(chat)).unwrap();
    }

    /// 视频分段路径带 `./`、当前 XML 路径不带时，分段不能把当前 XML 删掉。
    #[test]
    fn rolling_onto_dot_prefixed_current_path_keeps_the_xml() {
        // 相对路径才能复现：绝对路径中间的 `.` 在 `Path` 比较时本来就会被忽略
        let dir = PathBuf::from(format!(
            "danmaku-roll-dot-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let template = dir.join("danmaku");
        let config = XmlWriterConfig::default();
        let mut writer = XmlWriter::new(format_output_path(&template), config.clone()).unwrap();
        write_one_chat(&mut writer);
        let current_path = writer.file_path().to_path_buf();
        let dotted = Path::new(".").join(&current_path);
        assert_ne!(current_path, dotted);

        let rolled = roll_writer(&mut writer, &template, &config, Some(dotted.clone()));

        let content = std::fs::read_to_string(&current_path);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(rolled.unwrap());
        let content = content.unwrap();
        assert!(content.contains("hello"));
        assert!(content.trim_end().ends_with("</i>"));
    }

    #[test]
    fn rolling_onto_another_spelling_of_the_current_path_keeps_the_xml() {
        let dir = std::env::temp_dir().join(format!(
            "danmaku-roll-alias-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        let template = dir.join("danmaku");
        let config = XmlWriterConfig::default();
        let mut writer = XmlWriter::new(format_output_path(&template), config.clone()).unwrap();
        write_one_chat(&mut writer);
        let current_path = writer.file_path().to_path_buf();
        let alias = dir
            .join("sub")
            .join("..")
            .join(current_path.file_name().unwrap());

        assert!(roll_writer(&mut writer, &template, &config, Some(alias)).unwrap());

        let content = std::fs::read_to_string(&current_path).unwrap();
        assert!(content.contains("hello"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn rolling_replaces_a_different_existing_target() {
        let dir = std::env::temp_dir().join(format!(
            "danmaku-roll-replace-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let template = dir.join("danmaku");
        let new_path = dir.join("segment.xml");
        std::fs::write(&new_path, "stale").unwrap();
        let config = XmlWriterConfig::default();
        let mut writer = XmlWriter::new(format_output_path(&template), config.clone()).unwrap();
        write_one_chat(&mut writer);
        let current_path = writer.file_path().to_path_buf();

        assert!(roll_writer(&mut writer, &template, &config, Some(new_path.clone())).unwrap());

        assert!(!current_path.exists());
        let content = std::fs::read_to_string(&new_path).unwrap();
        assert!(content.contains("hello"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn test_format_output_path() {
        let template = PathBuf::from("/tmp/test_%Y%m%d");
        let result = format_output_path(&template);
        assert!(result.to_string_lossy().contains("/tmp/test_"));
        assert!(result.extension().map(|e| e == "xml").unwrap_or(false));
    }

    fn test_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "danmaku-{tag}-{}-{}",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    struct PendingPlatform {
        entered: Arc<tokio::sync::Notify>,
    }

    #[async_trait::async_trait]
    impl Platform for PendingPlatform {
        fn name(&self) -> &'static str {
            "Pending"
        }

        async fn get_connection_info(
            &self,
            _url: &str,
            _context: &PlatformContext,
        ) -> Result<ConnectionInfo> {
            self.entered.notify_one();
            futures::future::pending().await
        }

        fn heartbeat_config(&self) -> crate::protocols::HeartbeatConfig {
            crate::protocols::HeartbeatConfig::none()
        }

        fn decode_message(&self, _data: &[u8]) -> Result<DecodeResult> {
            Ok(DecodeResult::empty())
        }
    }

    #[tokio::test]
    async fn stop_cancels_pending_connection_setup_and_finalizes_output() {
        let dir = test_dir("pending-stop");
        let entered = Arc::new(tokio::sync::Notify::new());
        let recorder = DanmakuRecorder {
            config: RecorderConfig::new("https://example.invalid/room", dir.join("danmaku")),
            platform: Arc::new(PendingPlatform {
                entered: entered.clone(),
            }),
        };
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (stop_tx, stop_rx) = watch::channel(false);
        let recording = tokio::spawn(recorder.run(cmd_rx, stop_rx));
        entered.notified().await;
        stop_tx.send(true).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(1), recording)
                .await
                .unwrap()
                .unwrap()
                .is_ok()
        );
        assert!(!dir.join("danmaku.xml").exists());
        drop(cmd_tx);
        let _ = fs::remove_dir_all(dir);
    }

    struct FlakyPollingPlatform {
        attempts: std::sync::atomic::AtomicUsize,
    }

    #[async_trait::async_trait]
    impl Platform for FlakyPollingPlatform {
        fn name(&self) -> &'static str {
            "FlakyPolling"
        }

        async fn get_connection_info(
            &self,
            _url: &str,
            context: &PlatformContext,
        ) -> Result<ConnectionInfo> {
            let continuation = context
                .extra
                .get("continuation")
                .map_or("initial", String::as_str);
            Ok(ConnectionInfo::new(format!(
                "poll://youtube?continuation={continuation}"
            )))
        }

        fn heartbeat_config(&self) -> crate::protocols::HeartbeatConfig {
            crate::protocols::HeartbeatConfig::none()
        }

        fn decode_message(&self, _data: &[u8]) -> Result<DecodeResult> {
            Ok(DecodeResult::empty())
        }

        async fn poll_messages(
            &self,
            _url: &str,
            context: &mut PlatformContext,
        ) -> Result<Vec<DanmakuEvent>> {
            let attempt = self
                .attempts
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if attempt == 1 {
                return Err(DanmakuError::ConnectionClosed);
            }
            if attempt > 1 {
                assert_eq!(
                    context.extra.get("continuation").map(String::as_str),
                    Some("next")
                );
            }
            context
                .extra
                .insert("continuation".to_string(), "next".to_string());
            Ok(vec![DanmakuEvent::Chat(crate::message::ChatMessage::new(
                format!("message-{attempt}"),
            ))])
        }
    }

    #[tokio::test(start_paused = true)]
    async fn polling_reconnects_after_failure_without_losing_continuation() {
        let dir = test_dir("polling-reconnect");
        let (live_tx, mut live_rx) = broadcast::channel(16);
        let recorder = DanmakuRecorder {
            config: RecorderConfig::new("https://youtube.com/watch?v=test", dir.join("danmaku"))
                .with_live_tx(live_tx),
            platform: Arc::new(FlakyPollingPlatform {
                attempts: std::sync::atomic::AtomicUsize::new(0),
            }),
        };
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (stop_tx, stop_rx) = watch::channel(false);
        let recording = tokio::spawn(recorder.run(cmd_rx, stop_rx));
        for expected in ["message-0", "message-2"] {
            let event = tokio::time::timeout(Duration::from_secs(60), live_rx.recv())
                .await
                .unwrap()
                .unwrap();
            let DanmakuEvent::Chat(chat) = event else {
                panic!("expected chat")
            };
            assert_eq!(chat.content, expected);
        }
        stop_tx.send(true).unwrap();
        assert!(recording.await.unwrap().is_ok());
        let content = fs::read_to_string(dir.join("danmaku.xml")).unwrap();
        assert!(content.trim_end().ends_with("</i>"));
        drop(cmd_tx);
        let _ = fs::remove_dir_all(dir);
    }

    /// 连接总是失败的平台：录制器会一直停在 30s 重连等待里。
    struct UnreachablePlatform;

    #[async_trait::async_trait]
    impl Platform for UnreachablePlatform {
        fn name(&self) -> &'static str {
            "Unreachable"
        }

        async fn get_connection_info(
            &self,
            _url: &str,
            _context: &PlatformContext,
        ) -> Result<ConnectionInfo> {
            Err(DanmakuError::ConnectionClosed)
        }

        fn heartbeat_config(&self) -> crate::protocols::HeartbeatConfig {
            crate::protocols::HeartbeatConfig::none()
        }

        fn decode_message(&self, _data: &[u8]) -> Result<DecodeResult> {
            Ok(DecodeResult::empty())
        }
    }

    /// 所有 RecorderHandle 被丢弃（例如持有它的下载任务被 abort）后，
    /// `stop_rx.changed()` 每次都立即返回 Err。修复前只看 `borrow()`（仍为 false），
    /// `select!` 在这个分支上空转：任务永不让出工作线程、永不结束。
    #[test]
    fn dropping_every_handle_stops_the_recorder() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let dir = test_dir("handle-dropped");
        let recorder = DanmakuRecorder {
            config: RecorderConfig::new("https://example.invalid/room", dir.join("danmaku")),
            platform: Arc::new(UnreachablePlatform),
        };
        let (cmd_tx, cmd_rx) = mpsc::channel(16);
        let (stop_tx, stop_rx) = watch::channel(false);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        rt.spawn(async move {
            let result = recorder.run(cmd_rx, stop_rx).await;
            let _ = done_tx.send(result.is_ok());
        });

        // 等录制器进入重连等待，再丢掉全部句柄
        std::thread::sleep(Duration::from_millis(200));
        drop(cmd_tx);
        drop(stop_tx);

        let finished = done_rx.recv_timeout(Duration::from_secs(5));
        // 修复前任务在空转，不能等它让出线程
        rt.shutdown_background();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            finished,
            Ok(true),
            "recorder kept running after every handle was dropped"
        );
    }

    /// 斗鱼式 TCP 帧：`len | len | type | body`，len = 8 + body.len()（小端）。
    fn tcp_frame(body: &[u8]) -> Vec<u8> {
        let len = (8 + body.len()) as u32;
        let mut frame = Vec::new();
        frame.extend_from_slice(&len.to_le_bytes());
        frame.extend_from_slice(&len.to_le_bytes());
        frame.extend_from_slice(&690u32.to_le_bytes());
        frame.extend_from_slice(body);
        frame
    }

    #[tokio::test]
    async fn tcp_frame_reader_splits_coalesced_frames_and_survives_cancellation() {
        let (mut server, mut client) = tokio::io::duplex(1024);
        let first = tcp_frame(b"first-body");
        let second = tcp_frame(b"second");
        let mut reader = TcpFrameReader::default();

        // 半帧到达后读 future 被丢弃（模拟 select! 里其它分支抢先）
        server.write_all(&first[..15]).await.unwrap();
        let cancelled =
            tokio::time::timeout(Duration::from_millis(20), reader.read_frame(&mut client)).await;
        assert!(cancelled.is_err());

        // 剩余部分与下一帧粘在一起到达
        let mut rest = first[15..].to_vec();
        rest.extend_from_slice(&second);
        server.write_all(&rest).await.unwrap();
        assert_eq!(reader.read_frame(&mut client).await.unwrap(), first);
        assert_eq!(reader.read_frame(&mut client).await.unwrap(), second);

        drop(server);
        assert!(matches!(
            reader.read_frame(&mut client).await,
            Err(DanmakuError::ConnectionClosed)
        ));
    }

    #[test]
    fn tcp_frame_reader_rejects_bogus_lengths_without_buffering_them() {
        for length in [0u32, 7, u32::MAX] {
            let mut header = Vec::new();
            header.extend_from_slice(&length.to_le_bytes());
            header.extend_from_slice(&length.to_le_bytes());
            header.extend_from_slice(&690u32.to_le_bytes());
            let mut reader = TcpFrameReader { buf: header };
            assert!(
                matches!(reader.take_frame(), Err(DanmakuError::Decode(_))),
                "length {length} accepted"
            );
        }
    }

    /// 走 TCP 传输、心跳极频繁的平台；每帧解出一条正文为帧体的弹幕。
    struct TcpEchoPlatform {
        addr: String,
    }

    #[async_trait::async_trait]
    impl Platform for TcpEchoPlatform {
        fn name(&self) -> &'static str {
            "TcpEcho"
        }

        async fn get_connection_info(
            &self,
            _url: &str,
            _context: &PlatformContext,
        ) -> Result<ConnectionInfo> {
            Ok(ConnectionInfo::new(format!("tcp://{}", self.addr)).with_tcp_transport())
        }

        fn heartbeat_config(&self) -> crate::protocols::HeartbeatConfig {
            crate::protocols::HeartbeatConfig::binary(b"hb".to_vec(), Duration::from_millis(5))
        }

        fn decode_message(&self, data: &[u8]) -> Result<DecodeResult> {
            let body = String::from_utf8_lossy(&data[12..]).into_owned();
            Ok(DecodeResult::with_events(vec![DanmakuEvent::Chat(
                crate::message::ChatMessage::new(body),
            )]))
        }
    }

    /// 一帧分两次到达、中间心跳分支抢先完成时，读帧 future 被 `select!` 丢弃。
    /// 修复前用 `read_exact` 读进局部缓冲的半帧随之丢失，后续字节被当成帧头，
    /// 流整体错位（这里错位后的“长度”为 1，连接报错并进入 30s 重连）。
    #[tokio::test]
    async fn tcp_frame_split_across_heartbeats_is_not_lost() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let first_body = b"AA\x01\x00\x00\x00-first";
        let first = tcp_frame(first_body);
        let second = tcp_frame(b"second");
        let server = {
            let (first, second) = (first.clone(), second.clone());
            tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                // 帧头 + 2 字节正文先到，剩余部分在若干次心跳之后才到
                socket.write_all(&first[..14]).await.unwrap();
                tokio::time::sleep(Duration::from_millis(150)).await;
                socket.write_all(&first[14..]).await.unwrap();
                socket.write_all(&second).await.unwrap();
                // 保持连接直到测试结束
                tokio::time::sleep(Duration::from_secs(10)).await;
            })
        };

        let dir = test_dir("tcp-split");
        let (live_tx, mut live_rx) = broadcast::channel(16);
        let recorder = DanmakuRecorder {
            config: RecorderConfig::new("tcp-echo", dir.join("danmaku")).with_live_tx(live_tx),
            platform: Arc::new(TcpEchoPlatform { addr }),
        };
        let handle = recorder.start();

        let mut received = Vec::new();
        for _ in 0..2 {
            match tokio::time::timeout(Duration::from_secs(5), live_rx.recv()).await {
                Ok(Ok(DanmakuEvent::Chat(chat))) => received.push(chat.content),
                _ => break,
            }
        }

        handle.stop().await.unwrap();
        server.abort();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(
            received,
            vec![
                String::from_utf8(first_body.to_vec()).unwrap(),
                "second".to_string()
            ]
        );
    }

    struct StalledWsPlatform {
        ws_url: String,
        fallback_ws_urls: Vec<String>,
    }

    #[async_trait::async_trait]
    impl Platform for StalledWsPlatform {
        fn name(&self) -> &'static str {
            "StalledWs"
        }

        async fn get_connection_info(
            &self,
            _url: &str,
            _context: &PlatformContext,
        ) -> Result<ConnectionInfo> {
            Ok(ConnectionInfo::new(self.ws_url.clone())
                .with_fallback_ws_urls(self.fallback_ws_urls.clone()))
        }

        fn heartbeat_config(&self) -> crate::protocols::HeartbeatConfig {
            crate::protocols::HeartbeatConfig::none()
        }

        fn decode_message(&self, data: &[u8]) -> Result<DecodeResult> {
            let text = String::from_utf8_lossy(data).into_owned();
            Ok(DecodeResult::with_events(vec![DanmakuEvent::Chat(
                crate::message::ChatMessage::new(text),
            )]))
        }
    }

    /// TCP listener accepts connections and never replies to the WebSocket HTTP Upgrade
    /// handshake. `rolling()` and `stop()` must still complete within milliseconds and
    /// rotate the active XML file immediately instead of stalling on the handshake.
    #[tokio::test]
    async fn stalled_ws_handshake_listener_still_rolls_and_stops_within_milliseconds() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accepted = Arc::new(tokio::sync::Notify::new());
        let server_accepted = accepted.clone();
        let server = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            server_accepted.notify_one();
            // Hold the accepted TCP socket open without sending any HTTP/WS reply.
            tokio::time::sleep(Duration::from_secs(30)).await;
        });

        let dir = test_dir("stalled-ws-roll");
        let recorder = DanmakuRecorder::with_platform(
            RecorderConfig::new("https://example.invalid/ws", dir.join("danmaku")),
            Arc::new(StalledWsPlatform {
                ws_url: format!("ws://{addr}"),
                fallback_ws_urls: Vec::new(),
            }),
        );
        let handle = recorder.start();

        tokio::time::timeout(Duration::from_secs(2), accepted.notified())
            .await
            .expect("recorder should connect to the TCP listener");

        let seg1 = dir.join("seg1.xml");
        let seg2 = dir.join("seg2.xml");

        let start = std::time::Instant::now();
        assert!(handle.rolling(Some(seg1.clone())).await.unwrap());
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "first rolling stalled on WebSocket handshake: {:?}",
            start.elapsed()
        );
        assert!(seg1.exists(), "seg1.xml must be finalized on disk");
        assert!(
            fs::read_to_string(&seg1)
                .unwrap()
                .trim_end()
                .ends_with("</i>")
        );

        let start = std::time::Instant::now();
        assert!(handle.rolling(Some(seg2.clone())).await.unwrap());
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "second rolling stalled on WebSocket handshake: {:?}",
            start.elapsed()
        );
        assert!(seg2.exists(), "seg2.xml must be finalized on disk");
        assert!(
            fs::read_to_string(&seg2)
                .unwrap()
                .trim_end()
                .ends_with("</i>")
        );

        let stop_start = std::time::Instant::now();
        handle.stop().await.unwrap();
        assert!(
            stop_start.elapsed() < Duration::from_millis(500),
            "stop stalled on WebSocket handshake: {:?}",
            stop_start.elapsed()
        );
        assert!(
            !dir.join("danmaku.xml").exists(),
            "trailing empty XML should be cleaned up on stop"
        );

        server.abort();
        let _ = fs::remove_dir_all(dir);
    }

    /// Plain TCP listener accepts the connection and never sends any frames; `rolling()`
    /// and `stop()` must complete within milliseconds and rotate the output XML path.
    #[tokio::test]
    async fn stalled_tcp_listener_still_rolls_and_stops_within_milliseconds() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let accepted = Arc::new(tokio::sync::Notify::new());
        let server_accepted = accepted.clone();
        let server = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            server_accepted.notify_one();
            tokio::time::sleep(Duration::from_secs(30)).await;
        });

        let dir = test_dir("stalled-tcp-roll");
        let recorder = DanmakuRecorder::with_platform(
            RecorderConfig::new("tcp-stalled", dir.join("danmaku")),
            Arc::new(TcpEchoPlatform { addr }),
        );
        let handle = recorder.start();

        tokio::time::timeout(Duration::from_secs(2), accepted.notified())
            .await
            .expect("recorder should connect to the TCP listener");

        let seg1 = dir.join("tcp_seg1.xml");
        let start = std::time::Instant::now();
        assert!(handle.rolling(Some(seg1.clone())).await.unwrap());
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "rolling stalled on silent TCP peer: {:?}",
            start.elapsed()
        );
        assert!(seg1.exists());
        assert!(
            fs::read_to_string(&seg1)
                .unwrap()
                .trim_end()
                .ends_with("</i>")
        );

        let stop_start = std::time::Instant::now();
        handle.stop().await.unwrap();
        assert!(stop_start.elapsed() < Duration::from_millis(500));

        server.abort();
        let _ = fs::remove_dir_all(dir);
    }

    /// During the 30s reconnect backoff sleep, `rolling()` must still immediately rotate
    /// `xml_writer` to a new file and `stop()` must exit without waiting out the 30s timer.
    #[tokio::test]
    async fn rolling_and_stop_succeed_immediately_during_reconnect_backoff() {
        let dir = test_dir("backoff-roll");
        let recorder = DanmakuRecorder::with_platform(
            RecorderConfig::new("https://example.invalid/room", dir.join("danmaku")),
            Arc::new(UnreachablePlatform),
        );
        let handle = recorder.start();

        // Give the recorder a moment to hit `UnreachablePlatform` and enter 30s sleep.
        tokio::time::sleep(Duration::from_millis(30)).await;

        let seg1 = dir.join("backoff_seg1.xml");
        let seg2 = dir.join("backoff_seg2.xml");

        let start = std::time::Instant::now();
        assert!(handle.rolling(Some(seg1.clone())).await.unwrap());
        assert!(handle.rolling(Some(seg2.clone())).await.unwrap());
        assert!(start.elapsed() < Duration::from_millis(500));
        assert!(seg1.exists());
        assert!(seg2.exists());

        let stop_start = std::time::Instant::now();
        handle.stop().await.unwrap();
        assert!(stop_start.elapsed() < Duration::from_millis(500));

        let _ = fs::remove_dir_all(dir);
    }

    /// Bounded connect timeout allows a stalled WebSocket handshake on the primary endpoint
    /// to fail over to `fallback_ws_urls` instead of hanging forever.
    #[tokio::test]
    async fn stalled_primary_ws_handshake_times_out_and_falls_back_to_working_endpoint() {
        let stalled_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stalled_addr = stalled_listener.local_addr().unwrap();
        let stalled_server = tokio::spawn(async move {
            let (_socket, _) = stalled_listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
        });

        let fallback_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let fallback_addr = fallback_listener.local_addr().unwrap();
        let fallback_server = tokio::spawn(async move {
            let (socket, _) = fallback_listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            ws.send(Message::Text("from-fallback".into()))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(10)).await;
        });

        let dir = test_dir("ws-fallback-timeout");
        let (live_tx, mut live_rx) = broadcast::channel(16);
        let recorder = DanmakuRecorder::with_platform(
            RecorderConfig::new("https://example.invalid/ws", dir.join("danmaku"))
                .with_live_tx(live_tx)
                .with_connect_timeout(Duration::from_millis(80)),
            Arc::new(StalledWsPlatform {
                ws_url: format!("ws://{stalled_addr}"),
                fallback_ws_urls: vec![format!("ws://{fallback_addr}")],
            }),
        );
        let handle = recorder.start();

        let event = tokio::time::timeout(Duration::from_secs(2), live_rx.recv())
            .await
            .expect("stalled primary WS should time out and fall back")
            .unwrap();
        match event {
            DanmakuEvent::Chat(chat) => assert_eq!(chat.content, "from-fallback"),
            other => panic!("unexpected event: {other:?}"),
        }

        handle.stop().await.unwrap();
        stalled_server.abort();
        fallback_server.abort();
        let _ = fs::remove_dir_all(dir);
    }

    struct LocalWsPlatform {
        ws_url: String,
    }

    #[async_trait::async_trait]
    impl Platform for LocalWsPlatform {
        fn name(&self) -> &'static str {
            "LocalWs"
        }

        async fn get_connection_info(
            &self,
            _url: &str,
            _context: &PlatformContext,
        ) -> Result<ConnectionInfo> {
            Ok(ConnectionInfo::new(self.ws_url.clone()))
        }

        fn heartbeat_config(&self) -> crate::protocols::HeartbeatConfig {
            crate::protocols::HeartbeatConfig::none()
        }

        fn decode_message(&self, data: &[u8]) -> Result<DecodeResult> {
            let text =
                std::str::from_utf8(data).map_err(|e| DanmakuError::Decode(e.to_string()))?;
            Ok(DecodeResult::with_events(vec![DanmakuEvent::Chat(
                crate::message::ChatMessage::new(text.to_string()),
            )]))
        }
    }

    /// Delegate framing/decoding to real `Bilibili` while connecting to a local WS server.
    struct LocalBilibiliWsPlatform {
        ws_url: String,
        inner: crate::protocols::bilibili::Bilibili,
    }

    #[async_trait::async_trait]
    impl Platform for LocalBilibiliWsPlatform {
        fn name(&self) -> &'static str {
            self.inner.name()
        }

        async fn get_connection_info(
            &self,
            _url: &str,
            _context: &PlatformContext,
        ) -> Result<ConnectionInfo> {
            Ok(ConnectionInfo::new(self.ws_url.clone()))
        }

        fn heartbeat_config(&self) -> crate::protocols::HeartbeatConfig {
            self.inner.heartbeat_config()
        }

        fn should_disconnect_on_decode_error(&self, err: &DanmakuError) -> bool {
            self.inner.should_disconnect_on_decode_error(err)
        }

        fn decode_message(&self, msg: &[u8]) -> Result<DecodeResult> {
            self.inner.decode_message(msg)
        }

        fn decode_recording_message(
            &self,
            msg: &[u8],
            save_detail: bool,
            save_raw: bool,
        ) -> Result<RecordingDecodeResult> {
            self.inner
                .decode_recording_message(msg, save_detail, save_raw)
        }
    }

    #[tokio::test]
    async fn malformed_bilibili_frame_disconnects_and_reconnects_immediately() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let conn_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let conn_count_server = conn_count.clone();

        let server = tokio::spawn(async move {
            // Connection #1: send a malformed Bilibili frame (packet_len=8 < header_len=16),
            // then keep the socket open; the client MUST disconnect immediately on its own.
            let (socket1, _) = listener.accept().await.unwrap();
            conn_count_server.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut ws1 = tokio_tungstenite::accept_async(socket1).await.unwrap();
            let mut malformed =
                crate::protocols::bilibili::build_packet(br#"{"cmd":"DANMU_MSG"}"#, 5);
            malformed[0..4].copy_from_slice(&8u32.to_be_bytes());
            ws1.send(Message::Binary(malformed.into())).await.unwrap();
            let hold_bad_conn = tokio::spawn(async move {
                // Wait until client closes ws1
                while let Some(Ok(_)) = ws1.next().await {}
            });

            // Connection #2: send a valid Bilibili DANMU_MSG and keep reading WS frames.
            let (socket2, _) = listener.accept().await.unwrap();
            conn_count_server.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut ws2 = tokio_tungstenite::accept_async(socket2).await.unwrap();
            let valid_json = serde_json::json!({
                "cmd": "DANMU_MSG",
                "info": [
                    [0, 1, 25, 16777215, 0],
                    "recovered-after-malformed-frame",
                    [12345, "Tester"]
                ]
            })
            .to_string();
            let valid_pkt = crate::protocols::bilibili::build_packet(valid_json.as_bytes(), 5);
            ws2.send(Message::Binary(valid_pkt.into())).await.unwrap();
            let _ = hold_bad_conn.await;
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let dir = test_dir("bili-malformed-reconnect");
        let (live_tx, mut live_rx) = broadcast::channel(16);
        let recorder = DanmakuRecorder::with_platform(
            RecorderConfig::new("https://live.bilibili.com/1", dir.join("danmaku"))
                .with_live_tx(live_tx)
                .with_reconnect_delay(Duration::from_millis(25)),
            Arc::new(LocalBilibiliWsPlatform {
                ws_url: format!("ws://{addr}"),
                inner: crate::protocols::bilibili::Bilibili::new(),
            }),
        );
        let handle = recorder.start();

        let event = tokio::time::timeout(Duration::from_secs(3), live_rx.recv())
            .await
            .expect("recorder should disconnect on malformed Bilibili frame and reconnect")
            .unwrap();
        match event {
            DanmakuEvent::Chat(chat) => {
                assert_eq!(chat.content, "recovered-after-malformed-frame");
            }
            other => panic!("expected Chat event, got {other:?}"),
        }
        assert_eq!(conn_count.load(std::sync::atomic::Ordering::SeqCst), 2);

        handle.stop().await.unwrap();
        server.abort();
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn ws_unanswered_ping_heals_half_open_connection_and_reconnects() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            // Connection #1: send one message, then freeze without reading/replying Pong.
            let (socket1, _) = listener.accept().await.unwrap();
            let mut ws1 = tokio_tungstenite::accept_async(socket1).await.unwrap();
            ws1.send(Message::Text("before-half-open".into()))
                .await
                .unwrap();
            let _hold_frozen = tokio::spawn(async move {
                let _keep_alive = ws1;
                tokio::time::sleep(Duration::from_secs(10)).await;
            });

            // Connection #2: healthy server after client self-heals via Ping/Pong timeout.
            let (socket2, _) = listener.accept().await.unwrap();
            let mut ws2 = tokio_tungstenite::accept_async(socket2).await.unwrap();
            ws2.send(Message::Text("after-ws-ping-heal".into()))
                .await
                .unwrap();
            while ws2.next().await.is_some() {}
        });

        let dir = test_dir("ws-ping-heal");
        let (live_tx, mut live_rx) = broadcast::channel(16);
        let recorder = DanmakuRecorder::with_platform(
            RecorderConfig::new("https://example.invalid/ws", dir.join("danmaku"))
                .with_live_tx(live_tx)
                .with_ws_ping(Duration::from_millis(50), Duration::from_millis(60))
                .with_read_timeout(Duration::from_secs(10))
                .with_reconnect_delay(Duration::from_millis(25)),
            Arc::new(LocalWsPlatform {
                ws_url: format!("ws://{addr}"),
            }),
        );
        let handle = recorder.start();

        let mut received = Vec::new();
        for _ in 0..2 {
            let ev = tokio::time::timeout(Duration::from_secs(3), live_rx.recv())
                .await
                .expect("expected half-open WS connection to self-heal")
                .unwrap();
            if let DanmakuEvent::Chat(chat) = ev {
                received.push(chat.content);
            }
        }
        assert_eq!(received, vec!["before-half-open", "after-ws-ping-heal"]);

        handle.stop().await.unwrap();
        server.abort();
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn ws_answered_ping_keeps_quiet_connection_alive_past_read_timeout() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let conn_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let conn_count_server = conn_count.clone();

        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            conn_count_server.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();

            // Quiet room for ~220ms (> read_timeout=100ms), actively servicing WS Ping -> Pong!
            let deadline = Instant::now() + Duration::from_millis(220);
            loop {
                tokio::select! {
                    _ = sleep_until(deadline) => break,
                    msg = ws.next() => {
                        if let Some(Ok(Message::Ping(payload))) = msg {
                            ws.send(Message::Pong(payload)).await.unwrap();
                        }
                    }
                }
            }

            ws.send(Message::Text("still-same-connection".into()))
                .await
                .unwrap();
            while ws.next().await.is_some() {}
        });

        let dir = test_dir("ws-pong-keepalive");
        let (live_tx, mut live_rx) = broadcast::channel(16);
        let recorder = DanmakuRecorder::with_platform(
            RecorderConfig::new("https://example.invalid/ws", dir.join("danmaku"))
                .with_live_tx(live_tx)
                .with_ws_ping(Duration::from_millis(35), Duration::from_millis(80))
                .with_read_timeout(Duration::from_millis(100))
                .with_reconnect_delay(Duration::from_secs(5)),
            Arc::new(LocalWsPlatform {
                ws_url: format!("ws://{addr}"),
            }),
        );
        let handle = recorder.start();

        let ev = tokio::time::timeout(Duration::from_secs(2), live_rx.recv())
            .await
            .expect("quiet WS connection answering Pong must stay alive")
            .unwrap();
        match ev {
            DanmakuEvent::Chat(chat) => assert_eq!(chat.content, "still-same-connection"),
            other => panic!("expected Chat, got {other:?}"),
        }
        assert_eq!(
            conn_count.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "must not disconnect when Pong frames arrive within timeout"
        );

        handle.stop().await.unwrap();
        server.abort();
        let _ = fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn tcp_read_timeout_heals_silent_half_open_connection_and_reconnects() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();

        let server = tokio::spawn(async move {
            // Connection #1: send one frame, then stay silent past read_timeout.
            let (mut sock1, _) = listener.accept().await.unwrap();
            sock1
                .write_all(&tcp_frame(b"tcp-before-stall"))
                .await
                .unwrap();
            let _hold = tokio::spawn(async move {
                let mut drain = [0u8; 64];
                while sock1.read(&mut drain).await.unwrap_or(0) > 0 {}
            });

            // Connection #2: send recovery frame after read_timeout triggers reconnect.
            let (mut sock2, _) = listener.accept().await.unwrap();
            sock2
                .write_all(&tcp_frame(b"tcp-after-heal"))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let dir = test_dir("tcp-read-timeout-heal");
        let (live_tx, mut live_rx) = broadcast::channel(16);
        let recorder = DanmakuRecorder::with_platform(
            RecorderConfig::new("tcp-echo", dir.join("danmaku"))
                .with_live_tx(live_tx)
                .with_read_timeout(Duration::from_millis(80))
                .with_reconnect_delay(Duration::from_millis(25)),
            Arc::new(TcpEchoPlatform { addr }),
        );
        let handle = recorder.start();

        let mut received = Vec::new();
        for _ in 0..2 {
            let ev = tokio::time::timeout(Duration::from_secs(3), live_rx.recv())
                .await
                .expect("silent TCP connection must heal via read_timeout")
                .unwrap();
            if let DanmakuEvent::Chat(chat) = ev {
                received.push(chat.content);
            }
        }
        assert_eq!(received, vec!["tcp-before-stall", "tcp-after-heal"]);

        handle.stop().await.unwrap();
        server.abort();
        let _ = fs::remove_dir_all(dir);
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn ws_tls_connector_falls_back_to_default_roots_on_verifier_error() {
        // Plaintext ws:// never builds a TLS connector.
        let ws = select_ws_tls_connector("ws://127.0.0.1:8080/chat", "test", true, || {
            panic!("should not build TLS connector for ws://")
        })
        .unwrap();
        assert!(ws.is_none());

        // When fallback is enabled (universal default across non-Android platforms),
        // a platform verifier failure degrades to tokio-tungstenite's default rustls verifier.
        let fallback = select_ws_tls_connector("wss://example.com/chat", "test", true, || {
            Err(DanmakuError::Decode("platform verifier unavailable".into()))
        })
        .unwrap();
        assert!(fallback.is_none());

        // When fallback is explicitly disabled, platform verifier failure still surfaces an error.
        let res = select_ws_tls_connector("wss://example.com/chat", "test", false, || {
            Err(DanmakuError::Decode("platform verifier unavailable".into()))
        });
        assert!(matches!(res, Err(DanmakuError::Decode(_))));
    }
}
