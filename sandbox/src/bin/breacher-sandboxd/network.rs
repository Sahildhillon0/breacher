//! The sandbox's side of the network proxy: `127.0.0.1:3128`, forwarded to the host's proxy
//! through the Unix socket mounted at `/run/breacher/proxy.sock`.
//!
//! The port is bound at start-up, so no command can take it first; while the network is off,
//! connections to it are closed at once and commands get no proxy variables, as before Stage 6.
//! Services and language servers get them always: they outlive a change of policy, and a program
//! can't be given variables once it runs.
//! Each forwarded connection starts with `job <who>`: the job of the process that connected,
//! found through `/proc` (its socket's inode, the process holding it, its nearest supervisor).

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::io::AsyncWriteExt;
use tokio::net::{TcpSocket, TcpStream, UnixStream};
use tokio::sync::Semaphore;

use crate::jobs::Supervisors;

/// Where commands find the proxy.
pub(crate) const PROXY: &str = "127.0.0.1:3128";
/// The host proxy's socket, as mounted inside.
const SOCKET: &str = "/run/breacher/proxy.sock";
/// The most connections forwarded at once, as many as the host proxy serves. Each holds two of
/// the daemon's descriptors; the next ones wait to be accepted.
const MAX_FORWARDS: usize = 256;
/// How many connections may wait to be accepted. The default (128) is less than one command can
/// open, and a connection that finds the queue full hangs in `connect` instead of waiting in it.
const BACKLOG: u32 = 1024;
/// How long to wait after a failed accept (out of descriptors), instead of trying on at full speed.
const ACCEPT_PAUSE: Duration = Duration::from_millis(50);
/// How long a client may keep its side open once the host proxy has closed the connection, as on
/// the host: an idle client can't hold a place for good.
const AFTER_UPSTREAM: Duration = Duration::from_secs(5);

/// The variables that send commands' traffic to the proxy: the usual ones in both cases, and
/// npm's own (it reads its config, not always these).
pub(crate) fn env() -> Vec<(String, String)> {
    let url = format!("http://{PROXY}");
    let mut env = Vec::new();
    for name in ["HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "npm_config_proxy", "npm_config_https_proxy"] {
        env.push((name.to_string(), url.clone()));
        env.push((name.to_ascii_lowercase(), url.clone()));
    }
    for name in ["NO_PROXY", "no_proxy"] {
        env.push((name.to_string(), "localhost,127.0.0.1,::1".to_string()));
    }
    env.sort();
    env.dedup();
    env
}

/// Forwards `127.0.0.1:3128` to the host proxy while `on`.
pub(crate) struct Forwarder {
    on: Arc<AtomicBool>,
}

impl Forwarder {
    /// Binds the port now (off until [`Forwarder::set`]).
    pub(crate) async fn start(supervisors: Supervisors, on: bool) -> std::io::Result<Self> {
        let socket = TcpSocket::new_v4()?;
        socket.set_reuseaddr(true)?;
        socket.bind(PROXY.parse().map_err(std::io::Error::other)?)?;
        let listener = socket.listen(BACKLOG)?;
        let on = Arc::new(AtomicBool::new(on));
        let accepting = Arc::clone(&on);
        let places = Arc::new(Semaphore::new(MAX_FORWARDS));
        tokio::spawn(async move {
            loop {
                // A place first: a connection accepted without one would hold its descriptor.
                let Ok(place) = Arc::clone(&places).acquire_owned().await else { return };
                let Ok((stream, peer)) = listener.accept().await else {
                    tokio::time::sleep(ACCEPT_PAUSE).await;
                    continue;
                };
                if accepting.load(Ordering::Relaxed) {
                    let supervisors = supervisors.clone();
                    tokio::spawn(async move {
                        forward(stream, peer, supervisors).await;
                        drop(place);
                    });
                }
                // Off: dropped, so the connection closes at once.
            }
        });
        Ok(Self { on })
    }

    pub(crate) fn set(&self, on: bool) {
        self.on.store(on, Ordering::Relaxed);
    }

    pub(crate) fn is_on(&self) -> bool {
        self.on.load(Ordering::Relaxed)
    }
}

