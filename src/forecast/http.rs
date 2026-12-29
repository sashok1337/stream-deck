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

async fn get(request: reqwest::RequestBuilder, outcome: &mut Outcome) -> reqwest::Result<()> {
    let mut response = request.send().await?;
    // The header can arrive long before the body, which may then time out
    // or be cancelled. Keep its deadline outside the cancellable future.
    outcome.retry_after = wait(response.headers(), SystemTime::now());
    if response.status() != StatusCode::OK {
        eprintln!("LunarWerx returned HTTP {}.", response.status().as_u16());
        return Ok(());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > MAX_BODY - bytes.len() {
            return Ok(());
        }
        bytes.extend_from_slice(&chunk);
    }
    *outcome = decode(response.status(), response.headers(), &bytes);
    Ok(())
}

// Called by the dedicated worker. Drop an outstanding request on Ctrl-C,
// including when a resolver thread is still waiting for the OS.
pub(super) fn fetch(
    timeout: u64,
    stop: &AtomicBool,
    current: impl Fn() -> bool,
) -> Option<Outcome> {
    let mut dispatched = false;
    let outcome = fetch_with(stop, async |outcome| {
        let request = client(timeout)?.get(ENDPOINT);
        if !current() {
            return Ok(());
        }
        dispatched = true;
        get(request, outcome).await
    });
    (dispatched || current()).then_some(outcome)
}

fn fetch_with(
    stop: &AtomicBool,
    request: impl AsyncFnOnce(&mut Outcome) -> reqwest::Result<()>,
) -> Outcome {
    let Ok(runtime) = Builder::new_current_thread().enable_all().build() else {
        return Outcome::default();
    };
    let mut outcome = Outcome::default();
    runtime.block_on(async {
        let mut pending = std::pin::pin!(request(&mut outcome));
        while !stop.load(Ordering::Relaxed) {
            if let Ok(result) =
                tokio::time::timeout(Duration::from_millis(200), pending.as_mut()).await
            {
                if let Err(e) = result {
                    let reason = if e.is_timeout() {
                        "timeout"
                    } else if e.is_connect() {
                        "connection failed"
                    } else {
                        "request failed"
                    };
                    eprintln!("LunarWerx {reason}.");
                }
                break;
            }
        }
    });
    runtime.shutdown_background();
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cancelled_session_does_not_dispatch() {
        for stopped in [false, true] {
            assert!(fetch(1, &AtomicBool::new(stopped), || false).is_none());
        }
    }

    #[test]
    fn interrupted_body_preserves_retry_after() {
        for cancel in [false, true] {
            let stop = AtomicBool::new(false);
            let response = fetch_with(&stop, async |outcome| {
                outcome.retry_after = 900;
                if cancel {
                    stop.store(true, Ordering::Relaxed);
                    return std::future::pending().await;
                }
                // Synthesize a reqwest error without opening a connection.
                client(1)?.get("invalid URL").build()?;
                unreachable!()
            });
            assert_eq!(response.retry_after, 900);
            assert!(response.data.is_none());
        }
    }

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
