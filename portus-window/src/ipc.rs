use crate::handler::CommandHandler;
use portus_window_protocol::{
    decode_frame, encode_frame, ErrorCode, FrameError, Request, Response, MAX_FRAME_BYTES,
    PROTOCOL_VERSION,
};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Semaphore;

const MAX_CONCURRENT_IPC_CONNECTIONS: usize = 64;
const IPC_FRAME_READ_TIMEOUT: Duration = Duration::from_secs(5);

pub use portus_window_protocol::default_ipc_path;

#[derive(Debug)]
pub enum PlatformListener {
    #[cfg(unix)]
    Unix(tokio::net::UnixListener),
    #[cfg(windows)]
    NamedPipe {
        pipe_name: String,
        server: tokio::net::windows::named_pipe::NamedPipeServer,
    },
}

#[cfg(unix)]
pub struct SocketCleanup {
    path: PathBuf,
    device: u64,
    inode: u64,
}

#[cfg(unix)]
impl SocketCleanup {
    pub fn for_bound_socket(path: PathBuf) -> io::Result<Self> {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};

        let metadata = std::fs::symlink_metadata(&path)?;
        if !metadata.file_type().is_socket() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("'{}' is not a Unix socket", path.display()),
            ));
        }

        Ok(Self {
            path,
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    }
}

#[cfg(unix)]
impl Drop for SocketCleanup {
    fn drop(&mut self) {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};

        if let Ok(metadata) = std::fs::symlink_metadata(&self.path) {
            if metadata.file_type().is_socket()
                && metadata.dev() == self.device
                && metadata.ino() == self.inode
            {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

#[cfg(windows)]
pub struct SocketCleanup {
    #[allow(dead_code)]
    pipe_name: String,
}

#[cfg(windows)]
impl SocketCleanup {
    pub fn for_bound_socket(path: PathBuf) -> io::Result<Self> {
        Ok(Self {
            pipe_name: path.to_string_lossy().into_owned(),
        })
    }
}

#[cfg(unix)]
pub fn bind_listener(path: &Path) -> io::Result<PlatformListener> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && parent != Path::new("/") {
            match std::fs::symlink_metadata(parent) {
                Ok(metadata) => {
                    if metadata.file_type().is_symlink() || !metadata.is_dir() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!(
                                "socket parent '{}' must be a real directory",
                                parent.display()
                            ),
                        ));
                    }
                    if parent != Path::new("/tmp") {
                        let current_uid = unsafe { libc::geteuid() };
                        if metadata.uid() != current_uid {
                            return Err(io::Error::new(
                                io::ErrorKind::PermissionDenied,
                                format!(
                                    "socket parent '{}' is not owned by current user",
                                    parent.display()
                                ),
                            ));
                        }
                        if metadata.permissions().mode() & 0o077 != 0 {
                            std::fs::set_permissions(
                                parent,
                                std::fs::Permissions::from_mode(0o700),
                            )?;
                        }
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    let mut builder = std::fs::DirBuilder::new();
                    builder.recursive(true).mode(0o700);
                    builder.create(parent)?;
                }
                Err(error) => return Err(error),
            }
        }
    }

    recover_stale_socket(path)?;

    let listener = std::os::unix::net::UnixListener::bind(path)?;

    if let Err(error) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)) {
        let _ = std::fs::remove_file(path);
        return Err(error);
    }
    if let Err(error) = listener.set_nonblocking(true) {
        let _ = std::fs::remove_file(path);
        return Err(error);
    }

    match tokio::net::UnixListener::from_std(listener) {
        Ok(listener) => Ok(PlatformListener::Unix(listener)),
        Err(error) => {
            let _ = std::fs::remove_file(path);
            Err(error)
        }
    }
}

#[cfg(windows)]
pub fn sanitize_pipe_name(path: &Path) -> String {
    let s = path.to_string_lossy();
    if s.starts_with(r"\\.\pipe\") {
        s.into_owned()
    } else {
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("portus-window");
        format!(r"\\.\pipe\{file_name}")
    }
}