async fn forward(mut stream: TcpStream, peer: SocketAddr, supervisors: Supervisors) {
    let owner = attribute(peer.port(), &supervisors).unwrap_or_else(|| "-".to_string());
    let Ok(mut upstream) = UnixStream::connect(SOCKET).await else { return };
    if upstream.write_all(format!("job {owner}\n").as_bytes()).await.is_err() {
        return;
    }
    let (mut from_client, mut to_client) = stream.split();
    let (mut from_proxy, mut to_proxy) = upstream.split();
    let up = async {
        let _ = tokio::io::copy(&mut from_client, &mut to_proxy).await;
        let _ = to_proxy.shutdown().await;
    };
    let down = async {
        let _ = tokio::io::copy(&mut from_proxy, &mut to_client).await;
        let _ = to_client.shutdown().await;
    };
    tokio::pin!(up, down);
    tokio::select! {
        () = &mut up => down.await,
        () = &mut down => {
            let _ = tokio::time::timeout(AFTER_UPSTREAM, up).await;
        }
    }
}

/// The job of the process whose socket has local port `port` and talks to the proxy.
fn attribute(port: u16, supervisors: &Supervisors) -> Option<String> {
    let inode = socket_inode(port)?;
    let target = format!("socket:[{inode}]");
    let me = rustix::process::getpid().as_raw_nonzero().get();
    for entry in std::fs::read_dir("/proc").ok()?.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else { continue };
        if pid == me {
            continue;
        }
        let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else { continue };
        let holds =
            fds.flatten().any(|fd| std::fs::read_link(fd.path()).is_ok_and(|link| link.as_os_str() == target.as_str()));
        if holds {
            return supervisors.owner_of(pid);
        }
    }
    None
}

/// The inode of the client socket `127.0.0.1:port` → the proxy port. A client with an IPv6 socket
/// for both families (.NET, Java) connects to `::ffff:127.0.0.1` and is in the second table, which
/// a kernel without IPv6 doesn't have.
fn socket_inode(port: u16) -> Option<u64> {
    ["/proc/self/net/tcp", "/proc/self/net/tcp6"]
        .iter()
        .find_map(|table| inode_in(&std::fs::read_to_string(table).ok()?, port))
}

/// The inode of the socket from local port `port` to the proxy port, in a `/proc/net/tcp` table.
fn inode_in(table: &str, port: u16) -> Option<u64> {
    let proxy_port = PROXY.rsplit_once(':').and_then(|(_, p)| p.parse::<u16>().ok())?;
    table.lines().skip(1).find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let port_of = |addr: &str| addr.rsplit_once(':').and_then(|(_, p)| u16::from_str_radix(p, 16).ok());
        let (local, remote, inode) = (fields.get(1)?, fields.get(2)?, fields.get(9)?);
        (port_of(local)? == port && port_of(remote)? == proxy_port).then(|| inode.parse().ok()).flatten()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_get_both_spellings_and_no_proxy_for_loopback() {
        let env = env();
        for name in ["HTTP_PROXY", "https_proxy", "ALL_PROXY", "npm_config_https_proxy"] {
            assert!(env.contains(&(name.to_string(), "http://127.0.0.1:3128".to_string())), "{name}");
        }
        assert!(env.contains(&("no_proxy".to_string(), "localhost,127.0.0.1,::1".to_string())));
    }

    #[test]
    fn a_client_is_found_in_the_ipv4_and_the_ipv6_table() {
        let header =
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n";
        // The daemon's end (3128 is local) comes first: only the client's end is wanted.
        let v4 = format!(
            "{header}   0: 0100007F:0C38 0100007F:9C40 01 00000000:00000000 00:00000000 00000000  1000        0 111 1\n   \
             1: 0100007F:9C40 0100007F:0C38 01 00000000:00000000 00:00000000 00000000  1000        0 222 1\n"
        );
        assert_eq!(inode_in(&v4, 40000), Some(222));
        assert_eq!(inode_in(&v4, 40001), None);
        // `::ffff:127.0.0.1`, as a dual-stack socket has it.
        let mapped = "0000000000000000FFFF00000100007F";
        let v6 = format!(
            "{header}   0: {mapped}:9C41 {mapped}:0C38 01 00000000:00000000 00:00000000 00000000  1000        0 333 1\n"
        );
        assert_eq!(inode_in(&v6, 40001), Some(333));
        assert_eq!(inode_in(header, 40001), None);
    }
}
