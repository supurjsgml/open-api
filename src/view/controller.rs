use std::sync::Arc;

use axum::response::{Html, Redirect};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};

use crate::AppState;

/// 문서 및 뷰 페이지 라우터를 생성합니다.
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/", get(root_redirect))
        .route("/redoc", get(redoc_page))
        .route("/jsp", get(jsp_page))
        .route("/swagger-ui", get(swagger_ui_empty))
        .route("/swagger-ui/index.html", get(swagger_ui_empty))
        .route("/v3/api-docs", get(openapi_empty))
}

/// 컴파일 타임에 내장되는 Redoc HTML 템플릿 (파일 시스템에 없을 때 폴백으로 사용)
const REDOC_HTML_EMBEDDED: &str = include_str!("../../resources/templates/html/index.html");
/// 컴파일 타임에 내장되는 카멜케이스 변환기 HTML 템플릿
const CONVERT_CAMEL_HTML_EMBEDDED: &str =
    include_str!("../../resources/templates/html/ConvertCamel.html");

/// GET `/`
/// 루트 경로 접속 시 `/redoc` 문서 페이지로 리다이렉트합니다.
pub async fn root_redirect() -> Redirect {
    Redirect::to("/redoc")
}

/// GET `/redoc`
/// Redoc API 명세서 화면(`index.html`)을 렌더링합니다.
pub async fn redoc_page() -> Html<String> {
    let html = tokio::fs::read_to_string("resources/templates/html/index.html")
        .await
        .unwrap_or_else(|_| REDOC_HTML_EMBEDDED.to_string());
    Html(html)
}

/// GET `/jsp`
/// 카멜케이스 변환기 도구 화면(`ConvertCamel.html`)을 렌더링합니다.
pub async fn jsp_page() -> Html<String> {
    let html = tokio::fs::read_to_string("resources/templates/html/ConvertCamel.html")
        .await
        .unwrap_or_else(|_| CONVERT_CAMEL_HTML_EMBEDDED.to_string());
    Html(html)
}

/// GET `/swagger-ui` 및 `/swagger-ui/index.html`
/// Rust 서버에서는 Swagger UI를 제공하지 않고 빈 화면을 반환합니다.
pub async fn swagger_ui_empty() -> Html<&'static str> {
    Html("")
}

/// GET `/v3/api-docs`
/// 확장프로그램 연결 확인(HTTP 200) 호환만 유지하고 API 명세는 노출하지 않습니다.
pub async fn openapi_empty() -> Json<Value> {
    Json(json!({}))
}