#[cfg(windows)]
fn create_named_pipe_server(
    pipe_name: &str,
    first_instance: bool,
) -> io::Result<tokio::net::windows::named_pipe::NamedPipeServer> {
    use std::ffi::c_void;
    use tokio::net::windows::named_pipe::ServerOptions;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};

    let user_sid = portus_window_protocol::current_user_sid()?;

    let sddl = format!("D:P(A;;GA;;;{user_sid})\0");
    let sddl_wide: Vec<u16> = sddl.encode_utf16().collect();
    let mut sd = PSECURITY_DESCRIPTOR::default();

    let result = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR(sddl_wide.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
        .map_err(|error| {
            io::Error::other(format!(
                "ConvertStringSecurityDescriptorToSecurityDescriptorW failed: {error}"
            ))
        })?;

        let mut sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: sd.0,
            bInheritHandle: false.into(),
        };

        let mut options = ServerOptions::new();
        options
            .first_pipe_instance(first_instance)
            .reject_remote_clients(true);
        let pipe = options.create_with_security_attributes_raw(
            pipe_name,
            (&mut sa as *mut SECURITY_ATTRIBUTES).cast::<c_void>(),
        );
        let _ = LocalFree(HLOCAL(sd.0));
        pipe
    };

    result
}

#[cfg(windows)]
pub fn bind_listener(path: &Path) -> io::Result<PlatformListener> {
    let pipe_name = sanitize_pipe_name(path);
    let server = create_named_pipe_server(&pipe_name, true)?;

    Ok(PlatformListener::NamedPipe { pipe_name, server })
}

