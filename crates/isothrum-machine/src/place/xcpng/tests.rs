use isothrum_runner::fake_https::{self as https, Request};
use isothrum_runner::tls::{Fingerprint, Refusal, Trust};
use serde_json::{Value, json};

use super::api::{Network, Sr};
use super::check::{Finding, Needs, findings};
use super::*;

/// The fake host's root password.
const PASSWORD: &str = "pw";

/// What an XCP-ng 8.3 host answered, method by method (its records cut to what is read).
fn xapi(req: &Request) -> (u16, String) {
    let call: Value = serde_json::from_str(&req.body).unwrap();
    let params = call["params"].as_array().cloned().unwrap_or_default();
    let signed_in = params.first() == Some(&json!("OpaqueRef:s"));
    let result = match call["method"].as_str().unwrap_or_default() {
        "session.login_with_password" if params.get(1) == Some(&json!(PASSWORD)) => json!("OpaqueRef:s"),
        "session.login_with_password" => {
            return (200, json!({"jsonrpc": "2.0", "error": {"code": 1, "message": "SESSION_AUTHENTICATION_FAILED", "data": ["root", "Authentication failure"]}, "id": 1}).to_string());
        }
        _ if !signed_in => {
            return (
                200,
                json!({"jsonrpc": "2.0", "error": {"code": 1, "message": "SESSION_INVALID", "data": [params.first()]}, "id": 1}).to_string(),
            );
        }
        "host.get_all_records" => json!({"OpaqueRef:h": {
            "name_label": "xcp-ng", "software_version": {"product_brand": "XCP-ng", "product_version": "8.3.0"},
            "cpu_info": {"cpu_count": "4"}, "metrics": "OpaqueRef:m"
        }}),
        "host_metrics.get_record" => json!({"memory_total": 12_884_365_312_u64, "memory_free": 9_126_412_288_u64}),
        "SR.get_all_records" => json!({
            "OpaqueRef:1": {"name_label": "Local storage", "type": "ext", "content_type": "user", "physical_size": 40_354_775_040_i64, "physical_utilisation": 780_705_792},
            "OpaqueRef:2": {"name_label": "DVD drives", "type": "udev", "content_type": "iso", "physical_size": 678_756_352, "physical_utilisation": 678_756_352},
            "OpaqueRef:3": {"name_label": "XCP-ng Tools", "type": "iso", "content_type": "iso", "physical_size": -1, "physical_utilisation": -1},
            "OpaqueRef:4": {"name_label": "NFS", "type": "nfs", "content_type": "", "physical_size": 100_000_000_000_i64, "physical_utilisation": 0}
        }),
        "network.get_all_records" => json!({
            "OpaqueRef:a": {"name_label": "iso1-app", "bridge": "xapi2", "PIFs": [], "other_config": {}},
            "OpaqueRef:b": {"name_label": "Pool-wide network 0", "bridge": "xenbr0", "PIFs": ["OpaqueRef:p"], "other_config": {}},
            "OpaqueRef:c": {"name_label": "Host internal management network", "bridge": "xenapi", "PIFs": [], "other_config": {"is_host_internal_management_network": "true"}}
        }),
        "session.logout" => Value::Null,
        other => panic!("unexpected call {other}"),
    };
    (200, json!({"jsonrpc": "2.0", "result": result, "id": 1}).to_string())
}

fn port(https: &https::Server) -> u16 {
    https.endpoint.rsplit(':').next().unwrap().parse().unwrap()
}

#[test]
fn the_api_url_brackets_an_ipv6_host() {
    assert_eq!(Server::new("fd00::5", DEFAULT_PORT).api_url(), "https://[fd00::5]:443/jsonrpc");
    assert_eq!(Server::new("xcp.example", 8443).api_url(), "https://xcp.example:8443/jsonrpc");
}

