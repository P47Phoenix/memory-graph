//! Loopback ports for tests that run beside many others (#489): an address
//! that stays dead for a whole test ([`DeadAddr`]), and connects that ride
//! out a busy machine's port table and nothing else ([`connect`],
//! [`tcp_connect`]).
use std::future::Future;
use std::io;
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;
use tonic::transport::{Channel, Endpoint, Error};

/// A loopback address where every connect is refused for as long as this
/// lives: the port is bound but never listened on, so no other test (or
/// process) is given it. A port that was bound and closed is anybody's.
///
/// Its `Display` is `127.0.0.1:<port>`. Keep it in a named variable for the
/// whole test.
#[must_use = "the address is only reserved while this is held"]
pub struct DeadAddr {
    pub(super) addr: SocketAddr,
    _held: tokio::net::TcpSocket,
}

impl DeadAddr {
    pub fn reserve() -> Self {
        // std has no socket that is bound without listening; tokio's needs
        // no runtime until it connects or listens.
        let s = tokio::net::TcpSocket::new_v4().expect("a socket");
        s.bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .expect("bind a loopback port");
        DeadAddr {
            addr: s.local_addr().expect("the bound address"),
            _held: s,
        }
    }

    /// Keep `addr`, which a server of this test just stopped listening on.
    /// `None`, with a note on stderr, if that fails (something else has it
    /// already).
    pub fn hold(addr: SocketAddr) -> Option<Self> {
        Self::try_hold(addr)
            .inspect_err(|e| eprintln!("note: the stopped server's {addr} is not held: {e}"))
            .ok()
    }

    fn try_hold(addr: SocketAddr) -> io::Result<Self> {
        let s = tokio::net::TcpSocket::new_v4()?;
        // Off Windows, connections the server closed (`TIME_WAIT`) would
        // make this bind fail. Only this one: with the option still on, the
        // port could be bound again beside it.
        #[cfg(not(windows))]
        s.set_reuseaddr(true)?;
        s.bind(addr)?;
        #[cfg(not(windows))]
        s.set_reuseaddr(false)?;
        Ok(DeadAddr { addr, _held: s })
    }
}

impl std::fmt::Display for DeadAddr {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.addr.fmt(f)
    }
}

/// How often a connect that found its local port busy is tried again, and
/// the pause between two tries (each try gets another port).
const BUSY_PORT_RETRIES: u32 = 50;
const BUSY_PORT_PAUSE: Duration = Duration::from_millis(20);

