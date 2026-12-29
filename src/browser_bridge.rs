//! Local Unix socket server and Chrome Native Messaging host for browser context detection.
//!
//! Chrome connects to `daapstt browser-bridge` via Native Messaging (4-byte LE
//! length-prefixed JSON on stdio). That helper connects to
//! `$XDG_RUNTIME_DIR/daapstt/browser.sock` (newline-delimited JSON) and proxies
//! queries from the daemon to the Chrome extension.

use anyhow::{anyhow, bail, Context, Result};
use log::{debug, info, warn};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::env;
use std::fs::{self, Metadata};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot, Notify};
use tokio::task::JoinHandle;
use tokio::time::timeout;

const PROTOCOL_VERSION: u8 = 1;
const SOCKET_DIRECTORY: &str = "daapstt";
const SOCKET_NAME: &str = "browser.sock";
const MAX_FRAME_BYTES: usize = 64 * 1024;
const MAX_NATIVE_MSG_BYTES: usize = 1024 * 1024;
const QUERY_TIMEOUT: Duration = Duration::from_millis(300);
const RECONNECT_INITIAL: Duration = Duration::from_millis(500);
const RECONNECT_MAX: Duration = Duration::from_secs(2);

/// Context reported by the Chrome extension for its active tab.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserContext {
    pub url: String,
    pub document_focused: bool,
    pub editable_focused: bool,
    #[serde(default)]
    pub field_kind: Option<String>,
    #[serde(default)]
    pub window_title: Option<String>,
}

#[derive(Debug, Deserialize)]
struct BridgeResponse {
    id: Option<u64>,
    ok: Option<bool>,
    #[serde(default)]
    context: Option<BrowserContext>,
}

struct PendingQuery {
    id: u64,
    window_title: Option<String>,
    reply: oneshot::Sender<Option<BrowserContext>>,
}

type ClientMap = Arc<Mutex<HashMap<u64, mpsc::Sender<PendingQuery>>>>;

/// Handle held by the daemon to query connected Chrome native messaging bridges.
#[derive(Clone, Default)]
pub struct BrowserBridge {
    clients: ClientMap,
    next_request_id: Arc<AtomicU64>,
}

impl BrowserBridge {
    pub fn empty() -> Self {
        Self {
            clients: Arc::new(Mutex::new(HashMap::new())),
            next_request_id: Arc::new(AtomicU64::new(1)),
        }
    }

    /// Queries all connected browser bridges concurrently and returns the best
    /// matching active tab context, or `None` when no bridge is connected or
    /// all queries fail/time out.
    pub async fn query_target(&self, window_title: Option<&str>) -> Option<BrowserContext> {
        let senders: Vec<(u64, mpsc::Sender<PendingQuery>)> = {
            let guard = self.clients.lock().ok()?;
            if guard.is_empty() {
                return None;
            }
            guard.iter().map(|(&id, tx)| (id, tx.clone())).collect()
        };

        let mut receivers = Vec::with_capacity(senders.len());
        let mut stale_ids = Vec::new();
        for (client_id, sender) in senders {
            let id = self.next_request_id.fetch_add(1, Ordering::Relaxed);
            let (reply_tx, reply_rx) = oneshot::channel();
            let query = PendingQuery {
                id,
                window_title: window_title.map(str::to_owned),
                reply: reply_tx,
            };
            if sender.try_send(query).is_ok() {
                receivers.push(reply_rx);
            } else {
                stale_ids.push(client_id);
            }
        }
        if !stale_ids.is_empty() {
            if let Ok(mut guard) = self.clients.lock() {
                for id in stale_ids {
                    guard.remove(&id);
                }
            }
        }
        if receivers.is_empty() {
            return None;
        }

        let mut handles = Vec::with_capacity(receivers.len());
        for rx in receivers {
            handles.push(tokio::spawn(async move {
                timeout(QUERY_TIMEOUT, rx).await.ok()?.ok()?
            }));
        }

        let mut contexts = Vec::new();
        for handle in handles {
            if let Ok(Some(ctx)) = handle.await {
                contexts.push(ctx);
            }
        }

        select_best_context(contexts, window_title)
    }
}

fn title_matches(window_title: &str, tab_title: &str) -> bool {
    window_title == tab_title
        || window_title
            .strip_prefix(tab_title)
            .is_some_and(|rest| rest.starts_with(" - "))
}

