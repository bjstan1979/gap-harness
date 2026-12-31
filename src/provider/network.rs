// Only fixed labels cross the telemetry boundary. Source strings can contain URLs,
// proxy credentials or certificate details.
pub(super) fn transport_class(error: &anyhow::Error) -> Option<&'static str> {
    let e = error.downcast_ref::<reqwest::Error>()?;
    if e.is_timeout() {
        return Some(if e.is_connect() {
            "connect_timeout"
        } else {
            "request_timeout"
        });
    }
    let mut cause = std::error::Error::source(e);
    while let Some(source) = cause {
        cause = source.source();
        if let Some(io) = source.downcast_ref::<std::io::Error>() {
            use std::io::ErrorKind::*;
            match io.kind() {
                ConnectionReset => return Some("connection_reset"),
                ConnectionRefused if e.is_connect() => return Some("connection_refused"),
                NetworkUnreachable | HostUnreachable if e.is_connect() => {
                    return Some("unreachable");
                }
                TimedOut if e.is_connect() => return Some("connect_timeout"),
                _ => {}
            }
        }
        if !e.is_connect() {
            continue;
        }
        let msg = source.to_string().to_ascii_lowercase();
        if msg.contains("dns error") || msg.contains("failed to lookup address") {
            return Some("dns");
        }
        if msg.contains("certificate") || msg.contains("tls handshake") || msg.contains("tls alert")
        {
            return Some("tls");
        }
    }
    if e.is_connect() {
        return Some("connect");
    }
    if e.is_body() || e.is_decode() {
        return Some("stream_body");
    }
    e.is_request().then_some("send_request")
}

#[derive(Default)]
pub(super) struct FastFailures {
    last: Option<&'static str>,
    count: u64,
}

impl FastFailures {
    pub fn exhausted(
        &mut self,
        class: &'static str,
        elapsed: std::time::Duration,
        limit: u64,
    ) -> bool {
        // Winsock can spend just over two seconds rejecting a closed loopback port.
        let seconds = if cfg!(windows) && class == "connection_refused" {
            3
        } else {
            2
        };
        if elapsed > std::time::Duration::from_secs(seconds)
            || !matches!(
                class,
                "connection_refused" | "unreachable" | "dns" | "tls" | "connect"
            )
        {
            *self = Self::default();
            return false;
        }
        if self.last != Some(class) {
            self.last = Some(class);
            self.count = 0;
        }
        self.count += 1;
        self.count > limit
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn only_consecutive_fast_connections_consume_the_budget() {
        let mut failures = FastFailures::default();
        for class in [
            "connect_timeout",
            "request_timeout",
            "stream_timeout",
            "stream_body",
            "send_request",
            "rate_limit",
            "http_transient",
            "stream_interrupted",
        ] {
            assert!(!failures.exhausted(class, Duration::ZERO, 0));
        }
        for class in ["connection_refused", "dns", "tls", "connect", "unreachable"] {
            assert!(!failures.exhausted(class, Duration::ZERO, 1));
            assert!(failures.exhausted(class, Duration::from_secs(2), 1));
            let windows_refusal = cfg!(windows) && class == "connection_refused";
            assert_eq!(
                failures.exhausted(class, Duration::from_millis(2050), 1),
                windows_refusal
            );
            assert!(!failures.exhausted(class, Duration::from_millis(3001), 1));
            assert!(!failures.exhausted(class, Duration::ZERO, 1));
        }
    }
}
