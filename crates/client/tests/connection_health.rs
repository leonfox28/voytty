//! Real encrypted transport, local-only delivery, controlled watcher clock.
#[path = "../../../tests/support/reset_transport.rs"]
mod reset_transport;

use std::{sync::Arc, time::Duration};

use iroh::{Endpoint, SecretKey, endpoint::presets, test_utils::test_transport::TestNetwork};
use reset_transport::ResetTransport;
use voytty_client::{connection_health::watch, iroh_controller::VOYTTY_ALPN};

#[tokio::test]
async fn silent_peer_gets_two_probes_then_only_that_transport_closes() {
    let network = TestNetwork::new();
    let builder = |key| {
        Endpoint::builder(presets::Minimal)
            .clear_ip_transports()
            .clear_relay_transports()
            .address_lookup(network.address_lookup())
            .secret_key(key)
    };
    let host_key = SecretKey::generate();
    let gate = Arc::new(ResetTransport::new(
        network
            .create_transport(host_key.public())
            .expect("host transport"),
    ));
    let host = builder(host_key)
        .add_custom_transport(gate.clone())
        .alpns(vec![VOYTTY_ALPN.to_vec()])
        .bind()
        .await
        .expect("host");
    let key = SecretKey::generate();
    let client = builder(key.clone())
        .add_custom_transport(
            network
                .create_transport(key.public())
                .expect("client transport"),
        )
        .bind()
        .await
        .expect("client");
    let connect = || async {
        let (outgoing, incoming) = tokio::join!(client.connect(host.id(), VOYTTY_ALPN), async {
            host.accept().await.expect("incoming").await.expect("TLS")
        });
        (outgoing.expect("connected"), incoming)
    };
    let (old, receiver) = tokio::time::timeout(Duration::from_secs(5), connect())
        .await
        .expect("initial connection");
    let (replacement, _other) = tokio::time::timeout(Duration::from_secs(5), connect())
        .await
        .expect("replacement");
    gate.block_sends(true);
    tokio::time::pause();
    let watcher = watch(old.weak_handle());
    tokio::pin!(watcher);
    assert!(futures_util::poll!(&mut watcher).is_pending());
    for second in 1..=30 {
        tokio::time::advance(Duration::from_millis(1001)).await;
        assert_eq!(futures_util::poll!(&mut watcher).is_ready(), second == 30);
        if matches!(second, 15 | 22) {
            let probe = tokio::time::timeout(Duration::from_secs(1), receiver.read_datagram())
                .await
                .expect("probe delivered")
                .expect("read probe");
            assert_eq!(&probe[..], b"VT1");
        }
    }
    tokio::time::resume();
    assert!(gate.dropped() > 0);
    assert_eq!(old.stats().frame_tx.datagram, 2);
    assert!(matches!(
        old.close_reason(),
        Some(iroh::endpoint::ConnectionError::LocallyClosed)
    ));
    assert!(replacement.close_reason().is_none());
    gate.block_sends(false);
    tokio::join!(client.close(), host.close());
}
