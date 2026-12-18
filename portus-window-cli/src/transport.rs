use super::{request_for, Cli, CliOutcome, Commands};
use portus_window_protocol::{
    decode_frame, encode_frame, ActiveWindow, ErrorCode, FrameError, LoadState, OpenResult,
    Request, Response, MAX_FRAME_BYTES, PROTOCOL_VERSION,
};
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

pub async fn execute(cli: Cli) -> CliOutcome {
    let base_duration = Duration::from_millis(cli.timeout_ms);
    if let Commands::Interact {
        interaction_timeout_ms,
        ..
    } = &cli.command
    {
        if cli.timeout_ms <= *interaction_timeout_ms {
            return CliOutcome::from_response(Response::error(
                ErrorCode::ValidationFailed,
                format!(
                    "global --timeout-ms ({}) must be greater than --interaction-timeout-ms ({interaction_timeout_ms})",
                    cli.timeout_ms
                ),
            ));
        }
    }

    let duration = match &cli.command {
        Commands::Confirm {
            confirm_timeout_ms, ..
        } => base_duration.max(Duration::from_millis(
            confirm_timeout_ms.saturating_add(2_000),
        )),
        _ => base_duration,
    };
    let effective_timeout_ms = duration.as_millis().min(u64::MAX as u128) as u64;

    let socket = cli
        .socket
        .clone()
        .unwrap_or_else(portus_window_protocol::default_ipc_path);
    let explicit_socket = cli.socket.as_deref();
    let deadline = tokio::time::Instant::now() + duration;

    if matches!(cli.command, Commands::Start) {
        return ensure_daemon_started(&socket, explicit_socket, deadline, effective_timeout_ms)
            .await;
    }

    let wait_loaded = matches!(
        &cli.command,
        Commands::Open {
            wait_loaded: true,
            ..
        } | Commands::Navigate {
            wait_loaded: true,
            ..
        } | Commands::Reload {
            wait_loaded: true,
            ..
        }
    );
    let wait_closed = matches!(
        &cli.command,
        Commands::Open {
            wait_closed: true,
            ..
        }
    );
    let should_autostart = !cli.no_autostart
        && matches!(
            &cli.command,
            Commands::Open { .. }
                | Commands::OpenBatch { .. }
                | Commands::Apply { .. }
                | Commands::Notify { .. }
                | Commands::Confirm { .. }
        );

    let request = match request_for(&cli.command) {
        Ok(request) => request,
        Err(message) => {
            return CliOutcome::from_response(Response::error(
                ErrorCode::ValidationFailed,
                message,
            ));
        }
    };

    let mut outcome = send_request(&socket, request.clone(), duration, effective_timeout_ms).await;
    if should_autostart && is_daemon_unavailable(&outcome) {
        let start_outcome =
            ensure_daemon_started(&socket, explicit_socket, deadline, effective_timeout_ms).await;
        if start_outcome.exit_code != 0 {
            return start_outcome;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return CliOutcome::from_response(Response::error(
                ErrorCode::Timeout,
                format!("command timed out after {effective_timeout_ms} ms while starting daemon"),
            ));
        }
        outcome = send_request(&socket, request, remaining, effective_timeout_ms).await;
    }

    if (!wait_loaded && !wait_closed) || outcome.exit_code != 0 {
        return outcome;
    }

    let window_session_id = match &outcome.response {
        Response::Ok { data, .. } => {
            if let Ok(open_result) = serde_json::from_value::<OpenResult>(data.clone()) {
                open_result.window_session_id
            } else if let Ok(window) = serde_json::from_value::<ActiveWindow>(data.clone()) {
                window.window_session_id
            } else {
                return CliOutcome::from_response(Response::error(
                    ErrorCode::InvalidResponse,
                    "daemon returned unexpected response payload for wait flag".to_string(),
                ));
            }
        }
        Response::Error { .. } => return outcome,
    };

    if wait_loaded {
        outcome =
            wait_until_loaded(&socket, &window_session_id, deadline, effective_timeout_ms).await;
        if !wait_closed || outcome.exit_code != 0 {
            return outcome;
        }
    }

    if wait_closed {
        return wait_until_closed(&socket, &window_session_id, deadline, effective_timeout_ms)
            .await;
    }

    outcome
}

fn is_daemon_unavailable(outcome: &CliOutcome) -> bool {
    matches!(
        &outcome.response,
        Response::Error { error, .. } if error.code == ErrorCode::DaemonUnavailable
    )
}

