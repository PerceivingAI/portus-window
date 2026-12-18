use super::{AuthGrantTarget, AuthenticatedSessionAuthority, PendingAuthGrant};
use parking_lot::Mutex;
use serde::Serialize;
use std::collections::BTreeMap;
use std::sync::Arc;
use tauri::{
    webview::NewWindowResponse, AppHandle, Manager, PhysicalPosition, Position, WebviewUrl,
    WebviewWindow, WebviewWindowBuilder, WindowEvent,
};
use thiserror::Error;
use url::Url;
use uuid::Uuid;

const CONSENT_DIALOG_WIDTH: f64 = 520.0;
const CONSENT_DIALOG_HEIGHT: f64 = 380.0;
const CONSENT_WINDOW_PREFIX: &str = "portus-auth-consent-";

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AuthConsentView {
    pub domain: String,
    pub window_session_id: Option<String>,
    pub browser: String,
    pub scope: String,
    pub reason: Option<String>,
    pub provenance: &'static str,
}

#[derive(Clone)]
struct ConsentRecord {
    target: AuthGrantTarget,
    grant: PendingAuthGrant,
}

#[derive(Debug, Error)]
pub enum AuthConsentError {
    #[error("authenticated-session consent request is not pending")]
    NotPending,
    #[error("authenticated-session consent window could not be created: {0}")]
    Window(String),
    #[error("authenticated-session consent view could not be serialized: {0}")]
    Serialization(String),
}

pub struct AuthConsentController {
    app: AppHandle,
    authority: Arc<AuthenticatedSessionAuthority>,
    by_token: Mutex<BTreeMap<String, ConsentRecord>>,
    by_target: Mutex<BTreeMap<AuthGrantTarget, String>>,
}

