//! TLS certificate inspection for the rdpsee `cert` verb.
//!
//! Negotiates an enhanced-security (TLS) protocol via the X.224 layer, performs
//! the TLS handshake through `ironrdp-tls`, and reports the server certificate.
//! `ironrdp_tls::upgrade` already returns a parsed `x509_cert::Certificate`, so
//! the certificate fields come straight off that with no extra parsing crate.
//!
//! The negotiated TLS version and cipher suite come from `ironrdp_tls::negotiated()`
//! (Devolutions/IronRDP PR #1384, `ironrdp-tls` 0.2.2). Both fields are `None` unless
//! the active TLS backend can introspect them; the `rustls` backend this crate uses
//! reports both.

use std::{fmt::Write as _, sync::Arc, time::Duration};

use anyhow::{Context as _, Result, bail};
use ironrdp_pdu::nego::{ConnectionConfirm, ResponseFlags, SecurityProtocol};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt as _},
    net::TcpStream,
};
use tokio_rustls::{
    TlsConnector,
    rustls::{
        self, DigitallySignedStruct, SignatureScheme,
        client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
        crypto::WebPkiSupportedAlgorithms,
        pki_types::{CertificateDer, ServerName, UnixTime},
    },
};
use x509_cert::{
    Certificate,
    der::{Decode as _, Encode as _},
    ext::pkix::{SubjectAltName, name::GeneralName},
};

use crate::{
    connection::Destination,
    known_certs::{Fingerprint, KnownCertificates},
    probe,
};

/// A server's TLS certificate, as reported by `rdpsee cert`.
#[derive(Debug, Serialize)]
pub(crate) struct CertReport {
    pub server: String,
    pub subject: String,
    pub issuer: String,
    pub self_signed: bool,
    pub not_before: String,
    pub not_after: String,
    pub serial: String,
    pub signature_algorithm: String,
    pub public_key: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub subject_alt_names: Vec<String>,
    pub sha256_fingerprint: String,
    /// Negotiated TLS protocol version, e.g. `"TLSv1_3"`. `None` if the active
    /// TLS backend cannot report it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_version: Option<String>,
    /// Negotiated cipher suite, e.g. `"TLS13_AES_256_GCM_SHA384"`. `None` if
    /// the active TLS backend cannot report it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tls_cipher_suite: Option<String>,
}

impl CertReport {
    pub(crate) fn print_human(&self) {
        println!("server:       {}", self.server);
        println!("subject:      {}", self.subject);
        println!("issuer:       {}", self.issuer);
        println!(
            "self-signed:  {}",
            if self.self_signed { "yes" } else { "no" }
        );
        println!("not before:   {}", self.not_before);
        println!("not after:    {}", self.not_after);
        println!("serial:       {}", self.serial);
        println!("signature:    {}", self.signature_algorithm);
        println!("public key:   {}", self.public_key);
        if !self.subject_alt_names.is_empty() {
            println!("subject alt:  {}", self.subject_alt_names.join(", "));
        }
        println!("sha256:       {}", self.sha256_fingerprint);
        if let Some(version) = &self.tls_version {
            println!("tls version:  {version}");
        }
        if let Some(suite) = &self.tls_cipher_suite {
            println!("tls cipher:   {suite}");
        }
    }
}

/// A completed RDP-over-TLS handshake without authentication: the negotiated
/// security parameters plus the server certificate.
pub(crate) struct TlsHandshake {
    pub protocol: SecurityProtocol,
    pub flags: ResponseFlags,
    pub certificate: Certificate,
    pub negotiated: ironrdp_tls::NegotiatedTls,
}