async fn ensure_daemon_started(
    socket: &Path,
    explicit_socket: Option<&Path>,
    deadline: tokio::time::Instant,
    timeout_ms: u64,
) -> CliOutcome {
    let initial_remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
    if initial_remaining.is_zero() {
        return CliOutcome::from_response(Response::error(
            ErrorCode::Timeout,
            format!("timed out after {timeout_ms} ms"),
        ));
    }
    let ping = send_request(
        socket,
        Request::ping(),
        initial_remaining.min(Duration::from_millis(500)),
        timeout_ms,
    )
    .await;
    if ping.exit_code == 0 {
        return ping;
    }

    if let Err(message) = spawn_daemon_detached(explicit_socket) {
        return CliOutcome::from_response(Response::error(ErrorCode::DaemonUnavailable, message));
    }

    const POLL_INTERVAL: Duration = Duration::from_millis(50);
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return CliOutcome::from_response(Response::error(
                ErrorCode::Timeout,
                format!("portus-window daemon did not become ready within {timeout_ms} ms"),
            ));
        }
        let attempt = send_request(
            socket,
            Request::ping(),
            remaining.min(Duration::from_millis(500)),
            timeout_ms,
        )
        .await;
        if attempt.exit_code == 0 {
            return attempt;
        }
        let remaining_after = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining_after.is_zero() {
            return CliOutcome::from_response(Response::error(
                ErrorCode::Timeout,
                format!("portus-window daemon did not become ready within {timeout_ms} ms"),
            ));
        }
        tokio::time::sleep(POLL_INTERVAL.min(remaining_after)).await;
    }
}

fn resolve_daemon_binary() -> std::path::PathBuf {
    let binary_name = if cfg!(windows) {
        "portus-window.exe"
    } else {
        "portus-window"
    };
    if let Ok(current_exe) = std::env::current_exe() {
        if let Some(dir) = current_exe.parent() {
            let sibling = dir.join(binary_name);
            if sibling.is_file() {
                return sibling;
            }
        }
    }
    std::path::PathBuf::from(binary_name)
}

fn spawn_daemon_detached(explicit_socket: Option<&Path>) -> Result<(), String> {
    use std::process::{Command, Stdio};

    let binary = resolve_daemon_binary();
    let mut command = Command::new(&binary);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(socket) = explicit_socket {
        command.env("PORTUS_WINDOW_SOCKET", socket);
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            command.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }

    command.spawn().map_err(|error| {
        format!(
            "could not auto-start host daemon '{}': {error}",
            binary.display()
        )
    })?;
    Ok(())
}

async fn wait_until_closed(
    socket: &Path,
    window_session_id: &str,
    deadline: tokio::time::Instant,
    timeout_ms: u64,
) -> CliOutcome {
    const POLL_INTERVAL: Duration = Duration::from_millis(100);

    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return CliOutcome::from_response(Response::error(
                ErrorCode::Timeout,
                format!("window '{window_session_id}' was not closed within {timeout_ms} ms"),
            ));
        }
        let remaining = deadline.saturating_duration_since(now);
        let status_request = Request::Status {
            version: PROTOCOL_VERSION,
            target: window_session_id.to_string(),
        };
        let status_outcome = send_request(socket, status_request, remaining, timeout_ms).await;
        match &status_outcome.response {
            Response::Error { error, .. } if error.code == ErrorCode::TargetNotFound => {
                return CliOutcome::from_response(Response::ok(serde_json::json!({
                    "window_session_id": window_session_id,
                    "closed": true,
                })));
            }
            Response::Error { error, .. } if error.code == ErrorCode::Timeout => {
                return CliOutcome::from_response(Response::error(
                    ErrorCode::Timeout,
                    format!("window '{window_session_id}' was not closed within {timeout_ms} ms"),
                ));
            }
            Response::Error { .. } => return status_outcome,
            Response::Ok { .. } => {}
        }

        let remaining_after = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining_after.is_zero() {
            return CliOutcome::from_response(Response::error(
                ErrorCode::Timeout,
                format!("window '{window_session_id}' was not closed within {timeout_ms} ms"),
            ));
        }
        tokio::time::sleep(POLL_INTERVAL.min(remaining_after)).await;
    }
}

