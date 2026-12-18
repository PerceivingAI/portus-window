use crate::auth_session::consent::is_trusted_consent_app_url;
use parking_lot::Mutex;
use portus_window_protocol::{
    ConfirmResult, NotifyResult, MAX_CONFIRM_TIMEOUT_MS, MAX_PROMPT_LABEL_CHARS,
    MAX_PROMPT_MESSAGE_CHARS, MAX_PROMPT_TITLE_CHARS,
};
use serde::Serialize;
use std::sync::{mpsc, Arc};
use std::time::Duration;
use tauri::{
    webview::NewWindowResponse, AppHandle, Manager, PhysicalPosition, Position, WebviewUrl,
    WebviewWindow, WebviewWindowBuilder, WindowEvent,
};
use thiserror::Error;
use url::Url;
use uuid::Uuid;

const PROMPT_WINDOW_PREFIX: &str = "portus-prompt-";
const PROMPT_DIALOG_WIDTH: f64 = 480.0;
const PROMPT_DIALOG_HEIGHT: f64 = 290.0;

#[derive(Debug, Error)]
pub enum PromptError {
    #[error("{0}")]
    Validation(String),
    #[error("{0}")]
    Operation(String),
    #[error("confirmation prompt timed out after {0} ms")]
    Timeout(u64),
}

#[derive(Serialize)]
struct NotifyPayload<'a> {
    title: &'a str,
    message: &'a str,
}

#[derive(Serialize)]
struct ConfirmPayload<'a> {
    title: &'a str,
    message: &'a str,
    approve_label: &'a str,
    deny_label: &'a str,
}

pub fn validate_notify(title: &str, message: &str) -> Result<(String, String), PromptError> {
    let title = title.trim();
    if title.is_empty() || title.chars().count() > MAX_PROMPT_TITLE_CHARS {
        return Err(PromptError::Validation(format!(
            "notify title must be between 1 and {MAX_PROMPT_TITLE_CHARS} characters"
        )));
    }
    let message = message.trim();
    if message.is_empty() || message.chars().count() > MAX_PROMPT_MESSAGE_CHARS {
        return Err(PromptError::Validation(format!(
            "notify message must be between 1 and {MAX_PROMPT_MESSAGE_CHARS} characters"
        )));
    }
    Ok((title.to_string(), message.to_string()))
}

pub fn validate_confirm(
    title: &str,
    message: &str,
    approve_label: Option<&str>,
    deny_label: Option<&str>,
    timeout_ms: u64,
) -> Result<(String, String, String, String), PromptError> {
    let (title, message) = validate_notify(title, message)?;
    if !(100..=MAX_CONFIRM_TIMEOUT_MS).contains(&timeout_ms) {
        return Err(PromptError::Validation(format!(
            "confirm timeout must be between 100 and {MAX_CONFIRM_TIMEOUT_MS} ms"
        )));
    }
    let approve = approve_label.map(str::trim).unwrap_or("Approve");
    if approve.is_empty() || approve.chars().count() > MAX_PROMPT_LABEL_CHARS {
        return Err(PromptError::Validation(format!(
            "approve label must be between 1 and {MAX_PROMPT_LABEL_CHARS} characters"
        )));
    }
    let deny = deny_label.map(str::trim).unwrap_or("Cancel");
    if deny.is_empty() || deny.chars().count() > MAX_PROMPT_LABEL_CHARS {
        return Err(PromptError::Validation(format!(
            "deny label must be between 1 and {MAX_PROMPT_LABEL_CHARS} characters"
        )));
    }
    Ok((title, message, approve.to_string(), deny.to_string()))
}

