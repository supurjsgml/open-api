use chrono::{Duration, Local, NaiveTime};
use redis::AsyncCommands;
use tracing::{error, info};

use crate::AppState;

/// Redis 키 접두사
const KEY_PREFIX: &str = "rate:limit:";

/// 일일 호출 제한 판정 결과
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RateLimitDecision {
    Allowed,
    LimitExceeded,
    Unavailable,
}

/// 이메일과 Google 고유 식별자(sub)를 기반으로 일일 제한 초과 여부를 검사합니다.
/// 운영(`prod`) 환경에서는 Redis 장애 시 Fail-Closed(`Unavailable`)로 차단합니다.
pub async fn check_limit(
    state: &AppState,
    email: Option<&str>,
    google_sub_id: Option<&str>,
) -> RateLimitDecision {
    // 관리자 이메일 목록에 포함된 경우 횟수 제한 없이 즉시 통과
    if let Some(em) = email
        && state.config.admin_emails.iter().any(|admin| admin == em)
    {
        info!(
            "[RateLimit] Admin bypass triggered for email: {} (sub: {:?})",
            em, google_sub_id
        );
        return RateLimitDecision::Allowed;
    }

    let sub_id = match google_sub_id {
        Some(s) if !s.trim().is_empty() => s,
        _ => return RateLimitDecision::LimitExceeded,
    };

    let daily_limit = state.config.daily_limit.max(1);
    let is_prod = state.config.profile == "prod";

    let Some(ref client) = state.redis_client else {
        if is_prod {
            error!("[RateLimit] Redis client unavailable in prod; blocking request");
            return RateLimitDecision::Unavailable;
        }
        return RateLimitDecision::Allowed;
    };

    let today = Local::now().format("%Y%m%d").to_string();
    let key = format!("{}{}:{}", KEY_PREFIX, today, sub_id);

    let Ok(mut conn) = client.get_multiplexed_async_connection().await else {
        error!("[RateLimit] Redis connection error for sub: {}", sub_id);
        return if is_prod {
            RateLimitDecision::Unavailable
        } else {
            RateLimitDecision::Allowed
        };
    };

    // Redis INCR 명령어로 카운트를 원자적으로 1 증가시키고 현재 값을 가져옵니다.
    let count: redis::RedisResult<i64> = conn.incr(&key, 1).await;
    match count {
        Ok(current_count) => {
            // 오늘 최초 요청인 경우 자정까지의 남은 시간(초)을 계산하여 만료 시간(TTL) 설정
            if current_count == 1 {
                let now = Local::now();
                if let Some(tomorrow) = (now + Duration::days(1))
                    .date_naive()
                    .and_time(NaiveTime::MIN)
                    .and_local_timezone(Local)
                    .single()
                {
                    let seconds_until_midnight = (tomorrow - now).num_seconds().max(1);
                    let _: redis::RedisResult<()> = conn.expire(&key, seconds_until_midnight).await;
                }
            }

            if current_count > daily_limit {
                info!(
                    "[RateLimit] User {} (email: {:?}) exceeded daily limit of {}",
                    sub_id, email, daily_limit
                );
                return RateLimitDecision::LimitExceeded;
            }
            RateLimitDecision::Allowed
        }
        Err(e) => {
            error!(
                "[RateLimit] Redis INCR error for sub: {}. Error: {}",
                sub_id, e
            );
            if is_prod {
                RateLimitDecision::Unavailable
            } else {
                RateLimitDecision::Allowed
            }
        }
    }
}
