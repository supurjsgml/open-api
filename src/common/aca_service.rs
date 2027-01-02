use std::{
    collections::HashMap,
    env,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use chrono::Utc;
use futures_util::future::join_all;
use hmac::{Hmac, Mac};
use regex::Regex;
use reqwest::header::CONTENT_LENGTH;
use serde::Deserialize;
use sha2::Sha256;
use tokio::sync::RwLock;
use tracing::{error, info, warn};
use url::Url;

use crate::config::AcaConfig;

type HmacSha256 = Hmac<Sha256>;

const DEFAULT_ARM_BASE_URL: &str = "https://management.azure.com";
const ARM_RESOURCE_URI: &str = "https://management.azure.com/";
const MSI_API_VERSION: &str = "2019-08-01";
const MSI_HEADER_NAME: &str = "X-IDENTITY-HEADER";
const MAX_CLOCK_SKEW_SECS: i64 = 300;
const ARM_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

pub type AcaCooldownMap = Arc<RwLock<HashMap<String, Instant>>>;

static REVISION_REGEX: OnceLock<Regex> = OnceLock::new();

fn revision_regex() -> &'static Regex {
    REVISION_REGEX.get_or_init(|| {
        Regex::new(r"^[a-z0-9][a-z0-9-]{0,126}$").expect("valid ACA revision regex")
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VerificationStatus {
    Valid,
    SecretNotConfigured,
    InvalidTarget,
    InvalidRevision,
    Expired,
    InvalidSignature,
}

#[derive(Debug, Clone)]
pub struct VerificationResult {
    pub status: VerificationStatus,
    pub target_app: String,
    pub revision: String,
    pub exp: i64,
    pub message: String,
}

impl VerificationResult {
    pub fn is_valid(&self) -> bool {
        self.status == VerificationStatus::Valid
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartStatus {
    Success,
    Cooldown,
    InactiveRevision,
    NoActiveRevisions,
    Misconfigured,
    InvalidRequest,
    Failed,
}

#[derive(Debug, Clone)]
pub struct RestartResult {
    pub status: RestartStatus,
    pub target_app: String,
    pub restarted_revisions: Vec<String>,
    pub message: String,
}

#[derive(Debug, Deserialize)]
struct MsiTokenResponse {
    access_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RevisionListResponse {
    #[serde(default)]
    value: Vec<RevisionItem>,
}

#[derive(Debug, Deserialize)]
struct RevisionItem {
    #[serde(default)]
    name: String,
    #[serde(default)]
    properties: RevisionProperties,
}

#[derive(Debug, Default, Deserialize)]
struct RevisionProperties {
    #[serde(default)]
    active: bool,
}

/// 대상 앱에 대해 허용된 리비전명 형식인지 검증합니다.
pub fn is_valid_revision_for_app(app_name: &str, revision: &str) -> bool {
    if app_name.is_empty() || revision.is_empty() {
        return false;
    }
    revision_regex().is_match(revision) && revision.starts_with(&format!("{}--", app_name))
}

fn is_allowed_app(config: &AcaConfig, app_name: &str) -> bool {
    !app_name.is_empty() && config.allowed_apps.iter().any(|a| a == app_name)
}

fn canonical_payload(target_app: &str, revision: &str, exp: i64) -> String {
    format!("{}|{}|{}", target_app, revision, exp)
}

fn compute_hmac_bytes(secret: &str, payload: &str) -> Vec<u8> {
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC-SHA256 accepts any key length");
    mac.update(payload.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{:02x}", b);
    }
    out
}

fn decode_hex_32(hex_str: &str) -> Option<[u8; 32]> {
    let trimmed = hex_str.trim();
    if trimmed.len() != 64 {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut out = [0u8; 32];
    for i in 0..32 {
        let hi = hex_nibble(bytes[i * 2])?;
        let lo = hex_nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// 지정된 파라미터에 대한 HMAC-SHA256 서명(64자리 소문자 hex)을 생성합니다.
pub fn sign_restart_token(
    secret: &str,
    target_app: &str,
    revision: &str,
    exp: i64,
) -> Result<String, String> {
    let secret = secret.trim();
    if secret.is_empty() {
        return Err("ACA_RESTART_SECRET이 설정되지 않았습니다.".to_string());
    }
    let payload = canonical_payload(target_app.trim(), revision.trim(), exp);
    Ok(encode_hex_lower(&compute_hmac_bytes(secret, &payload)))
}

/// 카카오톡 버튼에 포함할 서명된 ACA 재시작 경로를 생성합니다.
pub fn build_restart_path(config: &AcaConfig, target_app: &str, revision: &str) -> Option<String> {
    build_restart_path_at(config, target_app, revision, Utc::now().timestamp())
}

pub fn build_restart_path_at(
    config: &AcaConfig,
    target_app: &str,
    revision: &str,
    now_epoch_secs: i64,
) -> Option<String> {
    let secret = config.restart_secret.trim();
    if secret.is_empty() {
        warn!("ACA_RESTART_SECRET 미설정으로 재시작 링크 생성을 생략합니다.");
        return None;
    }

    let normalized_target = target_app.trim();
    if !is_allowed_app(config, normalized_target) {
        warn!(
            "허용되지 않은 ACA 앱 대상으로 재시작 링크 생성이 차단되었습니다: {}",
            normalized_target
        );
        return None;
    }

    let mut normalized_revision = revision.trim();
    if !normalized_revision.is_empty()
        && !is_valid_revision_for_app(normalized_target, normalized_revision)
    {
        warn!(
            "리비전 형식이 올바르지 않아 앱 전체 재시작 링크로 대체합니다: target={}",
            normalized_target
        );
        normalized_revision = "";
    }

    let ttl = config.token_ttl_secs.max(60);
    let exp = now_epoch_secs + ttl;
    let sig = sign_restart_token(secret, normalized_target, normalized_revision, exp).ok()?;

    let mut path = format!(
        "/api/aca/restart?target={}",
        urlencoding::encode(normalized_target)
    );
    if !normalized_revision.is_empty() {
        path.push_str(&format!(
            "&revision={}",
            urlencoding::encode(normalized_revision)
        ));
    }
    path.push_str(&format!("&exp={}&sig={}", exp, sig));
    Some(path)
}

/// 요청된 재시작 토큰과 파라미터의 유효성·만료·서명을 상수 시간 비교로 검증합니다.
pub fn verify_restart_token(
    config: &AcaConfig,
    target_app: Option<&str>,
    revision: Option<&str>,
    exp_raw: Option<&str>,
    sig: Option<&str>,
) -> VerificationResult {
    verify_restart_token_at(
        config,
        target_app,
        revision,
        exp_raw,
        sig,
        Utc::now().timestamp(),
    )
}

pub fn verify_restart_token_at(
    config: &AcaConfig,
    target_app: Option<&str>,
    revision: Option<&str>,
    exp_raw: Option<&str>,
    sig: Option<&str>,
    now_epoch_secs: i64,
) -> VerificationResult {
    let secret = config.restart_secret.trim();
    if secret.is_empty() {
        return VerificationResult {
            status: VerificationStatus::SecretNotConfigured,
            target_app: String::new(),
            revision: String::new(),
            exp: 0,
            message: "재시작 인증 시크릿이 구성되지 않았습니다.".to_string(),
        };
    }

    let normalized_target = target_app.unwrap_or("").trim().to_string();
    if !is_allowed_app(config, &normalized_target) {
        return VerificationResult {
            status: VerificationStatus::InvalidTarget,
            target_app: normalized_target,
            revision: String::new(),
            exp: 0,
            message: "허용되지 않은 대상 앱입니다.".to_string(),
        };
    }

    let normalized_revision = revision.unwrap_or("").trim().to_string();
    if !normalized_revision.is_empty()
        && !is_valid_revision_for_app(&normalized_target, &normalized_revision)
    {
        return VerificationResult {
            status: VerificationStatus::InvalidRevision,
            target_app: normalized_target,
            revision: normalized_revision,
            exp: 0,
            message: "올바르지 않은 리비전 형식입니다.".to_string(),
        };
    }

    let Ok(exp) = exp_raw.unwrap_or("").trim().parse::<i64>() else {
        return VerificationResult {
            status: VerificationStatus::InvalidSignature,
            target_app: normalized_target,
            revision: normalized_revision,
            exp: 0,
            message: "유효하지 않은 만료 시각입니다.".to_string(),
        };
    };

    let max_allowed_exp = now_epoch_secs + config.token_ttl_secs.max(60) + MAX_CLOCK_SKEW_SECS;
    if exp < now_epoch_secs || exp > max_allowed_exp {
        return VerificationResult {
            status: VerificationStatus::Expired,
            target_app: normalized_target,
            revision: normalized_revision,
            exp,
            message: "만료되었거나 유효 범위를 벗어난 재시작 링크입니다.".to_string(),
        };
    }

    let Some(sig_bytes) = decode_hex_32(sig.unwrap_or("")) else {
        return VerificationResult {
            status: VerificationStatus::InvalidSignature,
            target_app: normalized_target,
            revision: normalized_revision,
            exp,
            message: "서명 검증에 실패했습니다.".to_string(),
        };
    };

    let payload = canonical_payload(&normalized_target, &normalized_revision, exp);
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC-SHA256 accepts any key length");
    mac.update(payload.as_bytes());
    if mac.verify_slice(&sig_bytes).is_err() {
        return VerificationResult {
            status: VerificationStatus::InvalidSignature,
            target_app: normalized_target,
            revision: normalized_revision,
            exp,
            message: "서명 검증에 실패했습니다.".to_string(),
        };
    }

    VerificationResult {
        status: VerificationStatus::Valid,
        target_app: normalized_target,
        revision: normalized_revision,
        exp,
        message: "검증 완료".to_string(),
    }
}

/// 운영 환경의 Managed Identity 및 ARM 엔드포인트로 ACA 리비전을 재시작합니다.
pub async fn restart_container_app(
    client: &reqwest::Client,
    config: &AcaConfig,
    cooldowns: &AcaCooldownMap,
    target_app: &str,
    requested_revision: &str,
    restart_all: bool,
) -> RestartResult {
    let identity_endpoint = env::var("IDENTITY_ENDPOINT").unwrap_or_default();
    let identity_header = env::var("IDENTITY_HEADER").unwrap_or_default();
    restart_container_app_with_endpoints(
        client,
        config,
        cooldowns,
        target_app,
        requested_revision,
        restart_all,
        &identity_endpoint,
        &identity_header,
        DEFAULT_ARM_BASE_URL,
    )
    .await
}

/// 테스트에서 Mock MSI/ARM 엔드포인트를 주입할 수 있도록 분리한 내부 재시작 구현입니다.
#[allow(clippy::too_many_arguments)]
pub async fn restart_container_app_with_endpoints(
    client: &reqwest::Client,
    config: &AcaConfig,
    cooldowns: &AcaCooldownMap,
    target_app: &str,
    requested_revision: &str,
    restart_all: bool,
    identity_endpoint: &str,
    identity_header: &str,
    arm_base_url: &str,
) -> RestartResult {
    let normalized_target = target_app.trim().to_string();
    let normalized_revision = requested_revision.trim().to_string();

    if !is_allowed_app(config, &normalized_target) {
        return RestartResult {
            status: RestartStatus::InvalidRequest,
            target_app: normalized_target,
            restarted_revisions: Vec::new(),
            message: "허용되지 않은 대상 앱입니다.".to_string(),
        };
    }

    if !restart_all
        && !normalized_revision.is_empty()
        && !is_valid_revision_for_app(&normalized_target, &normalized_revision)
    {
        return RestartResult {
            status: RestartStatus::InvalidRequest,
            target_app: normalized_target,
            restarted_revisions: Vec::new(),
            message: "올바르지 않은 리비전 형식입니다.".to_string(),
        };
    }

    let sub_id = config.subscription_id.trim();
    let rg = config.resource_group.trim();
    if sub_id.is_empty() || rg.is_empty() {
        error!("Azure ACA 설정 누락으로 재시작을 수행할 수 없습니다. (subscription_id 또는 resource_group 미설정)");
        return RestartResult {
            status: RestartStatus::Misconfigured,
            target_app: normalized_target,
            restarted_revisions: Vec::new(),
            message: "Azure ACA 구독 또는 리소스 그룹 설정이 누락되었습니다.".to_string(),
        };
    }

    let identity_endpoint = identity_endpoint.trim();
    let identity_header = identity_header.trim();
    if identity_endpoint.is_empty() || identity_header.is_empty() {
        error!("Managed Identity 환경변수(IDENTITY_ENDPOINT/IDENTITY_HEADER)가 감지되지 않았습니다.");
        return RestartResult {
            status: RestartStatus::Misconfigured,
            target_app: normalized_target,
            restarted_revisions: Vec::new(),
            message: "Managed Identity 환경변수(IDENTITY_ENDPOINT/IDENTITY_HEADER)가 감지되지 않았습니다.".to_string(),
        };
    }

    let cooldown_key = format!(
        "{}:{}",
        normalized_target,
        if restart_all || normalized_revision.is_empty() {
            "*"
        } else {
            normalized_revision.as_str()
        }
    );
    let now = Instant::now();
    if !try_acquire_cooldown(cooldowns, &cooldown_key, now, config.cooldown_secs).await {
        warn!("재시작 쿨다운으로 중복 요청이 차단되었습니다: key={}", cooldown_key);
        return RestartResult {
            status: RestartStatus::Cooldown,
            target_app: normalized_target,
            restarted_revisions: Vec::new(),
            message: "방금 동일한 재시작 요청이 처리되었습니다. 잠시 후 다시 시도해 주세요.".to_string(),
        };
    }

    let access_token = match fetch_managed_identity_token(client, identity_endpoint, identity_header).await {
        Ok(token) => token,
        Err(reason) => {
            release_cooldown(cooldowns, &cooldown_key, now).await;
            error!("Managed Identity 토큰 발급 실패: {}", reason);
            return RestartResult {
                status: RestartStatus::Failed,
                target_app: normalized_target,
                restarted_revisions: Vec::new(),
                message: "Azure Container Apps 재시작 호출 중 오류가 발생했습니다.".to_string(),
            };
        }
    };

    let arm_base = arm_base_url.trim_end_matches('/');
    let active_revisions = match list_active_revisions(
        client,
        arm_base,
        sub_id,
        rg,
        &normalized_target,
        config.api_version.trim(),
        &access_token,
    )
    .await
    {
        Ok(list) => list,
        Err(reason) => {
            release_cooldown(cooldowns, &cooldown_key, now).await;
            error!("ACA 활성 리비전 조회 실패: app={}, reason={}", normalized_target, reason);
            return RestartResult {
                status: RestartStatus::Failed,
                target_app: normalized_target,
                restarted_revisions: Vec::new(),
                message: "Azure Container Apps 재시작 호출 중 오류가 발생했습니다.".to_string(),
            };
        }
    };

    if active_revisions.is_empty() {
        release_cooldown(cooldowns, &cooldown_key, now).await;
        return RestartResult {
            status: RestartStatus::NoActiveRevisions,
            target_app: normalized_target,
            restarted_revisions: Vec::new(),
            message: "현재 활성화된 리비전이 없습니다.".to_string(),
        };
    }

    let target_revisions: Vec<String> = if restart_all || normalized_revision.is_empty() {
        active_revisions
    } else if active_revisions.iter().any(|r| r == &normalized_revision) {
        vec![normalized_revision.clone()]
    } else {
        release_cooldown(cooldowns, &cooldown_key, now).await;
        return RestartResult {
            status: RestartStatus::InactiveRevision,
            target_app: normalized_target,
            restarted_revisions: Vec::new(),
            message: format!(
                "요청한 리비전({})은 이미 비활성화되었습니다. 전체 활성 리비전 재시작을 선택해 주세요.",
                normalized_revision
            ),
        };
    };

    info!(
        "ACA 리비전 재시작 호출 시작: app={}, revisions={:?}",
        normalized_target, target_revisions
    );

    let futures = target_revisions.iter().map(|rev| {
        restart_single_revision(
            client,
            arm_base,
            sub_id,
            rg,
            &normalized_target,
            rev,
            config.api_version.trim(),
            &access_token,
        )
    });
    let results = join_all(futures).await;

    let mut restarted = Vec::with_capacity(results.len());
    for res in results {
        match res {
            Ok(rev_name) => restarted.push(rev_name),
            Err(reason) => {
                release_cooldown(cooldowns, &cooldown_key, now).await;
                error!(
                    "ACA 리비전 재시작 실패: app={}, reason={}",
                    normalized_target, reason
                );
                return RestartResult {
                    status: RestartStatus::Failed,
                    target_app: normalized_target,
                    restarted_revisions: Vec::new(),
                    message: "Azure Container Apps 재시작 호출 중 오류가 발생했습니다.".to_string(),
                };
            }
        }
    }

    info!(
        "ACA 리비전 재시작 요청 완료: app={}, revisions={:?}",
        normalized_target, restarted
    );
    RestartResult {
        status: RestartStatus::Success,
        target_app: normalized_target,
        restarted_revisions: restarted,
        message: "ACA 리비전 재시작 요청이 정상 접수되었습니다.".to_string(),
    }
}

async fn fetch_managed_identity_token(
    client: &reqwest::Client,
    identity_endpoint: &str,
    identity_header: &str,
) -> Result<String, String> {
    let mut url = Url::parse(identity_endpoint).map_err(|_| "invalid IDENTITY_ENDPOINT".to_string())?;
    url.query_pairs_mut()
        .append_pair("api-version", MSI_API_VERSION)
        .append_pair("resource", ARM_RESOURCE_URI);

    let resp = client
        .get(url)
        .header(MSI_HEADER_NAME, identity_header)
        .timeout(ARM_REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(|_| "MSI HTTP request error".to_string())?;

    if !resp.status().is_success() {
        return Err(format!("MSI HTTP status {}", resp.status().as_u16()));
    }

    let parsed: MsiTokenResponse = resp
        .json()
        .await
        .map_err(|_| "MSI JSON parse error".to_string())?;

    parsed
        .access_token
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "missing access_token in MSI response".to_string())
}

async fn list_active_revisions(
    client: &reqwest::Client,
    arm_base: &str,
    sub_id: &str,
    rg: &str,
    app_name: &str,
    api_version: &str,
    access_token: &str,
) -> Result<Vec<String>, String> {
    let url = format!(
        "{}/subscriptions/{}/resourceGroups/{}/providers/Microsoft.App/containerApps/{}/revisions?api-version={}",
        arm_base,
        urlencoding::encode(sub_id),
        urlencoding::encode(rg),
        urlencoding::encode(app_name),
        urlencoding::encode(api_version),
    );

    let resp = client
        .get(&url)
        .bearer_auth(access_token)
        .timeout(ARM_REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(|_| "ARM list revisions HTTP error".to_string())?;

    if !resp.status().is_success() {
        return Err(format!("ARM list revisions status {}", resp.status().as_u16()));
    }

    let parsed: RevisionListResponse = resp
        .json()
        .await
        .map_err(|_| "ARM list revisions parse error".to_string())?;

    let active = parsed
        .value
        .into_iter()
        .filter(|item| item.properties.active && is_valid_revision_for_app(app_name, &item.name))
        .map(|item| item.name)
        .collect();
    Ok(active)
}

#[allow(clippy::too_many_arguments)]
async fn restart_single_revision(
    client: &reqwest::Client,
    arm_base: &str,
    sub_id: &str,
    rg: &str,
    app_name: &str,
    revision_name: &str,
    api_version: &str,
    access_token: &str,
) -> Result<String, String> {
    let url = format!(
        "{}/subscriptions/{}/resourceGroups/{}/providers/Microsoft.App/containerApps/{}/revisions/{}/restart?api-version={}",
        arm_base,
        urlencoding::encode(sub_id),
        urlencoding::encode(rg),
        urlencoding::encode(app_name),
        urlencoding::encode(revision_name),
        urlencoding::encode(api_version),
    );

    let resp = client
        .post(&url)
        .bearer_auth(access_token)
        .header(CONTENT_LENGTH, "0")
        .timeout(ARM_REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(|_| "ARM restart HTTP error".to_string())?;

    if !resp.status().is_success() {
        return Err(format!("ARM restart status {}", resp.status().as_u16()));
    }

    Ok(revision_name.to_string())
}

async fn try_acquire_cooldown(
    cooldowns: &AcaCooldownMap,
    key: &str,
    now: Instant,
    cooldown_secs: u64,
) -> bool {
    if cooldown_secs == 0 {
        return true;
    }
    let mut map = cooldowns.write().await;
    if let Some(&last) = map.get(key) {
        if now.saturating_duration_since(last) < Duration::from_secs(cooldown_secs) {
            return false;
        }
    }
    map.insert(key.to_string(), now);
    true
}

async fn release_cooldown(cooldowns: &AcaCooldownMap, key: &str, acquired_at: Instant) {
    let mut map = cooldowns.write().await;
    if map.get(key).copied() == Some(acquired_at) {
        map.remove(key);
    }
}
