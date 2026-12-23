mod common;

use anyhow::Context;
use std::rc::Rc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::SeqCst;
use std::time::Duration;

use ya_relay_client::model::{AlternativeAddress, IROH_TICKET_V1, MAX_ADDRESS_BYTES};
use ya_relay_client::{ClientBuilder, FailFast};
use ya_relay_core::crypto::{CryptoProvider, FallbackCryptoProvider};
use ya_relay_core::key::generate;
use ya_relay_core::testing::TestServerWrapper;
use ya_relay_server::testing::server::init_test_server;

use common::hack_make_ip_private;
use common::spawn_receive;

#[test_log::test(actix_rt::test)]
async fn client_updates_one_network_without_losing_other_addresses() -> anyhow::Result<()> {
    let wrapper = init_test_server().await?;
    // No initial relay session. Publishing the first record must also work on demand.
    let publisher = ClientBuilder::from_url(wrapper.url()).build().await?;
    let other = publisher.clone();
    let reader = ClientBuilder::from_url(wrapper.url()).build().await?;
    let id = publisher.node_id();

    // iroh-tickets 1.0.0 EndpointTicket::encode_bytes with a relay URL and 192.0.2.1:7777.
    let ticket = [
        b"\x00\x58".as_slice(),
        &[0x66; 31],
        b"\x02\x00\x17https://relay.example./\x01\x00\xc0\x00\x02\x01\xe1\x3c",
    ]
    .concat();
    assert!(publisher.local_alternative_addresses().is_empty());
    let (a, b) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::try_join!(
            publisher.set_alternative_address(IROH_TICKET_V1, ticket.clone()),
            other.set_alternative_address("other.v1", [1, 0, 255]),
        )
    })
    .await??;
    assert!(a && b);
    assert_eq!(
        reader.find_alternative_address(id, IROH_TICKET_V1).await?,
        Some(ticket)
    );
    assert_eq!(reader.find_alternative_address(id, "iroh").await?, None);
    let published = reader.find_alternative_addresses(id).await?;
    assert_eq!(published.len(), 2);
    assert_eq!(other.local_alternative_addresses(), published);
    assert!(other.set_alternative_address("other.v1", []).await.is_err());
    assert!(other
        .set_alternative_address("other.v1", [0; MAX_ADDRESS_BYTES + 1])
        .await
        .is_err());
    assert_eq!(publisher.local_alternative_addresses(), published);
    assert_eq!(reader.find_alternative_addresses(id).await?, published);

    assert!(other.set_alternative_address("other.v1", [9]).await?);
    assert_eq!(
        reader.find_alternative_address(id, "other.v1").await?,
        Some(vec![9])
    );
    assert_eq!(reader.find_alternative_addresses(id).await?.len(), 2);
    assert!(publisher.remove_alternative_address(IROH_TICKET_V1).await?);
    assert_eq!(
        reader.find_alternative_address(id, IROH_TICKET_V1).await?,
        None
    );
    assert_eq!(
        reader.find_alternative_address(id, "other.v1").await?,
        Some(vec![9])
    );
    assert_eq!(other.local_alternative_addresses().len(), 1);
    Ok(())
}

#[test_log::test(actix_rt::test)]
async fn restored_session_serves_signed_addresses_without_reconnecting() -> anyhow::Result<()> {
    use ya_relay_server::testing::server::{init_test_server_with_config, test_default_config};

    let state = tempfile::tempdir()?;
    let original = init_test_server().await?;
    let mut crypto = FallbackCryptoProvider::default();
    crypto.add(generate());
    let alias = crypto.aliases().await?[0];
    let publisher = ClientBuilder::from_url(original.url())
        .crypto(crypto)
        .connect(FailFast::Yes)
        .build()
        .await?;
    let owner = publisher.node_id();
    let addresses = vec![
        AlternativeAddress {
            network: IROH_TICKET_V1.into(),
            address: vec![0, 1, 255],
        },
        AlternativeAddress {
            network: "iroh-delegation.v1".into(),
            address: vec![2, 0, 3],
        },
    ];
    assert!(
        publisher
            .set_alternative_addresses(addresses.clone())
            .await?
    );
    let id = original
        .server
        .sessions()
        .node_session(owner)
        .unwrap()
        .session_id;
    original.server.save_state(state.path())?;
    assert!(state.path().join("sessions_v3.state").is_file());
    // An older snapshot left over from an upgrade must not mask v3.
    std::fs::write(state.path().join("sessions_v2.state"), [])?;

    // Keep the original relay bound. The publisher only knows its port, so it
    // cannot repair the snapshot by reconnecting to the second relay.
    let mut config = test_default_config();
    config.state_dir = Some(state.path().to_owned());
    let restored = init_test_server_with_config(config).await?;
    let sessions = restored.server.sessions();
    assert_eq!(sessions.node_session(owner).unwrap().session_id, id);
    assert_eq!(sessions.node_session(alias).unwrap().session_id, id);
    let reader = ClientBuilder::from_url(restored.url()).build().await?;
    assert_eq!(reader.find_alternative_addresses(owner).await?, addresses);
    assert_eq!(reader.find_alternative_addresses(alias).await?, addresses);
    Ok(())
}