fn select_best_context(
    contexts: Vec<BrowserContext>,
    window_title: Option<&str>,
) -> Option<BrowserContext> {
    if contexts.is_empty() {
        return None;
    }

    let score = |ctx: &BrowserContext| -> (bool, bool) {
        let title_hit = match (window_title, ctx.window_title.as_deref()) {
            (Some(win), Some(tab)) if !tab.is_empty() => title_matches(win, tab),
            _ => false,
        };
        (ctx.document_focused, title_hit)
    };

    contexts.into_iter().max_by_key(score)
}

/// Starts the daemon-side Unix socket server at `$XDG_RUNTIME_DIR/daapstt/browser.sock`.
///
/// If the runtime directory or socket cannot be created safely, logs a warning
/// and returns an empty bridge so normal dictation continues unaffected.
pub async fn start_server(shutdown: Arc<Notify>) -> (BrowserBridge, Option<JoinHandle<()>>) {
    let path = match prepare_server_socket_path() {
        Ok(path) => path,
        Err(e) => {
            warn!("browser bridge disabled: {e}");
            return (BrowserBridge::empty(), None);
        }
    };
    match start_server_at(path, shutdown).await {
        Ok((bridge, handle)) => (bridge, Some(handle)),
        Err(e) => {
            warn!("failed to start browser bridge server: {e}");
            (BrowserBridge::empty(), None)
        }
    }
}

/// Starts the bridge server bound to an explicit Unix socket path.
async fn start_server_at(
    path: PathBuf,
    shutdown: Arc<Notify>,
) -> Result<(BrowserBridge, JoinHandle<()>)> {
    if let Ok(metadata) = fs::symlink_metadata(&path) {
        validate_owner(&metadata, "browser bridge socket")?;
        if !metadata.file_type().is_socket() {
            bail!(
                "refusing to replace non-socket file at {}",
                path.display()
            );
        }
        fs::remove_file(&path)
            .with_context(|| format!("failed to remove stale socket {}", path.display()))?;
    }

    let listener = UnixListener::bind(&path)
        .with_context(|| format!("failed to bind browser bridge socket {}", path.display()))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("failed to chmod browser bridge socket {}", path.display()))?;
    info!("browser bridge listening at {}", path.display());

    let bridge = BrowserBridge::empty();
    let clients = bridge.clients.clone();
    let handle = tokio::spawn(async move {
        let mut next_client_id = 1_u64;
        let effective_uid = unsafe { libc::geteuid() };
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    match accepted {
                        Ok((stream, _)) => {
                            let peer_uid = match stream.peer_cred() {
                                Ok(cred) => cred.uid(),
                                Err(e) => {
                                    warn!("browser bridge rejected peer without credentials: {e}");
                                    continue;
                                }
                            };
                            if peer_uid != effective_uid {
                                warn!("browser bridge rejected peer owned by uid {peer_uid}");
                                continue;
                            }
                            let client_id = next_client_id;
                            next_client_id += 1;
                            let (tx, rx) = mpsc::channel(16);
                            if let Ok(mut guard) = clients.lock() {
                                guard.insert(client_id, tx);
                            }
                            let client_clients = clients.clone();
                            let client_shutdown = shutdown.clone();
                            debug!("browser bridge client {client_id} connected");
                            tokio::spawn(async move {
                                handle_client(stream, rx, client_shutdown).await;
                                if let Ok(mut guard) = client_clients.lock() {
                                    guard.remove(&client_id);
                                }
                                debug!("browser bridge client {client_id} disconnected");
                            });
                        }
                        Err(e) => {
                            warn!("browser bridge accept error: {e}");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                }
                _ = shutdown.notified() => {
                    info!("browser bridge server shutting down");
                    break;
                }
            }
        }
        let _ = fs::remove_file(&path);
    });

    Ok((bridge, handle))
}

