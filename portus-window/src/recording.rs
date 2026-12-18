use crate::window_core::WindowCoreError;
use portus_window_protocol::RecordResult;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tauri::{
    webview::NewWindowResponse, AppHandle, Manager, PhysicalPosition, Position, WebviewUrl,
    WebviewWindow, WebviewWindowBuilder,
};

pub const MIN_RECORD_DURATION_SECONDS: f64 = 0.1;
pub const MAX_RECORD_DURATION_SECONDS: f64 = 600.0;
const RECORD_FPS: u32 = 15;
const MISSING_FFMPEG_WINDOW_LABEL: &str = "portus-missing-ffmpeg-notice";
const NOTICE_DIALOG_WIDTH: f64 = 480.0;
const NOTICE_DIALOG_HEIGHT: f64 = 280.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordFormat {
    Mp4,
    Webm,
}

impl RecordFormat {
    fn extension(self) -> &'static str {
        match self {
            Self::Mp4 => ".mp4",
            Self::Webm => ".webm",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RecordSpec {
    pub out: PathBuf,
    pub format: RecordFormat,
    pub duration_seconds: f64,
    pub overwrite: bool,
}

impl RecordSpec {
    pub fn from_request(
        out: &str,
        duration_seconds: f64,
        overwrite: bool,
    ) -> Result<Self, WindowCoreError> {
        if !duration_seconds.is_finite()
            || !(MIN_RECORD_DURATION_SECONDS..=MAX_RECORD_DURATION_SECONDS)
                .contains(&duration_seconds)
        {
            return Err(WindowCoreError::Validation(format!(
                "record duration must be between {MIN_RECORD_DURATION_SECONDS} and {MAX_RECORD_DURATION_SECONDS} seconds"
            )));
        }

        let trimmed = out.trim();
        if trimmed.is_empty() {
            return Err(WindowCoreError::Validation(
                "record output path must not be empty".to_string(),
            ));
        }
        let path = PathBuf::from(trimmed);
        if !path.is_absolute() {
            return Err(WindowCoreError::Validation(
                "record output path must be absolute".to_string(),
            ));
        }

        let format = match path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("mp4") => RecordFormat::Mp4,
            Some("webm") => RecordFormat::Webm,
            _ => {
                return Err(WindowCoreError::Validation(
                    "record output path must end with .mp4 or .webm".to_string(),
                ))
            }
        };

        let parent = path.parent().ok_or_else(|| {
            WindowCoreError::Validation("record output path has no parent directory".to_string())
        })?;
        let parent_meta = std::fs::symlink_metadata(parent).map_err(|error| {
            WindowCoreError::Validation(format!(
                "record output parent directory '{}' is unavailable: {error}",
                parent.display()
            ))
        })?;
        if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
            return Err(WindowCoreError::Validation(format!(
                "record output parent '{}' must be a real directory",
                parent.display()
            )));
        }

        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.is_file() {
                    return Err(WindowCoreError::Validation(format!(
                        "record output '{}' must not be a symlink or directory",
                        path.display()
                    )));
                }
                if !overwrite {
                    return Err(WindowCoreError::Validation(format!(
                        "record output '{}' already exists; pass --overwrite to replace it",
                        path.display()
                    )));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(WindowCoreError::Validation(format!(
                    "could not inspect record output '{}': {error}",
                    path.display()
                )));
            }
        }

        Ok(Self {
            out: path,
            format,
            duration_seconds,
            overwrite,
        })
    }
}

