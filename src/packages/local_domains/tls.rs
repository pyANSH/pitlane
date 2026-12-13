//! TLS server side for the local names: rustls (the copy ureq already links, ring) over
//! blocking sockets. [`TlsStream`] is a server connection that can be cloned for the two directions of a proxy (one
//! thread reads, another writes), like a `TcpStream`; [`Conn`] is what the proxy needs of either; [`pipe`] joins a
//! connection to an upstream socket both ways.

use rustls::ServerConnection;
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

/// A client connection the proxy serves: plain TCP or TLS over it.
pub trait Conn: Read + Write + Send + Sized + 'static {
    fn try_clone(&self) -> io::Result<Self>;
    fn shutdown(&self, how: Shutdown) -> io::Result<()>;
    fn set_read_timeout(&self, d: Option<Duration>) -> io::Result<()>;
}

impl Conn for TcpStream {
    fn try_clone(&self) -> io::Result<Self> {
        TcpStream::try_clone(self)
    }
    fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        TcpStream::shutdown(self, how)
    }
    fn set_read_timeout(&self, d: Option<Duration>) -> io::Result<()> {
        TcpStream::set_read_timeout(self, d)
    }
}

struct Inner {
    conn: Mutex<ServerConnection>,
    /// Held while TLS records are taken out of `conn` and written to the socket, so two writers keep their order.
    out: Mutex<()>,
}

/// A TLS server connection over a TCP socket, shareable between a reading and a writing thread.
pub struct TlsStream {
    tcp: TcpStream,
    inner: Arc<Inner>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl TlsStream {
    pub fn new(tcp: TcpStream, cfg: Arc<rustls::ServerConfig>) -> io::Result<TlsStream> {
        let conn = ServerConnection::new(cfg).map_err(io::Error::other)?;
        Ok(TlsStream { tcp, inner: Arc::new(Inner { conn: Mutex::new(conn), out: Mutex::new(()) }) })
    }

    /// Writes every pending TLS record to the socket (outside the connection's lock: a slow peer never stops the
    /// reading thread from taking in what arrives).
    fn send_pending(&self) -> io::Result<()> {
        let _o = lock(&self.inner.out);
        loop {
            let mut buf = vec![];
            {
                let mut c = lock(&self.inner.conn);
                while c.wants_write() {
                    c.write_tls(&mut buf)?;
                }
            }
            if buf.is_empty() {
                return Ok(());
            }
            (&self.tcp).write_all(&buf)?;
        }
    }
}

impl Read for TlsStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            match lock(&self.inner.conn).reader().read(buf) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(0),
                Err(e) => return Err(e),
            }
            let mut raw = [0u8; 8192];
            let n = (&self.tcp).read(&mut raw)?;
            let r = {
                let mut c = lock(&self.inner.conn);
                if n == 0 {
                    // The peer closed the socket: whatever plaintext is left, then the end.
                    let _ = c.read_tls(&mut &[][..]);
                    let _ = c.process_new_packets();
                    return match c.reader().read(buf) {
                        Ok(n) => Ok(n),
                        Err(_) => Ok(0),
                    };
                }
                let mut s = &raw[..n];
                let mut r = Ok(());
                while !s.is_empty() && r.is_ok() {
                    r = c.read_tls(&mut s).and_then(|_| c.process_new_packets().map(|_| ()).map_err(io::Error::other));
                }
                r
            };
            // Handshake replies, alerts (also after an error: the peer learns why).
            let sent = self.send_pending();
            r?;
            sent?;
        }
    }
}

impl Write for TlsStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = lock(&self.inner.conn).writer().write(buf)?;
        self.send_pending()?;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        lock(&self.inner.conn).writer().flush()?;
        self.send_pending()
    }
}

impl Conn for TlsStream {
    fn try_clone(&self) -> io::Result<Self> {
        Ok(TlsStream { tcp: self.tcp.try_clone()?, inner: self.inner.clone() })
    }
    fn shutdown(&self, how: Shutdown) -> io::Result<()> {
        if matches!(how, Shutdown::Write | Shutdown::Both) {
            lock(&self.inner.conn).send_close_notify();
            let _ = self.send_pending();
        }
        self.tcp.shutdown(how)
    }
    fn set_read_timeout(&self, d: Option<Duration>) -> io::Result<()> {
        self.tcp.set_read_timeout(d)
    }
}

/// Joins `client` and `up` both ways until either side is done.
#[cfg(test)]
pub fn pipe<C: Conn>(mut client: C, mut up: TcpStream) {
    if let (Ok(mut c2), Ok(mut u2)) = (client.try_clone(), up.try_clone()) {
        std::thread::spawn(move || {
            let _ = io::copy(&mut c2, &mut u2);
            let _ = u2.shutdown(Shutdown::Write);
        });
        let _ = io::copy(&mut up, &mut client);
    }
    let _ = client.shutdown(Shutdown::Both);
    let _ = up.shutdown(Shutdown::Both);
}

// certificates ----------------------------------------------------------------------------------------------------------

/// A certificate from the local CA, ready for rustls.
pub fn certified(ca: &super::ca::Ca, names: &[String], ips: &[std::net::IpAddr]) -> Result<Arc<CertifiedKey>, String> {
    let (cert, key) = ca.issue(names, ips)?;
    let key = rustls::pki_types::PrivateKeyDer::Pkcs8(key.into());
    let signer = rustls::crypto::ring::sign::any_supported_type(&key).map_err(|x| x.to_string())?;
    Ok(Arc::new(CertifiedKey::new(vec![cert.into()], signer)))
}

