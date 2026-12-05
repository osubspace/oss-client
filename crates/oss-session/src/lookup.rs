//! Name lookups away from the caller's thread.
//!
//! Turning a host name into an address asks the system's resolver, which can take
//! seconds when the network is down or the resolver is slow, and a caller on the
//! game's thread would hold the window for all of it. [`Lookup`] does it on a short
//! thread of its own and is asked each frame whether the answer has come.

use std::io::ErrorKind;
use std::net::{SocketAddr, ToSocketAddrs};
use std::sync::mpsc::{Receiver, TryRecvError, channel};

/// A "host:port" being turned into an address.
pub struct Lookup {
    state: State,
}

enum State {
    /// Known without asking the resolver, or already collected.
    Ready(Option<std::io::Result<SocketAddr>>),
    /// The resolver's answer, on its way from a thread of its own.
    Waiting(Receiver<std::io::Result<SocketAddr>>),
}

impl Lookup {
    /// Starts finding `server` ("host:port"). An address written out in full, or
    /// one that cannot be a host and a port at all, is settled here and then;
    /// only a name goes to the resolver, on a thread of its own. `not_found` is
    /// the error when the resolver knows the name but gives no address.
    pub fn start(server: &str, not_found: &'static str) -> Self {
        let state = if let Ok(addr) = server.parse::<SocketAddr>() {
            State::Ready(Some(Ok(addr)))
        } else if is_host_and_port(server) {
            let (tx, rx) = channel();
            let name = server.to_owned();
            let spawned = std::thread::Builder::new()
                .name("lookup".into())
                .spawn(move || {
                    let _ = tx.send(resolve(&name, not_found));
                });
            match spawned {
                Ok(_) => State::Waiting(rx),
                // No thread to be had: ask here, as before.
                Err(_) => State::Ready(Some(resolve(server, not_found))),
            }
        } else {
            // Not "host:port": the standard library refuses it without asking
            // anyone, with its own words for why.
            State::Ready(Some(resolve(server, not_found)))
        };
        Self { state }
    }

    /// The address, or why there is none, once known; `None` while the resolver
    /// is still working. Gives the answer once.
    pub fn poll(&mut self) -> Option<std::io::Result<SocketAddr>> {
        match &mut self.state {
            State::Ready(answer) => answer.take(),
            State::Waiting(rx) => match rx.try_recv() {
                Ok(answer) => {
                    self.state = State::Ready(None);
                    Some(answer)
                }
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => {
                    self.state = State::Ready(None);
                    Some(Err(std::io::Error::other(
                        "the lookup stopped without an answer",
                    )))
                }
            },
        }
    }
}

/// Whether `server` has the shape "host:port", with a port that is a number.
fn is_host_and_port(server: &str) -> bool {
    server
        .rsplit_once(':')
        .is_some_and(|(_, port)| port.parse::<u16>().is_ok())
}

/// The first address the resolver gives for `server`.
fn resolve(server: &str, not_found: &'static str) -> std::io::Result<SocketAddr> {
    server
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| std::io::Error::new(ErrorKind::NotFound, not_found))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait(mut l: Lookup) -> std::io::Result<SocketAddr> {
        let started = std::time::Instant::now();
        loop {
            if let Some(answer) = l.poll() {
                assert!(l.poll().is_none(), "the answer is given once");
                return answer;
            }
            assert!(started.elapsed().as_secs() < 30, "no answer");
            std::thread::yield_now();
        }
    }

    /// An address written out needs nobody, and is there at once.
    #[test]
    fn an_address_is_known_at_once() {
        let mut l = Lookup::start("127.0.0.1:5000", "none");
        assert_eq!(
            l.poll().unwrap().unwrap(),
            "127.0.0.1:5000".parse().unwrap()
        );
        let mut l = Lookup::start("[::1]:5000", "none");
        assert_eq!(l.poll().unwrap().unwrap(), "[::1]:5000".parse().unwrap());
    }

    /// Something that is not a host and a port is refused at once, in the
    /// standard library's own words, as it was before the lookup moved.
    #[test]
    fn what_cannot_be_an_address_is_refused_at_once() {
        for bad in ["nowhere", "nowhere:", "host:port", "host:70000"] {
            let mut l = Lookup::start(bad, "none");
            let answer = l.poll().expect("settled at once");
            let before = resolve(bad, "none");
            assert_eq!(
                answer.unwrap_err().to_string(),
                before.unwrap_err().to_string(),
                "{bad}"
            );
        }
    }

    /// A name goes to the resolver on another thread and comes back.
    #[test]
    fn a_name_is_looked_up_elsewhere() {
        let addr = wait(Lookup::start("localhost:5000", "none")).unwrap();
        assert!(addr.ip().is_loopback(), "{addr}");
        assert_eq!(addr.port(), 5000);
    }
}
