//! Owner-only local IPC transport with newline-delimited JSON request/response framing.
//!
//! - **Windows:** Named Pipe (`\\.\pipe\anylink-daemon-...`) protected with a DACL
//!   granting access only to the current user's SID and rejecting remote clients.
//! - **Unix (macOS / Linux):** `0600` Unix Domain Socket (`tokio::net::UnixListener`)
//!   inside a `0700` directory.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::watch;

use crate::idem::IdemState;

/// Hard upper bound on a single IPC JSON line to prevent unbounded allocation.
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// Local IPC endpoint descriptor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IpcEndpoint {
    NamedPipe(String),
    UnixSocket(PathBuf),
}

impl IpcEndpoint {
    pub fn display_string(&self) -> String {
        match self {
            IpcEndpoint::NamedPipe(name) => name.clone(),
            IpcEndpoint::UnixSocket(path) => path.to_string_lossy().into_owned(),
        }
    }

    pub fn from_override(raw: &str) -> Self {
        #[cfg(windows)]
        {
            if raw.starts_with(r"\\.\pipe\") {
                IpcEndpoint::NamedPipe(raw.to_string())
            } else {
                IpcEndpoint::NamedPipe(format!(r"\\.\pipe\{raw}"))
            }
        }
        #[cfg(unix)]
        {
            IpcEndpoint::UnixSocket(PathBuf::from(raw))
        }
    }
}

/// Returns the default owner-only IPC endpoint for the current user.
pub fn default_endpoint() -> IpcEndpoint {
    #[cfg(windows)]
    {
        let user = std::env::var("USERNAME").unwrap_or_else(|_| "user".to_string());
        let safe: String = user
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        IpcEndpoint::NamedPipe(format!(r"\\.\pipe\anylink-daemon-{safe}"))
    }
    #[cfg(unix)]
    {
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .or_else(|| anylink_core::registry::canonical_config_dir().ok())
            .unwrap_or_else(std::env::temp_dir);
        IpcEndpoint::UnixSocket(base.join("anylink-daemon.sock"))
    }
}

/// RPC command sent to the local AnyLink daemon.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum DaemonCommand {
    Ping,
    Status,
    ListServices,
    Wake {
        name: String,
    },
    Drain {
        name: String,
    },
    RegisterService {
        name: String,
        container_name: String,
        #[serde(default)]
        auto_heal: bool,
        #[serde(default)]
        idle_timeout_secs: Option<u64>,
    },
    UnregisterService {
        name: String,
    },
    HealService {
        name: String,
    },
    Stop,
    IdemBegin {
        key: String,
        operation: String,
        request_hash: String,
    },
    IdemComplete {
        key: String,
        operation: String,
        response_json: String,
    },
    IdemFail {
        key: String,
        operation: String,
        error_json: String,
    },
}

/// Framed JSON request sent from CLI / agent clients to the daemon.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DaemonRequest {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    pub command: DaemonCommand,
}

impl DaemonRequest {
    pub fn new(command: DaemonCommand) -> Self {
        Self {
            id: format!("req-{}", crate::supervisor::wall_ms()),
            idempotency_key: None,
            command,
        }
    }

    pub fn with_idempotency_key(mut self, key: impl Into<String>) -> Self {
        self.idempotency_key = Some(key.into());
        self
    }
}

/// Framed JSON response returned by the daemon.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DaemonResponse {
    pub id: String,
    pub ok: bool,
    #[serde(default)]
    pub payload: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub replayed: bool,
}

impl DaemonResponse {
    pub fn ok(id: String, payload: serde_json::Value) -> Self {
        Self {
            id,
            ok: true,
            payload,
            error: None,
            replayed: false,
        }
    }

    pub fn err(id: String, message: impl Into<String>) -> Self {
        Self {
            id,
            ok: false,
            payload: serde_json::Value::Null,
            error: Some(message.into()),
            replayed: false,
        }
    }
}

/// Marker struct proving `IdemState` is part of the public IPC contract.
#[allow(dead_code)]
fn _idem_state_check(_s: IdemState) {}

/// Callback executed for each decoded [`DaemonRequest`].
pub type RequestHandler = Arc<dyn Fn(DaemonRequest) -> DaemonResponse + Send + Sync>;

/// Async callback executed for each decoded [`DaemonRequest`].
pub type AsyncRequestHandler = Arc<
    dyn Fn(
            DaemonRequest,
        ) -> std::pin::Pin<Box<dyn std::future::Future<Output = DaemonResponse> + Send>>
        + Send
        + Sync,
