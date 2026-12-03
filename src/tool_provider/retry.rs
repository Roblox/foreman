//! Retries for the HTTP requests that tool providers make.
//!
//! A tool install makes several requests (release list pages, then the asset download). One
//! dropped connection or one 5xx answer from GitHub, GitLab or Artifactory used to fail the whole
//! install. `send_with_retry` sends a request again, with exponential backoff, when the failure is
//! transient:
//!
//! - a connect error, a timeout, or a send or body-read error (for example, a reset connection);
//! - a 5xx status;
//! - a 429 status, after the delay that its `Retry-After` header asks for, if any.
//!
//! Other 4xx statuses are not retried. They go to the caller, which handles them as before.

use std::{thread, time::Duration};

use reqwest::{
    blocking::{RequestBuilder, Response},
    header::{HeaderMap, RETRY_AFTER},
    StatusCode,
};

use crate::error::{ForemanError, ForemanResult};

/// How many times to try a request, and how long to wait between tries.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    /// Total tries, including the first one.
    pub max_attempts: u32,
    /// Wait after the first failed try. Each later wait is twice the one before it.
    pub base_delay: Duration,
    /// Upper limit for one wait, including a wait that `Retry-After` asks for.
    pub max_delay: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            max_attempts: 3,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(30),
        }
    }
}

impl RetryPolicy {
    /// The wait after failed try number `attempt` (1-based): base, 2 * base, 4 * base, ...
    fn backoff(&self, attempt: u32) -> Duration {
        let factor = 2u32.saturating_pow(attempt.saturating_sub(1));
        self.base_delay
            .checked_mul(factor)
            .unwrap_or(self.max_delay)
            .min(self.max_delay)
    }
}

/// True for the request errors that a later try can fix.
fn is_transient_error(error: &reqwest::Error) -> bool {
    error.is_connect() || error.is_timeout() || error.is_request() || error.is_body()
}

/// True for the statuses that a later try can fix: 429 and every 5xx.
fn is_retryable_status(status: StatusCode) -> bool {
    status == StatusCode::TOO_MANY_REQUESTS || status.is_server_error()
}

/// The delay that a `Retry-After: <seconds>` header asks for. An HTTP-date value is not used; the
/// caller then falls back to the backoff delay.
fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?;
    value.trim().parse::<u64>().ok().map(Duration::from_secs)
}

/// Sends the request that `build` makes and reads the response with `read`, with the default
/// policy. See the module documentation for what is retried.
pub fn send_with_retry<B, R, T>(url: &str, build: B, read: R) -> ForemanResult<T>
where
    B: Fn() -> RequestBuilder,
    R: Fn(Response) -> reqwest::Result<T>,
{
    send_with_retry_policy(url, &RetryPolicy::default(), thread::sleep, build, read)
}