async fn handle_client(
    stream: UnixStream,
    mut query_rx: mpsc::Receiver<PendingQuery>,
    shutdown: Arc<Notify>,
) {
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    let mut pending: HashMap<u64, oneshot::Sender<Option<BrowserContext>>> = HashMap::new();

    loop {
        tokio::select! {
            _ = shutdown.notified() => break,
            query = query_rx.recv() => {
                let Some(query) = query else { break };
                let payload = json!({
                    "v": PROTOCOL_VERSION,
                    "id": query.id,
                    "op": "query_target",
                    "window_title": query.window_title,
                });
                let mut line = match serde_json::to_vec(&payload) {
                    Ok(bytes) => bytes,
                    Err(_) => continue,
                };
                line.push(b'\n');
                if write_half.write_all(&line).await.is_err() || write_half.flush().await.is_err() {
                    break;
                }
                pending.insert(query.id, query.reply);
            }
            frame = read_line_frame(&mut reader, MAX_FRAME_BYTES) => {
                match frame {
                    Ok(Some(bytes)) => {
                        match serde_json::from_slice::<BridgeResponse>(&bytes) {
                            Ok(response) => {
                                if let Some(id) = response.id {
                                    if let Some(reply) = pending.remove(&id) {
                                        let ctx = if response.ok.unwrap_or(false) {
                                            response.context
                                        } else {
                                            None
                                        };
                                        let _ = reply.send(ctx);
                                    }
                                }
                            }
                            Err(e) => {
                                warn!("browser bridge received invalid JSON response: {e}");
                            }
                        }
                    }
                    Ok(None) => break,
                    Err(e) => {
                        warn!("browser bridge read error: {e}");
                        break;
                    }
                }
            }
        }
    }
}

/// Runs the Chrome Native Messaging host (`daapstt browser-bridge`).
///
/// Writes only 4-byte little-endian length-prefixed JSON frames to `stdout`.
/// Diagnostics must go exclusively to `stderr` via the logger.
pub async fn run_native_host() -> Result<()> {
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();
    run_native_host_with(stdin, stdout, resolve_validated_socket_path).await
}

async fn run_native_host_with<R, W, F>(
    stdin: R,
    mut stdout: W,
    resolve_socket: F,
) -> Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin,
    F: Fn() -> Result<PathBuf>,
{
    let (stdin_tx, mut stdin_rx) = mpsc::channel::<Vec<u8>>(32);
    let stdin_task = tokio::spawn(async move {
        let mut reader = stdin;
        loop {
            match read_native_message(&mut reader).await {
                Ok(Some(msg)) => {
                    if stdin_tx.send(msg).await.is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(e) => {
                    warn!("browser-bridge stdin error: {e}");
                    break;
                }
            }
        }
    });

    let effective_uid = unsafe { libc::geteuid() };
    let mut backoff = RECONNECT_INITIAL;

    'outer: loop {
        let stream = match resolve_socket().and_then(|p| Ok(p)) {
            Ok(path) => match UnixStream::connect(&path).await {
                Ok(stream) => match stream.peer_cred() {
                    Ok(cred) if cred.uid() == effective_uid => {
                        backoff = RECONNECT_INITIAL;
                        Some(stream)
                    }
                    Ok(cred) => {
                        warn!("browser-bridge rejected daemon owned by uid {}", cred.uid());
                        None
                    }
                    Err(e) => {
                        warn!("browser-bridge failed to inspect daemon credentials: {e}");
                        None
                    }
                },
                Err(e) => {
                    debug!("browser-bridge cannot connect to {}: {e}", path.display());
                    None
                }
            },
            Err(e) => {
                debug!("browser-bridge socket unavailable: {e}");
                None
            }
        };

        let Some(stream) = stream else {
            tokio::select! {
                msg = stdin_rx.recv() => {
                    match msg {
                        Some(bytes) => {
                            if is_ping_message(&bytes) {
                                let _ = write_native_message(&mut stdout, br#"{"op":"pong"}"#).await;
                            }
                        }
                        None => break 'outer,
                    }
                }
                _ = tokio::time::sleep(backoff) => {
                    backoff = (backoff * 2).min(RECONNECT_MAX);
                }
            }
            continue;
        };

        let (read_half, mut write_half) = tokio::io::split(stream);
        let mut reader = BufReader::new(read_half);
        loop {
            tokio::select! {
                frame = read_line_frame(&mut reader, MAX_FRAME_BYTES) => {
                    match frame {
                        Ok(Some(bytes)) => {
                            if write_native_message(&mut stdout, &bytes).await.is_err() {
                                break 'outer;
                            }
                        }
                        Ok(None) => {
                            debug!("browser-bridge daemon socket closed; reconnecting");
                            break;
                        }
                        Err(e) => {
                            warn!("browser-bridge socket read error: {e}");
                            break;
                        }
                    }
                }
                msg = stdin_rx.recv() => {
                    let Some(bytes) = msg else {
                        break 'outer;
                    };
                    if is_ping_message(&bytes) {
                        if write_native_message(&mut stdout, br#"{"op":"pong"}"#).await.is_err() {
                            break 'outer;
                        }
                        continue;
                    }
                    if serde_json::from_slice::<Value>(&bytes).is_err() {
                        warn!("browser-bridge ignoring invalid JSON from extension");
                        continue;
                    }
                    let mut line = bytes;
                    line.push(b'\n');
                    if write_half.write_all(&line).await.is_err()
                        || write_half.flush().await.is_err()
                    {
                        debug!("browser-bridge daemon socket write failed; reconnecting");
                        break;
                    }
                }
            }
        }
    }

    stdin_task.abort();
    Ok(())
}

fn is_ping_message(bytes: &[u8]) -> bool {
    serde_json::from_slice::<Value>(bytes)
        .ok()
        .and_then(|v| v.get("op").and_then(Value::as_str).map(|op| op == "ping"))
        .unwrap_or(false)
}

async fn read_native_message<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Option<Vec<u8>>> {
    let mut len_buf = [0_u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e).context("failed reading native message length"),
    }
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 {
        bail!("native message length must be greater than zero");
    }
    if len > MAX_NATIVE_MSG_BYTES {
        bail!("native message length {len} exceeds limit {MAX_NATIVE_MSG_BYTES}");
    }
    let mut buf = vec![0_u8; len];
    reader
        .read_exact(&mut buf)
        .await
        .context("failed reading native message payload")?;
    Ok(Some(buf))
}