>;

async fn handle_stream<S>(stream: S, handler: AsyncRequestHandler) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut reader = BufReader::new(read_half);
    let mut line = String::new();

    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            break;
        }
        if line.len() > MAX_FRAME_BYTES {
            let err_resp = DaemonResponse::err("unknown".to_string(), "request frame too large");
            let mut out = serde_json::to_string(&err_resp)?;
            out.push('\n');
            write_half.write_all(out.as_bytes()).await?;
            write_half.flush().await?;
            break;
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let resp = match serde_json::from_str::<DaemonRequest>(trimmed) {
            Ok(req) => handler(req).await,
            Err(e) => {
                DaemonResponse::err("invalid".to_string(), format!("invalid request JSON: {e}"))
            }
        };

        let mut encoded = serde_json::to_string(&resp)?;
        encoded.push('\n');
        write_half.write_all(encoded.as_bytes()).await?;
        write_half.flush().await?;
    }
    Ok(())
}

async fn exchange_json<S>(stream: S, req: &DaemonRequest) -> Result<DaemonResponse>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (read_half, mut write_half) = tokio::io::split(stream);
    let mut encoded = serde_json::to_string(req)?;
    encoded.push('\n');
    write_half.write_all(encoded.as_bytes()).await?;
    write_half.flush().await?;

    let mut reader = BufReader::new(read_half);
    let mut line = String::new();
    let n = reader.read_line(&mut line).await?;
    if n == 0 {
        bail!("daemon closed IPC connection without responding");
    }
    if line.len() > MAX_FRAME_BYTES {
        bail!("daemon IPC response exceeded maximum frame size");
    }
    let resp: DaemonResponse =
        serde_json::from_str(line.trim()).context("failed to decode daemon IPC response")?;
    Ok(resp)
}

/// Spawns an owner-only local IPC server until `shutdown` flips to `true`.
pub async fn spawn_server(
    endpoint: IpcEndpoint,
    handler: RequestHandler,
    shutdown: watch::Receiver<bool>,
) -> Result<tokio::task::JoinHandle<()>> {
    let async_handler: AsyncRequestHandler = Arc::new(move |req| {
        let h = Arc::clone(&handler);
        Box::pin(async move { h(req) })
    });
    spawn_server_async(endpoint, async_handler, shutdown).await
}

/// Spawns an owner-only local IPC server backed by an async request handler.
pub async fn spawn_server_async(
    endpoint: IpcEndpoint,
    handler: AsyncRequestHandler,
    shutdown: watch::Receiver<bool>,
) -> Result<tokio::task::JoinHandle<()>> {
    #[cfg(windows)]
    {
        match endpoint {
            IpcEndpoint::NamedPipe(name) => {
                windows_ipc::spawn_server(name, handler, shutdown).await
            }
            IpcEndpoint::UnixSocket(path) => {
                bail!(
                    "Unix socket endpoint is not supported on Windows: {}",
                    path.display()
                )
            }
        }
    }
    #[cfg(unix)]
    {
        match endpoint {
            IpcEndpoint::UnixSocket(path) => unix_ipc::spawn_server(path, handler, shutdown).await,
            IpcEndpoint::NamedPipe(name) => {
                bail!("Windows Named Pipe endpoint is not supported on Unix: {name}")
            }
        }
    }
}

/// Sends a single JSON request to the daemon and returns the decoded response.
pub async fn send_request(endpoint: &IpcEndpoint, req: &DaemonRequest) -> Result<DaemonResponse> {
    #[cfg(windows)]
    {
        match endpoint {
            IpcEndpoint::NamedPipe(name) => windows_ipc::send_request(name, req).await,
            IpcEndpoint::UnixSocket(path) => {
                bail!(
                    "Unix socket endpoint is not supported on Windows: {}",
                    path.display()
                )
            }
        }
    }
    #[cfg(unix)]
    {
        match endpoint {
            IpcEndpoint::UnixSocket(path) => unix_ipc::send_request(path, req).await,
            IpcEndpoint::NamedPipe(name) => {
                bail!("Windows Named Pipe endpoint is not supported on Unix: {name}")
            }
        }
    }
}

#[cfg(unix)]
mod unix_ipc {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use tokio::net::{UnixListener, UnixStream};

    pub async fn spawn_server(
        path: PathBuf,
        handler: AsyncRequestHandler,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<tokio::task::JoinHandle<()>> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create IPC dir {}", parent.display()))?;
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
                .with_context(|| format!("failed to chmod 0700 {}", parent.display()))?;
        }

