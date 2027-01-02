use std::collections::HashMap;
use std::net::IpAddr;

use chrono::{Duration, Utc};
use chrono_tz::Asia::Seoul;
use redis::AsyncCommands;
use tracing::{error, info, warn};

use crate::AppState;
use crate::internal::dto::{BotBanEntryDTO, BotBanReqDTO, DashboardStatsDTO, PageVisitsDTO, VisitorHitReqDTO};

const VISITOR_KEY_PREFIX: &str = "visitor_count:";
const PAGE_VISITS_KEY: &str = "page_visits";
const BOT_BAN_KEY: &str = "botguard:ban";
const DEFAULT_BAN_TTL_DAYS: i64 = 90;
const MAX_BAN_TTL_DAYS: i64 = 365;
const MAX_BOT_BANS: isize = 10_000;
const MILLIS_PER_DAY: i64 = 86_400_000;

/// 최근 7일간의 일별 방문자 수와 증감 추이를 조회합니다.
pub async fn get_dashboard_stats(state: &AppState) -> DashboardStatsDTO {
    let today_kst = Utc::now().with_timezone(&Seoul).date_naive();

    let mut keys = Vec::with_capacity(7);
    let mut days = Vec::with_capacity(7);

    for i in (0..=6).rev() {
        let date = today_kst - Duration::days(i);
        keys.push(format!("{}{}", VISITOR_KEY_PREFIX, date.format("%Y-%m-%d")));
        if i == 0 {
            days.push("오늘".to_string());
        } else {
            days.push(date.format("%d").to_string());
        }
    }

    // Redis MGET 명령어로 7일치 방문자 데이터를 한 번의 네트워크 왕복으로 조회
    let raw_counts: Vec<Option<String>> = match get_mget(state, &keys).await {
        Some(list) => list,
        None => vec![None; 7],
    };

    let mut sparkline_values = Vec::with_capacity(7);
    let mut this_week_total: i64 = 0;

    for idx in 0..7 {
        let count = raw_counts
            .get(idx)
            .and_then(|opt| opt.as_deref())
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        sparkline_values.push(count);
        this_week_total += count;
    }

    let today_count = *sparkline_values.last().unwrap_or(&0);
    let (trend, trend_direction) = if this_week_total > 0 {
        let avg = this_week_total as f64 / 7.0;
        if avg > 0.0 {
            let percent = ((today_count as f64 - avg) / avg) * 100.0;
            let abs_percent = percent.abs().round() as i64;
            let dir = if percent >= 0.0 { "up" } else { "down" };
            (Some(format!("{}%", abs_percent)), Some(dir.to_string()))
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };

    DashboardStatsDTO {
        label: "주간 방문자 (1주)".to_string(),
        value: format_with_commas(this_week_total),
        description: None,
        trend,
        trend_direction,
        sparkline_values,
        days,
    }
}

/// 페이지별 누적 방문 횟수를 Redis Hash(`page_visits`)에서 조회합니다.
pub async fn get_page_visits(state: &AppState) -> PageVisitsDTO {
    let entries = get_hgetall(state, PAGE_VISITS_KEY).await;

    let parse_val = |key: &str| -> i64 {
        entries
            .get(key)
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(0)
    };

    PageVisitsDTO {
        main: parse_val("Main"),
        camel: parse_val("Camel"),
        translate: parse_val("Translate"),
        diff: parse_val("Diff"),
        jasypt: parse_val("Jasypt"),
    }
}

/// 페이지 방문 수 및 신규 세션인 경우 오늘자 일일 방문자 수를 1 증가시킵니다.
pub async fn record_hit(state: &AppState, req_dto: VisitorHitReqDTO) {
    let page_name = req_dto
        .page_name
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "Main".to_string());

    let Some(ref client) = state.redis_client else {
        return;
    };

    let Ok(mut conn) = client.get_multiplexed_async_connection().await else {
        error!("Failed to connect to Redis for record_hit");
        return;
    };

    // HINCRBY로 해당 페이지 방문 카운트 1 증가
    let _: redis::RedisResult<i64> = conn.hincr(PAGE_VISITS_KEY, &page_name, 1).await;

    // 신규 세션이면 오늘 날짜(KST) 기준 방문자 수 1 증가
    if req_dto.is_new_session {
        let today_str = Utc::now()
            .with_timezone(&Seoul)
            .format("%Y-%m-%d")
            .to_string();
        let visitor_key = format!("{}{}", VISITOR_KEY_PREFIX, today_str);
        let _: redis::RedisResult<i64> = conn.incr(&visitor_key, 1).await;
        info!("New session visitor count incremented for {}", today_str);
    }
}

/// Redis MGET 헬퍼 함수
async fn get_mget(state: &AppState, keys: &[String]) -> Option<Vec<Option<String>>> {
    let client = state.redis_client.as_ref()?;
    let mut conn = client.get_multiplexed_async_connection().await.ok()?;
    conn.mget(keys).await.ok()
}