/// Negotiate an enhanced-security protocol and complete the TLS handshake,
/// returning the negotiated parameters and the server certificate. No
/// `CredSSP`, no session. Shared by the `cert` and `id` verbs.
pub(crate) async fn connect_tls(dest: &Destination, timeout: Duration) -> Result<TlsHandshake> {
    let addr = dest.addr_string();

    let mut stream = tokio::time::timeout(timeout, TcpStream::connect(&addr))
        .await
        .map_err(|_| anyhow::anyhow!("connect timeout"))?
        .map_err(|e| anyhow::anyhow!("TCP connect to {addr}: {e}"))?;

    let requested = SecurityProtocol::SSL | SecurityProtocol::HYBRID | SecurityProtocol::HYBRID_EX;
    let (protocol, flags) = match probe::negotiate_protocol(&mut stream, requested, timeout).await?
    {
        ConnectionConfirm::Response { protocol, flags } if !protocol.is_standard_rdp_security() => {
            (protocol, flags)
        }
        ConnectionConfirm::Response { .. } => {
            bail!("server selected standard RDP security; no TLS to inspect");
        }
        ConnectionConfirm::Failure { code } => {
            bail!(
                "server rejected negotiation (failure code {})",
                u32::from(code)
            );
        }
    };

    // The TLS handshake follows the negotiation on the same stream.
    let (tls_stream, certificate) = ironrdp_tls::upgrade(stream, &dest.name)
        .await
        .map_err(|e| anyhow::anyhow!("TLS upgrade: {e}"))?;
    let negotiated = ironrdp_tls::negotiated(&tls_stream);

    Ok(TlsHandshake {
        protocol,
        flags,
        certificate,
        negotiated,
    })
}

/// How a session connection checks the server's certificate.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Check {
    /// It has to be the one the server showed before. The first one is remembered.
    #[default]
    Known,
    /// The same, but a changed one replaces what was remembered.
    KnownOrChanged,
    /// The chain has to verify, or the fingerprint to match, or both.
    Required {
        verify_chain: bool,
        pin_sha256: Option<Fingerprint>,
    },
    Nothing,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct CertPolicy(Check);

/// Environment variable that does what `--no-cert-check` does.
const NO_CERT_CHECK_ENV: &str = "RDPDO_NO_CERT_CHECK";
/// Environment variable that hides the notes about certificates.
const NO_CERT_WARNING_ENV: &str = "RDPDO_NO_CERT_WARNING";

fn is_set(variable: &str) -> bool {
    std::env::var(variable).is_ok_and(|value| value == "1")
}

impl CertPolicy {
    /// Build the policy from the certificate options and `RDPDO_NO_CERT_CHECK`.
    pub(crate) fn from_args(
        verify_chain: bool,
        pin: Option<&str>,
        accept_changed: bool,
        no_check: bool,
    ) -> Result<Self> {
        Self::choose(
            verify_chain,
            pin,
            accept_changed,
            no_check,
            is_set(NO_CERT_CHECK_ENV),
        )
    }

    /// An option on the command line wins over the environment.
    #[expect(clippy::fn_params_excessive_bools, reason = "one for each option")]
    fn choose(
        verify_chain: bool,
        pin: Option<&str>,
        accept_changed: bool,
        no_check: bool,
        no_check_env: bool,
    ) -> Result<Self> {
        let required = verify_chain || pin.is_some();
        if usize::from(required) + usize::from(accept_changed) + usize::from(no_check) > 1 {
            bail!(
                "--accept-changed-cert and --no-cert-check each go alone, without --verify-cert, \
                 --cert-sha256 or each other"
            );
        }
        Ok(Self(if required {
            Check::Required {
                verify_chain,
                pin_sha256: pin.map(parse_sha256).transpose()?,
            }
        } else if accept_changed {
            Check::KnownOrChanged
        } else if no_check || no_check_env {
            Check::Nothing
        } else {
            Check::Known
        }))
    }

