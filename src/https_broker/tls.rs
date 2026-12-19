//! A per-run certificate authority constrained by `NameConstraints` to only the
//! exact hostnames a broker intercepts. Its private key stays in this process.

use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, GeneralSubtree, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, NameConstraints,
};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use std::{io, sync::Arc};

pub(crate) struct Authority {
    pub(crate) ca_pem: String,
    pub(crate) server: Arc<rustls::ServerConfig>,
}

/// Build an ephemeral CA constrained to `permitted_domains` and a leaf
/// certificate covering `leaf_sans` (HTTP/1.1 ALPN only).
pub(crate) fn authority(
    common_name: &str,
    permitted_domains: &[&str],
    leaf_sans: &[&str],
) -> io::Result<Authority> {
    if permitted_domains.is_empty() || leaf_sans.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "run CA requires at least one permitted domain and leaf SAN",
        ));
    }
    let failed = |error: rcgen::Error| io::Error::other(format!("cannot make the run CA: {error}"));
    let (first, last) = validity_years();
    let (not_before, not_after) = (
        rcgen::date_time_ymd(first, 1, 1),
        rcgen::date_time_ymd(last, 1, 1),
    );

    let mut ca = CertificateParams::new(Vec::<String>::new()).map_err(failed)?;
    ca.distinguished_name
        .push(DnType::CommonName, common_name.to_owned());
    ca.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    ca.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    ca.name_constraints = Some(NameConstraints {
        permitted_subtrees: permitted_domains
            .iter()
            .map(|domain| GeneralSubtree::DnsName((*domain).to_owned()))
            .collect(),
        excluded_subtrees: vec![],
    });
    ca.not_before = not_before;
    ca.not_after = not_after;
    let ca_key = KeyPair::generate().map_err(failed)?;
    let ca_cert = ca.self_signed(&ca_key).map_err(failed)?;
    let issuer = Issuer::new(ca, ca_key);

    let sans: Vec<String> = leaf_sans.iter().map(|san| (*san).to_owned()).collect();
    let mut leaf = CertificateParams::new(sans).map_err(failed)?;
    leaf.distinguished_name
        .push(DnType::CommonName, leaf_sans[0].to_owned());
    leaf.use_authority_key_identifier_extension = true;
    leaf.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    leaf.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    leaf.not_before = not_before;
    leaf.not_after = not_after;
    let leaf_key = KeyPair::generate().map_err(failed)?;
    let leaf_cert = leaf.signed_by(&leaf_key, &issuer).map_err(failed)?;

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut server = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(io::Error::other)?
        .with_no_client_auth()
        .with_single_cert(
            vec![leaf_cert.der().clone(), ca_cert.der().clone()],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der())),
        )
        .map_err(io::Error::other)?;
    // One request per tunnel, HTTP/1.1 only.
    server.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Authority {
        ca_pem: ca_cert.pem(),
        server: Arc::new(server),
    })
}

/// From the start of last year to the start of the year after next: wide
/// enough for clock drift and long runs, without a date dependency.
fn validity_years() -> (i32, i32) {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let year = 1970 + (seconds / 31_556_952) as i32;
    (year - 1, year + 2)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rustls::pki_types::{CertificateDer, ServerName, pem::PemObject};
    use std::io::{Read, Write};

    pub(crate) fn client_config(ca_pem: &str) -> Arc<rustls::ClientConfig> {
        let mut roots = rustls::RootCertStore::empty();
        for cert in CertificateDer::pem_slice_iter(ca_pem.as_bytes()) {
            roots.add(cert.unwrap()).unwrap();
        }
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let mut config = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        Arc::new(config)
    }

    fn verify_hosts(authority: &Authority, allowed: &[&str], rejected: &[&str]) {
        for (host, expect_ok) in allowed
            .iter()
            .map(|h| (*h, true))
            .chain(rejected.iter().map(|h| (*h, false)))
        {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let server_config = Arc::clone(&authority.server);
            let server = std::thread::spawn(move || {
                let (socket, _) = listener.accept().unwrap();
                let connection = rustls::ServerConnection::new(server_config).unwrap();
                let mut tls = rustls::StreamOwned::new(connection, socket);
                let mut byte = [0];
                if tls.read_exact(&mut byte).is_ok() {
                    tls.write_all(&byte).unwrap();
                    tls.flush().unwrap();
                }
            });
            let connection = rustls::ClientConnection::new(
                client_config(&authority.ca_pem),
                ServerName::try_from(host.to_string()).unwrap(),
            )
            .unwrap();
            let mut tls = rustls::StreamOwned::new(
                connection,
                std::net::TcpStream::connect(address).unwrap(),
            );
            let echoed = tls.write_all(b"x").and_then(|()| {
                let mut byte = [0];
                tls.read_exact(&mut byte).map(|()| byte)
            });
            if expect_ok {
                assert_eq!(echoed.unwrap(), *b"x", "{host}");
                assert_eq!(tls.conn.alpn_protocol(), Some(&b"http/1.1"[..]));
            } else {
                assert!(echoed.is_err(), "the leaf must not cover {host}");
            }
            drop(tls);
            server.join().unwrap();
        }
    }

    #[test]
    fn clients_trusting_the_run_ca_accept_only_constrained_hosts() {
        let github = authority(
            "Pithos GitHub broker (this run only)",
            &["github.com"],
            &["github.com", "api.github.com"],
        )
        .unwrap();
        verify_hosts(&github, &["github.com", "api.github.com"], &["example.com"]);

        let llm = authority(
            "Pithos LLM broker (this run only)",
            &[
                "api.openai.com",
                "chatgpt.com",
                "generativelanguage.googleapis.com",
            ],
            &[
                "api.openai.com",
                "chatgpt.com",
                "generativelanguage.googleapis.com",
            ],
        )
        .unwrap();
        verify_hosts(
            &llm,
            &[
                "api.openai.com",
                "chatgpt.com",
                "generativelanguage.googleapis.com",
            ],
            &["example.com", "auth.openai.com"],
        );
    }
}
