#[allow(dead_code)]
mod common;

use std::net::SocketAddr;

use vilicus_helper::{config, log, onboarding_test::Instance};
use vilicus_protocol::{
    ClientMsg, FEATURE_CONTROLLERS, FEATURE_NETWORK, FEATURE_ROOT_ONBOARDING, ServerMsg,
};

#[test]
fn onboarding_instance_is_empty_local_and_stops_with_its_owner() {
    let dir = tempfile::tempdir().unwrap();
    let instance = Instance::start(dir.path()).unwrap();
    let file = config::config_file();
    assert_eq!(file, dir.path().join("helper.toml"));
    assert_eq!(log::default_file(), dir.path().join("helper.log"));
    let addr: SocketAddr = config::load_options(&file)
        .unwrap()
        .listen
        .unwrap()
        .parse()
        .unwrap();
    assert!(addr.ip().is_loopback());
    let token = config::read_token(&file).unwrap().unwrap();
    tokio::runtime::Runtime::new().unwrap().block_on(async {
        let (mut client, features) = common::connect_with_features(
            addr, &token, &[FEATURE_CONTROLLERS, FEATURE_NETWORK],
        ).await;
        assert!(features.iter().any(|f| f == FEATURE_ROOT_ONBOARDING));
        assert!(!features.iter().any(|f| f == FEATURE_NETWORK));
        let sessions = common::recv_until(&mut client, |m| matches!(m, ServerMsg::Sessions { .. }), common::TIMEOUT).await;
        assert!(matches!(sessions, Some(ServerMsg::Sessions { sessions }) if sessions.is_empty()));
        common::send(&mut client, ClientMsg::AskToJoin {
            address: "127.0.0.1:1".into(),
            request: Some(7),
        }).await;
        let refusal = common::recv_until(&mut client, |m| matches!(m, ServerMsg::Error { request: Some(7), .. }), common::TIMEOUT).await;
        assert!(matches!(refusal, Some(ServerMsg::Error { message, .. }) if message.contains("no network")));
        common::spawn(&mut client, "echo onboarding-test").await;
    });
    assert!(!dir.path().join("network.toml").exists());
    drop(instance);
    assert!(std::net::TcpStream::connect(addr).is_err());
}
