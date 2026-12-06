//! TLS to the test MySQL, whose certificate tests/fixtures/tls signed.

mod common;

use myformer::server::{Server, SslMode, Tls};
use mysql::Conn;
use mysql::prelude::Queryable;

fn cipher(conn: &mut Conn) -> String {
    let row: Option<(String, String)> = conn
        .query_first("SHOW SESSION STATUS LIKE 'Ssl_cipher'")
        .unwrap();
    row.map(|(_, value)| value).unwrap_or_default()
}

fn with(server: &Server, tls: Tls) -> Server {
    Server {
        tls,
        ..server.clone()
    }
}

fn mode(mode: SslMode) -> Tls {
    Tls {
        mode: Some(mode),
        ..Tls::default()
    }
}

#[test]
fn encrypts_unless_disabled() {
    let Some((server, _)) = common::mysql() else {
        return;
    };
    for tls in [Tls::default(), mode(SslMode::Required)] {
        let mut conn = with(&server, tls).connect().unwrap();
        assert_ne!(cipher(&mut conn), "");
    }
    let mut conn = with(&server, mode(SslMode::Disabled)).connect().unwrap();
    assert_eq!(cipher(&mut conn), "");
}

#[test]
fn verify_identity_checks_the_certificate() {
    let Some((server, _)) = common::mysql() else {
        return;
    };
    let trusted = Tls {
        ca: Some(common::tls("ca.pem")),
        ..Tls::default()
    };
    let mut conn = with(&server, trusted).connect().unwrap();
    assert_ne!(cipher(&mut conn), "");

    let err = with(&server, mode(SslMode::VerifyIdentity))
        .connect()
        .unwrap_err();
    let err = format!("{err:#}");
    assert!(err.contains("UnknownIssuer"), "{err}");
}

#[test]
fn signs_in_with_a_client_certificate() {
    let Some((server, mut root)) = common::mysql() else {
        return;
    };
    root.query_drop(
        "CREATE USER IF NOT EXISTS 'myformer_x509'@'%' IDENTIFIED BY 'x509' REQUIRE X509",
    )
    .unwrap();
    let user = Server {
        user: "myformer_x509".to_string(),
        password: Some("x509".to_string()),
        ..server.clone()
    };
    let mut conn = with(
        &user,
        Tls {
            ca: Some(common::tls("ca.pem")),
            cert: Some(common::tls("client-cert.pem")),
            key: Some(common::tls("client-key.pem")),
            ..Tls::default()
        },
    )
    .connect()
    .unwrap();
    let me: Option<String> = conn.query_first("SELECT CURRENT_USER()").unwrap();
    assert_eq!(me.as_deref(), Some("myformer_x509@%"));

    let err = with(&user, Tls::default()).connect().unwrap_err();
    let err = format!("{err:#}");
    assert!(err.contains("Access denied"), "{err}");
}