impl AuthConsentController {
    pub fn new(app: AppHandle, authority: Arc<AuthenticatedSessionAuthority>) -> Self {
        Self {
            app,
            authority,
            by_token: Mutex::new(BTreeMap::new()),
            by_target: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn present(self: &Arc<Self>, target: &AuthGrantTarget) -> Result<(), AuthConsentError> {
        let grant = self
            .authority
            .pending_grant(target)
            .ok_or(AuthConsentError::NotPending)?;
        let existing_token = { self.by_target.lock().get(target).cloned() };
        if let Some(token) = existing_token {
            let existing = self.by_token.lock().get(&token).cloned();
            if existing
                .as_ref()
                .is_some_and(|record| record.grant == grant)
            {
                if let Some(dialog) = self.app.get_webview_window(&consent_window_label(&token)) {
                    let _ = dialog.set_focus();
                    return Ok(());
                }
            }
            self.remove_record(&token);
            self.close_consent_window(&token);
        }

        let target_window_session_id = match grant.window_session_id.as_deref() {
            Some(window_session_id) => window_session_id.to_string(),
            None => {
                return Err(AuthConsentError::Window(
                    "consent request has no presentation window".to_string(),
                ));
            }
        };
        let parent = self
            .app
            .get_webview_window(&target_window_session_id)
            .ok_or_else(|| {
                AuthConsentError::Window("target window is no longer open".to_string())
            })?;

        let token = Uuid::new_v4().simple().to_string();
        let view = AuthConsentView::from(&grant);
        let payload = serde_json::to_string(&view)
            .map_err(|error| AuthConsentError::Serialization(error.to_string()))?;

        let record = ConsentRecord {
            target: target.clone(),
            grant,
        };
        self.by_token.lock().insert(token.clone(), record);
        self.by_target.lock().insert(target.clone(), token.clone());

        let label = consent_window_label(&token);
        let script = consent_dialog_script(&token, &payload);
        let nav_controller = Arc::downgrade(self);
        let nav_token = token.clone();
        let nav_window_id = target_window_session_id.clone();

        let dialog =
            WebviewWindowBuilder::new(&self.app, label, WebviewUrl::App("index.html".into()))
                .title("Portus Window — Browser Session Permission")
                .inner_size(CONSENT_DIALOG_WIDTH, CONSENT_DIALOG_HEIGHT)
                .resizable(false)
                .minimizable(false)
                .maximizable(false)
                .always_on_top(true)
                .focused(false)
                .visible(false)
                .initialization_script(&script)
                .on_navigation(move |url| {
                    if let Some((decision_token, approve)) = consent_navigation_decision(url) {
                        if decision_token == nav_token {
                            if let Some(controller) = nav_controller.upgrade() {
                                controller.decide_for_window(
                                    &decision_token,
                                    &nav_window_id,
                                    approve,
                                );
                            }
                        }
                        return false;
                    }
                    is_trusted_consent_app_url(url)
                })
                .on_new_window(|_, _| NewWindowResponse::Deny)
                .build()
                .map_err(|error| {
                    self.remove_record(&token);
                    AuthConsentError::Window(error.to_string())
                })?;

        configure_platform_dialog_hints(&dialog, &parent);
        position_dialog_over_parent(&dialog, &parent);

        let event_controller = Arc::downgrade(self);
        let event_token = token.clone();
        dialog.on_window_event(move |event| {
            if matches!(
                event,
                WindowEvent::CloseRequested { .. } | WindowEvent::Destroyed
            ) {
                if let Some(controller) = event_controller.upgrade() {
                    controller.cancel_if_pending(&event_token);
                }
            }
        });

        if let Err(error) = dialog.show().and_then(|_| dialog.set_focus()) {
            self.remove_record(&token);
            let _ = dialog.destroy();
            return Err(AuthConsentError::Window(error.to_string()));
        }
        Ok(())
    }

    pub fn cancel_window(&self, window_session_id: &str) {
        let tokens = self
            .by_token
            .lock()
            .iter()
            .filter(|(_, record)| {
                record.grant.window_session_id.as_deref() == Some(window_session_id)
            })
            .map(|(token, _)| token.clone())
            .collect::<Vec<_>>();
        for token in tokens {
            self.cancel_if_pending(&token);
            self.close_consent_window(&token);
        }
    }

    pub fn decide_for_window(&self, token: &str, window_session_id: &str, approve: bool) -> bool {
        let Some(record) = self.by_token.lock().get(token).cloned() else {
            return false;
        };
        let Some(target_window_id) = record.grant.window_session_id.as_deref() else {
            return false;
        };
        if target_window_id != window_session_id {
            return false;
        }
        self.remove_record(token);
        let result = if approve {
            self.authority
                .authorize_pending_exact(&record.target, &record.grant)
        } else {
            self.authority
                .deny_pending_exact(&record.target, &record.grant)
        };
        if let Err(error) = result {
            eprintln!(
                "Portus Window authenticated-session consent decision was stale or failed: {error}"
            );
        }
        self.close_consent_window(token);
        true
    }

    fn cancel_if_pending(&self, token: &str) {
        let Some(record) = self.remove_record(token) else {
            return;
        };
        if let Err(error) = self
            .authority
            .deny_pending_exact(&record.target, &record.grant)
        {
            eprintln!(
                "Portus Window authenticated-session consent cancellation was stale or failed: {error}"
            );
        }
    }

    fn remove_record(&self, token: &str) -> Option<ConsentRecord> {
        let record = self.by_token.lock().remove(token)?;
        let mut by_target = self.by_target.lock();
        if by_target
            .get(&record.target)
            .is_some_and(|current| current == token)
        {
            by_target.remove(&record.target);
        }
        Some(record)
    }

    fn close_consent_window(&self, token: &str) {
        if let Some(dialog) = self.app.get_webview_window(&consent_window_label(token)) {
            let _ = dialog.destroy();
        }
    }
}

fn consent_window_label(token: &str) -> String {
    format!("{CONSENT_WINDOW_PREFIX}{token}")
}

fn configure_platform_dialog_hints(dialog: &WebviewWindow, parent: &WebviewWindow) {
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
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (dialog, parent);
    }
}

fn position_dialog_over_parent(dialog: &WebviewWindow, parent: &WebviewWindow) {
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
}

impl From<&PendingAuthGrant> for AuthConsentView {
    fn from(grant: &PendingAuthGrant) -> Self {
        Self {
            domain: grant.domain.clone(),
            window_session_id: grant.window_session_id.clone(),
            browser: format!("{:?}", grant.browser).to_ascii_lowercase(),
            scope: format!("{:?}", grant.scope).to_ascii_lowercase(),
            reason: grant.reason.clone(),
            provenance: "local_agent_ipc",
        }
    }
}

pub(crate) fn is_trusted_consent_app_url(url: &Url) -> bool {
    if url.as_str() == "about:blank" {
        return true;
    }
    let is_tauri_scheme = url.scheme() == "tauri" && url.host_str() == Some("localhost");
    let is_webview2_tauri = (url.scheme() == "http" || url.scheme() == "https")
        && url.host_str() == Some("tauri.localhost");
    (is_tauri_scheme || is_webview2_tauri) && (url.path() == "/" || url.path() == "/index.html")
}

pub(crate) fn consent_navigation_decision(url: &Url) -> Option<(String, bool)> {
    if url.scheme() != "portus-consent" {
        return None;
    }
    let approve = match url.host_str() {
        Some("approve") => true,
        Some("deny") => false,
        _ => return None,
    };
    let token = url
        .query_pairs()
        .find(|(key, _)| key == "token")
        .map(|(_, value)| value.into_owned())?;
    if token.is_empty() {
        return None;
    }
    Some((token, approve))
}

fn consent_dialog_script(token: &str, payload: &str) -> String {
    let token = serde_json::to_string(token).expect("consent token is serializable");
    format!(
        r#"(() => {{
const token={token};
const data={payload};
const render=()=>{{
  document.head.innerHTML='';
  document.body.innerHTML='';
  const meta=document.createElement('meta');
  meta.setAttribute('http-equiv','Content-Security-Policy');
  meta.setAttribute('content',"default-src 'none'; style-src 'unsafe-inline'; script-src 'none'; object-src 'none'; base-uri 'none'");
  document.head.append(meta);
  const style=document.createElement('style');
  style.textContent=`html,body{{margin:0;width:100%;height:100%;background:#0d1117;color:#f5f7fa;font-family:system-ui,-apple-system,sans-serif;box-sizing:border-box;overflow:hidden}}*{{box-sizing:border-box}}.dialog{{display:flex;flex-direction:column;justify-content:space-between;height:100%;padding:24px 26px}}.eyebrow{{margin:0 0 8px;font-size:11px;letter-spacing:.16em;color:#8b949e;text-transform:uppercase}}h1{{margin:0 0 16px;font-size:20px;line-height:1.25;font-weight:650}}.details{{margin:0;display:grid;grid-template-columns:88px 1fr;gap:8px 12px;padding:14px 16px;border-radius:10px;background:#161b22;border:1px solid #30363d;font-size:13px}}.details dt{{color:#8b949e;font-weight:600}}.details dd{{margin:0;color:#e6edf3;word-break:break-word}}.note{{margin:14px 0 0;font-size:12px;color:#8b949e;line-height:1.4}}.actions{{display:flex;justify-content:flex-end;gap:10px;margin-top:20px}}button{{font:inherit;font-size:13px;cursor:pointer;padding:9px 16px;border-radius:8px;font-weight:650}}.deny{{color:#e6edf3;background:transparent;border:1px solid #484f58}}.allow{{background:#f0f6fc;color:#0d1117;border:1px solid #f0f6fc}}button:focus-visible{{outline:2px solid #58a6ff;outline-offset:2px}}`;
  document.head.append(style);

  const main=document.createElement('main');
  main.className='dialog';
  main.setAttribute('role','dialog');
  main.setAttribute('aria-modal','true');

  const top=document.createElement('div');
  const eyebrow=document.createElement('p');
  eyebrow.className='eyebrow';
  eyebrow.textContent='PORTUS WINDOW';
  const title=document.createElement('h1');
  title.textContent='Allow browser session access?';

  const dl=document.createElement('dl');
  dl.className='details';
  const addRow=(label,value)=>{{
    if(!value) return;
    const dt=document.createElement('dt'); dt.textContent=label;
    const dd=document.createElement('dd'); dd.textContent=String(value);
    dl.append(dt,dd);
  }};
  addRow('Domain',data.domain);
  addRow('Browser',data.browser);
  addRow('Scope',data.scope);
  addRow('Reason',data.reason);
  addRow('Source',data.provenance);

  const note=document.createElement('p');
  note.className='note';
  note.textContent='Cookies stay inside this isolated Portus Window session and are never returned to the agent.';

  top.append(eyebrow,title,dl,note);

  const actions=document.createElement('div');
  actions.className='actions';
  const deny=document.createElement('button');
  deny.type='button'; deny.className='deny'; deny.textContent='Deny';
  const allow=document.createElement('button');
  allow.type='button'; allow.className='allow'; allow.textContent='Allow';

  let decided=false;
  const decide=(value)=>{{
    if(decided) return;
    decided=true;
    window.location.href='portus-consent://'+(value?'approve':'deny')+'?token='+encodeURIComponent(token);
  }};
  deny.onclick=()=>decide(false);
  allow.onclick=()=>decide(true);
  document.addEventListener('keydown',(event)=>{{if(event.key==='Escape') decide(false);}});

  actions.append(deny,allow);
  main.append(top,actions);
  document.body.append(main);
  deny.focus();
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
    use crate::auth_session::AuthSiteBundle;
    use portus_window_protocol::{AuthSessionScope, BrowserKind};

    #[test]
    fn consent_navigation_accepts_only_explicit_local_decisions() {
        assert_eq!(
            consent_navigation_decision(&Url::parse("portus-consent://approve?token=abc").unwrap()),
            Some(("abc".to_string(), true))
        );
        assert_eq!(
            consent_navigation_decision(&Url::parse("portus-consent://deny?token=abc").unwrap()),
            Some(("abc".to_string(), false))
        );
        assert_eq!(
            consent_navigation_decision(&Url::parse("https://example.com").unwrap()),
            None
        );
        assert_eq!(
            consent_navigation_decision(&Url::parse("portus-consent://other").unwrap()),
            None
        );
    }

    #[test]
    fn trusted_consent_app_url_allows_only_bundled_app_document() {
        assert!(is_trusted_consent_app_url(
            &Url::parse("tauri://localhost/index.html").unwrap()
        ));
        assert!(is_trusted_consent_app_url(
            &Url::parse("http://tauri.localhost/index.html").unwrap()
        ));
        assert!(is_trusted_consent_app_url(
            &Url::parse("https://tauri.localhost/").unwrap()
        ));
        assert!(is_trusted_consent_app_url(
            &Url::parse("about:blank").unwrap()
        ));
        assert!(!is_trusted_consent_app_url(
            &Url::parse("https://example.com/index.html").unwrap()
        ));
        assert!(!is_trusted_consent_app_url(
            &Url::parse("file:///etc/passwd").unwrap()
        ));
    }

    #[test]
    fn consent_view_contains_provenance_but_no_cookie_material() {
        let grant = PendingAuthGrant {
            target: AuthGrantTarget::Window("wsess_0123456789abcdef0123456789abcdef".to_string()),
            domain: "example.com".to_string(),
            window_session_id: Some("wsess_0123456789abcdef0123456789abcdef".to_string()),
            browser: BrowserKind::Firefox,
            scope: AuthSessionScope::Session,
            reason: Some("Open the signed-in page".to_string()),
            cookie_domains: vec!["example.com".to_string()],
            bundle: AuthSiteBundle::ExactDomain,
        };
        let view = AuthConsentView::from(&grant);
        let json = serde_json::to_string(&view).unwrap();
        assert_eq!(view.provenance, "local_agent_ipc");
        assert!(json.contains("example.com"));
        for forbidden in ["cookie", "token", "authorization", "secret-value"] {
            assert!(!json.contains(forbidden));
        }

        let script = consent_dialog_script("tok123", &json);
        assert!(script.contains("addRow('Domain',data.domain)"));
        assert!(script.contains("addRow('Browser',data.browser)"));
        assert!(script.contains("addRow('Scope',data.scope)"));
        assert!(script.contains("addRow('Reason',data.reason)"));
        assert!(script.contains("deny.focus()"));
        assert!(!consent_window_label("tok123").starts_with("wsess_"));
    }
}
