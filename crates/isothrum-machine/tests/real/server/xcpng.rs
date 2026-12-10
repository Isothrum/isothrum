//! An XCP-ng host's API as a caller sets one up: its certificate read and pinned (the right pin
//! accepted, a wrong one refused before anything is sent, the pinned one had as PEM for
//! Terraform's provider), signed in to by password, a wrong
//! password refused, and its placement and checks read. The test makes nothing on the host.

use std::time::Duration;

use isothrum_machine::place;
use isothrum_machine::place::xcpng::check::{self, DEFAULT_STORAGE, Finding, Needs};
use isothrum_machine::place::xcpng::{DEFAULT_PORT, DEFAULT_USER, Server, SignInError, sign_in};
use isothrum_runner::tls::{Fingerprint, Refusal, Trust};

use crate::{setting, settings};

/// How long the certificate's handshake may take.
const HANDSHAKE: Duration = Duration::from_secs(10);

/// The host's certificate is read from its handshake; pinned, it is accepted, a wrong pin is
/// refused naming the certificate offered, and a wrong password is refused. Signed in, its
/// placement lists the storage repository and uplink set (or the host's own), and the checks find
/// nothing missing there, and a name it doesn't have is a finding listing those it has.
#[tokio::test]
#[ignore = "real server: cargo xtask e2e --tier server"]
async fn the_hosts_certificate_is_pinned_and_its_placement_read() {
    let [host, password] = match settings(["ISOTHRUM_TEST_XCPNG_HOST", "ISOTHRUM_TEST_XCPNG_PASSWORD"]) {
        Ok(found) => found,
        Err(why) => skip!("no XCP-ng host: {why}"),
    };
    let port = setting("ISOTHRUM_TEST_XCPNG_PORT").and_then(|p| p.parse().ok()).unwrap_or(DEFAULT_PORT);
    let user = setting("ISOTHRUM_TEST_XCPNG_USER").unwrap_or_else(|| DEFAULT_USER.to_owned());
    let server = Server::new(host, port);

    let pin = place::certificate(&server.host, server.port, HANDSHAKE).await.expect("its certificate");
    let pem = place::pinned_pem(&server.host, server.port, pin, HANDSHAKE)
        .await
        .expect("the pinned certificate as PEM");
    assert!(pem.starts_with("-----BEGIN CERTIFICATE-----\n"), "{pem}");
    let wrong = Fingerprint::parse(&"00".repeat(32)).expect("a fingerprint");
    let refused = sign_in(&server, &user, &password, Trust::Pinned(Some(wrong)))
        .await
        .expect_err("a wrong pin is refused");
    assert!(
        matches!(refused, SignInError::Certificate(Refusal::Changed { presented, .. }) if presented == pin),
        "{refused:?}"
    );
    let rejected = sign_in(&server, &user, "not-the-password", Trust::Pinned(Some(pin))).await;
    assert!(matches!(rejected, Err(SignInError::Rejected)), "{rejected:?}");

    let session = sign_in(&server, &user, &password, Trust::Pinned(Some(pin)))
        .await
        .expect("the right pin signs in");
    let placement = session.placement().await.expect("its placement");
    println!(
        "{} ({}): {:?}; storage {:?}; uplinks {:?}",
        placement.name,
        placement.product,
        placement.capacity,
        placement.storage.iter().map(|s| &s.name_label).collect::<Vec<_>>(),
        placement.uplinks.iter().map(|n| &n.name_label).collect::<Vec<_>>()
    );
    assert!(placement.product.starts_with("XCP-ng"), "{}", placement.product);
    assert!(placement.capacity.is_some_and(|c| c.cpus > 0 && c.mem_total >= c.mem_free));
    let storage = setting("ISOTHRUM_TEST_XCPNG_SR").unwrap_or_else(|| DEFAULT_STORAGE.to_owned());
    let uplink = setting("ISOTHRUM_TEST_XCPNG_NETWORK")
        .or_else(|| placement.uplinks.first().map(|n| n.name_label.clone()))
        .expect("the host has a network with a physical interface");
    assert!(placement.storage.iter().any(|s| s.name_label == storage), "{storage} holds disks");
    let needs = Needs { storage, uplink };
    assert_eq!(check::check(&session, &needs).await.expect("its checks"), []);

    let elsewhere = Needs {
        uplink: "no such network".into(),
        ..needs
    };
    let found = check::check(&session, &elsewhere).await.expect("its checks");
    assert!(
        matches!(found.as_slice(), [Finding::NoSuchUplink { found, .. }] if !found.is_empty()),
        "{found:?}"
    );
    session.sign_out().await;
}