async fn wait_until_loaded(
    socket: &Path,
    window_session_id: &str,
    deadline: tokio::time::Instant,
    timeout_ms: u64,
) -> CliOutcome {
    const POLL_INTERVAL: Duration = Duration::from_millis(50);

    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return CliOutcome::from_response(Response::error(
                ErrorCode::Timeout,
                format!(
                    "window '{window_session_id}' did not finish loading within {timeout_ms} ms"
                ),
            ));
        }
        let remaining = deadline.saturating_duration_since(now);
        let status_request = Request::Status {
            version: PROTOCOL_VERSION,
            target: window_session_id.to_string(),
        };
        let status_outcome = send_request(socket, status_request, remaining, timeout_ms).await;
        match &status_outcome.response {
            Response::Ok { data, .. } => {
                let window = match serde_json::from_value::<ActiveWindow>(data.clone()) {
                    Ok(window) => window,
                    Err(error) => {
                        return CliOutcome::from_response(Response::error(
                            ErrorCode::InvalidResponse,
                            format!("daemon returned invalid status data: {error}"),
                        ));
                    }
                };
                if matches!(window.load_state, LoadState::Loaded | LoadState::Failed) {
                    return status_outcome;
                }
            }
            Response::Error { error, .. } if error.code == ErrorCode::Timeout => {
                return CliOutcome::from_response(Response::error(
                    ErrorCode::Timeout,
                    format!(
                        "window '{window_session_id}' did not finish loading within {timeout_ms} ms"
                    ),
                ));
            }
            Response::Error { .. } => return status_outcome,
        }

        let remaining_after = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining_after.is_zero() {
            return CliOutcome::from_response(Response::error(
                ErrorCode::Timeout,
                format!(
                    "window '{window_session_id}' did not finish loading within {timeout_ms} ms"
                ),
            ));
        }
        tokio::time::sleep(POLL_INTERVAL.min(remaining_after)).await;
    }
}

#[cfg(unix)]
async fn send_request(
    socket: &Path,
    request: Request,
    duration: Duration,
    timeout_ms: u64,
) -> CliOutcome {
    use tokio::net::UnixStream;

    let mut stream = match timeout(duration, UnixStream::connect(socket)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => {
            return CliOutcome::from_response(Response::error(
                ErrorCode::DaemonUnavailable,
                format!(
                    "could not connect to daemon at '{}': {error}",
                    socket.display()
                ),
            ));
        }
        Err(_) => {
            return CliOutcome::from_response(Response::error(
                ErrorCode::Timeout,
                format!("connection timed out after {timeout_ms} ms"),
            ));
        }
    };

    let expected_uid = unsafe { libc::geteuid() };
    match stream.peer_cred() {
        Ok(cred) if cred.uid() == expected_uid => {}
        Ok(cred) => {
            return CliOutcome::from_response(Response::error(
                ErrorCode::DaemonUnavailable,
                format!(
                    "refusing to talk to daemon socket owned by uid {} (expected {})",
                    cred.uid(),
                    expected_uid
                ),
            ));
        }
        Err(error) => {
            return CliOutcome::from_response(Response::error(
                ErrorCode::DaemonUnavailable,
                format!("could not verify daemon peer credentials: {error}"),
            ));
        }
    }

    execute_on_stream(&mut stream, request, duration, timeout_ms).await
}

#[cfg(windows)]
async fn send_request(
    socket: &Path,
    request: Request,
    duration: Duration,
    timeout_ms: u64,
) -> CliOutcome {
    use std::os::windows::io::AsRawHandle;
    use tokio::net::windows::named_pipe::ClientOptions;

    let pipe_name = {
        let s = socket.to_string_lossy();
        if s.starts_with(r"\\.\pipe\") {
            s.into_owned()
        } else {
            let file_name = socket
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("portus-window");
            format!(r"\\.\pipe\{file_name}")
        }
    };

    const ERROR_PIPE_BUSY: i32 = 231;
    let mut client = match timeout(duration, async {
        loop {
            match ClientOptions::new().open(&pipe_name) {
                Ok(client) => return Ok(client),
                Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                    tokio::time::sleep(Duration::from_millis(15)).await;
                }
                Err(error) => return Err(error),
            }
        }
    })
    .await
    {
        Ok(Ok(client)) => client,
        Ok(Err(error)) => {
            return CliOutcome::from_response(Response::error(
                ErrorCode::DaemonUnavailable,
                format!("could not connect to daemon named pipe '{pipe_name}': {error}"),
            ));
        }
        Err(_) => {
            return CliOutcome::from_response(Response::error(
                ErrorCode::Timeout,
                format!("connection timed out after {timeout_ms} ms"),
            ));
        }
    };

    if let Err(error) =
        portus_window_protocol::verify_windows_handle_owned_by_current_user(client.as_raw_handle())
    {
        return CliOutcome::from_response(Response::error(
            ErrorCode::DaemonUnavailable,
            format!("refusing to talk to daemon named pipe '{pipe_name}': {error}"),
        ));
    }

    execute_on_stream(&mut client, request, duration, timeout_ms).await
}

