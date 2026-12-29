//! Only this fixed, anonymous request can leave the forecast worker.
use super::Forecast;
use reqwest::{
    Client, StatusCode,
    header::{HeaderMap, RETRY_AFTER},
};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, SystemTime},
};
use tokio::runtime::Builder;

const ENDPOINT: &str = "https://codex.lunarwerx.com/api/v1/forecast";
const MAX_BODY: usize = 1024 * 1024;

#[derive(Default)]
pub(super) struct Outcome {
    pub data: Option<Forecast>,
    pub retry_after: u64,
}

fn wait(headers: &HeaderMap, now: SystemTime) -> u64 {
    let Some(value) = headers.get(RETRY_AFTER).and_then(|v| v.to_str().ok()) else {
        return 0;
    };
    let value = value.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return seconds;
    }
    httpdate::parse_http_date(value)
        .ok()
        .and_then(|date| date.duration_since(now).ok())
        .map_or(0, |duration| {
            duration.as_secs() + u64::from(duration.subsec_nanos() != 0)
        })
}

pub(super) fn decode(status: StatusCode, headers: &HeaderMap, body: &[u8]) -> Outcome {
    let data = if status == StatusCode::OK && body.len() <= MAX_BODY {
        serde_json::from_slice(body).ok()
    } else {
        None
    };
    Outcome {
        data,
        retry_after: wait(headers, SystemTime::now()),
    }
}

fn client(timeout: u64) -> reqwest::Result<Client> {
    Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(timeout))
        .build()
}

async fn get(timeout: u64) -> reqwest::Result<Outcome> {
    let mut response = client(timeout)?.get(ENDPOINT).send().await?;
    if response.status() != StatusCode::OK {
        eprintln!("LunarWerx returned HTTP {}.", response.status().as_u16());
    }
    let mut bytes = Vec::new();
    if response.status() == StatusCode::OK {
        while let Some(chunk) = response.chunk().await? {
            if bytes.len() + chunk.len() > MAX_BODY {
                return Ok(decode(response.status(), response.headers(), &[]));
            }
            bytes.extend_from_slice(&chunk);
        }
    }
    Ok(decode(response.status(), response.headers(), &bytes))
}

// Called by the dedicated worker. Drop an outstanding request on Ctrl-C,
// including when a resolver thread is still waiting for the OS.
pub(super) fn fetch(timeout: u64, stop: &AtomicBool) -> Outcome {
    let Ok(runtime) = Builder::new_current_thread().enable_all().build() else {
        return Outcome::default();
    };
    let result = runtime.block_on(async {
        let mut pending = std::pin::pin!(get(timeout));
        while !stop.load(Ordering::Relaxed) {
            if let Ok(result) =
                tokio::time::timeout(Duration::from_millis(200), pending.as_mut()).await
            {
                return result.unwrap_or_else(|e| {
                    let reason = if e.is_timeout() {
                        "timeout"
                    } else if e.is_connect() {
                        "connection failed"
                    } else {
                        "request failed"
                    };
                    eprintln!("LunarWerx {reason}.");
                    Outcome::default()
                });
            }
        }
        Outcome::default()
    });
    runtime.shutdown_background();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn honors_both_retry_after_formats() {
        let mut h = HeaderMap::new();
        let base = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        for (v, w) in [
            ("700", 700),
            ("Thu, 01 Jan 1970 00:20:00 GMT", 1100),
            ("invalid", 0),
            ("-4", 0),
        ] {
            h.insert(RETRY_AFTER, v.parse().unwrap());
            assert_eq!(wait(&h, base), w);
        }
    }
    #[test]
    fn fixed_https_request_has_no_private_headers_query_or_body() {
        let request = client(10).unwrap().get(ENDPOINT).build().unwrap();
        assert_eq!(request.url().as_str(), ENDPOINT);
        assert!(request.url().query().is_none());
        assert_eq!(request.method(), reqwest::Method::GET);
        assert!(request.body().is_none() && request.headers().is_empty());
    }
}