/// A server config whose certificate comes from `resolver` (ring, TLS 1.2 and 1.3, HTTP/1.1 only).
pub fn server_config(resolver: Arc<dyn ResolvesServerCert>) -> Result<Arc<rustls::ServerConfig>, String> {
    let mut c = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|x| x.to_string())?
        .with_no_client_auth()
        .with_cert_resolver(resolver);
    c.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(c))
}

/// A certificate per asked name (SNI), made on first use and kept for the process. `allowed` decides which names
/// get one (the local names); no SNI (an address): `localhost`, 127.0.0.1 and ::1.
pub struct PerName {
    ca: Arc<super::ca::Ca>,
    allowed: Box<dyn Fn(&str) -> bool + Send + Sync>,
    made: Mutex<HashMap<String, Arc<CertifiedKey>>>,
}

impl std::fmt::Debug for PerName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PerName").field("names", &lock(&self.made).len()).finish()
    }
}

const MAX_NAMES: usize = 512;

impl PerName {
    pub fn new(ca: Arc<super::ca::Ca>, allowed: Box<dyn Fn(&str) -> bool + Send + Sync>) -> PerName {
        PerName { ca, allowed, made: Mutex::new(HashMap::new()) }
    }

    pub fn get(&self, sni: Option<&str>) -> Option<Arc<CertifiedKey>> {
        let name = sni.map(|s| s.trim_end_matches('.').to_ascii_lowercase()).unwrap_or_else(|| "localhost".into());
        if name != "localhost" && !(self.allowed)(&name) {
            return None;
        }
        let mut g = lock(&self.made);
        if let Some(k) = g.get(&name) {
            return Some(k.clone());
        }
        let ips: Vec<std::net::IpAddr> = if name == "localhost" { vec![[127, 0, 0, 1].into(), std::net::Ipv6Addr::LOCALHOST.into()] } else { vec![] };
        let k = certified(&self.ca, std::slice::from_ref(&name), &ips).ok()?;
        if g.len() >= MAX_NAMES {
            g.clear();
        }
        g.insert(name, k.clone());
        Some(k)
    }
}

impl ResolvesServerCert for PerName {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        self.get(hello.server_name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    /// A rustls client that trusts only `ca` (as a browser that trusts the local CA would).
    fn client(ca: &super::super::ca::Ca, name: &str, port: u16) -> rustls::StreamOwned<rustls::ClientConnection, TcpStream> {
        let mut roots = rustls::RootCertStore::empty();
        roots.add(rustls::pki_types::CertificateDer::from(ca.cert_der.clone())).unwrap();
        let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider())).with_safe_default_protocol_versions().unwrap().with_root_certificates(roots).with_no_client_auth();
        let conn = rustls::ClientConnection::new(Arc::new(cfg), rustls::pki_types::ServerName::try_from(name.to_string()).unwrap()).unwrap();
        let tcp = TcpStream::connect(("127.0.0.1", port)).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        rustls::StreamOwned::new(conn, tcp)
    }

    #[test]
    fn tls_names_get_certificates_and_pipe_both_ways() {
        let tmp = std::env::temp_dir().join(format!("forge-tls-{}", crate::vault::random_hex(4)));
        std::fs::create_dir_all(&tmp).unwrap();
        let sealer = crate::vault::Sealer::load(&tmp).unwrap();
        let ca = Arc::new(super::super::ca::Ca::load_or_create(&tmp, &sealer, &[]).unwrap());
        let resolver = Arc::new(PerName::new(ca.clone(), Box::new(|n: &str| n.ends_with(".localhost"))));
        let cfg = server_config(resolver.clone()).unwrap();
        // An echo upstream, and a TLS front that pipes to it.
        let echo = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let echo_port = echo.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for mut c in echo.incoming().flatten() {
                std::thread::spawn(move || {
                    let mut b = [0u8; 1024];
                    while let Ok(n) = c.read(&mut b) {
                        if n == 0 || c.write_all(&b[..n]).is_err() {
                            break;
                        }
                    }
                });
            }
        });
        let front = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = front.local_addr().unwrap().port();
        std::thread::spawn(move || {
            for c in front.incoming().flatten() {
                let cfg = cfg.clone();
                std::thread::spawn(move || {
                    let s = TlsStream::new(c, cfg).unwrap();
                    pipe(s, TcpStream::connect(("127.0.0.1", echo_port)).unwrap());
                });
            }
        });
        let mut c = client(&ca, "web.shop.localhost", port);
        c.write_all(b"hello over tls").unwrap();
        let mut got = [0u8; 14];
        c.read_exact(&mut got).unwrap();
        assert_eq!(&got, b"hello over tls");
        // A name the resolver doesn't serve: the handshake fails.
        let mut bad = client(&ca, "example.com", port);
        assert!(bad.write_all(b"x").and_then(|_| bad.read(&mut [0u8; 4])).is_err());
        assert!(resolver.get(Some("api.shop.localhost")).is_some() && resolver.get(None).is_some() && resolver.get(Some("example.com")).is_none());
        let _ = std::fs::remove_dir_all(tmp);
    }
}