#[test_log::test(actix_rt::test)]
async fn discover_alternative_addresses_without_opening_a_peer_connection() -> anyhow::Result<()> {
    let wrapper = init_test_server().await?;
    let mut crypto = FallbackCryptoProvider::default();
    crypto.add(generate());
    let alias = crypto.aliases().await?[0];
    let publisher = ClientBuilder::from_url(wrapper.url())
        .crypto(crypto)
        .connect(FailFast::Yes)
        .build()
        .await?;
    let reader = ClientBuilder::from_url(wrapper.url())
        .connect(FailFast::Yes)
        .build()
        .await?;

    let id = publisher.node_id();
    assert!(reader.find_alternative_addresses(id).await?.is_empty());
    let legacy = reader.find_node(id).await?;
    let addresses = vec![
        AlternativeAddress::iroh([7; 32]),
        AlternativeAddress {
            network: "other-p2p.v1".into(),
            address: vec![0, 255, 13],
        },
    ];
    assert!(
        publisher
            .set_alternative_addresses(addresses.clone())
            .await?
    );
    let discovered = reader.find_alternative_addresses(alias).await?;
    assert_eq!(discovered, addresses);
    assert_eq!(discovered[0].iroh_endpoint_id(), Some([7; 32]));
    assert_eq!(discovered[1].iroh_endpoint_id(), None);
    assert_eq!(reader.sessions().await.len(), 1);
    let classic = reader.find_node(id).await?;
    assert_eq!(classic.endpoints, legacy.endpoints);
    assert!(classic.alternative_addresses.is_none());

    // Alternative discovery must work even when the UDP endpoint is private.
    wrapper.remove_node_endpoints(id).await;
    let changed = vec![AlternativeAddress::iroh([8; 32])];
    assert!(publisher.set_alternative_addresses(changed.clone()).await?);
    assert!(reader.find_node(id).await?.endpoints.is_empty());
    assert_eq!(reader.find_alternative_addresses(id).await?, changed);
    assert!(publisher
        .set_alternative_addresses(vec![AlternativeAddress::default()])
        .await
        .is_err());
    // Drop the server-side state so a successful lookup requires re-publication.
    let sessions = wrapper.server.sessions();
    let old_id = sessions.node_session(id).unwrap().session_id;
    sessions.remove_session(&old_id).unwrap();
    assert!(sessions.node_session(id).is_none());
    publisher.reconnect_server().await;
    assert_eq!(reader.find_alternative_addresses(id).await?, changed);
    assert!(publisher.set_alternative_addresses(vec![]).await?);
    assert!(reader.find_alternative_addresses(alias).await?.is_empty());
    publisher.reconnect_server().await;
    assert!(reader.find_alternative_addresses(id).await?.is_empty());
    Ok(())
}