pub fn show_notify(
    app: &AppHandle,
    parent: Option<&WebviewWindow>,
    title: &str,
    message: &str,
) -> Result<NotifyResult, PromptError> {
    let (title, message) = validate_notify(title, message)?;
    let token = Uuid::new_v4().simple().to_string();
    let label = format!("{PROMPT_WINDOW_PREFIX}notify-{token}");
    let payload = serde_json::to_string(&NotifyPayload {
        title: &title,
        message: &message,
    })
    .map_err(|error| PromptError::Operation(error.to_string()))?;
    let script = notify_dialog_script(&token, &payload);

    let close_app = app.clone();
    let close_label = label.clone();
    let expected_token = token.clone();

    let dialog = WebviewWindowBuilder::new(app, label, WebviewUrl::App("index.html".into()))
        .title(format!("Portus Window — {title}"))
        .inner_size(PROMPT_DIALOG_WIDTH, PROMPT_DIALOG_HEIGHT)
        .resizable(false)
        .minimizable(false)
        .maximizable(false)
        .always_on_top(true)
        .focused(false)
        .visible(false)
        .initialization_script(&script)
        .on_navigation(move |url| {
            if is_prompt_decision(url, "close", &expected_token) {
                if let Some(win) = close_app.get_webview_window(&close_label) {
                    let _ = win.destroy();
                }
                return false;
            }
            is_trusted_consent_app_url(url)
        })
        .on_new_window(|_, _| NewWindowResponse::Deny)
        .build()
        .map_err(|error| PromptError::Operation(error.to_string()))?;

    configure_dialog_window(&dialog, parent);
    dialog
        .show()
        .and_then(|_| dialog.set_focus())
        .map_err(|error| {
            let _ = dialog.destroy();
            PromptError::Operation(error.to_string())
        })?;

    Ok(NotifyResult { presented: true })
}

pub fn show_confirm(
    app: &AppHandle,
    parent: Option<&WebviewWindow>,
    title: &str,
    message: &str,
    approve_label: Option<&str>,
    deny_label: Option<&str>,
    timeout_ms: u64,
) -> Result<ConfirmResult, PromptError> {
    let (title, message, approve_label, deny_label) =
        validate_confirm(title, message, approve_label, deny_label, timeout_ms)?;
    let token = Uuid::new_v4().simple().to_string();
    let label = format!("{PROMPT_WINDOW_PREFIX}confirm-{token}");
    let payload = serde_json::to_string(&ConfirmPayload {
        title: &title,
        message: &message,
        approve_label: &approve_label,
        deny_label: &deny_label,
    })
    .map_err(|error| PromptError::Operation(error.to_string()))?;
    let script = confirm_dialog_script(&token, &payload);

    let (sender, receiver) = mpsc::sync_channel::<ConfirmResult>(1);
    let shared_sender = Arc::new(Mutex::new(Some(sender)));

    let nav_sender = Arc::clone(&shared_sender);
    let nav_app = app.clone();
    let nav_label = label.clone();
    let expected_token = token.clone();

    let dialog =
        WebviewWindowBuilder::new(app, label.clone(), WebviewUrl::App("index.html".into()))
            .title(format!("Portus Window — {title}"))
            .inner_size(PROMPT_DIALOG_WIDTH, PROMPT_DIALOG_HEIGHT)
            .resizable(false)
            .minimizable(false)
            .maximizable(false)
            .always_on_top(true)
            .focused(false)
            .visible(false)
            .initialization_script(&script)
            .on_navigation(move |url| {
                let decision = if is_prompt_decision(url, "approve", &expected_token) {
                    Some(ConfirmResult {
                        approved: true,
                        dismissed: false,
                    })
                } else if is_prompt_decision(url, "deny", &expected_token) {
                    Some(ConfirmResult {
                        approved: false,
                        dismissed: false,
                    })
                } else if is_prompt_decision(url, "dismiss", &expected_token) {
                    Some(ConfirmResult {
                        approved: false,
                        dismissed: true,
                    })
                } else {
                    None
                };
                if let Some(result) = decision {
                    if let Some(tx) = nav_sender.lock().take() {
                        let _ = tx.send(result);
                    }
                    if let Some(win) = nav_app.get_webview_window(&nav_label) {
                        let _ = win.destroy();
                    }
                    return false;
                }
                is_trusted_consent_app_url(url)
            })
            .on_new_window(|_, _| NewWindowResponse::Deny)
            .build()
            .map_err(|error| PromptError::Operation(error.to_string()))?;

    configure_dialog_window(&dialog, parent);

    let event_sender = Arc::clone(&shared_sender);
    dialog.on_window_event(move |event| {
        if matches!(
            event,
            WindowEvent::CloseRequested { .. } | WindowEvent::Destroyed
        ) {
            if let Some(tx) = event_sender.lock().take() {
                let _ = tx.send(ConfirmResult {
                    approved: false,
                    dismissed: true,
                });
            }
        }
    });

    if let Err(error) = dialog.show().and_then(|_| dialog.set_focus()) {
        let _ = dialog.destroy();
        return Err(PromptError::Operation(error.to_string()));
    }

    match receiver.recv_timeout(Duration::from_millis(timeout_ms)) {
        Ok(result) => Ok(result),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            let _ = shared_sender.lock().take();
            if let Some(win) = app.get_webview_window(&label) {
                let _ = win.destroy();
            }
            Err(PromptError::Timeout(timeout_ms))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => Ok(ConfirmResult {
            approved: false,
            dismissed: true,
        }),
    }
}

