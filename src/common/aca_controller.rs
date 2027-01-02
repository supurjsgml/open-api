use std::sync::Arc;

use axum::{
    Form, Router,
    extract::{Query, State},
    http::{HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
    routing::get,
};
use chrono::DateTime;
use chrono_tz::Asia::Seoul;
use serde::Deserialize;
use tracing::warn;

use crate::{
    AppState,
    common::aca_service::{
        self, RestartResult, RestartStatus, VerificationResult, VerificationStatus,
    },
};

#[derive(Debug, Deserialize)]
pub struct AcaRestartQuery {
    pub target: Option<String>,
    pub revision: Option<String>,
    pub exp: Option<String>,
    pub sig: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct AcaRestartForm {
    pub target: Option<String>,
    pub revision: Option<String>,
    pub scope: Option<String>,
    pub exp: Option<String>,
    pub sig: Option<String>,
}

/// Azure Container Apps 파드(리비전) 재시작 라우터를 생성합니다.
pub fn router() -> Router<Arc<AppState>> {
    Router::new().route("/api/aca/restart", get(confirm_restart).post(execute_restart))
}

/// GET /api/aca/restart - HMAC 서명을 검증하고 재시작 확인 HTML 페이지를 반환합니다.
pub async fn confirm_restart(
    State(state): State<Arc<AppState>>,
    Query(query): Query<AcaRestartQuery>,
) -> Response {
    let verification = aca_service::verify_restart_token(
        &state.config.aca,
        query.target.as_deref(),
        query.revision.as_deref(),
        query.exp.as_deref(),
        query.sig.as_deref(),
    );

    if !verification.is_valid() {
        warn!(
            "ACA 재시작 확인 페이지 요청 거부: status={:?}",
            verification.status
        );
        return html_response(
            verification_http_status(verification.status),
            render_message_page("재시작 요청 차단", &verification.message, false),
        );
    }

    let sig = query.sig.as_deref().unwrap_or("").trim();
    html_response(StatusCode::OK, render_confirm_page(&verification, sig))
}

/// POST /api/aca/restart - HMAC 서명을 재검증한 뒤 Managed Identity로 ACA 리비전을 재시작합니다.
pub async fn execute_restart(
    State(state): State<Arc<AppState>>,
    Form(form): Form<AcaRestartForm>,
) -> Response {
    let verification = aca_service::verify_restart_token(
        &state.config.aca,
        form.target.as_deref(),
        form.revision.as_deref(),
        form.exp.as_deref(),
        form.sig.as_deref(),
    );

    if !verification.is_valid() {
        warn!(
            "ACA 재시작 실행 요청 거부: status={:?}",
            verification.status
        );
        return html_response(
            verification_http_status(verification.status),
            render_message_page("재시작 실행 거부", &verification.message, false),
        );
    }

    let scope = form.scope.as_deref().unwrap_or("revision");
    let restart_all = scope.eq_ignore_ascii_case("all") || verification.revision.is_empty();

    let result = aca_service::restart_container_app(
        &state.http_client,
        &state.config.aca,
        &state.aca_cooldowns,
        &verification.target_app,
        &verification.revision,
        restart_all,
    )
    .await;

    html_response(restart_http_status(result.status), render_result_page(&result))
}

fn html_response(status: StatusCode, body: String) -> Response {
    let mut resp = (status, body).into_response();
    let headers = resp.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=UTF-8"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    resp
}

fn verification_http_status(status: VerificationStatus) -> StatusCode {
    match status {
        VerificationStatus::Valid => StatusCode::OK,
        VerificationStatus::SecretNotConfigured => StatusCode::SERVICE_UNAVAILABLE,
        VerificationStatus::InvalidTarget
        | VerificationStatus::InvalidRevision
        | VerificationStatus::Expired
        | VerificationStatus::InvalidSignature => StatusCode::FORBIDDEN,
    }
}

fn restart_http_status(status: RestartStatus) -> StatusCode {
    match status {
        RestartStatus::Success => StatusCode::OK,
        RestartStatus::Cooldown => StatusCode::TOO_MANY_REQUESTS,
        RestartStatus::InactiveRevision | RestartStatus::NoActiveRevisions => StatusCode::CONFLICT,
        RestartStatus::Misconfigured => StatusCode::SERVICE_UNAVAILABLE,
        RestartStatus::InvalidRequest => StatusCode::BAD_REQUEST,
        RestartStatus::Failed => StatusCode::BAD_GATEWAY,
    }
}

fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn format_kst(exp_secs: i64) -> String {
    DateTime::from_timestamp(exp_secs, 0)
        .map(|dt| dt.with_timezone(&Seoul).format("%Y-%m-%d %H:%M:%S KST").to_string())
        .unwrap_or_else(|| exp_secs.to_string())
}

fn render_confirm_page(v: &VerificationResult, sig: &str) -> String {
    let safe_target = escape_html(&v.target_app);
    let safe_revision = escape_html(&v.revision);
    let safe_sig = escape_html(sig);
    let exp_text = escape_html(&format_kst(v.exp));

    let scope_section = if v.target_app == "rest-api" && !v.revision.is_empty() {
        format!(
            r#"<fieldset class="scope-box">
  <legend>재시작 범위</legend>
  <label class="radio-row">
    <input type="radio" name="scope" value="revision" checked />
    <span>발생 리비전만 재시작 (<code>{}</code>)</span>
  </label>
  <label class="radio-row">
    <input type="radio" name="scope" value="all" />
    <span>rest-api 활성 리비전 전체 재시작 (Java + Rust)</span>
  </label>
</fieldset>"#,
            safe_revision
        )
    } else {
        let target_desc = if v.revision.is_empty() {
            format!("{} 활성 리비전 전체", safe_target)
        } else {
            safe_revision.clone()
        };
        format!(
            r#"<input type="hidden" name="scope" value="all" />
<p class="meta">대상 범위: <code>{}</code></p>"#,
            target_desc
        )
    };

    let content = format!(
        r#"<h1>ACA 파드 재시작 확인</h1>
<p class="meta">대상 앱: <strong>{target}</strong></p>
<p class="meta">링크 만료: {exp_text}</p>
<form method="post" action="/api/aca/restart">
  <input type="hidden" name="target" value="{target}" />
  <input type="hidden" name="revision" value="{revision}" />
  <input type="hidden" name="exp" value="{exp}" />
  <input type="hidden" name="sig" value="{sig}" />
  {scope_section}
  <button type="submit" class="btn">재시작 실행</button>
</form>"#,
        target = safe_target,
        exp_text = exp_text,
        revision = safe_revision,
        exp = v.exp,
        sig = safe_sig,
        scope_section = scope_section,
    );

    wrap_layout("ACA 파드 재시작 확인", &content)
}

fn render_result_page(result: &RestartResult) -> String {
    let ok = result.status == RestartStatus::Success;
    let safe_app = escape_html(&result.target_app);
    let safe_msg = escape_html(&result.message);

    let list_html = if result.restarted_revisions.is_empty() {
        String::new()
    } else {
        let mut buf = String::from(r#"<ul class="rev-list">"#);
        for rev in &result.restarted_revisions {
            buf.push_str(&format!("<li><code>{}</code></li>", escape_html(rev)));
        }
        buf.push_str("</ul>");
        buf
    };

    let content = format!(
        r#"<h1 class="{status_cls}">{heading}</h1>
<p class="meta">대상 앱: <strong>{app}</strong></p>
<p>{msg}</p>
{list_html}"#,
        status_cls = if ok { "status-ok" } else { "status-err" },
        heading = if ok { "재시작 요청 완료" } else { "재시작 처리 실패" },
        app = safe_app,
        msg = safe_msg,
        list_html = list_html,
    );

    wrap_layout("ACA 파드 재시작 결과", &content)
}

fn render_message_page(title: &str, message: &str, ok: bool) -> String {
    let content = format!(
        r#"<h1 class="{}">{}</h1>
<p>{}</p>"#,
        if ok { "status-ok" } else { "status-err" },
        escape_html(title),
        escape_html(message)
    );
    wrap_layout(title, &content)
}

fn wrap_layout(title: &str, body_html: &str) -> String {
    format!(
        r#"<!DOCTYPE html>
<html lang="ko">
<head>
  <meta charset="UTF-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1.0" />
  <title>{title}</title>
  <style>
    body {{ font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif; background: #0f172a; color: #e2e8f0; margin: 0; padding: 24px; }}
    .card {{ max-width: 480px; margin: 40px auto; background: #1e293b; border: 1px solid #334155; border-radius: 12px; padding: 24px; }}
    h1 {{ margin-top: 0; font-size: 20px; }}
    .status-ok {{ color: #4ade80; }}
    .status-err {{ color: #f87171; }}
    .meta {{ font-size: 14px; color: #cbd5e1; margin: 8px 0; }}
    .scope-box {{ border: 1px solid #334155; border-radius: 8px; padding: 12px; margin: 16px 0; }}
    .scope-box legend {{ font-size: 13px; color: #94a3b8; padding: 0 6px; }}
    .radio-row {{ display: flex; align-items: center; gap: 8px; margin: 8px 0; font-size: 14px; cursor: pointer; }}
    code {{ background: #0f172a; padding: 2px 6px; border-radius: 4px; font-size: 13px; }}
    .rev-list {{ padding-left: 20px; margin: 12px 0 0; }}
    .rev-list li {{ margin: 6px 0; }}
    .btn {{ width: 100%; margin-top: 16px; padding: 12px 16px; border: 0; border-radius: 8px; background: #2563eb; color: #ffffff; font-size: 15px; font-weight: 600; cursor: pointer; }}
    .btn:hover {{ background: #1d4ed8; }}
  </style>
</head>
<body>
  <main class="card">{body}</main>
</body>
</html>"#,
        title = escape_html(title),
        body = body_html,
    )
}