#[tokio::test]
async fn a_self_signed_host_gets_no_password_until_its_certificate_is_pinned() {
    let https = https::Server::start(xapi).await.unwrap();
    let server = Server::new("127.0.0.1", port(&https));
    match sign_in(&server, DEFAULT_USER, PASSWORD, Trust::Pinned(None)).await {
        Err(SignInError::Certificate(Refusal::Unconfirmed { presented })) => assert_eq!(presented, https::fingerprint()),
        other => panic!("{other:?}"),
    }
    let other = Fingerprint::parse(&"AB".repeat(32)).unwrap();
    match sign_in(&server, DEFAULT_USER, PASSWORD, Trust::Pinned(Some(other))).await {
        Err(SignInError::Certificate(Refusal::Changed { pinned, presented })) => assert_eq!((pinned, presented), (other, https::fingerprint())),
        other => panic!("{other:?}"),
    }
    assert_eq!(https.requests().len(), 0, "no password left before the certificate was pinned");

    let session = sign_in(&server, DEFAULT_USER, PASSWORD, Trust::Pinned(Some(https::fingerprint())))
        .await
        .unwrap();
    let placement = session.placement().await.unwrap();
    assert_eq!((placement.name.as_str(), placement.product.as_str()), ("xcp-ng", "XCP-ng 8.3.0"));
    assert_eq!(
        placement.capacity,
        Some(Capacity {
            cpus: 4,
            mem_total: 12_884_365_312,
            mem_free: 9_126_412_288
        })
    );
    assert_eq!(
        placement.storage.iter().map(|s| s.name_label.as_str()).collect::<Vec<_>>(),
        ["NFS", "Local storage"],
        "the repositories that hold disks, the roomiest first"
    );
    assert_eq!(
        placement.uplinks.iter().map(|n| n.name_label.as_str()).collect::<Vec<_>>(),
        ["Pool-wide network 0"],
        "a private network and XAPI's internal one are no uplink"
    );
    let needs = Needs {
        storage: check::DEFAULT_STORAGE.into(),
        uplink: "Pool-wide network 0".into(),
    };
    assert_eq!(check::check(&session, &needs).await.unwrap(), []);
    session.sign_out().await;
    let sent: Vec<String> = https
        .requests()
        .iter()
        .map(|r| serde_json::from_str::<Value>(&r.body).unwrap()["method"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(sent.first().map(String::as_str), Some("session.login_with_password"));
    assert_eq!(sent.last().map(String::as_str), Some("session.logout"), "the session is ended on the host");
}

#[tokio::test]
async fn a_wrong_password_is_rejected_and_an_ended_session_is_the_apis_error() {
    let https = https::Server::start(xapi).await.unwrap();
    let server = Server::new("127.0.0.1", port(&https));
    let pinned = Trust::Pinned(Some(https::fingerprint()));
    assert_eq!(sign_in(&server, DEFAULT_USER, "wrong", pinned).await.unwrap_err(), SignInError::Rejected);
    let session = sign_in(&server, DEFAULT_USER, PASSWORD, pinned).await.unwrap();
    let ended = Session {
        reference: "OpaqueRef:gone".into(),
        ..session
    };
    match ended.networks().await {
        Err(CallError::Api(error)) => assert_eq!(error.message, "SESSION_INVALID"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn an_answer_that_isnt_xapis_fails_the_sign_in_saying_so() {
    let https = https::Server::start(|_: &Request| (200, "<html>not here</html>".into())).await.unwrap();
    let server = Server::new("127.0.0.1", port(&https));
    match sign_in(&server, DEFAULT_USER, PASSWORD, Trust::Pinned(Some(https::fingerprint()))).await {
        Err(SignInError::Failed(why)) => assert!(why.contains("isn't XAPI's"), "{why}"),
        other => panic!("{other:?}"),
    }
}

/// `json`, records read.
fn listed<T: serde::de::DeserializeOwned>(json: Value) -> Vec<T> {
    serde_json::from_value(json).unwrap()
}

#[test]
fn each_wrong_name_is_a_finding_listing_what_there_is() {
    let storage: Vec<Sr> = listed(json!([
        {"name_label": "Local storage", "type": "ext", "content_type": "user"},
        {"name_label": "XCP-ng Tools", "type": "iso", "content_type": "iso"}
    ]));
    let networks: Vec<Network> = listed(json!([
        {"name_label": "Pool-wide network 0", "PIFs": ["p"]},
        {"name_label": "iso1-app", "PIFs": []}
    ]));
    let needs = |sr: &str, uplink: &str| Needs {
        storage: sr.into(),
        uplink: uplink.into(),
    };
    assert_eq!(findings(&storage, &networks, &needs("Local storage", "Pool-wide network 0")), []);
    assert_eq!(
        findings(&storage, &networks, &needs("SSD", "Pool-wide network associated with eth0")),
        [
            Finding::NoSuchStorage {
                asked: "SSD".into(),
                found: vec!["Local storage".into()]
            },
            Finding::NoSuchUplink {
                asked: "Pool-wide network associated with eth0".into(),
                found: vec!["Pool-wide network 0".into()]
            },
        ]
    );
    assert_eq!(
        findings(&storage, &networks, &needs("XCP-ng Tools", "iso1-app")),
        [Finding::NotForDisks("XCP-ng Tools".into()), Finding::NoUplink("iso1-app".into())]
    );
}

#[test]
fn the_free_space_of_a_repository_is_never_negative() {
    let sr: Sr = serde_json::from_value(json!({"physical_size": -1, "physical_utilisation": -1})).unwrap();
    assert_eq!(sr.free(), 0);
    let full: Sr = serde_json::from_value(json!({"physical_size": 10, "physical_utilisation": 12})).unwrap();
    assert_eq!(full.free(), 0);
}