#[cfg(feature = "encryption")]
#[test_log::test(actix_rt::test)]
async fn encrypted_forwards_expose_session_identities() -> anyhow::Result<()> {
    let wrapper = init_test_server().await?;

    let mut crypto = FallbackCryptoProvider::default();
    crypto.add(generate());
    let alias = crypto.aliases().await.unwrap()[0];

    let receiver = ClientBuilder::from_url(wrapper.url())
        .connect(FailFast::Yes)
        .build()
        .await?;
    let sender = ClientBuilder::from_url(wrapper.url())
        .connect(FailFast::Yes)
        .crypto(crypto)
        .build()
        .await?;

    hack_make_ip_private(&wrapper, &receiver).await;
    hack_make_ip_private(&wrapper, &sender).await;

    let mut incoming = receiver
        .forward_receiver()
        .await
        .context("no forward receiver")?;

    let mut unreliable = sender.forward_unreliable(receiver.node_id()).await?;
    unreliable.send(vec![1u8].into()).await?;

    let forwarded = tokio::time::timeout(Duration::from_secs(5), incoming.recv())
        .await?
        .context("unreliable forward channel closed")?;
    let identities = forwarded
        .authenticated_identities
        .context("unreliable payload was not authenticated")?;
    assert_eq!(identities.first(), Some(&sender.node_id()));
    assert!(identities.contains(&alias));

    let mut reliable = sender.forward_reliable(receiver.node_id()).await?;
    reliable.send(vec![2u8].into()).await?;

    let forwarded = tokio::time::timeout(Duration::from_secs(5), incoming.recv())
        .await?
        .context("reliable forward channel closed")?;
    let identities = forwarded
        .authenticated_identities
        .context("reliable payload was not authenticated")?;
    assert_eq!(identities.first(), Some(&sender.node_id()));
    assert!(identities.contains(&alias));

    Ok(())
}

#[test_log::test(actix_rt::test)]
async fn test_find_node_by_alias() -> anyhow::Result<()> {
    let wrapper = init_test_server().await?;

    let mut crypto = FallbackCryptoProvider::default();
    crypto.add(generate());

    let alias = crypto.aliases().await.unwrap()[0];

    let client1 = ClientBuilder::from_url(wrapper.url())
        .connect(FailFast::Yes)
        .build()
        .await?;
    let client2 = ClientBuilder::from_url(wrapper.url())
        .connect(FailFast::Yes)
        .crypto(crypto)
        .build()
        .await?;

    let rx1 = client1
        .forward_receiver()
        .await
        .context("no forward receiver")?;
    let rx2 = client2
        .forward_receiver()
        .await
        .context("no forward receiver")?;

    let received1 = Rc::new(AtomicBool::new(false));
    let received2 = Rc::new(AtomicBool::new(false));

    println!("Setting up");

    spawn_receive(">> 1", received1.clone(), rx1);
    spawn_receive(">> 2", received2.clone(), rx2);

    println!("Forwarding: unreliable");

    let mut tx1 = client1.forward_unreliable(alias).await.unwrap();
    let mut tx2 = client2.forward_unreliable(client1.node_id()).await.unwrap();

    tx1.send(vec![1u8].into()).await?;
    tx2.send(vec![2u8].into()).await?;

    tokio::time::sleep(Duration::from_millis(100)).await;

    assert!(received1.load(SeqCst));
    assert!(received2.load(SeqCst));
    Ok(())
}

#[test_log::test(actix_rt::test)]
async fn test_find_node_by_alias_private_ip() -> anyhow::Result<()> {
    let wrapper = init_test_server().await?;

    let mut crypto = FallbackCryptoProvider::default();
    crypto.add(generate());

    let alias = crypto.aliases().await.unwrap()[0];

    let client1 = ClientBuilder::from_url(wrapper.url())
        .connect(FailFast::Yes)
        .build()
        .await?;
    let client2 = ClientBuilder::from_url(wrapper.url())
        .connect(FailFast::Yes)
        .crypto(crypto)
        .build()
        .await?;

    hack_make_ip_private(&wrapper, &client1).await;
    hack_make_ip_private(&wrapper, &client2).await;

    let _rx1 = client1
        .forward_receiver()
        .await
        .context("no forward receiver")?;
    let rx2 = client2
        .forward_receiver()
        .await
        .context("no forward receiver")?;

    let received2 = Rc::new(AtomicBool::new(false));

    println!("Setting up");

    spawn_receive(">> 2", received2.clone(), rx2);

    println!("Forwarding: unreliable");
    let mut tx1 = client1.forward_unreliable(alias).await.unwrap();
    tx1.send(vec![1u8].into()).await?;

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(received2.load(SeqCst));

    received2.store(false, SeqCst);

    let mut tx1 = client1.forward_unreliable(client2.node_id()).await.unwrap();
    tx1.send(vec![1u8].into()).await?;

    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(received2.load(SeqCst));

    Ok(())
}