async fn write_native_message<W: AsyncWrite + Unpin>(writer: &mut W, payload: &[u8]) -> Result<()> {
    let len = payload.len();
    if len == 0 || len > MAX_NATIVE_MSG_BYTES {
        bail!("outgoing native message length {len} out of bounds");
    }
    let header = (len as u32).to_le_bytes();
    writer
        .write_all(&header)
        .await
        .context("failed writing native message length")?;
    writer
        .write_all(payload)
        .await
        .context("failed writing native message payload")?;
    writer
        .flush()
        .await
        .context("failed flushing native message output")?;
    Ok(())
}

async fn read_line_frame<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    max_bytes: usize,
) -> Result<Option<Vec<u8>>> {
    let mut frame = Vec::new();
    loop {
        let available = reader.fill_buf().await.context("failed reading frame")?;
        if available.is_empty() {
            if frame.is_empty() {
                return Ok(None);
            }
            bail!("frame ended before newline");
        }
        let newline = available.iter().position(|byte| *byte == b'\n');
        let take = newline.map_or(available.len(), |pos| pos);
        if frame.len() + take > max_bytes {
            bail!("frame exceeds {max_bytes} bytes");
        }
        frame.extend_from_slice(&available[..take]);
        reader.consume(take + usize::from(newline.is_some()));
        if newline.is_some() {
            return Ok(Some(frame));
        }
    }
}