    /// Judge the certificate of a server that has proven to hold its key. Returns what to
    /// tell the user, if anything.
    fn judge(
        self,
        server: &Destination,
        actual: &Fingerprint,
        known: Option<&KnownCertificates>,
    ) -> Result<Option<String>> {
        let accept_changed = match self.0 {
            Check::Nothing => {
                return Ok(Some(
                    "warning: the server's certificate wasn't checked".to_owned(),
                ));
            }
            Check::Required { pin_sha256, .. } => {
                return match pin_sha256 {
                    Some(expected) if expected != *actual => bail!(
                        "server certificate does not match --cert-sha256 (expected {}, server presented {})",
                        hex_lower(&expected),
                        hex_lower(actual)
                    ),
                    _ => Ok(None),
                };
            }
            Check::Known => false,
            Check::KnownOrChanged => true,
        };
        let address = server.addr_string();
        let shown = hex_lower(actual);
        let Some(known) = known else {
            return Ok(Some(format!(
                "warning: there's no place to remember the certificate of {address} \
                 (SHA-256 {shown}), so a change wouldn't be noticed. \
                 RDPDO_KNOWN_CERTIFICATES can name a file"
            )));
        };
        let file = known.path().display();
        let before = known.of(server)?;
        match before {
            Some(before) if before == *actual => return Ok(None),
            Some(before) if !accept_changed => bail!(
                "the certificate of {address} has changed, so no password was sent\n  \
                 remembered: {}\n  presented:  {shown}\n\
                 If the server was installed again or got a new certificate, connect once with \
                 --accept-changed-cert. If you didn't expect this, someone may be posing as the \
                 server. The certificates are remembered in {file}",
                hex_lower(&before)
            ),
            _ => {}
        }
        let news = if before.is_some() {
            "the changed certificate"
        } else {
            "the certificate"
        };
        Ok(Some(match known.remember(server, actual) {
            Ok(()) => format!(
                "note: {news} of {address} (SHA-256 {shown}) is remembered in {file} and has to \
                 be the same from now on"
            ),
            Err(error) => format!(
                "warning: {news} of {address} (SHA-256 {shown}) couldn't be remembered, so a \
                 change wouldn't be noticed: {error:#}"
            ),
        }))
    }
}

/// Accepts any certificate, and makes the server prove that it holds the key to it.
///
/// A certificate is public. Without this proof, which ironrdp-tls leaves out when it accepts
/// invalid certificates, anyone in between could show a copy of the right one, and comparing
/// fingerprints would tell nothing.
#[derive(Debug)]
struct ProvesItsKey(WebPkiSupportedAlgorithms);

impl ServerCertVerifier for ProvesItsKey {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, signature, &self.0)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, signature, &self.0)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_schemes()
    }
}

async fn upgrade_with_proof<S>(
    stream: S,
    server_name: &str,
) -> std::io::Result<(ironrdp_tls::TlsStream<S>, Certificate)>
where
    S: Unpin + AsyncRead + AsyncWrite,
{
    use std::io::Error;

    // ironrdp-tls's settings, with the verifier replaced.
    let mut config = ironrdp_tls::rustls_client_config(
        ironrdp_tls::CertificateValidation::DangerouslyAcceptInvalidCertificate,
        server_name,
        None,
    )?;
    let algorithms = config.crypto_provider().signature_verification_algorithms;
    config
        .dangerous()
        .set_certificate_verifier(Arc::new(ProvesItsKey(algorithms)));
    let name = ServerName::try_from(server_name.to_owned()).map_err(Error::other)?;
    let mut tls_stream = TlsConnector::from(Arc::new(config))
        .connect(name, stream)
        .await?;
    tls_stream.flush().await?;
    let certificate = tls_stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(<[_]>::first)
        .ok_or_else(|| Error::other("the server showed no certificate"))?;
    let certificate = Certificate::from_der(certificate).map_err(Error::other)?;
    Ok((tls_stream, certificate))
}

/// SHA-256 of the certificate's DER encoding, the value `rdpsee cert` prints.
fn sha256_of(certificate: &Certificate) -> Result<Fingerprint> {
    let der = certificate
        .to_der()
        .map_err(|e| anyhow::anyhow!("re-encode certificate DER: {e}"))?;
    Ok(Sha256::digest(&der).into())
}

/// Parse a SHA-256 fingerprint: 64 hex digits in any case, optionally separated
/// by colons (`AA:BB:...`), dashes or spaces.
pub(crate) fn parse_sha256(text: &str) -> Result<Fingerprint> {
    let digits: String = text
        .chars()
        .filter(|c| !matches!(c, ':' | '-') && !c.is_whitespace())
        .collect();
    if digits.len() != 64 || !digits.chars().all(|c| c.is_ascii_hexdigit()) {
        bail!(
            "--cert-sha256 needs a SHA-256 fingerprint of 64 hex digits (with or without \
             colons), got '{text}'"
        );
    }
    let mut out = [0u8; 32];
    for (byte, pair) in out.iter_mut().zip(digits.as_bytes().chunks(2)) {
        // Every character was checked as a hex digit above.
        *byte = u8::from_str_radix(std::str::from_utf8(pair)?, 16)?;
    }
    Ok(out)
}

