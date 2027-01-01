use serde::{Deserialize, Serialize};

/// 카카오톡 메시지 전송 요청 DTO
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct KakaoSendReqDTO {
    pub msg: Option<String>,
}

/// 카카오 토큰 갱신 응답 DTO
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KakaoTokenResDTO {
    pub access_token: Option<String>,
    pub new_refresh_token: Option<String>,
}