        if path.exists() {
            // Only remove stale sockets when nothing is listening.
            if UnixStream::connect(&path).await.is_ok() {
                bail!("another daemon is already listening on {}", path.display());
            }
            let _ = std::fs::remove_file(&path);
        }

        let listener = UnixListener::bind(&path)
            .with_context(|| format!("failed to bind Unix socket {}", path.display()))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to chmod 0600 {}", path.display()))?;

        let cleanup_path = path.clone();
        Ok(tokio::spawn(async move {
            loop {
                tokio::select! {
                    accepted = listener.accept() => match accepted {
                        Ok((stream, _)) => {
                            let h = Arc::clone(&handler);
                            tokio::spawn(async move {
                                if let Err(e) = handle_stream(stream, h).await {
                                    tracing::debug!(error = %e, "IPC client disconnected");
                                }
                            });
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "Unix IPC accept error");
                        }
                    },
                    _ = shutdown.wait_for(|v| *v) => break,
                }
            }
            let _ = std::fs::remove_file(&cleanup_path);
        }))
    }

    pub async fn send_request(
        path: &std::path::Path,
        req: &DaemonRequest,
    ) -> Result<DaemonResponse> {
        let stream = UnixStream::connect(path)
            .await
            .with_context(|| format!("failed to connect to daemon socket {}", path.display()))?;
        exchange_json(stream, req).await
    }
}