/// Upgrade `stream` to TLS for a session connection and apply `policy` to the
/// server's certificate before anything else (credentials included) is sent.
pub(crate) async fn upgrade_checked<S>(
    stream: S,
    server: &Destination,
    policy: CertPolicy,
    known: Option<&KnownCertificates>,
) -> Result<(ironrdp_tls::TlsStream<S>, Certificate)>
where
    S: Unpin + AsyncRead + AsyncWrite,
{
    use ironrdp_tls::{
        CertificateValidation::{DangerouslyAcceptInvalidCertificate, Strict},
        upgrade_with_certificate_validation as upgrade,
    };

    let (tls_stream, certificate) = match policy.0 {
        Check::Required {
            verify_chain: true, ..
        } => upgrade(stream, &server.name, Strict)
            .await
            .context("TLS upgrade with --verify-cert")?,
        Check::Nothing => upgrade(stream, &server.name, DangerouslyAcceptInvalidCertificate)
            .await
            .context("TLS upgrade")?,
        _ => upgrade_with_proof(stream, &server.name).await.context(
            "TLS upgrade, in which the server has to prove that it holds its certificate's key \
             (--no-cert-check leaves that out)",
        )?,
    };
    let note = policy.judge(server, &sha256_of(&certificate)?, known)?;
    if let Some(note) = note.filter(|_| !is_set(NO_CERT_WARNING_ENV)) {
        eprintln!("{note}");
    }
    Ok((tls_stream, certificate))
}

/// Negotiate TLS and report the server certificate (the `cert` verb).
pub(crate) async fn fetch_cert(dest: &Destination, timeout: Duration) -> Result<CertReport> {
    let handshake = connect_tls(dest, timeout).await?;
    build_report(
        dest.addr_string(),
        &handshake.certificate,
        &handshake.negotiated,
    )
}

fn build_report(
    server: String,
    cert: &Certificate,
    negotiated: &ironrdp_tls::NegotiatedTls,
) -> Result<CertReport> {
    let tbs = cert.tbs_certificate();
    let subject = tbs.subject().to_string();
    let issuer = tbs.issuer().to_string();
    let der = cert
        .to_der()
        .map_err(|e| anyhow::anyhow!("re-encode certificate DER: {e}"))?;

    Ok(CertReport {
        self_signed: subject == issuer,
        server,
        subject,
        issuer,
        not_before: tbs.validity().not_before.to_string(),
        not_after: tbs.validity().not_after.to_string(),
        serial: tbs.serial_number().to_string(),
        signature_algorithm: oid_name(&tbs.signature().oid.to_string()),
        public_key: oid_name(&tbs.subject_public_key_info().algorithm.oid.to_string()),
        subject_alt_names: subject_alt_names(tbs),
        sha256_fingerprint: hex_lower(&Sha256::digest(&der)),
        tls_version: negotiated.version.clone(),
        tls_cipher_suite: negotiated.cipher_suite.clone(),
    })
}

fn subject_alt_names(tbs: &x509_cert::TbsCertificate) -> Vec<String> {
    match tbs.get_extension::<SubjectAltName>() {
        Ok(Some((_critical, san))) => san.0.iter().map(general_name).collect(),
        _ => Vec::new(),
    }
}

fn general_name(name: &GeneralName) -> String {
    match name {
        GeneralName::DnsName(dns) => format!("DNS:{dns}"),
        GeneralName::Rfc822Name(email) => format!("email:{email}"),
        GeneralName::UniformResourceIdentifier(uri) => format!("URI:{uri}"),
        GeneralName::IpAddress(ip) => format!("IP:{}", format_ip(ip.as_bytes())),
        other => format!("{other:?}"),
    }
}