pub fn find_system_ffmpeg() -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    let binary_name = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub fn record_window(
    app: &AppHandle,
    window: &WebviewWindow,
    window_session_id: &str,
    spec: &RecordSpec,
) -> Result<RecordResult, String> {
    let Some(ffmpeg_path) = find_system_ffmpeg() else {
        show_missing_ffmpeg_notice(app, window);
        return Err(
            "ffmpeg is required for window recording but was not found on PATH. Install ffmpeg to enable recording."
                .to_string(),
        );
    };

    let parent = spec
        .out
        .parent()
        .ok_or_else(|| "record output path has no parent directory".to_string())?;
    let temp_file = tempfile::Builder::new()
        .prefix(".portus-rec-")
        .suffix(spec.format.extension())
        .tempfile_in(parent)
        .map_err(|error| format!("could not create temporary recording file: {error}"))?;
    let temp_path = temp_file.path().to_path_buf();

    let mut command = Command::new(&ffmpeg_path);
    command
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "image2pipe",
            "-vcodec",
            "png",
            "-framerate",
            &RECORD_FPS.to_string(),
            "-i",
            "pipe:0",
            "-vf",
            "pad=ceil(iw/2)*2:ceil(ih/2)*2",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    match spec.format {
        RecordFormat::Mp4 => {
            command.args([
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-pix_fmt",
                "yuv420p",
                "-movflags",
                "+faststart",
            ]);
        }
        RecordFormat::Webm => {
            command.args([
                "-c:v",
                "libvpx-vp9",
                "-deadline",
                "realtime",
                "-cpu-used",
                "5",
                "-pix_fmt",
                "yuv420p",
            ]);
        }
    }
    command.arg(&temp_path);

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = command
        .spawn()
        .map_err(|error| format!("could not start ffmpeg: {error}"))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "ffmpeg stdin pipe was unavailable".to_string())?;

    let target_duration = Duration::from_secs_f64(spec.duration_seconds);
    let frame_interval = Duration::from_secs_f64(1.0 / RECORD_FPS as f64);
    let started_at = Instant::now();
    let mut captured_frames = 0_u64;
    let mut capture_error: Option<String> = None;

    loop {
        let tick_start = Instant::now();
        match crate::screenshot::capture_png_bytes(window) {
            Ok(png_bytes) => {
                if let Err(error) = stdin.write_all(&png_bytes) {
                    capture_error = Some(format!("ffmpeg pipe write failed: {error}"));
                    break;
                }
                captured_frames += 1;
            }
            Err(error) => {
                capture_error = Some(format!("frame capture failed: {error}"));
                break;
            }
        }

        let elapsed = started_at.elapsed();
        if elapsed >= target_duration {
            break;
        }
        let remaining = target_duration.saturating_sub(elapsed);
        let sleep_for = frame_interval
            .saturating_sub(tick_start.elapsed())
            .min(remaining);
        if !sleep_for.is_zero() {
            std::thread::sleep(sleep_for);
        }
    }

    drop(stdin);
    let output = child
        .wait_with_output()
        .map_err(|error| format!("failed waiting for ffmpeg to finish: {error}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let detail = if stderr.is_empty() {
            capture_error.unwrap_or_else(|| format!("exit status {}", output.status))
        } else {
            stderr.chars().take(512).collect()
        };
        return Err(format!("ffmpeg recording failed: {detail}"));
    }
    if let Some(error) = capture_error {
        return Err(error);
    }
    if captured_frames == 0 {
        return Err("recording captured zero frames".to_string());
    }

    persist_recording(temp_file, &spec.out, spec.overwrite)?;
    let bytes = std::fs::metadata(&spec.out)
        .map_err(|error| format!("could not inspect recorded output file: {error}"))?
        .len();

    Ok(RecordResult {
        window_session_id: window_session_id.to_string(),
        path: spec.out.to_string_lossy().into_owned(),
        duration_seconds: spec.duration_seconds,
        bytes,
    })
}

fn persist_recording(
    temp_file: tempfile::NamedTempFile,
    dest: &Path,
    overwrite: bool,
) -> Result<(), String> {
    if overwrite {
        match std::fs::symlink_metadata(dest) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_file() {
                    return Err(
                        "record output changed to a non-regular file before persistence"
                            .to_string(),
                    );
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(format!(
                    "could not re-check record output before persistence: {error}"
                ));
            }
        }
        temp_file.persist(dest).map_err(|error| {
            format!(
                "could not atomically replace record output: {}",
                error.error
            )
        })?;
    } else {
        temp_file
            .persist_noclobber(dest)
            .map_err(|error| format!("could not persist record output: {}", error.error))?;
    }
    Ok(())
}

fn show_missing_ffmpeg_notice(app: &AppHandle, parent: &WebviewWindow) {
    if let Some(existing) = app.get_webview_window(MISSING_FFMPEG_WINDOW_LABEL) {
        let _ = existing.set_focus();
        return;
    }

    let install_hint = if cfg!(windows) {
        "winget install --id Gyan.FFmpeg -e"
    } else {
        "sudo apt install ffmpeg   # or dnf / pacman"
    };
    let script = missing_ffmpeg_dialog_script(install_hint);
    let close_app = app.clone();

    let Ok(dialog) = WebviewWindowBuilder::new(
        app,
        MISSING_FFMPEG_WINDOW_LABEL,
        WebviewUrl::App("index.html".into()),
    )
    .title("Portus Window — ffmpeg Required for Recording")
    .inner_size(NOTICE_DIALOG_WIDTH, NOTICE_DIALOG_HEIGHT)
    .resizable(false)
    .minimizable(false)
    .maximizable(false)
    .always_on_top(true)
    .focused(false)
    .visible(false)
    .initialization_script(&script)
    .on_navigation(move |url| {
        if url.scheme() == "portus-notice" && url.host_str() == Some("close") {
            if let Some(win) = close_app.get_webview_window(MISSING_FFMPEG_WINDOW_LABEL) {
                let _ = win.destroy();
            }
            return false;
        }
        crate::auth_session::consent::is_trusted_consent_app_url(url)
    })
    .on_new_window(|_, _| NewWindowResponse::Deny)
    .build() else {
        return;
    };

    #[cfg(target_os = "linux")]
    {
        use gtk::prelude::GtkWindowExt;
        if let (Ok(gtk_dialog), Ok(gtk_parent)) = (dialog.gtk_window(), parent.gtk_window()) {
            gtk_dialog.set_type_hint(gtk::gdk::WindowTypeHint::Dialog);
            gtk_dialog.set_transient_for(Some(&gtk_parent));
            gtk_dialog.set_skip_taskbar_hint(true);
            gtk_dialog.set_modal(false);
        }
    }

    if let (Ok(parent_pos), Ok(parent_size), Ok(dialog_size)) = (
        parent.outer_position(),
        parent.outer_size(),
        dialog.outer_size(),
    ) {
        let x = parent_pos.x + ((parent_size.width as i32 - dialog_size.width as i32) / 2);
        let y = parent_pos.y + ((parent_size.height as i32 - dialog_size.height as i32) / 2);
        let _ = dialog.set_position(Position::Physical(PhysicalPosition::new(x, y)));
    } else {
        let _ = dialog.center();
    }

    let _ = dialog.show().and_then(|_| dialog.set_focus());
}

