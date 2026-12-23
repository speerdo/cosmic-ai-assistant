//! Classify at the wire boundary. A provider may echo a credential in
//! any field, including an error code. Only a fixed category escapes.
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    MissingKey,
    RejectedKey,
    Quota,
    RateLimited,
    Unreachable,
    ModelMissing,
    Other,
}

impl Failure {
    pub(crate) fn embedded(body: &Value) -> Option<Self> {
        if !body["error"].is_null() || body["type"] == "error" {
            return Some(Self::classify(200, body));
        }
        let choice = &body["choices"][0];
        if !choice["error"].is_null() || choice["finish_reason"] == "error" {
            return Some(Self::classify(200, choice));
        }
        None
    }

    pub(crate) fn classify(status: u16, body: &Value) -> Self {
        let error = body.get("error").unwrap_or(body);
        let code = &error["code"];
        let message = error["message"]
            .as_str()
            .or_else(|| error.as_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let has = |names: &[&str]| {
            [code, &error["type"]]
                .iter()
                .filter_map(|v| v.as_str())
                .any(|s| names.contains(&s))
        };
        // A 200 streaming response can carry its own numeric status.
        let status = if status == 200 {
            code.as_u64()
                .and_then(|c| u16::try_from(c).ok())
                .unwrap_or(status)
        } else {
            status
        };
        if has(&["missing_api_key"]) {
            Self::MissingKey
        } else if status == 401 || has(&["invalid_api_key", "authentication_error", "invalid_key"])
        {
            Self::RejectedKey
        } else if status == 402
            || has(&[
                "insufficient_quota",
                "billing_error",
                "insufficient_credits",
                "billing_hard_limit_reached",
            ])
            || message.contains("credit balance is too low")
            || message.contains("insufficient credits")
        {
            Self::Quota
        } else if status == 429 || has(&["rate_limit_error", "rate_limit_exceeded"]) {
            Self::RateLimited
        } else if status == 404 || has(&["model_not_found", "not_found_error"]) {
            Self::ModelMissing
        } else if matches!(status, 408 | 502..=504 | 529) || has(&["overloaded_error"]) {
            Self::Unreachable
        } else {
            Self::Other
        }
    }
}

/// Never format a transport error, even after removing the URL. Its
/// sources can contain hostnames, request fragments and certificate data.
fn transport_cause(mut e: &(dyn std::error::Error + 'static)) -> &'static str {
    use std::io::ErrorKind;
    loop {
        if let Some(tls) = e.downcast_ref::<rustls::Error>() {
            return match tls {
                rustls::Error::InvalidCertificate(_) => "TLS certificate rejected",
                rustls::Error::AlertReceived(_) => "TLS peer alert",
                _ => "TLS protocol failure",
            };
        }
        if let Some(io) = e.downcast_ref::<std::io::Error>() {
            match io.kind() {
                ErrorKind::ConnectionRefused => return "connection refused",
                ErrorKind::ConnectionReset => return "connection reset",
                ErrorKind::ConnectionAborted => return "connection aborted",
                ErrorKind::TimedOut => return "I/O timeout",
                ErrorKind::UnexpectedEof => return "unexpected EOF",
                ErrorKind::NetworkUnreachable => return "network unreachable",
                ErrorKind::HostUnreachable => return "host unreachable",
                _ => {}
            }
            if let Some(inner) = io.get_ref() {
                e = inner;
                continue;
            }
        }
        let Some(source) = e.source() else {
            return "transport failure";
        };
        e = source;
    }
}

pub(crate) fn transport(phase: &'static str, error: reqwest::Error) -> crate::ReasonError {
    let error = error.without_url();
    let cause = if error.is_dns() {
        "DNS resolution failed"
    } else if error.is_timeout() && error.is_connect() {
        "connect timeout"
    } else if error.is_timeout() {
        "request timeout"
    } else {
        transport_cause(&error)
    };
    crate::ReasonError::Http(format!("{phase}: {cause}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_transport_errors_are_classified_without_source_text() {
        use std::io::{Error, ErrorKind};
        for (kind, expected) in [
            (ErrorKind::ConnectionRefused, "connection refused"),
            (ErrorKind::ConnectionReset, "connection reset"),
            (ErrorKind::TimedOut, "I/O timeout"),
        ] {
            let source = Error::new(kind, "PRIVATE");
            assert_eq!(transport_cause(&Error::other(source)), expected);
        }
        let tls = rustls::Error::General("PRIVATE".into());
        assert_eq!(transport_cause(&Error::other(tls)), "TLS protocol failure");
    }

    #[tokio::test]
    async fn tls_failure_never_echoes_the_peer_or_url() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut peer, _) = listener.accept().await.unwrap();
            let mut buf = [0; 8192];
            let _ = peer.read(&mut buf).await.unwrap();
            peer.write_all(b"HTTP/1.1 400 PRIVATE\r\n\r\n")
                .await
                .unwrap();
        });
        let error = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("https://{addr}/PRIVATE"))
            .send()
            .await
            .unwrap_err();
        let cause = transport("request", error).to_string();
        assert!(
            cause.contains("TLS") && !cause.contains("PRIVATE") && !cause.contains("127.0.0.1"),
            "{cause}"
        );
    }

    #[tokio::test]
    async fn refused_endpoint_is_diagnosable_and_private() {
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = socket.local_addr().unwrap();
        drop(socket);
        let error = reqwest::Client::builder()
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("http://{addr}/PRIVATE"))
            .send()
            .await
            .unwrap_err();
        let error = transport("request", error);
        assert_eq!(
            error.to_string(),
            "api request failed: request: connection refused"
        );
    }
}
