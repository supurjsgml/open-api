use std::sync::Arc;

use axum::extract::State;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::Value;

use crate::AppState;
use crate::common::dto::ApiBodyResponse;
use crate::common::util::api_res_util;
use crate::member::dto::{MemberReqDTO, MemberResDTO, TwoFactorVerifyReqDTO};
use crate::member::service;

/// 회원(잡코리아) 연동 도메인 라우터를 생성합니다.
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/member/jobKorea/login", post(job_korea_login))
        .route("/member/jobKorea/verify", post(job_korea_verify))
        .route("/member/jobKorea/logout", post(job_korea_logout))
}

/// POST `/member/jobKorea/login`
/// 잡코리아 계정 로그인 및 자동 이력서 갱신 스케줄러 등록을 요청합니다.
pub async fn job_korea_login(
    State(state): State<Arc<AppState>>,
    Json(req_dto): Json<MemberReqDTO>,
) -> Json<ApiBodyResponse<MemberResDTO>> {
    build_member_response(service::job_korea_login(&state, &req_dto).await, &["9001"])
}

/// POST `/member/jobKorea/verify`
/// 잡코리아 2단계 인증번호 검증 후 이력서 갱신 및 스케줄러 등록을 완료합니다.
pub async fn job_korea_verify(
    State(state): State<Arc<AppState>>,
    Json(req_dto): Json<TwoFactorVerifyReqDTO>,
) -> Json<ApiBodyResponse<MemberResDTO>> {
    build_member_response(
        service::job_korea_verify(&state, &req_dto).await,
        &["9002", "9003"],
    )
}

fn build_member_response(
    res_opt: Option<MemberResDTO>,
    passthrough_codes: &[&str],
) -> Json<ApiBodyResponse<MemberResDTO>> {
    let Some(res) = res_opt else {
        return Json(api_res_util::failed());
    };

    if let Some(err_code) = res.err_code.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
        let msg = res.err_msg.clone().unwrap_or_default();
        if passthrough_codes.contains(&err_code) {
            return Json(api_res_util::failed_data_message(res, msg));
        }
        return Json(api_res_util::failed_message(msg));
    }

    Json(api_res_util::success_data_message(res, "SUCCESS"))
}

/// POST `/member/jobKorea/logout`
/// 등록된 잡코리아 스케줄러 트리거를 일시 중지합니다.
pub async fn job_korea_logout(
    State(state): State<Arc<AppState>>,
    Json(req_dto): Json<MemberReqDTO>,
) -> Json<ApiBodyResponse<Value>> {
    service::job_korea_logout(&state, &req_dto).await;
    Json(api_res_util::success())
}
