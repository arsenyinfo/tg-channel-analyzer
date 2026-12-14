// Only send operator-authored text. Provider responses may contain user data.
pub(crate) fn emit(key: &str, state: &str, message: &str) {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::net::UnixDatagram;
        let priority = if state == "resolved" { 6 } else { 3 };
        let packet = format!(
            "PRIORITY={priority}\nHOME_ALERT=1\nALERT_KEY={key}\nALERT_STATE={state}\nMESSAGE={}\n",
            message.replace(['\n', '\r'], " ")
        );
        let sent = UnixDatagram::unbound().and_then(|socket| {
            socket.set_nonblocking(true)?;
            socket.send_to(packet.as_bytes(), "/run/systemd/journal/socket")
        });
        if sent.is_ok() {
            return;
        }
    }
    log::warn!("Service event {key} {state}: {message}");
}

fn billing_error(status: Option<u16>, detail: &str) -> bool {
    let detail = detail.to_ascii_lowercase();
    status == Some(402)
        || [
            "insufficient_quota",
            "billing_hard_limit_reached",
            "insufficient funds",
            "insufficient balance",
            "insufficient credits",
            "payment required",
            "prepaid credits have been exhausted",
            "billing_disabled",
        ]
        .iter()
        .any(|marker| detail.contains(marker))
}

pub(crate) fn provider_error(provider: &str, status: Option<u16>, detail: &str) {
    if billing_error(status, detail) {
        emit(
            "provider-billing",
            "event",
            &format!("{provider}: billing or quota exhausted. Check the provider balance."),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn distinguishes_billing_from_transient_throttling() {
        assert!(!billing_error(Some(429), "RESOURCE_EXHAUSTED"));
        assert!(billing_error(Some(429), "insufficient_quota"));
        assert!(billing_error(Some(402), ""));
        assert!(billing_error(None, "Insufficient credits"));
    }
}