fn configure_dialog_window(dialog: &WebviewWindow, parent: Option<&WebviewWindow>) {
    #[cfg(target_os = "linux")]
    {
        use gtk::prelude::GtkWindowExt;
        if let Ok(gtk_dialog) = dialog.gtk_window() {
            gtk_dialog.set_type_hint(gtk::gdk::WindowTypeHint::Dialog);
            gtk_dialog.set_skip_taskbar_hint(true);
            gtk_dialog.set_modal(false);
            if let Some(parent_window) = parent {
                if let Ok(gtk_parent) = parent_window.gtk_window() {
                    gtk_dialog.set_transient_for(Some(&gtk_parent));
                }
            }
        }
    }

    if let Some(parent_window) = parent {
        if let (Ok(parent_pos), Ok(parent_size), Ok(dialog_size)) = (
            parent_window.outer_position(),
            parent_window.outer_size(),
            dialog.outer_size(),
        ) {
            let x = parent_pos.x + ((parent_size.width as i32 - dialog_size.width as i32) / 2);
            let y = parent_pos.y + ((parent_size.height as i32 - dialog_size.height as i32) / 2);
            let _ = dialog.set_position(Position::Physical(PhysicalPosition::new(x, y)));
            return;
        }
    }
    let _ = dialog.center();
}

fn is_prompt_decision(url: &Url, action: &str, expected_token: &str) -> bool {
    if url.scheme() != "portus-prompt" || url.host_str() != Some(action) {
        return false;
    }
    url.query_pairs()
        .find(|(key, _)| key == "token")
        .is_some_and(|(_, value)| value == expected_token)
}

fn notify_dialog_script(token: &str, payload: &str) -> String {
    let token = serde_json::to_string(token).expect("prompt token is serializable");
    format!(
        r#"(() => {{
const token={token};
const data={payload};
const render=()=>{{
  document.head.innerHTML='';
  document.body.innerHTML='';
  const style=document.createElement('style');
  style.textContent=`html,body{{margin:0;width:100%;height:100%;background:#0d1117;color:#f5f7fa;font-family:system-ui,-apple-system,sans-serif;box-sizing:border-box;overflow:hidden}}*{{box-sizing:border-box}}.dialog{{display:flex;flex-direction:column;justify-content:space-between;height:100%;padding:24px 26px}}.eyebrow{{margin:0 0 8px;font-size:11px;letter-spacing:.16em;color:#8b949e;text-transform:uppercase}}h1{{margin:0 0 12px;font-size:20px;line-height:1.25;font-weight:650}}.msg{{margin:0;font-size:14px;line-height:1.5;color:#c9d1d9;white-space:pre-wrap;word-break:break-word;max-height:130px;overflow:auto}}.actions{{display:flex;justify-content:flex-end;margin-top:20px}}button{{font:inherit;font-size:13px;cursor:pointer;padding:9px 18px;border-radius:8px;font-weight:650;background:#f0f6fc;color:#0d1117;border:1px solid #f0f6fc}}button:focus-visible{{outline:2px solid #58a6ff;outline-offset:2px}}`;
  document.head.append(style);

  const main=document.createElement('main');
  main.className='dialog';
  main.setAttribute('role','alertdialog');
  main.setAttribute('aria-modal','true');
  const top=document.createElement('div');
  const eyebrow=document.createElement('p'); eyebrow.className='eyebrow'; eyebrow.textContent='PORTUS WINDOW';
  const title=document.createElement('h1'); title.textContent=data.title;
  const msg=document.createElement('p'); msg.className='msg'; msg.textContent=data.message;
  top.append(eyebrow,title,msg);
  const actions=document.createElement('div'); actions.className='actions';
  const ok=document.createElement('button'); ok.type='button'; ok.textContent='OK';
  const close=()=>{{ window.location.href='portus-prompt://close?token='+encodeURIComponent(token); }};
  ok.onclick=close;
  document.addEventListener('keydown',(e)=>{{if(e.key==='Escape'||e.key==='Enter') close();}});
  actions.append(ok);
  main.append(top,actions);
  document.body.append(main);
  ok.focus();
}};
if(document.readyState==='loading'){{ document.addEventListener('DOMContentLoaded',render,{{once:true}}); }}else{{ render(); }}
}})();"#
    )
}

