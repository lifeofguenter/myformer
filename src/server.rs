//! Where the server is and how to reach it: TCP or a Unix socket, and TLS
//! as the mysql client's `--ssl-mode` offers it.
//!
//! There is no VERIFY_CA. Certificates signed by a public CA are trusted
//! beside `--ssl-ca`, so a check of the CA alone would accept any server
//! with any public certificate: only the host name proves which server
//! answered.

use std::fmt;
use std::fs::File;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use mysql::{ClientIdentity, Conn, DriverError, OptsBuilder, SslOpts};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SslMode {
    #[value(name = "DISABLED")]
    Disabled,
    // TLS where the server offers it; the certificate is not checked.
    #[value(name = "PREFERRED")]
    Preferred,
    // TLS or no connection; the certificate is not checked.
    #[value(name = "REQUIRED")]
    Required,
    // TLS with a certificate for the host, signed by --ssl-ca or a public CA.
    #[value(name = "VERIFY_IDENTITY")]
    VerifyIdentity,
}

impl fmt::Display for SslMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let value = self.to_possible_value().expect("no skipped values");
        f.write_str(value.get_name())
    }
}

#[derive(Debug, Clone, Default)]
pub struct Tls {
    /// Unset: VERIFY_IDENTITY where there is a CA, else PREFERRED, as with
    /// the mysql client.
    pub mode: Option<SslMode>,
    /// CA certificates (PEM) trusted beside the public CAs.
    pub ca: Option<PathBuf>,
    /// Client certificate and its key (PEM).
    pub cert: Option<PathBuf>,
    pub key: Option<PathBuf>,
}

impl Tls {
    pub fn mode(&self) -> SslMode {
        self.mode.unwrap_or(if self.ca.is_some() {
            SslMode::VerifyIdentity
        } else {
            SslMode::Preferred
        })
    }
}

/// The password is a setting of its own.
#[derive(Debug, Clone)]
pub struct Server {
    pub host: String,
    pub port: u16,
    pub socket: Option<PathBuf>,
    pub user: String,
    pub password: Option<String>,
    pub tls: Tls,
}

impl Server {
    /// Refuses settings that contradict each other, or files that cannot be
    /// read, before anything connects.
    pub fn check(&self) -> Result<()> {
        let tls = &self.tls;
        let mode = tls.mode();
        let files = tls.ca.is_some() || tls.cert.is_some() || tls.key.is_some();
        if self.socket.is_some() {
            if files {
                bail!("--ssl-ca, --ssl-cert and --ssl-key need TCP, not --socket");
            }
            if matches!(mode, SslMode::Required | SslMode::VerifyIdentity) {
                bail!("--ssl-mode {mode} needs TCP, not --socket");
            }
        }
        if tls.cert.is_some() != tls.key.is_some() {
            bail!("--ssl-cert and --ssl-key go together");
        }
        match mode {
            SslMode::Disabled if files => {
                bail!("--ssl-mode DISABLED takes no --ssl-ca, --ssl-cert or --ssl-key")
            }
            SslMode::Preferred | SslMode::Required if tls.ca.is_some() => {
                bail!("--ssl-ca needs --ssl-mode VERIFY_IDENTITY")
            }
            _ => {}
        }
        for path in [&tls.ca, &tls.cert, &tls.key].into_iter().flatten() {
            File::open(path).with_context(|| path.display().to_string())?;
        }
        Ok(())
    }

    /// For messages.
    pub fn address(&self) -> String {
        match &self.socket {
            Some(socket) => socket.display().to_string(),
            None => format!("{}:{}", self.host, self.port),
        }
    }

    pub fn connect(&self) -> Result<Conn> {
        self.check()?;
        let mut opts = OptsBuilder::new()
            .user(Some(&self.user))
            .pass(self.password.as_deref())
            .prefer_socket(false);
        opts = match &self.socket {
            Some(socket) => opts.socket(Some(socket.to_string_lossy())),
            None => opts.ip_or_hostname(Some(&self.host)).tcp_port(self.port),
        };
        let mode = self.tls.mode();
        // A Unix socket never carries TLS.
        let ssl = match mode {
            _ if self.socket.is_some() => None,
            SslMode::Disabled => None,
            SslMode::Preferred | SslMode::Required => {
                Some(SslOpts::default().with_danger_accept_invalid_certs(true))
            }
            SslMode::VerifyIdentity => {
                Some(SslOpts::default().with_root_cert_path(self.tls.ca.clone()))
            }
        };
        let ssl = ssl.map(|ssl| match (&self.tls.cert, &self.tls.key) {
            (Some(cert), Some(key)) => {
                ssl.with_client_identity(Some(ClientIdentity::new(cert.clone(), key.clone())))
            }
            _ => ssl,
        });
        let conn = match Conn::new(opts.clone().ssl_opts(ssl)) {
            Err(mysql::Error::DriverError(DriverError::TlsNotSupported))
                if mode == SslMode::Preferred =>
            {
                Conn::new(opts)
            }
            conn => conn,
        };
        conn.with_context(|| self.address())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(socket: bool, tls: Tls) -> Server {
        Server {
            host: "127.0.0.1".into(),
            port: 3306,
            socket: socket.then(|| PathBuf::from("/run/mysqld/mysqld.sock")),
            user: "root".into(),
            password: None,
            tls,
        }
    }

    fn file() -> Option<PathBuf> {
        Some(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml"))
    }

    fn refused(socket: bool, tls: Tls) -> String {
        format!("{:#}", server(socket, tls).check().unwrap_err())
    }

    #[test]
    fn mode_follows_the_mysql_client() {
        assert_eq!(Tls::default().mode(), SslMode::Preferred);
        let ca = Tls {
            ca: file(),
            ..Tls::default()
        };
        assert_eq!(ca.mode(), SslMode::VerifyIdentity);
        assert!(server(false, ca).check().is_ok());
        assert!(server(true, Tls::default()).check().is_ok());
        assert_eq!(SslMode::VerifyIdentity.to_string(), "VERIFY_IDENTITY");
    }

    #[test]
    fn refuses_what_contradicts_itself() {
        let mode = |m| Tls {
            mode: Some(m),
            ..Tls::default()
        };
        assert_eq!(
            refused(true, mode(SslMode::Required)),
            "--ssl-mode REQUIRED needs TCP, not --socket"
        );
        assert_eq!(
            refused(
                true,
                Tls {
                    ca: file(),
                    ..Tls::default()
                }
            ),
            "--ssl-ca, --ssl-cert and --ssl-key need TCP, not --socket"
        );
        assert_eq!(
            refused(
                false,
                Tls {
                    cert: file(),
                    ..Tls::default()
                }
            ),
            "--ssl-cert and --ssl-key go together"
        );
        assert_eq!(
            refused(
                false,
                Tls {
                    ca: file(),
                    ..mode(SslMode::Disabled)
                }
            ),
            "--ssl-mode DISABLED takes no --ssl-ca, --ssl-cert or --ssl-key"
        );
        assert_eq!(
            refused(
                false,
                Tls {
                    ca: file(),
                    ..mode(SslMode::Required)
                }
            ),
            "--ssl-ca needs --ssl-mode VERIFY_IDENTITY"
        );
        let missing = refused(
            false,
            Tls {
                ca: Some(PathBuf::from("/nonexistent/ca.pem")),
                ..Tls::default()
            },
        );
        assert!(missing.starts_with("/nonexistent/ca.pem: "), "{missing}");
    }
}
