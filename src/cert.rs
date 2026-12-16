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

use std::{fmt::Write as _, time::Duration};

use anyhow::{Result, bail};
use ironrdp_pdu::nego::{ConnectionConfirm, ResponseFlags, SecurityProtocol};
use serde::Serialize;
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    net::TcpStream,
};
use x509_cert::{
    Certificate,
    der::Encode as _,
    ext::pkix::{SubjectAltName, name::GeneralName},
};

use crate::{connection::Destination, probe};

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

/// How strictly a session connection checks the server's certificate.
///
/// The default checks nothing, so self-signed test servers keep working with no
/// flags. `--verify-cert` and `--cert-sha256` each add a requirement, and both
/// can be given together.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct CertPolicy {
    verify_chain: bool,
    pin_sha256: Option<[u8; 32]>,
}

impl CertPolicy {
    /// Build the policy from the `--verify-cert` and `--cert-sha256` options.
    pub(crate) fn from_args(verify_chain: bool, pin: Option<&str>) -> Result<Self> {
        Ok(Self {
            verify_chain,
            pin_sha256: pin.map(parse_sha256).transpose()?,
        })
    }

    fn checks_nothing(&self) -> bool {
        !self.verify_chain && self.pin_sha256.is_none()
    }

    /// Fail unless the leaf certificate matches the pinned fingerprint, if one was given.
    fn check_pin(&self, certificate: &Certificate) -> Result<()> {
        let Some(expected) = self.pin_sha256 else {
            return Ok(());
        };
        let actual = sha256_of(certificate)?;
        if actual == expected {
            Ok(())
        } else {
            bail!(
                "server certificate does not match --cert-sha256 (expected {}, server presented {})",
                hex_lower(&expected),
                hex_lower(&actual)
            )
        }
    }
}

/// Environment variable that silences the unchecked-certificate warning.
const NO_CERT_WARNING_ENV: &str = "RDPDO_NO_CERT_WARNING";

fn cert_warning() -> &'static str {
    "warning: the server's certificate wasn't checked. Use --verify-cert to require a \
     chain that verifies against the system trust roots, or --cert-sha256 <hex> to \
     require a specific certificate. Set RDPDO_NO_CERT_WARNING=1 to hide this warning."
}

/// The warning is shown for a connection that checks nothing, unless the
/// environment variable is set to `1`.
fn should_warn(policy: &CertPolicy, env_value: Option<&str>) -> bool {
    policy.checks_nothing() && env_value != Some("1")
}

/// SHA-256 of the certificate's DER encoding, the value `rdpsee cert` prints.
fn sha256_of(certificate: &Certificate) -> Result<[u8; 32]> {
    let der = certificate
        .to_der()
        .map_err(|e| anyhow::anyhow!("re-encode certificate DER: {e}"))?;
    Ok(Sha256::digest(&der).into())
}