#[cfg(windows)]
mod windows_ipc {
    use super::*;
    use std::ffi::c_void;
    use std::time::Duration;
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeServer, ServerOptions};
    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_PIPE_BUSY, HANDLE, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
        TokenUser,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    /// Owned Windows security descriptor granting `GENERIC_ALL` only to the current user SID.
    struct OwnerOnlySd(PSECURITY_DESCRIPTOR);

    // SAFETY: The underlying security descriptor is immutable after creation and freed on drop.
    unsafe impl Send for OwnerOnlySd {}
    unsafe impl Sync for OwnerOnlySd {}

    impl OwnerOnlySd {
        fn for_current_user() -> Result<Self> {
            let sid = current_user_sid_string()?;
            let sddl = format!("D:P(A;;GA;;;{sid})\0");
            let sddl_utf16: Vec<u16> = sddl.encode_utf16().collect();
            let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();

            // SAFETY: Valid null-terminated UTF-16 SDDL string and valid output pointer.
            let ok = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl_utf16.as_ptr(),
                    SDDL_REVISION_1,
                    &mut sd,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 || sd.is_null() {
                bail!(
                    "ConvertStringSecurityDescriptorToSecurityDescriptorW failed: {}",
                    std::io::Error::last_os_error()
                );
            }
            Ok(Self(sd))
        }

        fn as_security_attributes(&self) -> SECURITY_ATTRIBUTES {
            SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: self.0,
                bInheritHandle: 0,
            }
        }
    }

    impl Drop for OwnerOnlySd {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: Allocated by ConvertStringSecurityDescriptorToSecurityDescriptorW.
                unsafe {
                    LocalFree(self.0);
                }
            }
        }
    }

    fn current_user_sid_string() -> Result<String> {
        // SAFETY: Win32 token query with proper buffer sizing and handle cleanup.
        unsafe {
            let mut token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                bail!(
                    "OpenProcessToken failed: {}",
                    std::io::Error::last_os_error()
                );
            }

            let mut needed = 0u32;
            GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
            let mut buf = vec![0u8; needed as usize];
            if GetTokenInformation(
                token,
                TokenUser,
                buf.as_mut_ptr().cast(),
                needed,
                &mut needed,
            ) == 0
            {
                let err = std::io::Error::last_os_error();
                CloseHandle(token);
                bail!("GetTokenInformation(TokenUser) failed: {err}");
            }
            CloseHandle(token);

            let user = &*(buf.as_ptr().cast::<TOKEN_USER>());
            let mut str_sid: *mut u16 = std::ptr::null_mut();
            if ConvertSidToStringSidW(user.User.Sid, &mut str_sid) == 0 || str_sid.is_null() {
                bail!(
                    "ConvertSidToStringSidW failed: {}",
                    std::io::Error::last_os_error()
                );
            }

            let mut len = 0usize;
            while *str_sid.add(len) != 0 {
                len += 1;
            }
            let slice = std::slice::from_raw_parts(str_sid, len);
            let result = String::from_utf16_lossy(slice);
            LocalFree(str_sid.cast());
            Ok(result)
        }
    }

    fn create_pipe_instance(name: &str, sd: &OwnerOnlySd, first: bool) -> Result<NamedPipeServer> {
        let mut opts = ServerOptions::new();
        opts.first_pipe_instance(first).reject_remote_clients(true);
        let mut sa = sd.as_security_attributes();
        // SAFETY: `sa` lives for the duration of `create_with_security_attributes_raw`.
        unsafe {
            opts.create_with_security_attributes_raw(
                name,
                (&mut sa as *mut SECURITY_ATTRIBUTES).cast::<c_void>(),
            )
        }
        .with_context(|| format!("failed to create named pipe {name}"))
    }

    pub async fn spawn_server(
        name: String,
        handler: AsyncRequestHandler,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<tokio::task::JoinHandle<()>> {
        let sd = Arc::new(OwnerOnlySd::for_current_user()?);
        let mut server = create_pipe_instance(&name, &sd, true)?;

        Ok(tokio::spawn(async move {
            loop {
                tokio::select! {
                    res = server.connect() => {
                        match res {
                            Ok(()) => {
                                let client = server;
                                server = match create_pipe_instance(&name, &sd, false) {
                                    Ok(next) => next,
                                    Err(e) => {
                                        tracing::error!(error = %e, "failed to create next pipe instance");
                                        break;
                                    }
                                };
                                let h = Arc::clone(&handler);
                                tokio::spawn(async move {
                                    if let Err(e) = handle_stream(client, h).await {
                                        tracing::debug!(error = %e, "named pipe client disconnected");
                                    }
                                });
                            }
                            Err(e) => {
                                tracing::warn!(error = %e, "named pipe connect error");
                                break;
                            }
                        }
                    }
                    _ = shutdown.wait_for(|v| *v) => break,
                }
            }
        }))
    }

    pub async fn send_request(name: &str, req: &DaemonRequest) -> Result<DaemonResponse> {
        let mut attempts = 0u32;
        let client = loop {
            match ClientOptions::new().open(name) {
                Ok(c) => break c,
                Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) && attempts < 20 => {
                    attempts += 1;
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                Err(e) => {
                    return Err(e).with_context(|| format!("failed to open named pipe {name}"));
                }
            }
        };
        exchange_json(client, req).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn test_endpoint() -> IpcEndpoint {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        #[cfg(windows)]
        {
            IpcEndpoint::NamedPipe(format!(
                r"\\.\pipe\anylink-daemon-test-{}-{}",
                std::process::id(),
                nanos
            ))
        }
        #[cfg(unix)]
        {
            // Keep path well under macOS SUN_LEN (104 bytes).
            let dir = std::path::PathBuf::from(format!(
                "/tmp/ali-{}-{:x}",
                std::process::id(),
                nanos & 0xFFFF_FFFF
            ));
            IpcEndpoint::UnixSocket(dir.join("d.sock"))
        }
    }

    #[tokio::test]
    async fn live_local_ipc_round_trip() {
        let endpoint = test_endpoint();
        let (stop_tx, stop_rx) = watch::channel(false);

        let handler: RequestHandler = Arc::new(|req| match req.command {
            DaemonCommand::Ping => DaemonResponse::ok(req.id, json!({ "pong": true })),
            DaemonCommand::Status => {
                DaemonResponse::ok(req.id, json!({ "running": true, "services": [] }))
            }
            _ => DaemonResponse::err(req.id, "unsupported"),
        });

        let handle = spawn_server(endpoint.clone(), handler, stop_rx)
            .await
            .expect("spawn ipc server");

        #[cfg(unix)]
        if let IpcEndpoint::UnixSocket(ref path) = endpoint {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "Unix socket must be owner-only 0600");
        }

        let ping_req = DaemonRequest::new(DaemonCommand::Ping);
        let ping_resp = send_request(&endpoint, &ping_req).await.expect("ping rpc");
        assert!(ping_resp.ok);
        assert_eq!(ping_resp.payload["pong"], true);

        let status_req = DaemonRequest::new(DaemonCommand::Status).with_idempotency_key("k-1");
        let status_resp = send_request(&endpoint, &status_req)
            .await
            .expect("status rpc");
        assert!(status_resp.ok);
        assert_eq!(status_resp.payload["running"], true);

        let _ = stop_tx.send(true);
        handle.await.expect("server task clean exit");

        #[cfg(unix)]
        if let IpcEndpoint::UnixSocket(ref path) = endpoint
            && let Some(parent) = path.parent()
        {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}
