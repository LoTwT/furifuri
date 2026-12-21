//! Proxy-aware WSS (`HTTP CONNECT` / `SOCKS5h` + `rustls/ring`) transport stub
//! (full implementation lands in M2-PR2).

/// Verifies at compile time that `tokio-tungstenite` (with `handshake`-only features)
/// and `furifuri-net`'s `rustls/ring` connector are wired without pulling `aws-lc-sys`.
pub type WsMessage = tokio_tungstenite::tungstenite::Message;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ws_transport_deps_link_without_global_crypto_provider() {
        let msg = WsMessage::Ping(Vec::new().into());
        assert!(msg.is_ping());
        let _connector =
            furifuri_net::shared_ws_tls_connector().expect("shared ws tls connector should build");
    }
}