fn runtime_dir() -> Result<PathBuf> {
    let runtime = env::var_os("XDG_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("XDG_RUNTIME_DIR is not set"))?;
    if !runtime.is_absolute() {
        bail!("XDG_RUNTIME_DIR is not an absolute path");
    }
    validate_private_directory(&runtime, "XDG runtime directory")?;
    Ok(runtime)
}

fn prepare_server_socket_path() -> Result<PathBuf> {
    let runtime = runtime_dir()?;
    let bridge_dir = runtime.join(SOCKET_DIRECTORY);
    match fs::symlink_metadata(&bridge_dir) {
        Ok(metadata) => {
            validate_owner(&metadata, "browser bridge runtime directory")?;
            if !metadata.file_type().is_dir() {
                bail!("browser bridge runtime path is not a directory");
            }
            if metadata.permissions().mode() & 0o077 != 0 {
                bail!("browser bridge runtime directory is accessible by other users");
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(&bridge_dir).with_context(|| {
                format!(
                    "failed to create browser bridge directory {}",
                    bridge_dir.display()
                )
            })?;
            fs::set_permissions(&bridge_dir, fs::Permissions::from_mode(0o700)).with_context(
                || {
                    format!(
                        "failed to chmod browser bridge directory {}",
                        bridge_dir.display()
                    )
                },
            )?;
        }
        Err(e) => {
            return Err(e).with_context(|| {
                format!(
                    "cannot inspect browser bridge directory {}",
                    bridge_dir.display()
                )
            });
        }
    }
    Ok(bridge_dir.join(SOCKET_NAME))
}

fn resolve_validated_socket_path() -> Result<PathBuf> {
    let runtime = runtime_dir()?;
    let bridge_dir = runtime.join(SOCKET_DIRECTORY);
    validate_private_directory(&bridge_dir, "browser bridge runtime directory")?;
    let socket = bridge_dir.join(SOCKET_NAME);
    validate_socket_path(&socket)?;
    Ok(socket)
}

fn validate_private_directory(path: &Path, description: &str) -> Result<()> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("cannot inspect {description} at {}", path.display()))?;
    validate_owner(&metadata, description)?;
    if !metadata.file_type().is_dir() {
        bail!("{description} is not a directory");
    }
    if metadata.permissions().mode() & 0o077 != 0 {
        bail!("{description} is accessible by other users");
    }
    Ok(())
}

fn validate_socket_path(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("cannot inspect browser bridge socket at {}", path.display()))?;
    validate_owner(&metadata, "browser bridge socket")?;
    if !metadata.file_type().is_socket() {
        bail!("browser bridge socket path is not a Unix socket");
    }
    if metadata.permissions().mode() & 0o077 != 0 {
        bail!("browser bridge socket is accessible by other users");
    }
    Ok(())
}

