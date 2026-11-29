//! Just enough IMAP for the shared mailbox (Proton Bridge on this machine): login over STARTTLS or TLS, and the
//! commands the Mail tab uses. Blocking: called from spawn_blocking. The Bridge's own certificate is self-signed, so on
//! a local address it isn't checked (the connection never leaves the host), as hub.imap_connect did.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::Arc;

trait Stream: Read + Write + Send {}
impl<T: Read + Write + Send> Stream for T {}

/// One response line, with the literals it carried ({n} bytes) taken out.
#[derive(Debug, Default)]
pub struct Line {
    pub text: String,
    pub literals: Vec<Vec<u8>>,
}

pub struct Imap {
    io: BufReader<Box<dyn Stream>>,
    tag: u32,
}

#[derive(Debug)]
struct NoCheck;

impl rustls::client::danger::ServerCertVerifier for NoCheck {
    fn verify_server_cert(&self, _: &rustls::pki_types::CertificateDer<'_>, _: &[rustls::pki_types::CertificateDer<'_>], _: &rustls::pki_types::ServerName<'_>,
                          _: &[u8], _: rustls::pki_types::UnixTime) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(&self, _: &[u8], _: &rustls::pki_types::CertificateDer<'_>, _: &rustls::DigitallySignedStruct) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(&self, _: &[u8], _: &rustls::pki_types::CertificateDer<'_>, _: &rustls::DigitallySignedStruct) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::ring::default_provider().signature_verification_algorithms.supported_schemes()
    }
}

fn tls(host: &str, tcp: TcpStream) -> Result<Box<dyn Stream>, String> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let builder = rustls::ClientConfig::builder_with_provider(provider).with_safe_default_protocol_versions().map_err(|e| e.to_string())?;
    let local = ["127.0.0.1", "localhost", "::1"].contains(&host);
    let config = if local {
        builder.dangerous().with_custom_certificate_verifier(Arc::new(NoCheck)).with_no_client_auth()
    } else {
        let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
        builder.with_root_certificates(roots).with_no_client_auth()
    };
    let name = rustls::pki_types::ServerName::try_from(host.to_string()).map_err(|e| e.to_string())?;
    let conn = rustls::ClientConnection::new(Arc::new(config), name).map_err(|e| e.to_string())?;
    Ok(Box::new(rustls::StreamOwned::new(conn, tcp)))
}

/// An IMAP quoted string.
pub fn quote(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

impl Imap {
    pub fn connect(host: &str, port: u16, security: &str, user: &str, pass: &str) -> Result<Imap, String> {
        use std::net::ToSocketAddrs;
        let addr = (host, port).to_socket_addrs().map_err(|e| e.to_string())?.next().ok_or("no address")?;
        let tcp = TcpStream::connect_timeout(&addr, std::time::Duration::from_secs(20)).map_err(|e| e.to_string())?;
        tcp.set_read_timeout(Some(std::time::Duration::from_secs(20))).ok();
        tcp.set_write_timeout(Some(std::time::Duration::from_secs(20))).ok();
        let mut me = if security == "ssl" {
            Imap { io: BufReader::new(tls(host, tcp)?), tag: 0 }
        } else {
            let mut plain = BufReader::new(Box::new(tcp.try_clone().map_err(|e| e.to_string())?) as Box<dyn Stream>);
            let mut greeting = String::new();
            plain.read_line(&mut greeting).map_err(|e| e.to_string())?;
            if security == "starttls" {
                plain.get_mut().write_all(b"a0 STARTTLS\r\n").map_err(|e| e.to_string())?;
                loop {
                    let mut l = String::new();
                    plain.read_line(&mut l).map_err(|e| e.to_string())?;
                    if l.is_empty() {
                        return Err("connection closed".into());
                    }
                    if l.starts_with("a0 ") {
                        if !l[3..].starts_with("OK") {
                            return Err(l.trim().to_string());
                        }
                        break;
                    }
                }
                drop(plain);
                Imap { io: BufReader::new(tls(host, tcp)?), tag: 0 }
            } else {
                Imap { io: plain, tag: 0 }
            }
        };
        if security == "ssl" {
            let mut greeting = String::new();
            me.io.read_line(&mut greeting).map_err(|e| e.to_string())?;
        }
        me.run(&format!("LOGIN {} {}", quote(user), quote(pass)), None).map(|_| me)
    }

    fn read_line(&mut self) -> Result<Line, String> {
        let mut out = Line::default();
        loop {
            let mut raw = Vec::new();
            self.io.read_until(b'\n', &mut raw).map_err(|e| e.to_string())?;
            if raw.is_empty() {
                return Err("the mailbox closed the connection".into());
            }
            let text = String::from_utf8_lossy(&raw).trim_end_matches(['\r', '\n']).to_string();
            // "... {123}": a literal follows
            if let Some(n) = text.strip_suffix('}').and_then(|t| t.rsplit_once('{')).and_then(|(_, n)| n.trim_end_matches('+').parse::<usize>().ok()) {
                let mut buf = vec![0; n];
                self.io.read_exact(&mut buf).map_err(|e| e.to_string())?;
                out.text.push_str(&text[..text.rfind('{').unwrap()]);
                out.text.push_str("{}");
                out.literals.push(buf);
                continue;
            }
            out.text.push_str(&text);
            return Ok(out);
        }
    }

    /// One command (literal: sent after the server's "+"): the untagged lines, or Err with the server's refusal.
    pub fn run(&mut self, command: &str, literal: Option<&[u8]>) -> Result<Vec<Line>, String> {
        self.tag += 1;
        let tag = format!("a{}", self.tag);
        let first = match literal { Some(l) => format!("{tag} {command} {{{}}}\r\n", l.len()), None => format!("{tag} {command}\r\n") };
        self.io.get_mut().write_all(first.as_bytes()).map_err(|e| e.to_string())?;
        if let Some(l) = literal {
            loop {
                let line = self.read_line()?;
                if line.text.starts_with('+') {
                    break;
                }
                if line.text.starts_with(&format!("{tag} ")) {
                    return Err(line.text[tag.len() + 1..].to_string());
                }
            }
            self.io.get_mut().write_all(l).map_err(|e| e.to_string())?;
            self.io.get_mut().write_all(b"\r\n").map_err(|e| e.to_string())?;
        }
        self.io.get_mut().flush().map_err(|e| e.to_string())?;
        let mut lines = Vec::new();
        loop {
            let line = self.read_line()?;
            if let Some(rest) = line.text.strip_prefix(&format!("{tag} ")) {
                if rest.starts_with("OK") {
                    lines.push(Line { text: format!("* {rest}"), literals: vec![] });
                    return Ok(lines);
                }
                return Err(rest.to_string());
            }
            lines.push(line);
        }
    }

    pub fn logout(mut self) {
        let _ = self.run("LOGOUT", None);
    }
}