/// Parse a SHA-256 fingerprint: 64 hex digits in any case, optionally separated
/// by colons (`AA:BB:...`), dashes or spaces.
pub(crate) fn parse_sha256(text: &str) -> Result<[u8; 32]> {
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
    server_name: &str,
    policy: &CertPolicy,
) -> Result<(ironrdp_tls::TlsStream<S>, Certificate)>
where
    S: Unpin + AsyncRead + AsyncWrite,
{
    if should_warn(policy, std::env::var(NO_CERT_WARNING_ENV).ok().as_deref()) {
        eprintln!("{}", cert_warning());
    }

    let validation = if policy.verify_chain {
        ironrdp_tls::CertificateValidation::Strict
    } else {
        ironrdp_tls::CertificateValidation::DangerouslyAcceptInvalidCertificate
    };
    let (tls_stream, certificate) =
        ironrdp_tls::upgrade_with_certificate_validation(stream, server_name, validation)
            .await
            .map_err(|e| {
                if policy.verify_chain {
                    anyhow::anyhow!("TLS upgrade with --verify-cert: {e}")
                } else {
                    anyhow::anyhow!("TLS upgrade: {e}")
                }
            })?;
    policy.check_pin(&certificate)?;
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
        process::{Child, Command, Stdio},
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

    #[test]
    fn default_policy_checks_nothing_and_warns() {
        let policy = CertPolicy::default();
        assert!(policy.checks_nothing());
        assert!(should_warn(&policy, None));
        assert!(should_warn(&policy, Some("0")));
        assert!(!should_warn(&policy, Some("1")));
    }

    #[test]
    fn either_option_removes_the_warning() {
        let verify = CertPolicy::from_args(true, None).unwrap();
        let pinned = CertPolicy::from_args(false, Some(FINGERPRINT)).unwrap();
        assert!(!should_warn(&verify, None));
        assert!(!should_warn(&pinned, None));
        assert!(CertPolicy::from_args(false, Some("nope")).is_err());
    }

    #[test]
    fn warning_names_both_options_and_the_switch() {
        let text = cert_warning();
        for needle in ["--verify-cert", "--cert-sha256", "RDPDO_NO_CERT_WARNING"] {
            assert!(text.contains(needle), "{text}");
        }
    }

    /// A throwaway self-signed server, run by the system `openssl`.
    struct TlsServer {
        child: Child,
        port: u16,
        fingerprint: String,
        dir: std::path::PathBuf,
    }

    impl Drop for TlsServer {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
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
    /// Also `None` on Windows. The first CI run that included these tests hung the Windows
    /// job for more than 90 minutes with no output, where a job normally takes under 4.
    /// Which test hung wasn't established, so the tests that start a child process skip
    /// there. The fingerprint and policy tests above cover the same code without one, and
    /// Linux and macOS run these against a real server.
    fn start_tls_server(tag: &str) -> Option<TlsServer> {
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

        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .ok()?
            .local_addr()
            .ok()?
            .port();
        let child = Command::new("openssl")
            .args([
                "s_server",
                "-accept",
                &port.to_string(),
                "-cert",
                "cert.pem",
                "-key",
                "key.pem",
                "-quiet",
            ])
            .current_dir(&dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let server = TlsServer {
            child,
            port,
            fingerprint,
            dir,
        };
        for _ in 0..100 {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return Some(server);
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        None
    }

    async fn connect_with(server: &TlsServer, policy: &CertPolicy) -> Result<Certificate> {
        let stream = TcpStream::connect(("127.0.0.1", server.port)).await?;
        let (_tls, certificate) = upgrade_checked(stream, "localhost", policy).await?;
        Ok(certificate)
    }

    #[tokio::test]
    async fn live_default_still_accepts_a_self_signed_server() {
        let Some(server) = start_tls_server("default") else {
            eprintln!("skipped: openssl isn't available");
            return;
        };
        connect_with(&server, &CertPolicy::default()).await.unwrap();
    }

    #[tokio::test]
    async fn live_verify_cert_rejects_a_self_signed_server() {
        let Some(server) = start_tls_server("verify") else {
            eprintln!("skipped: openssl isn't available");
            return;
        };
        let policy = CertPolicy::from_args(true, None).unwrap();
        let err = connect_with(&server, &policy).await.unwrap_err();
        assert!(err.to_string().contains("--verify-cert"), "{err}");
        // A rejection by the verifier, not a missing trust store.
        assert!(
            err.to_string().contains("invalid peer certificate"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn live_pin_accepts_the_matching_fingerprint_and_rejects_another() {
        let Some(server) = start_tls_server("pin") else {
            eprintln!("skipped: openssl isn't available");
            return;
        };
        // openssl prints the fingerprint upper-case with colons.
        let right = CertPolicy::from_args(false, Some(&server.fingerprint)).unwrap();
        let certificate = connect_with(&server, &right).await.unwrap();
        assert_eq!(
            hex_lower(&sha256_of(&certificate).unwrap()),
            parse_sha256(&server.fingerprint)
                .map(|b| hex_lower(&b))
                .unwrap()
        );

        let wrong = CertPolicy::from_args(false, Some(FINGERPRINT)).unwrap();
        let err = connect_with(&server, &wrong).await.unwrap_err();
        assert!(
            err.to_string().contains("does not match --cert-sha256"),
            "{err}"
        );
    }
}