fn validate_owner(metadata: &Metadata, description: &str) -> Result<()> {
    let effective_uid = unsafe { libc::geteuid() };
    if metadata.uid() != effective_uid {
        bail!("{description} is owned by a different user");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestSocketDir {
        root: PathBuf,
        path: PathBuf,
    }

    impl TestSocketDir {
        fn new() -> Self {
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let root = env::temp_dir().join(format!(
                "daapstt-browser-{}-{nonce}-{}",
                std::process::id(),
                TEST_COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&root).unwrap();
            fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
            let path = root.join(SOCKET_NAME);
            Self { root, path }
        }
    }

    impl Drop for TestSocketDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[tokio::test]
    async fn native_message_roundtrip_and_bounds_checks() {
        let mut buf = Vec::new();
        let payload = br#"{"id":1,"ok":true}"#;
        write_native_message(&mut buf, payload).await.unwrap();

        let mut cursor = std::io::Cursor::new(buf);
        let decoded = read_native_message(&mut cursor).await.unwrap().unwrap();
        assert_eq!(decoded, payload);
        assert!(read_native_message(&mut cursor).await.unwrap().is_none());

        let mut zero = std::io::Cursor::new(0_u32.to_le_bytes().to_vec());
        assert!(read_native_message(&mut zero).await.is_err());

        let mut huge = std::io::Cursor::new(((MAX_NATIVE_MSG_BYTES + 1) as u32).to_le_bytes().to_vec());
        assert!(read_native_message(&mut huge).await.is_err());
    }

    #[tokio::test]
    async fn server_queries_connected_client_and_cleans_up_on_shutdown() {
        let dir = TestSocketDir::new();
        let shutdown = Arc::new(Notify::new());
        let (bridge, handle) = start_server_at(dir.path.clone(), shutdown.clone())
            .await
            .unwrap();

        assert!(bridge.query_target(Some("Google Gemini")).await.is_none());

        let client = UnixStream::connect(&dir.path).await.unwrap();
        let client_task = tokio::spawn(async move {
            let (read_half, mut write_half) = tokio::io::split(client);
            let mut reader = BufReader::new(read_half);
            let line = read_line_frame(&mut reader, MAX_FRAME_BYTES)
                .await
                .unwrap()
                .unwrap();
            let req: Value = serde_json::from_slice(&line).unwrap();
            assert_eq!(req["op"], "query_target");
            assert_eq!(req["window_title"], "Gemini - Google Chrome");
            let id = req["id"].as_u64().unwrap();
            let resp = json!({
                "id": id,
                "ok": true,
                "context": {
                    "url": "https://gemini.google.com/app/dc0fac38d900f526",
                    "document_focused": true,
                    "editable_focused": true,
                    "field_kind": "contenteditable",
                    "window_title": "Gemini"
                }
            });
            let mut out = serde_json::to_vec(&resp).unwrap();
            out.push(b'\n');
            write_half.write_all(&out).await.unwrap();
            write_half.flush().await.unwrap();
        });

        // Give the accept loop a moment to register the connected client.
        for _ in 0..20 {
            if bridge
                .clients
                .lock()
                .map(|m| !m.is_empty())
                .unwrap_or(false)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let ctx = bridge
            .query_target(Some("Gemini - Google Chrome"))
            .await
            .expect("expected browser context");
        assert_eq!(ctx.url, "https://gemini.google.com/app/dc0fac38d900f526");
        assert!(ctx.document_focused);
        assert!(ctx.editable_focused);
        assert_eq!(ctx.field_kind.as_deref(), Some("contenteditable"));

        client_task.await.unwrap();
        shutdown.notify_waiters();
        handle.await.unwrap();
        assert!(!dir.path.exists());
    }

    #[test]
    fn select_best_context_prefers_focus_then_matching_title() {
        let unfocused = BrowserContext {
            url: "https://example.com".into(),
            document_focused: false,
            editable_focused: false,
            field_kind: None,
            window_title: Some("Gemini".into()),
        };
        let focused_other = BrowserContext {
            url: "https://docs.google.com".into(),
            document_focused: true,
            editable_focused: true,
            field_kind: Some("contenteditable".into()),
            window_title: Some("Docs".into()),
        };
        let focused_gemini = BrowserContext {
            url: "https://gemini.google.com/app".into(),
            document_focused: true,
            editable_focused: true,
            field_kind: Some("contenteditable".into()),
            window_title: Some("Gemini".into()),
        };

        let picked = select_best_context(
            vec![unfocused, focused_other, focused_gemini.clone()],
            Some("Gemini - Google Chrome"),
        );
        assert_eq!(picked, Some(focused_gemini));
    }

    #[tokio::test]
    async fn native_host_proxies_query_and_response_via_length_prefixed_frames() {
        let dir = TestSocketDir::new();
        let shutdown = Arc::new(Notify::new());
        let (bridge, server_handle) = start_server_at(dir.path.clone(), shutdown.clone())
            .await
            .unwrap();

        let (stdin_client, stdin_host) = tokio::io::duplex(4096);
        let (stdout_host, mut stdout_client) = tokio::io::duplex(4096);
        let socket_path = dir.path.clone();
        let host_handle = tokio::spawn(async move {
            run_native_host_with(stdin_host, stdout_host, move || Ok(socket_path.clone())).await
        });

        for _ in 0..30 {
            if bridge
                .clients
                .lock()
                .map(|m| !m.is_empty())
                .unwrap_or(false)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let query_task = tokio::spawn(async move {
            bridge.query_target(Some("Google Gemini - Google Chrome")).await
        });

        let req_bytes = read_native_message(&mut stdout_client)
            .await
            .unwrap()
            .unwrap();
        let req: Value = serde_json::from_slice(&req_bytes).unwrap();
        assert_eq!(req["op"], "query_target");
        let id = req["id"].as_u64().unwrap();

        let resp = json!({
            "id": id,
            "ok": true,
            "context": {
                "url": "https://gemini.google.com/app/dc0fac38d900f526",
                "document_focused": true,
                "editable_focused": true,
                "field_kind": "contenteditable",
                "window_title": "Google Gemini"
            }
        });
        let resp_bytes = serde_json::to_vec(&resp).unwrap();
        let mut stdin_client = stdin_client;
        write_native_message(&mut stdin_client, &resp_bytes)
            .await
            .unwrap();

        let ctx = query_task.await.unwrap().expect("expected proxied context");
        assert_eq!(ctx.url, "https://gemini.google.com/app/dc0fac38d900f526");
        assert!(ctx.editable_focused);

        drop(stdin_client);
        host_handle.await.unwrap().unwrap();
        shutdown.notify_waiters();
        server_handle.await.unwrap();
    }
}