#[cfg(unix)]
fn recover_stale_socket(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::FileTypeExt;

    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };

    if !metadata.file_type().is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("refusing to replace non-socket path '{}'", path.display()),
        ));
    }

    match std::os::unix::net::UnixStream::connect(path) {
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            format!("daemon socket '{}' is already active", path.display()),
        )),
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
            std::fs::remove_file(path)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub async fn serve(
    listener: PlatformListener,
    handler: Arc<impl CommandHandler + 'static>,
) -> io::Result<()> {
    let concurrency = Arc::new(Semaphore::new(MAX_CONCURRENT_IPC_CONNECTIONS));
    match listener {
        #[cfg(unix)]
        PlatformListener::Unix(unix_listener) => loop {
            let permit = match Arc::clone(&concurrency).acquire_owned().await {
                Ok(permit) => permit,
                Err(_) => return Ok(()),
            };
            let (stream, _) = match unix_listener.accept().await {
                Ok(accepted) => accepted,
                Err(error) => {
                    drop(permit);
                    eprintln!("Portus Window IPC accept failed: {error}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            };
            let expected_uid = unsafe { libc::geteuid() };
            match stream.peer_cred() {
                Ok(cred) if cred.uid() == expected_uid => {}
                Ok(cred) => {
                    drop(permit);
                    eprintln!(
                        "Portus Window IPC rejected connection from unexpected uid {} (expected {})",
                        cred.uid(),
                        expected_uid
                    );
                    continue;
                }
                Err(error) => {
                    drop(permit);
                    eprintln!("Portus Window IPC failed to verify peer credentials: {error}");
                    continue;
                }
            }
            let handler = Arc::clone(&handler);
            tokio::spawn(async move {
                let _permit = permit;
                if let Err(error) = handle_connection(stream, handler).await {
                    eprintln!("Portus Window IPC connection failed: {error}");
                }
            });
        },
        #[cfg(windows)]
        PlatformListener::NamedPipe { pipe_name, server } => {
            let mut current_server = server;
            loop {
                let permit = match Arc::clone(&concurrency).acquire_owned().await {
                    Ok(permit) => permit,
                    Err(_) => return Ok(()),
                };
                if let Err(error) = current_server.connect().await {
                    drop(permit);
                    eprintln!("Portus Window IPC named pipe connect failed: {error}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    if let Ok(next_server) = create_named_pipe_server(&pipe_name, false) {
                        current_server = next_server;
                    }
                    continue;
                }
                let connected_client = current_server;
                loop {
                    match create_named_pipe_server(&pipe_name, false) {
                        Ok(next_server) => {
                            current_server = next_server;
                            break;
                        }
                        Err(error) => {
                            eprintln!("Portus Window IPC named pipe recreate failed: {error}");
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                }
                let handler = Arc::clone(&handler);
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(error) = handle_connection(connected_client, handler).await {
                        eprintln!("Portus Window IPC named pipe connection failed: {error}");
                    }
                });
            }
        }
    }
}
#[cfg(unix)]
pub async fn handle_connection<S: AsyncReadExt + AsyncWriteExt + Unpin>(
    mut stream: S,
    handler: Arc<impl CommandHandler + 'static>,
) -> io::Result<()> {
    let frame_result =
        match tokio::time::timeout(IPC_FRAME_READ_TIMEOUT, read_frame(&mut stream)).await {
            Ok(result) => result,
            Err(_) => Err(FrameReadError::Timeout),
        };
    let response = match frame_result {
        Ok(frame) => {
            let handler = Arc::clone(&handler);
            tokio::task::spawn_blocking(move || process_frame(&frame, &handler))
                .await
                .unwrap_or_else(|error| {
                    Response::error(ErrorCode::Internal, format!("handler task failed: {error}"))
                })
        }
        Err(FrameReadError::TooLarge) => Response::error(
            ErrorCode::FrameTooLarge,
            format!("request exceeded the {MAX_FRAME_BYTES}-byte frame limit"),
        ),
        Err(FrameReadError::Empty) => {
            Response::error(ErrorCode::ValidationFailed, "request frame was empty")
        }
        Err(FrameReadError::MissingTerminator) => Response::error(
            ErrorCode::ValidationFailed,
            "request frame was not newline terminated",
        ),
        Err(FrameReadError::Timeout) => {
            Response::error(ErrorCode::Timeout, "request frame read timed out")
        }
        Err(FrameReadError::Io(error)) => return Err(error),
    };

    let payload = encode_frame(&response).map_err(frame_error_to_io)?;
    stream.write_all(&payload).await?;
    stream.flush().await
}

#[cfg(windows)]
pub async fn handle_connection<S: AsyncReadExt + AsyncWriteExt + Unpin>(
    mut stream: S,
    handler: Arc<impl CommandHandler + 'static>,
) -> io::Result<()> {
    loop {
        let frame_result =
            match tokio::time::timeout(IPC_FRAME_READ_TIMEOUT, read_frame(&mut stream)).await {
                Ok(result) => result,
                Err(_) => Err(FrameReadError::Timeout),
            };
        let (response, close_after_write) = match frame_result {
            Ok(frame) => {
                let handler = Arc::clone(&handler);
                let resp = tokio::task::spawn_blocking(move || process_frame(&frame, &handler))
                    .await
                    .unwrap_or_else(|error| {
                        Response::error(
                            ErrorCode::Internal,
                            format!("handler task failed: {error}"),
                        )
                    });
                (resp, false)
            }
            Err(FrameReadError::TooLarge) => (
                Response::error(
                    ErrorCode::FrameTooLarge,
                    format!("request exceeded the {MAX_FRAME_BYTES}-byte frame limit"),
                ),
                true,
            ),
            Err(FrameReadError::Empty) => return Ok(()),
            Err(FrameReadError::MissingTerminator) => (
                Response::error(
                    ErrorCode::ValidationFailed,
                    "request frame was not newline terminated",
                ),
                true,
            ),
            Err(FrameReadError::Timeout) => (
                Response::error(ErrorCode::Timeout, "request frame read timed out"),
                true,
            ),
            Err(FrameReadError::Io(error)) => return Err(error),
        };

        let payload = encode_frame(&response).map_err(frame_error_to_io)?;
        stream.write_all(&payload).await?;
        stream.flush().await?;
        if close_after_write {
            return Ok(());
        }
    }
}
fn process_frame(frame: &[u8], handler: &Arc<impl CommandHandler>) -> Response {
    let request = match decode_frame::<Request>(frame) {
        Ok(request) => request,
        Err(FrameError::TooLarge { .. }) => {
            return Response::error(ErrorCode::FrameTooLarge, "request frame was too large")
        }
        Err(error) => {
            return Response::error(
                ErrorCode::ValidationFailed,
                format!("could not decode request: {error}"),
            )
        }
    };

    if request.version() != PROTOCOL_VERSION {
        return Response::error(
            ErrorCode::VersionMismatch,
            format!(
                "protocol version {} is unsupported; expected {PROTOCOL_VERSION}",
                request.version()
            ),
        );
    }

    handler.handle(request)
}

pub async fn read_frame<R: AsyncReadExt + Unpin>(
    stream: &mut R,
) -> Result<Vec<u8>, FrameReadError> {
    let mut frame = Vec::with_capacity(256);
    let mut byte = [0_u8; 1];

    loop {
        let count = stream.read(&mut byte).await.map_err(FrameReadError::Io)?;
        if count == 0 {
            return if frame.is_empty() {
                Err(FrameReadError::Empty)
            } else {
                Err(FrameReadError::MissingTerminator)
            };
        }

        frame.push(byte[0]);
        if byte[0] == b'\n' {
            return Ok(frame);
        }
        if frame.len() > MAX_FRAME_BYTES {
            return Err(FrameReadError::TooLarge);
        }
    }
}

fn frame_error_to_io(error: FrameError) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

#[derive(Debug)]
pub enum FrameReadError {
    Empty,
    Io(io::Error),
    MissingTerminator,
    Timeout,
    TooLarge,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::handler::HealthHandler;
    use portus_window_protocol::{decode_frame, encode_frame, Response};

    #[cfg(unix)]
    use tempfile::tempdir;

    #[cfg(unix)]
    #[tokio::test]
    async fn ping_round_trip_over_unix_socket() {
        let directory = tempdir().expect("temporary directory should be created");
        let socket_path = directory.path().join("portus-window.socket");
        let listener = bind_listener(&socket_path).expect("listener should bind");
        let handler = Arc::new(HealthHandler);

        let server = tokio::spawn(async move {
            let PlatformListener::Unix(unix_listener) = listener;
            let (stream, _) = unix_listener.accept().await.expect("server should accept");
            handle_connection(stream, handler)
                .await
                .expect("server should handle ping");
        });

        let mut client = tokio::net::UnixStream::connect(&socket_path)
            .await
            .expect("client should connect");
        client
            .write_all(&encode_frame(&Request::ping()).expect("request should encode"))
            .await
            .expect("request should write");

        let frame = read_frame(&mut client).await.expect("response should read");
        let response: Response = decode_frame(&frame).expect("response should decode");
        assert!(matches!(response, Response::Ok { .. }));
        server.await.expect("server task should finish");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn ping_round_trip_over_windows_named_pipe() {
        use tokio::net::windows::named_pipe::ClientOptions;

        let pipe_name = format!(r"\\.\pipe\portus-window-test-{}", uuid::Uuid::new_v4());
        let pipe_path = PathBuf::from(&pipe_name);
        let listener = bind_listener(&pipe_path).expect("named pipe listener should bind");
        let handler = Arc::new(HealthHandler);

        let server = tokio::spawn(async move {
            match listener {
                PlatformListener::NamedPipe { server, .. } => {
                    server
                        .connect()
                        .await
                        .expect("server should connect client");
                    handle_connection(server, handler)
                        .await
                        .expect("server should handle ping");
                }
                #[cfg(unix)]
                PlatformListener::Unix(_) => unreachable!(),
            }
        });

        let mut client = ClientOptions::new()
            .open(&pipe_name)
            .expect("client should open named pipe");
        client
            .write_all(&encode_frame(&Request::ping()).expect("request should encode"))
            .await
            .expect("request should write");

        let frame = read_frame(&mut client).await.expect("response should read");
        let response: Response = decode_frame(&frame).expect("response should decode");
        assert!(matches!(response, Response::Ok { .. }));
        drop(client);
        server.await.expect("server task should finish");
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn version_mismatch_returns_deterministic_error() {
        let directory = tempdir().expect("temporary directory should be created");
        let socket_path = directory.path().join("portus-window.socket");
        let listener = bind_listener(&socket_path).expect("listener should bind");
        let handler = Arc::new(HealthHandler);

        let server = tokio::spawn(async move {
            let PlatformListener::Unix(unix_listener) = listener;
            let (stream, _) = unix_listener.accept().await.expect("server should accept");
            handle_connection(stream, handler)
                .await
                .expect("server should answer version mismatch");
        });

        let mut client = tokio::net::UnixStream::connect(&socket_path)
            .await
            .expect("client should connect");
        let request = Request::Ping {
            version: PROTOCOL_VERSION + 1,
        };
        client
            .write_all(&encode_frame(&request).expect("request should encode"))
            .await
            .expect("request should write");

        let frame = read_frame(&mut client).await.expect("response should read");
        let response: Response = decode_frame(&frame).expect("response should decode");
        assert!(matches!(
            response,
            Response::Error {
                error: portus_window_protocol::ResponseError {
                    code: ErrorCode::VersionMismatch,
                    ..
                },
                ..
            }
        ));
        server.await.expect("server task should finish");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stale_socket_is_recovered_but_regular_file_is_preserved() {
        let directory = tempdir().expect("temporary directory should be created");
        let socket_path = directory.path().join("stale.socket");
        let stale_listener = std::os::unix::net::UnixListener::bind(&socket_path)
            .expect("stale listener should bind");
        drop(stale_listener);

        let recovered = bind_listener(&socket_path).expect("stale socket should be replaced");
        drop(recovered);

        let file_path = directory.path().join("not-a-socket");
        std::fs::write(&file_path, b"preserve me").expect("regular file should be created");
        let error = bind_listener(&file_path).expect_err("regular file must not be replaced");
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read(&file_path).expect("regular file should remain"),
            b"preserve me"
        );
    }
}