/// `send_with_retry` with an explicit policy and sleep function, so that tests do not wait.
///
/// `build` makes a new request for each try. `read` gets every response that is not retried,
/// whatever its status, so the caller keeps its own status handling. On the last try, a
/// retryable status also goes to `read`.
pub fn send_with_retry_policy<B, R, S, T>(
    url: &str,
    policy: &RetryPolicy,
    mut sleep: S,
    build: B,
    read: R,
) -> ForemanResult<T>
where
    B: Fn() -> RequestBuilder,
    R: Fn(Response) -> reqwest::Result<T>,
    S: FnMut(Duration),
{
    let max_attempts = policy.max_attempts.max(1);
    let mut attempt = 1;
    loop {
        let is_last = attempt >= max_attempts;
        let (reason, delay) = match build().send() {
            Err(error) if !is_last && is_transient_error(&error) => {
                (error.to_string(), policy.backoff(attempt))
            }
            Err(error) => return Err(ForemanError::request_failed(error)),
            Ok(response) if !is_last && is_retryable_status(response.status()) => {
                let delay = retry_after(response.headers())
                    .map(|delay| delay.min(policy.max_delay))
                    .unwrap_or_else(|| policy.backoff(attempt));
                (format!("status {}", response.status()), delay)
            }
            Ok(response) => match read(response) {
                Ok(value) => return Ok(value),
                Err(error) if !is_last && is_transient_error(&error) => {
                    (error.to_string(), policy.backoff(attempt))
                }
                Err(error) => return Err(ForemanError::request_failed(error)),
            },
        };

        log::warn!(
            "request to {} failed ({}); retrying in {:.1}s (try {} of {})",
            url,
            reason,
            delay.as_secs_f64(),
            attempt + 1,
            max_attempts
        );
        sleep(delay);
        attempt += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::blocking::Client;
    use std::{
        io::{Read, Write},
        net::{TcpListener, TcpStream},
        sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        },
    };

    /// A local HTTP server that answers the Nth connection with `responses[N]` and then closes it.
    /// Returns the base URL and the number of requests that it got.
    fn serve(responses: Vec<&'static str>) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let count = Arc::new(AtomicUsize::new(0));
        let served = Arc::clone(&count);
        thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = match listener.accept() {
                    Ok(connection) => connection,
                    Err(_) => return,
                };
                read_request(&mut stream);
                served.fetch_add(1, Ordering::SeqCst);
                let _ = stream.write_all(response.as_bytes());
            }
        });
        (url, count)
    }

    fn read_request(stream: &mut TcpStream) {
        let mut request = Vec::new();
        let mut buffer = [0u8; 1024];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => return,
                Ok(read) => request.extend_from_slice(&buffer[..read]),
            }
        }
    }

    const OK: &str = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
    const UNAVAILABLE: &str =
        "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    const SERVER_ERROR: &str =
        "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    const RATE_LIMITED: &str =
        "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 7\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    const RATE_LIMITED_LONG: &str =
        "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 3600\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    const NOT_FOUND: &str =
        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    const UNAUTHORIZED: &str =
        "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    // Promises 10 bytes and sends 2, so reading the body fails.
    const TRUNCATED: &str = "HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nok";

    fn policy() -> RetryPolicy {
        RetryPolicy {
            max_attempts: 3,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(30),
        }
    }

    /// Runs one retried GET of `url` and returns (status, body) or the error, plus the sleeps.
    fn get(url: &str) -> (ForemanResult<(u16, String)>, Vec<Duration>) {
        let client = Client::new();
        let mut sleeps = Vec::new();
        let result = send_with_retry_policy(
            url,
            &policy(),
            |delay| sleeps.push(delay),
            || client.get(url),
            |response| {
                let status = response.status().as_u16();
                response.text().map(|body| (status, body))
            },
        );
        (result, sleeps)
    }

    #[test]
    fn backoff_doubles_and_stops_at_max_delay() {
        let policy = policy();
        assert_eq!(policy.backoff(1), Duration::from_secs(1));
        assert_eq!(policy.backoff(2), Duration::from_secs(2));
        assert_eq!(policy.backoff(3), Duration::from_secs(4));
        assert_eq!(policy.backoff(10), Duration::from_secs(30));
        assert_eq!(policy.backoff(u32::MAX), Duration::from_secs(30));
    }

    #[test]
    fn retries_a_5xx_then_returns_the_success() {
        let (url, count) = serve(vec![UNAVAILABLE, OK]);
        let (result, sleeps) = get(&url);

        assert_eq!(result.unwrap(), (200, "ok".to_string()));
        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert_eq!(sleeps, vec![Duration::from_secs(1)]);
    }

    #[test]
    fn waits_for_retry_after_on_429() {
        let (url, count) = serve(vec![RATE_LIMITED, OK]);
        let (result, sleeps) = get(&url);

        assert_eq!(result.unwrap(), (200, "ok".to_string()));
        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert_eq!(sleeps, vec![Duration::from_secs(7)]);
    }

    #[test]
    fn caps_retry_after_at_max_delay() {
        let (url, _) = serve(vec![RATE_LIMITED_LONG, OK]);
        let (result, sleeps) = get(&url);

        assert_eq!(result.unwrap(), (200, "ok".to_string()));
        assert_eq!(sleeps, vec![Duration::from_secs(30)]);
    }

    #[test]
    fn gives_the_last_5xx_to_the_caller_after_max_attempts() {
        let (url, count) = serve(vec![SERVER_ERROR, SERVER_ERROR, SERVER_ERROR, OK]);
        let (result, sleeps) = get(&url);

        assert_eq!(result.unwrap(), (500, String::new()));
        assert_eq!(count.load(Ordering::SeqCst), 3);
        assert_eq!(sleeps, vec![Duration::from_secs(1), Duration::from_secs(2)]);
    }

    #[test]
    fn does_not_retry_404() {
        let (url, count) = serve(vec![NOT_FOUND, OK]);
        let (result, sleeps) = get(&url);

        assert_eq!(result.unwrap(), (404, String::new()));
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(sleeps.is_empty());
    }

    #[test]
    fn does_not_retry_401() {
        let (url, count) = serve(vec![UNAUTHORIZED, OK]);
        let (result, sleeps) = get(&url);

        assert_eq!(result.unwrap(), (401, String::new()));
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert!(sleeps.is_empty());
    }

    #[test]
    fn retries_a_truncated_body() {
        let (url, count) = serve(vec![TRUNCATED, OK]);
        let (result, sleeps) = get(&url);

        assert_eq!(result.unwrap(), (200, "ok".to_string()));
        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert_eq!(sleeps, vec![Duration::from_secs(1)]);
    }

    #[test]
    fn retries_a_refused_connection_and_then_fails() {
        // Bind and drop a listener to get a local port that refuses connections.
        let url = {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}/", listener.local_addr().unwrap())
        };
        let (result, sleeps) = get(&url);

        assert!(matches!(result, Err(ForemanError::RequestFailed { .. })));
        assert_eq!(sleeps, vec![Duration::from_secs(1), Duration::from_secs(2)]);
    }

    #[test]
    fn does_not_retry_a_request_that_cannot_be_built() {
        let client = Client::new();
        let mut sleeps = Vec::new();
        let result = send_with_retry_policy(
            "not a url",
            &policy(),
            |delay| sleeps.push(delay),
            || client.get("not a url"),
            |response| response.text(),
        );

        assert!(matches!(result, Err(ForemanError::RequestFailed { .. })));
        assert!(sleeps.is_empty());
    }
}
