//! The HTTP sink: one `POST` per profile, as the wire contract describes.

use std::sync::atomic::AtomicBool;
use std::time::Duration;

use crate::config::{Secret, probe_name};
use crate::stats::log_once;
use crate::upload::{Delivery, Sink};

static LOGGED_REFUSAL: AtomicBool = AtomicBool::new(false);
static LOGGED_UNREACHABLE: AtomicBool = AtomicBool::new(false);

pub(crate) struct HttpSink {
    agent: ureq::Agent,
    url: String,
    authorization: Secret,
}

impl HttpSink {
    pub(crate) fn new(url: String, key: &Secret) -> Self {
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(0)
            .max_redirects_will_error(false)
            .max_idle_connections(1)
            .user_agent(probe_name());
        // rustls deprecates the ring provider for lacking post-quantum key
        // exchange. It is kept here because its alternative, aws-lc-rs, is a
        // much larger C build to put into every profiled application.
        #[cfg(feature = "https")]
        #[expect(
            deprecated,
            reason = "ring keeps the TLS build small; see the comment above"
        )]
        let config = config.tls_config(
            ureq::tls::TlsConfig::builder()
                .unversioned_rustls_crypto_provider(std::sync::Arc::new(
                    rustls::crypto::ring::default_provider(),
                ))
                .build(),
        );
        Self {
            agent: ureq::Agent::new_with_config(config.build()),
            url,
            authorization: Secret::bearer(key),
        }
    }
}

impl Sink for HttpSink {
    fn deliver(&mut self, profile: &[u8], timeout: Duration) -> Delivery {
        let response = self
            .agent
            .post(&self.url)
            .config()
            .timeout_global(Some(timeout))
            .build()
            .header("Authorization", self.authorization.expose())
            .header("Content-Type", "application/octet-stream")
            .send(profile);
        match response {
            Ok(response) => {
                let status = response.status().as_u16();
                let retry_after = response
                    .headers()
                    .get("retry-after")
                    .and_then(|value| value.to_str().ok())
                    .and_then(parse_retry_after);
                let delivery = classify(status, retry_after);
                if delivery == Delivery::Rejected {
                    log_once(
                        &LOGGED_REFUSAL,
                        format_args!(
                            "the server refused a profile with status {status}; it was dropped"
                        ),
                    );
                }
                delivery
            }
            Err(error) => {
                log_once(
                    &LOGGED_UNREACHABLE,
                    format_args!("upload failed, will retry: {error}"),
                );
                Delivery::Retry { after: None }
            }
        }
    }
}

/// The wire contract's answer table.
pub(crate) fn classify(status: u16, retry_after: Option<Duration>) -> Delivery {
    match status {
        200..=299 => Delivery::Accepted,
        408 | 429 | 500..=599 => Delivery::Retry { after: retry_after },
        _ => Delivery::Rejected,
    }
}

/// `Retry-After` in its seconds form; the HTTP-date form is ignored.
pub(crate) fn parse_retry_after(value: &str) -> Option<Duration> {
    value.trim().parse::<u64>().ok().map(Duration::from_secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_follow_the_wire_contract() {
        let after = Some(Duration::from_secs(3));
        assert_eq!(classify(200, None), Delivery::Accepted);
        assert_eq!(classify(204, None), Delivery::Accepted);
        for status in [400, 401, 403, 404, 413, 302] {
            assert_eq!(classify(status, after), Delivery::Rejected, "{status}");
        }
        for status in [429, 500, 502, 503, 599] {
            assert_eq!(
                classify(status, after),
                Delivery::Retry { after },
                "{status}"
            );
        }
        assert_eq!(classify(503, None), Delivery::Retry { after: None });
    }

    #[test]
    fn retry_after_seconds() {
        assert_eq!(parse_retry_after(" 12 "), Some(Duration::from_secs(12)));
        assert_eq!(parse_retry_after("Wed, 21 Oct 2026 07:28:00 GMT"), None);
        assert_eq!(parse_retry_after("-1"), None);
    }
}
