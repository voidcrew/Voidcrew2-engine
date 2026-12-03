//! Listener shared by the VM's synchronous OpenPort call and the server accept loop.
use std::io;
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub(crate) struct HostedPort {
    ip: IpAddr,
    allowed: Vec<std::ops::RangeInclusive<u16>>,
    socket: Arc<Mutex<Option<TcpListener>>>,
}

impl HostedPort {
    pub(crate) fn bind(addr: SocketAddr) -> io::Result<Self> {
        Self::with_ranges(addr, None)
    }

    pub(crate) fn with_ranges(addr: SocketAddr, spec: Option<&str>) -> io::Result<Self> {
        let mut allowed = Vec::new();
        if let Some(spec) = spec.filter(|s| !s.eq_ignore_ascii_case("any")) {
            let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "invalid -ports range");
            for item in spec.split(',').map(str::trim) {
                let (start, end) = item.split_once('-').unwrap_or((item, item));
                let start: u16 = start.parse().map_err(|_| invalid())?;
                let end: u16 = end.parse().map_err(|_| invalid())?;
                if start == 0 || start > end {
                    return Err(invalid());
                }
                allowed.push(start..=end);
            }
        }
        let port = Self {
            ip: addr.ip(),
            allowed,
            socket: Arc::default(),
        };
        port.open(Some(addr.port()))?;
        Ok(port)
    }

    pub(crate) fn open(&self, port: Option<u16>) -> io::Result<()> {
        let mut socket = self.socket.lock().unwrap();
        if let Some(port) = port {
            if socket
                .as_ref()
                .is_some_and(|s| s.local_addr().is_ok_and(|addr| addr.port() == port))
            {
                return Ok(());
            }
            let bind = |port| TcpListener::bind(SocketAddr::new(self.ip, port));
            let listener = if self.allowed.is_empty() {
                bind(port)?
            } else if port == 0 {
                self.allowed
                    .iter()
                    .cloned()
                    .flatten()
                    .find_map(|p| bind(p).ok())
                    .ok_or(io::ErrorKind::AddrNotAvailable)?
            } else if self.allowed.iter().any(|range| range.contains(&port)) {
                bind(port)?
            } else {
                return Err(io::ErrorKind::PermissionDenied.into());
            };
            listener.set_nonblocking(true)?;
            *socket = Some(listener);
        } else {
            *socket = None;
        }
        Ok(())
    }

    pub(crate) fn local_addr(&self) -> io::Result<SocketAddr> {
        self.socket
            .lock()
            .unwrap()
            .as_ref()
            .ok_or(io::ErrorKind::NotConnected)?
            .local_addr()
    }

    pub(crate) fn accept(&self) -> io::Result<(TcpStream, SocketAddr)> {
        self.socket
            .lock()
            .unwrap()
            .as_ref()
            .ok_or(io::ErrorKind::WouldBlock)?
            .accept()
    }
}