/// Redis HGETALL 헬퍼 함수
async fn get_hgetall(state: &AppState, key: &str) -> HashMap<String, String> {
    let Some(ref client) = state.redis_client else {
        return HashMap::new();
    };
    let Ok(mut conn) = client.get_multiplexed_async_connection().await else {
        return HashMap::new();
    };
    conn.hgetall(key).await.unwrap_or_default()
}

/// 정수를 천 단위 콤마 문자열(예: 48,250)로 포맷팅합니다.
fn format_with_commas(n: i64) -> String {
    let is_negative = n < 0;
    let s = n.abs().to_string();
    let mut result = String::new();
    let chars: Vec<char> = s.chars().collect();
    let len = chars.len();

    for (i, ch) in chars.into_iter().enumerate() {
        if i > 0 && (len - i) % 3 == 0 {
            result.push(',');
        }
        result.push(ch);
    }

    if is_negative {
        format!("-{}", result)
    } else {
        result
    }
}

/// Redis ZSET(`botguard:ban`)에서 만료되지 않은 봇 차단 IP 목록을 조회합니다.
pub async fn get_bot_bans(state: &AppState) -> Vec<BotBanEntryDTO> {
    let Some(ref client) = state.redis_client else {
        return Vec::new();
    };
    let Ok(mut conn) = client.get_multiplexed_async_connection().await else {
        error!("Failed to connect to Redis for get_bot_bans");
        return Vec::new();
    };

    let now_ms = Utc::now().timestamp_millis() as f64;
    let res: redis::RedisResult<(i64, Vec<(String, f64)>)> = redis::pipe()
        .cmd("ZREMRANGEBYSCORE")
        .arg(BOT_BAN_KEY)
        .arg("-inf")
        .arg(now_ms)
        .cmd("ZRANGEBYSCORE")
        .arg(BOT_BAN_KEY)
        .arg(now_ms)
        .arg("+inf")
        .arg("WITHSCORES")
        .query_async(&mut conn)
        .await;

    match res {
        Ok((_, entries)) => entries
            .into_iter()
            .map(|(ip, score)| BotBanEntryDTO {
                ip,
                expires_at: score as i64,
            })
            .collect(),
        Err(e) => {
            error!("Redis 봇 차단 목록 조회 중 오류 발생: {}", e);
            Vec::new()
        }
    }
}

/// 공인 IP를 검증한 뒤 Redis ZSET(`botguard:ban`)에 만료 시각과 함께 등록합니다.
pub async fn add_bot_ban(state: &AppState, req_dto: BotBanReqDTO) -> bool {
    let Some(normalized_ip) = req_dto.ip.as_deref().and_then(normalize_public_ip) else {
        warn!("유효하지 않거나 비공인 IP 차단 요청 무시: {:?}", req_dto.ip);
        return false;
    };

    let Some(ref client) = state.redis_client else {
        return false;
    };
    let Ok(mut conn) = client.get_multiplexed_async_connection().await else {
        error!("Failed to connect to Redis for add_bot_ban");
        return false;
    };

    let ttl_days = req_dto
        .ttl_days
        .unwrap_or(DEFAULT_BAN_TTL_DAYS)
        .clamp(1, MAX_BAN_TTL_DAYS);
    let now_ms = Utc::now().timestamp_millis();
    let expires_at_ms = now_ms + ttl_days * MILLIS_PER_DAY;

    let res: redis::RedisResult<()> = redis::pipe()
        .cmd("ZREMRANGEBYSCORE")
        .arg(BOT_BAN_KEY)
        .arg("-inf")
        .arg(now_ms as f64)
        .ignore()
        .cmd("ZADD")
        .arg(BOT_BAN_KEY)
        .arg(expires_at_ms as f64)
        .arg(&normalized_ip)
        .ignore()
        .cmd("ZREMRANGEBYRANK")
        .arg(BOT_BAN_KEY)
        .arg(0)
        .arg(-(MAX_BOT_BANS + 1))
        .ignore()
        .query_async(&mut conn)
        .await;

    match res {
        Ok(()) => {
            warn!(
                "봇 IP 차단 등록 완료: ip={}, reason={:?}, ttlDays={}",
                normalized_ip, req_dto.reason, ttl_days
            );
            true
        }
        Err(e) => {
            error!("Redis 봇 차단 IP 등록 중 오류 발생 (ip={}): {}", normalized_ip, e);
            false
        }
    }
}

/// 사설/루프백/링크로컬/멀티캐스트를 제외한 공인 IP 문자열만 정규화해 반환합니다.
fn normalize_public_ip(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let cleaned = trimmed.strip_prefix("::ffff:").unwrap_or(trimmed);
    let addr: IpAddr = cleaned.parse().ok()?;

    let is_non_public = match addr {
        IpAddr::V4(v4) => {
            v4.is_private()
                || v4.is_loopback()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_multicast()
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || (v6.segments()[0] & 0xfe00) == 0xfc00
                || (v6.segments()[0] & 0xffc0) == 0xfe80
        }
    };

    if is_non_public {
        None
    } else {
        Some(addr.to_string())
    }
}