async fn execute_on_stream<S: AsyncReadExt + AsyncWriteExt + Unpin>(
    stream: &mut S,
    request: Request,
    duration: Duration,
    timeout_ms: u64,
) -> CliOutcome {
    let interaction_request = matches!(request, Request::Interact { .. });

    let payload = match encode_frame(&request) {
        Ok(payload) => payload,
        Err(FrameError::TooLarge { actual, maximum }) => {
            return CliOutcome::from_response(Response::error(
                ErrorCode::FrameTooLarge,
                format!("request is {actual} bytes; maximum protocol frame is {maximum} bytes"),
            ));
        }
        Err(error) => {
            return CliOutcome::from_response(Response::error(
                ErrorCode::Internal,
                format!("failed to encode request: {error}"),
            ));
        }
    };

    match timeout(duration, stream.write_all(&payload)).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            return CliOutcome::from_response(Response::error(
                ErrorCode::DaemonUnavailable,
                format!("failed to send request: {error}"),
            ));
        }
        Err(_) => {
            return CliOutcome::from_response(Response::error(
                ErrorCode::Timeout,
                format!("request write timed out after {timeout_ms} ms"),
            ));
        }
    }

    let frame = match timeout(duration, read_frame(stream)).await {
        Ok(Ok(frame)) => frame,
        Ok(Err(error)) => {
            return CliOutcome::from_response(Response::error(
                ErrorCode::InvalidResponse,
                format!("failed to read daemon response: {error}"),
            ));
        }
        Err(_) => {
            return CliOutcome::from_response(Response::error(
                ErrorCode::Timeout,
                format!("daemon response timed out after {timeout_ms} ms"),
            ));
        }
    };

    match decode_frame::<Response>(&frame) {
        Ok(response) => outcome_from_daemon_response_for(response, interaction_request),
        Err(error) => CliOutcome::from_response(Response::error(
            ErrorCode::InvalidResponse,
            format!("daemon returned an invalid response: {error}"),
        )),
    }
}

#[cfg(test)]
pub(super) fn outcome_from_daemon_response(response: Response) -> CliOutcome {
    outcome_from_daemon_response_for(response, false)
}

#[cfg(any(unix, windows, test))]
pub(super) fn outcome_from_daemon_response_for(
    response: Response,
    interaction_request: bool,
) -> CliOutcome {
    let version = response.version();
    if version != PROTOCOL_VERSION {
        return CliOutcome::from_response(Response::error(
            ErrorCode::VersionMismatch,
            format!("daemon response uses protocol version {version}; expected {PROTOCOL_VERSION}"),
        ));
    }
    if interaction_request {
        if let Response::Ok { data, .. } = &response {
            let result = match serde_json::from_value::<portus_window_protocol::InteractionResult>(
                data.clone(),
            ) {
                Ok(result) => result,
                Err(error) => {
                    return CliOutcome::from_response(Response::error(
                        ErrorCode::InvalidResponse,
                        format!("daemon returned invalid interaction result data: {error}"),
                    ));
                }
            };
            let mut outcome = CliOutcome::from_response(response);
            if !result.completed {
                outcome.exit_code = if result.actions.iter().any(|step| {
                    !step.ok && step.code == portus_window_protocol::InteractionStepCode::Timeout
                }) {
                    5
                } else {
                    6
                };
            }
            return outcome;
        }
    }
    CliOutcome::from_response(response)
}

pub(super) async fn read_frame<R: AsyncReadExt + Unpin>(
    stream: &mut R,
) -> std::io::Result<Vec<u8>> {
    let mut frame = Vec::with_capacity(256);
    let mut byte = [0_u8; 1];

    loop {
        let count = stream.read(&mut byte).await?;
        if count == 0 {
            if frame.is_empty() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "daemon closed the connection before sending a response",
                ));
            }
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "daemon response was not newline terminated",
            ));
        }

        frame.push(byte[0]);
        if byte[0] == b'\n' {
            return Ok(frame);
        }
        if frame.len() > MAX_FRAME_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "daemon response exceeded the protocol frame limit",
            ));
        }
    }
}