fn confirm_dialog_script(token: &str, payload: &str) -> String {
    let token = serde_json::to_string(token).expect("prompt token is serializable");
    format!(
        r#"(() => {{
const token={token};
const data={payload};
const render=()=>{{
  document.head.innerHTML='';
  document.body.innerHTML='';
  const style=document.createElement('style');
  style.textContent=`html,body{{margin:0;width:100%;height:100%;background:#0d1117;color:#f5f7fa;font-family:system-ui,-apple-system,sans-serif;box-sizing:border-box;overflow:hidden}}*{{box-sizing:border-box}}.dialog{{display:flex;flex-direction:column;justify-content:space-between;height:100%;padding:24px 26px}}.eyebrow{{margin:0 0 8px;font-size:11px;letter-spacing:.16em;color:#8b949e;text-transform:uppercase}}h1{{margin:0 0 12px;font-size:20px;line-height:1.25;font-weight:650}}.msg{{margin:0;font-size:14px;line-height:1.5;color:#c9d1d9;white-space:pre-wrap;word-break:break-word;max-height:130px;overflow:auto}}.actions{{display:flex;justify-content:flex-end;gap:10px;margin-top:20px}}button{{font:inherit;font-size:13px;cursor:pointer;padding:9px 16px;border-radius:8px;font-weight:650}}.deny{{color:#e6edf3;background:transparent;border:1px solid #484f58}}.allow{{background:#f0f6fc;color:#0d1117;border:1px solid #f0f6fc}}button:focus-visible{{outline:2px solid #58a6ff;outline-offset:2px}}`;
  document.head.append(style);

  const main=document.createElement('main');
  main.className='dialog';
  main.setAttribute('role','dialog');
  main.setAttribute('aria-modal','true');
  const top=document.createElement('div');
  const eyebrow=document.createElement('p'); eyebrow.className='eyebrow'; eyebrow.textContent='PORTUS WINDOW';
  const title=document.createElement('h1'); title.textContent=data.title;
  const msg=document.createElement('p'); msg.className='msg'; msg.textContent=data.message;
  top.append(eyebrow,title,msg);
  const actions=document.createElement('div'); actions.className='actions';
  const deny=document.createElement('button'); deny.type='button'; deny.className='deny'; deny.textContent=data.deny_label;
  const allow=document.createElement('button'); allow.type='button'; allow.className='allow'; allow.textContent=data.approve_label;
  let decided=false;
  const send=(action)=>{{ if(decided) return; decided=true; window.location.href='portus-prompt://'+action+'?token='+encodeURIComponent(token); }};
  deny.onclick=()=>send('deny');
  allow.onclick=()=>send('approve');
  document.addEventListener('keydown',(e)=>{{if(e.key==='Escape') send('dismiss');}});
  actions.append(deny,allow);
  main.append(top,actions);
  document.body.append(main);
  deny.focus();
}};
if(document.readyState==='loading'){{ document.addEventListener('DOMContentLoaded',render,{{once:true}}); }}else{{ render(); }}
}})();"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_validation_enforces_non_empty_bounded_fields() {
        assert!(validate_notify("", "body").is_err());
        assert!(validate_notify("Title", "").is_err());
        assert!(validate_notify("Title", "Body").is_ok());

        assert!(validate_confirm("Title", "Body", None, None, 50).is_err());
        assert!(validate_confirm("Title", "Body", Some(""), None, 5000).is_err());
        let (t, m, a, d) = validate_confirm("Title", "Body", None, None, 5000).unwrap();
        assert_eq!(
            (t, m, a, d),
            (
                "Title".into(),
                "Body".into(),
                "Approve".into(),
                "Cancel".into()
            )
        );
    }

    #[test]
    fn prompt_decision_url_checks_exact_token() {
        let ok_url = Url::parse("portus-prompt://approve?token=abc").unwrap();
        assert!(is_prompt_decision(&ok_url, "approve", "abc"));
        assert!(!is_prompt_decision(&ok_url, "deny", "abc"));
        assert!(!is_prompt_decision(&ok_url, "approve", "other"));
    }
}
