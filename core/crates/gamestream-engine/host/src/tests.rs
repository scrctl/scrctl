use super::*;

// Start a fresh "python3 -B tools/sunshine-lab/host.py --port 51389 --pin 1234"
// at the repo root. In core/ run cargo test -p gamestream-host -- --ignored.
// Fixed loopback only. Never pass real credentials or a real host to this test.
#[tokio::test]
#[ignore = "requires a fresh tools/sunshine-lab host on 127.0.0.1:51389"]
async fn sunshine_lab_pair_launch_resume() {
    let host = HostClient::new(HostAddress::parse("127.0.0.1:51389").unwrap());
    let info = host.probe().await.unwrap();
    assert_eq!(info.hostname, "Scrctl lab");
    assert_eq!(info.https_port, 51384);
    assert!(!info.paired);
    assert_eq!(
        host.pair("1235").await.unwrap_err(),
        HostError::InvalidHostProof
    );

    let credentials = host.pair("1234").await.unwrap();
    let saved = Zeroizing::new(credentials.export());
    let restored = Credentials::import(&saved).unwrap();
    assert_eq!(credentials.fingerprint(), restored.fingerprint());
    assert_eq!(credentials.host_id(), info.unique_id);
    assert_eq!(restored.host_id(), info.unique_id);
    assert!(host.server_info(&restored).await.unwrap().paired);
    let mut wrong = restored.clone();
    wrong.server = wrong.client.cert.clone();
    assert_eq!(
        host.applist(&wrong).await.unwrap_err(),
        HostError::HostIdentity
    );
    let mut wrong = restored.clone();
    wrong.host_id.push('x');
    assert_eq!(
        host.server_info(&wrong).await.unwrap_err(),
        HostError::HostIdentity
    );

    let apps = host.applist(&restored).await.unwrap();
    assert_eq!(apps.len(), 1);
    assert_eq!(apps[0].title, "Test Pattern");
    let config = LaunchConfig {
        app_id: apps[0].id,
        width: 1280,
        height: 720,
        fps: 60,
        host_audio: false,
        encrypted_rtsp: true,
    };
    let launched = host.launch(&restored, &config).await.unwrap();
    assert_eq!(launched.peer, "127.0.0.1:51410".parse().unwrap());
    assert!(launched.encrypted);
    assert_eq!(
        host.server_info(&restored).await.unwrap().current_game,
        apps[0].id
    );
    assert!(host.launch(&restored, &config).await.is_err());
    let resumed = host.resume(&restored, &config).await.unwrap();
    assert_eq!(resumed.peer, launched.peer);
    assert!(resumed.ri_key != launched.ri_key);
}

fn test_credentials() -> Credentials {
    Credentials {
        client: credentials::Identity::generate().unwrap().0,
        server: credentials::Identity::generate().unwrap().0.cert,
        http_port: 51425,
        https_port: 51420,
        host_id: "lab-host".into(),
    }
}

#[test]
fn rejects_incomplete_or_invalid_credentials_without_logging_secrets() {
    let mut original = test_credentials();
    let bytes = Zeroizing::new(original.export());
    let restored = Credentials::import(&bytes).unwrap();
    assert_eq!(restored.host_id(), "lab-host");
    assert_eq!(restored.http_port, original.http_port);
    assert_eq!(restored.https_port, original.https_port);
    assert_eq!(restored.fingerprint(), original.fingerprint());
    assert_eq!(restored.fingerprint().len(), 64);
    assert_eq!(format!("{restored:?}"), "Credentials([redacted])");
    for end in 0..bytes.len() {
        assert!(Credentials::import(&bytes[..end]).is_err());
    }
    let mut corrupted = bytes.clone();
    corrupted.push(0);
    assert!(Credentials::import(&corrupted).is_err());
    let mut unknown_version = bytes.clone();
    unknown_version[4] ^= 0xff;
    assert!(Credentials::import(&unknown_version).is_err());
    original.client.cert = original.server.clone();
    let mismatch = Zeroizing::new(original.export());
    assert_eq!(
        Credentials::import(&mismatch).unwrap_err(),
        HostError::InvalidCredentials
    );
}

#[tokio::test]
async fn invalid_settings_are_rejected_before_any_io() {
    let host = HostClient::new(HostAddress::parse("invalid.invalid").unwrap());
    for pin in ["", "012", "01 2", "abcd", "12345", "１２３４"] {
        assert_eq!(host.pair(pin).await.unwrap_err(), HostError::InvalidPin);
    }
    let credentials = test_credentials();
    assert_eq!(
        host.applist(&credentials).await.unwrap_err(),
        HostError::HostIdentity
    );
    let config = LaunchConfig {
        app_id: 1,
        width: 1280,
        height: 720,
        fps: 60,
        host_audio: false,
        encrypted_rtsp: true,
    };
    for invalid in [
        LaunchConfig {
            app_id: 0,
            ..config
        },
        LaunchConfig { width: 1, ..config },
        LaunchConfig {
            height: 721,
            ..config
        },
        LaunchConfig { fps: 0, ..config },
    ] {
        assert_eq!(
            host.launch(&credentials, &invalid).await.unwrap_err(),
            HostError::InvalidLaunch
        );
    }
    let plain = LaunchConfig {
        encrypted_rtsp: false,
        ..config
    };
    assert_eq!(
        host.resume(&credentials, &plain).await.unwrap_err(),
        HostError::EncryptionRequired
    );
}