fn missing_ffmpeg_dialog_script(install_hint: &str) -> String {
    let hint_json = serde_json::to_string(install_hint).expect("install hint is serializable");
    format!(
        r#"(() => {{
const installHint={hint_json};
const render=()=>{{
  document.head.innerHTML='';
  document.body.innerHTML='';
  const style=document.createElement('style');
  style.textContent=`html,body{{margin:0;width:100%;height:100%;background:#0d1117;color:#f5f7fa;font-family:system-ui,-apple-system,sans-serif;box-sizing:border-box;overflow:hidden}}*{{box-sizing:border-box}}.dialog{{display:flex;flex-direction:column;justify-content:space-between;height:100%;padding:22px 24px}}.eyebrow{{margin:0 0 8px;font-size:11px;letter-spacing:.16em;color:#8b949e;text-transform:uppercase}}h1{{margin:0 0 10px;font-size:19px;line-height:1.25;font-weight:650}}p{{margin:0 0 12px;font-size:13px;line-height:1.45;color:#c9d1d9}}code{{display:block;padding:10px 12px;border-radius:8px;background:#161b22;border:1px solid #30363d;color:#e6edf3;font-size:12px;font-family:ui-monospace,SFMono-Regular,Consolas,monospace;user-select:all}}.actions{{display:flex;justify-content:flex-end;margin-top:16px}}button{{font:inherit;font-size:13px;cursor:pointer;padding:9px 18px;border-radius:8px;font-weight:650;background:#f0f6fc;color:#0d1117;border:1px solid #f0f6fc}}button:focus-visible{{outline:2px solid #58a6ff;outline-offset:2px}}`;
  document.head.append(style);

  const main=document.createElement('main');
  main.className='dialog';
  main.setAttribute('role','alertdialog');
  main.setAttribute('aria-modal','true');

  const top=document.createElement('div');
  const eyebrow=document.createElement('p');
  eyebrow.className='eyebrow';
  eyebrow.textContent='PORTUS WINDOW';
  const title=document.createElement('h1');
  title.textContent='ffmpeg is not installed';
  const desc=document.createElement('p');
  desc.textContent='ffmpeg is optional for Portus Window, but it is required to record window video. Install it and ensure ffmpeg is on your PATH:';
  const cmd=document.createElement('code');
  cmd.textContent=installHint;
  top.append(eyebrow,title,desc,cmd);

  const actions=document.createElement('div');
  actions.className='actions';
  const ok=document.createElement('button');
  ok.type='button';
  ok.textContent='OK';
  const close=()=>{{ window.location.href='portus-notice://close'; }};
  ok.onclick=close;
  document.addEventListener('keydown',(event)=>{{if(event.key==='Escape'||event.key==='Enter') close();}});
  actions.append(ok);
  main.append(top,actions);
  document.body.append(main);
  ok.focus();
}};
if(document.readyState==='loading'){{
  document.addEventListener('DOMContentLoaded',render,{{once:true}});
}}else{{
  render();
}}
}})();"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_spec_validates_extension_duration_and_no_clobber() {
        let dir = tempfile::tempdir().unwrap();
        let mp4 = dir.path().join("demo.mp4");
        let webm = dir.path().join("demo.webm");
        let png = dir.path().join("demo.png");

        let spec = RecordSpec::from_request(mp4.to_str().unwrap(), 5.0, false).unwrap();
        assert_eq!(spec.format, RecordFormat::Mp4);

        let webm_spec = RecordSpec::from_request(webm.to_str().unwrap(), 0.1, false).unwrap();
        assert_eq!(webm_spec.format, RecordFormat::Webm);

        assert!(RecordSpec::from_request(png.to_str().unwrap(), 5.0, false).is_err());
        assert!(RecordSpec::from_request(mp4.to_str().unwrap(), f64::NAN, false).is_err());
        assert!(RecordSpec::from_request(mp4.to_str().unwrap(), 0.05, false).is_err());
        assert!(RecordSpec::from_request(mp4.to_str().unwrap(), 601.0, false).is_err());

        std::fs::write(&mp4, b"existing").unwrap();
        assert!(RecordSpec::from_request(mp4.to_str().unwrap(), 5.0, false).is_err());
        assert!(RecordSpec::from_request(mp4.to_str().unwrap(), 5.0, true).is_ok());
    }
}
