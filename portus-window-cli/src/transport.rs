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
    let duration = Duration::from_millis(cli.timeout_ms);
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
    let wait_loaded = matches!(
        &cli.command,
        Commands::Open {
            wait_loaded: true,
            ..
        }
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

    let socket = cli
        .socket
        .unwrap_or_else(portus_window_protocol::default_ipc_path);
    let deadline = tokio::time::Instant::now() + duration;

    let outcome = send_request(&socket, request, duration, cli.timeout_ms).await;
    if !wait_loaded || outcome.exit_code != 0 {
        return outcome;
    }

    let window_session_id = match &outcome.response {
        Response::Ok { data, .. } => match serde_json::from_value::<OpenResult>(data.clone()) {
            Ok(open_result) => open_result.window_session_id,
            Err(error) => {
                return CliOutcome::from_response(Response::error(
                    ErrorCode::InvalidResponse,
                    format!("daemon returned invalid open result data: {error}"),
                ));
            }
        },
        Response::Error { .. } => return outcome,
    };

    wait_until_loaded(&socket, &window_session_id, deadline, cli.timeout_ms).await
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