/// Whether a connect failed only because the local port the OS picked for
/// it is still taken for this address, by an older connection in
/// `TIME_WAIT`: Windows error 10048 (`AddrInUse`). Says nothing about the
/// server, unlike a refused connect, a timeout or a TLS failure.
fn local_port_busy(e: &(dyn std::error::Error + 'static)) -> bool {
    has_io_kind(e, io::ErrorKind::AddrInUse)
}

/// Whether an `io::Error` of `kind` is `e` or in its chain of causes.
fn has_io_kind(e: &(dyn std::error::Error + 'static), kind: io::ErrorKind) -> bool {
    std::iter::successors(Some(e), |e| e.source())
        .filter_map(|e| e.downcast_ref::<io::Error>())
        .any(|e| e.kind() == kind)
}

async fn retry_busy_port<T, E, F>(mut attempt: impl FnMut() -> F) -> Result<T, E>
where
    E: std::error::Error + 'static,
    F: Future<Output = Result<T, E>>,
{
    for _ in 0..BUSY_PORT_RETRIES {
        #[cfg(test)]
        if tests::pretend_busy() {
            continue;
        }
        match attempt().await {
            Err(e) if local_port_busy(&e) => tokio::time::sleep(BUSY_PORT_PAUSE).await,
            r => return r,
        }
    }
    attempt().await
}

/// Connect to `ep`. Tries again (for about a second) only when the local
/// port was busy; every other failure is returned at once.
pub async fn try_connect(ep: &Endpoint) -> Result<Channel, Error> {
    retry_busy_port(|| ep.connect()).await
}

/// [`try_connect`] to a running server's `url`. Panics if it fails.
pub async fn connect(url: impl Into<String>) -> Channel {
    let ep = Endpoint::from_shared(url.into()).expect("a URL");
    try_connect(&ep)
        .await
        .unwrap_or_else(|e| panic!("connect to {}: {e:?}", ep.uri()))
}

/// A plain TCP connection to `addr`, with [`try_connect`]'s retry rule.
pub fn tcp_connect(addr: SocketAddr) -> io::Result<TcpStream> {
    tcp_retry(|| TcpStream::connect(addr))
}

/// [`tcp_connect`], with a limit on each try.
pub fn tcp_connect_timeout(addr: SocketAddr, timeout: Duration) -> io::Result<TcpStream> {
    tcp_retry(|| TcpStream::connect_timeout(&addr, timeout))
}

fn tcp_retry(attempt: impl Fn() -> io::Result<TcpStream>) -> io::Result<TcpStream> {
    for _ in 0..BUSY_PORT_RETRIES {
        #[cfg(test)]
        if tests::pretend_busy() {
            continue;
        }
        match attempt() {
            Err(e) if local_port_busy(&e) => std::thread::sleep(BUSY_PORT_PAUSE),
            r => return r,
        }
    }
    attempt()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        /// How many tries on this thread still find their local port busy.
        static BUSY: Cell<u32> = const { Cell::new(0) };
    }

    pub(super) fn pretend_busy() -> bool {
        let left = BUSY.get();
        BUSY.set(left.saturating_sub(1));
        left > 0
    }

    /// Every way to connect goes through the retry.
    #[test]
    fn each_connect_tries_again_while_the_local_port_is_busy() {
        let d = tempfile::tempdir().unwrap();
        let s = crate::testing::TestServer::start(&d.path().join("g.redb"), vec![]);
        let url = format!("http://{}", s.endpoint());
        let check = |what: &str, connect: &dyn Fn()| {
            BUSY.set(3);
            connect();
            assert_eq!(BUSY.get(), 0, "{what} connects only once");
        };
        let ep = Endpoint::from_shared(url.clone()).unwrap();
        check("try_connect", &|| drop(run(try_connect(&ep)).unwrap()));
        check("connect", &|| drop(run(connect(url.as_str()))));
        check("tcp_connect", &|| drop(tcp_connect(s.addr()).unwrap()));
        check("tcp_connect_timeout", &|| {
            drop(tcp_connect_timeout(s.addr(), Duration::from_secs(10)).unwrap())
        });
    }

    fn run<T>(f: impl Future<Output = T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    #[test]
    fn a_dead_address_refuses_connects_and_is_not_given_away() {
        let dead = DeadAddr::reserve();
        let e = tcp_connect(dead.addr).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ConnectionRefused, "{e:?}");
        let e = std::net::TcpListener::bind(dead.addr).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AddrInUse, "{e:?}");
    }

    /// Also right after the server closed a connection of its own accord.
    #[test]
    fn a_stopped_servers_address_can_be_held_and_used_again() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = l.local_addr().unwrap();
        let mut client = tcp_connect(addr).unwrap();
        drop(l.accept().unwrap());
        assert_eq!(io::Read::read(&mut client, &mut [0]).unwrap(), 0);
        drop((client, l));
        let held = DeadAddr::hold(addr).expect("the port is free");
        assert!(DeadAddr::hold(addr).is_none());
        let e = tcp_connect(addr).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::ConnectionRefused, "{e:?}");
        let e = std::net::TcpListener::bind(addr).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AddrInUse, "{e:?}");
        drop(held);
        std::net::TcpListener::bind(addr).unwrap();
    }

    fn assert_held(addr: SocketAddr) {
        match std::net::TcpListener::bind(addr) {
            Err(e) => assert_eq!(e.kind(), io::ErrorKind::AddrInUse, "{e:?}"),
            Ok(_) => panic!("{addr} is free for another test to take"),
        }
    }

    #[test]
    fn a_stopped_test_server_holds_its_port() {
        let d = tempfile::tempdir().unwrap();
        let mut s = crate::testing::TestServer::start(&d.path().join("g.redb"), vec![]);
        let addr = s.addr();
        s.stop();
        assert_held(addr);
        s.restart();
        assert_eq!(s.addr(), addr);
        s.kill();
        assert_held(addr);
    }

    #[test]
    fn a_stopped_testbed_node_holds_its_port() {
        let mut tb = crate::testing::ClusterTestbed::new(1, vec![]);
        let node = tb.node_mut(1);
        let old = node.addr();
        node.stop();
        assert_held(old);
        node.restart();
        assert_eq!(node.addr(), old);
        node.kill();
        assert_held(old);
        // Moved: a start that is refused gives up neither address.
        let new = DeadAddr::reserve();
        let to = new.addr;
        node.listen_at(new);
        assert_held(to);
        node.config_mut().advertise = Some(to.to_string());
        node.try_restart().unwrap_err();
        assert_held(to);
        assert_held(old);
        node.release_addrs();
        std::net::TcpListener::bind(old).unwrap();
    }

    #[test]
    fn a_stopped_collector_holds_its_port() {
        let mut c = crate::testing::FakeCollector::start();
        let addr = c.endpoint().replace("http://", "").parse().unwrap();
        c.stop();
        assert_held(addr);
        c.restart();
        tcp_connect(addr).unwrap();
    }

    /// Through tonic's error, whose chain must reach the `io::Error`.
    #[test]
    fn a_server_that_does_not_listen_is_reported_at_the_first_try() {
        let dead = DeadAddr::reserve();
        let ep = Endpoint::from_shared(format!("http://{dead}")).unwrap();
        let tries = Cell::new(0);
        let e = run(retry_busy_port(|| {
            tries.set(tries.get() + 1);
            ep.connect()
        }))
        .unwrap_err();
        assert_eq!(tries.get(), 1, "{e:?}");
        assert!(has_io_kind(&e, io::ErrorKind::ConnectionRefused), "{e:?}");
    }

    #[test]
    fn a_busy_local_port_is_tried_again_but_not_forever() {
        let tries = Cell::new(0);
        let busy_until = |n: u32| {
            tries.set(0);
            run(retry_busy_port(|| {
                tries.set(tries.get() + 1);
                let r = if tries.get() < n {
                    Err(io::Error::from(io::ErrorKind::AddrInUse))
                } else {
                    Ok(())
                };
                std::future::ready(r)
            }))
        };
        busy_until(3).unwrap();
        assert_eq!(tries.get(), 3);
        let e = busy_until(u32::MAX).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::AddrInUse);
        assert_eq!(tries.get(), BUSY_PORT_RETRIES + 1);
        #[cfg(windows)]
        assert!(local_port_busy(&io::Error::from_raw_os_error(10048)));
    }
}