/// Map the most common algorithm OIDs to friendly names, falling back to the
/// dotted OID for anything else.
pub(crate) fn oid_name(oid: &str) -> String {
    let name = match oid {
        "1.2.840.113549.1.1.1" => "RSA",
        "1.2.840.113549.1.1.11" => "SHA256-RSA",
        "1.2.840.113549.1.1.12" => "SHA384-RSA",
        "1.2.840.113549.1.1.13" => "SHA512-RSA",
        "1.2.840.113549.1.1.5" => "SHA1-RSA",
        "1.2.840.10045.2.1" => "ECDSA",
        "1.2.840.10045.4.3.2" => "ECDSA-SHA256",
        "1.2.840.10045.4.3.3" => "ECDSA-SHA384",
        "1.3.101.112" => "Ed25519",
        _ => return oid.to_owned(),
    };
    name.to_owned()
}

fn format_ip(bytes: &[u8]) -> String {
    match bytes.len() {
        4 => std::net::Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3]).to_string(),
        16 => {
            let mut octets = [0u8; 16];
            octets.copy_from_slice(bytes);
            std::net::Ipv6Addr::from(octets).to_string()
        }
        _ => hex_lower(bytes),
    }
}

pub(crate) fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use std::{
        path::Path,
        process::{Command, Stdio},
    };

    use tokio::net::TcpStream;

    use super::*;

    const FINGERPRINT: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn fingerprint_parses_with_or_without_separators_in_any_case() {
        let plain = parse_sha256(FINGERPRINT).unwrap();
        assert_eq!(plain[0], 0x01);
        assert_eq!(plain[31], 0xef);

        let upper = FINGERPRINT.to_uppercase();
        let colons: Vec<String> = upper
            .as_bytes()
            .chunks(2)
            .map(|p| String::from_utf8(p.to_vec()).unwrap())
            .collect();
        assert_eq!(parse_sha256(&colons.join(":")).unwrap(), plain);
        assert_eq!(parse_sha256(&upper).unwrap(), plain);
        assert_eq!(parse_sha256(&colons.join("-")).unwrap(), plain);
        assert_eq!(parse_sha256(&format!("  {FINGERPRINT}\n")).unwrap(), plain);
    }

    #[test]
    fn fingerprint_rejects_the_wrong_length_and_non_hex() {
        assert!(parse_sha256("").is_err());
        assert!(parse_sha256(&FINGERPRINT[..62]).is_err());
        assert!(parse_sha256(&format!("{FINGERPRINT}00")).is_err());
        assert!(parse_sha256(&format!("zz{}", &FINGERPRINT[2..])).is_err());
        let err = parse_sha256("abc").unwrap_err();
        assert!(err.to_string().contains("--cert-sha256"), "{err}");
    }

    #[expect(clippy::fn_params_excessive_bools, reason = "one for each option")]
    fn policy(verify: bool, pin: Option<&str>, changed: bool, none: bool, env: bool) -> Check {
        CertPolicy::choose(verify, pin, changed, none, env)
            .unwrap()
            .0
    }

    #[test]
    fn the_options_choose_the_check() {
        assert_eq!(policy(false, None, false, false, false), Check::Known);
        assert_eq!(
            policy(false, None, true, false, false),
            Check::KnownOrChanged
        );
        assert_eq!(policy(false, None, false, true, false), Check::Nothing);
        assert_eq!(policy(false, None, false, false, true), Check::Nothing);
        // What the command line asks for isn't undone by the environment.
        assert_eq!(
            policy(false, None, true, false, true),
            Check::KnownOrChanged
        );
        let pinned = Check::Required {
            verify_chain: true,
            pin_sha256: Some(parse_sha256(FINGERPRINT).unwrap()),
        };
        assert_eq!(policy(true, Some(FINGERPRINT), false, false, true), pinned);
        assert!(CertPolicy::choose(false, Some("nope"), false, false, false).is_err());
        for (verify, pin, changed, none) in [
            (true, None, true, false),
            (true, None, false, true),
            (false, Some(FINGERPRINT), false, true),
            (false, None, true, true),
        ] {
            assert!(CertPolicy::choose(verify, pin, changed, none, false).is_err());
        }
    }

    fn known_file(name: &str) -> KnownCertificates {
        let dir = std::env::temp_dir().join(format!("rdpdo-judge-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        KnownCertificates::at(dir.join("known"))
    }

    #[test]
    fn a_changed_certificate_is_refused_until_it_is_accepted() {
        let known = known_file("changed");
        let server: Destination = "host".parse().unwrap();
        let judge =
            |check, sha256: &Fingerprint| CertPolicy(check).judge(&server, sha256, Some(&known));
        let first = judge(Check::Known, &[1; 32]).unwrap().unwrap();
        assert!(
            first.starts_with("note:") && first.contains("host:3389"),
            "{first}"
        );
        assert_eq!(judge(Check::Known, &[1; 32]).unwrap(), None);

        let refused = judge(Check::Known, &[2; 32]).unwrap_err().to_string();
        for part in [
            "has changed",
            "--accept-changed-cert",
            &hex_lower(&[1; 32]),
            &hex_lower(&[2; 32]),
        ] {
            assert!(refused.contains(part), "{refused}");
        }
        // A refusal changes nothing.
        assert_eq!(judge(Check::Known, &[1; 32]).unwrap(), None);

        assert!(judge(Check::KnownOrChanged, &[2; 32]).unwrap().is_some());
        assert_eq!(judge(Check::Known, &[2; 32]).unwrap(), None);
        assert!(judge(Check::Known, &[1; 32]).is_err());
    }

    #[test]
    fn a_certificate_that_cant_be_remembered_is_said_and_not_refused() {
        let server: Destination = "host".parse().unwrap();
        let judge = |known: Option<&KnownCertificates>| {
            CertPolicy::default().judge(&server, &[1; 32], known)
        };
        assert!(judge(None).unwrap().unwrap().starts_with("warning:"));
        // A folder can't be made inside a file.
        let blocked = KnownCertificates::at(std::env::current_exe().unwrap().join("known"));
        let answer = judge(Some(&blocked));
        assert!(answer.is_err() || answer.unwrap().unwrap().starts_with("warning:"));
    }

    /// A throwaway self-signed certificate and its key, made by the system `openssl`.
    struct TestCertificate {
        fingerprint: String,
        dir: std::path::PathBuf,
    }

    impl Drop for TestCertificate {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn openssl_output(args: &[&str], dir: &Path) -> Option<String> {
        let out = Command::new("openssl")
            .args(args)
            .current_dir(dir)
            .stderr(Stdio::null())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// `None` when `openssl` isn't available, so the live tests skip rather than fail.
    ///
    /// Also `None` on Windows, where the first CI run of these tests hung for more than 90
    /// minutes with no output. They ran `openssl` as the server as well then, and which test
    /// hung wasn't established. Linux and macOS run them.
    fn make_certificate(tag: &str) -> Option<TestCertificate> {
        if cfg!(windows) {
            return None;
        }
        let dir = std::env::temp_dir().join(format!("rdpdo-tls-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).ok()?;
        openssl_output(
            &[
                "req",
                "-x509",
                "-newkey",
                "rsa:2048",
                "-nodes",
                "-keyout",
                "key.pem",
                "-out",
                "cert.pem",
                "-days",
                "2",
                "-subj",
                "/CN=localhost",
            ],
            &dir,
        )?;
        let line = openssl_output(
            &[
                "x509",
                "-in",
                "cert.pem",
                "-noout",
                "-fingerprint",
                "-sha256",
            ],
            &dir,
        )?;
        let fingerprint = line.trim().split_once('=')?.1.to_owned();

        Some(TestCertificate { fingerprint, dir })
    }

    async fn connect_with(
        port: u16,
        check: Check,
        known: Option<&KnownCertificates>,
    ) -> Result<Certificate> {
        let stream = TcpStream::connect(("127.0.0.1", port)).await?;
        let server: Destination = format!("localhost:{port}").parse()?;
        let (_tls, certificate) =
            upgrade_checked(stream, &server, CertPolicy(check), known).await?;
        Ok(certificate)
    }

    fn pinned(fingerprint: &str) -> Check {
        policy(false, Some(fingerprint), false, false, false)
    }

    #[tokio::test]
    async fn live_a_self_signed_server_is_remembered() {
        let Some(own) = make_certificate("known") else {
            eprintln!("skipped: openssl isn't available");
            return;
        };
        let port = serve(&own.dir, &own.dir, true).await;
        let known = known_file("live");
        for _ in 0..2 {
            connect_with(port, Check::Known, Some(&known))
                .await
                .unwrap();
        }
        let destination: Destination = format!("localhost:{port}").parse().unwrap();
        assert_eq!(
            known.of(&destination).unwrap(),
            Some(parse_sha256(&own.fingerprint).unwrap())
        );
    }

    #[tokio::test]
    async fn live_verify_cert_rejects_a_self_signed_server() {
        let Some(own) = make_certificate("verify") else {
            eprintln!("skipped: openssl isn't available");
            return;
        };
        let port = serve(&own.dir, &own.dir, true).await;
        let check = policy(true, None, false, false, false);
        let err = connect_with(port, check, None).await.unwrap_err();
        let err = format!("{err:#}");
        assert!(err.contains("--verify-cert"), "{err}");
        // A rejection by the verifier, not a missing trust store.
        assert!(err.contains("invalid peer certificate"), "{err}");
    }

    #[tokio::test]
    async fn live_pin_accepts_the_matching_fingerprint_and_rejects_another() {
        let Some(own) = make_certificate("pin") else {
            eprintln!("skipped: openssl isn't available");
            return;
        };
        let port = serve(&own.dir, &own.dir, true).await;
        // openssl prints the fingerprint upper-case with colons.
        let certificate = connect_with(port, pinned(&own.fingerprint), None)
            .await
            .unwrap();
        assert_eq!(
            sha256_of(&certificate).unwrap(),
            parse_sha256(&own.fingerprint).unwrap()
        );
        let err = connect_with(port, pinned(FINGERPRINT), None)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("does not match --cert-sha256"),
            "{err}"
        );
    }

    /// Serves TLS with the certificate in `shown` and the key in `held`, and returns the port.
    async fn serve(shown: &Path, held: &Path, tls13: bool) -> u16 {
        use tokio_rustls::rustls::{
            pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject as _},
            sign::CertifiedKey,
            version,
        };

        #[derive(Debug)]
        struct Always(Arc<CertifiedKey>);
        impl rustls::server::ResolvesServerCert for Always {
            fn resolve(&self, _: rustls::server::ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
                Some(Arc::clone(&self.0))
            }
        }

        let provider = ironrdp_tls::rustls_client_config(
            ironrdp_tls::CertificateValidation::DangerouslyAcceptInvalidCertificate,
            "localhost",
            None,
        )
        .unwrap()
        .crypto_provider()
        .clone();
        let certificate = CertificateDer::from_pem_file(shown.join("cert.pem")).unwrap();
        let key = PrivateKeyDer::from_pem_file(held.join("key.pem")).unwrap();
        let key = provider.key_provider.load_private_key(key).unwrap();
        let versions = [if tls13 {
            &version::TLS13
        } else {
            &version::TLS12
        }];
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_protocol_versions(&versions)
            .unwrap()
            .with_no_client_auth()
            .with_cert_resolver(Arc::new(Always(Arc::new(CertifiedKey::new(
                vec![certificate],
                key,
            )))));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // Runs until the test's runtime ends.
        tokio::spawn(async move {
            let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
            let mut open = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                // Kept, so that the client is the one who closes.
                open.push(acceptor.accept(stream).await);
            }
        });
        port
    }

    #[tokio::test]
    async fn live_a_copied_certificate_without_its_key_is_refused() {
        let (Some(real), Some(impostor)) = (make_certificate("real"), make_certificate("impostor"))
        else {
            eprintln!("skipped: openssl isn't available");
            return;
        };
        for tls13 in [true, false] {
            // The control: with the key, the same server is accepted.
            let port = serve(&real.dir, &real.dir, tls13).await;
            connect_with(port, pinned(&real.fingerprint), None)
                .await
                .unwrap();
            let port = serve(&real.dir, &impostor.dir, tls13).await;
            let err = connect_with(port, pinned(&real.fingerprint), None)
                .await
                .unwrap_err();
            let err = format!("{err:#}");
            assert!(err.contains("prove"), "{err}");
            assert!(err.contains("BadSignature"), "{err}");
            // Without the check nobody notices.
            let port = serve(&real.dir, &impostor.dir, tls13).await;
            connect_with(port, Check::Nothing, None).await.unwrap();
        }
    }
}