#[test]
fn session_diagnostics_exclude_key_and_endpoint() {
    let peer: SocketAddr = "192.0.2.3:48010".parse().unwrap();
    let result = LaunchResult {
        session_url: format!("rtspenc://{peer}"),
        peer_ip: peer.ip(),
        peer,
        encrypted: true,
        ri_key: [0xba; 16],
        ri_key_id: 12345678,
    };
    assert_eq!(
        format!("{result:?}"),
        "LaunchResult { encrypted: true, .. }"
    );
}

#[test]
fn server_info_requires_authentication_and_uses_host_port() {
    let xml = r#"<?xml version="1.0" encoding="utf-8"?>
        <root status_code="200">
          <hostname>Office &amp; Home</hostname><uniqueid>local-1</uniqueid>
          <appversion>7.1.431.-1</appversion><HttpsPort>38443</HttpsPort>
          <PairStatus>1</PairStatus><currentgame>0</currentgame>
          <ServerCodecModeSupport>1573633</ServerCodecModeSupport>
          <DisplayMode><Width>1920</Width><Height>1080</Height></DisplayMode>
        </root>"#;
    let fields = xml::Response::parse(xml.as_bytes()).unwrap().root;
    let probe = fields.server_info(47989, false).unwrap();
    assert_eq!(probe.hostname, "Office & Home");
    assert_eq!(probe.https_port, 38443);
    assert_eq!(probe.codec_support, 1573633);
    assert!(!probe.paired);
    assert!(fields.server_info(47989, true).unwrap().paired);
    let xml = xml.replace("<HttpsPort>38443</HttpsPort>", "");
    let fields = xml::Response::parse(xml.as_bytes()).unwrap().root;
    assert_eq!(fields.server_info(51289, false).unwrap().https_port, 51284);
    assert!(fields.server_info(5, false).is_err());
}

#[test]
fn unicode_and_xml_entities_in_app_names_are_preserved() {
    let body = r#"<root status_code="200">
        <App><ID>2137483647</ID><AppTitle>中文 &amp; &#x41; <![CDATA[<TV>]]></AppTitle><IsHdrSupported>1</IsHdrSupported></App>
        <App><AppTitle>A&#39;s game</AppTitle><ID>8</ID></App>
    </root>"#;
    let apps = xml::Response::parse(body.as_bytes()).unwrap().apps;
    assert_eq!(
        apps,
        [
            App {
                id: 2137483647,
                title: "中文 & A <TV>".into(),
                hdr_supported: true
            },
            App {
                id: 8,
                title: "A's game".into(),
                hdr_supported: false
            },
        ]
    );
}

#[test]
fn rejects_structurally_ambiguous_and_malformed_xml() {
    for body in [
        r#"<root status_code="200"><paired>1</paired><paired>0</paired></root>"#,
        r#"<root status_code="200"><paired>1<sub/>0</paired></root>"#,
        r#"<root status_code="200"><paired>1</paired>"#,
        r#"<root status_code="200"/><root status_code="200"/>"#,
        r#"<root status_code="200" status_code="403"/>"#,
        r#"<root status_code="200"><App><ID>0</ID><AppTitle>Bad</AppTitle></App></root>"#,
        r#"<root status_code="200"><App><ID>1</ID><AppTitle>One</AppTitle></App><App><ID>1</ID><AppTitle>Two</AppTitle></App></root>"#,
        r#"<!DOCTYPE root [<!ENTITY host "value">]><root status_code="200"/>"#,
        r#"<root status_code="200"><hostname>&missing;</hostname></root>"#,
        r#"<root><paired>1</paired></root>"#,
        r#"<html status_code="200"/>"#,
        "",
    ] {
        assert!(xml::Response::parse(body.as_bytes()).is_err(), "{body}");
    }
    let deep = format!("<root status_code=\"200\">{}", "<child>".repeat(16));
    assert_eq!(
        xml::Response::parse(deep.as_bytes()).err(),
        Some(HostError::TooLarge)
    );
}

#[test]
fn xml_error_does_not_expose_host_supplied_messages() {
    let body = br#"<root status_code="-1" status_message="sensitive text"/>"#;
    let err = xml::Response::parse(body).err().unwrap();
    assert_eq!(err, HostError::Status(-1));
    assert!(!format!("{err:?} {err}").contains("sensitive"));
}
