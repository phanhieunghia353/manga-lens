//! Loopback ports for the fake workers of one test process.
//!
//! Asking the OS for port 0 and closing the socket again lets it hand the same
//! port to the next request, so two tests running at once (or two workers of
//! one test) could be given one port, and the second launch found it busy.
//! Each port here is given out at most once per process.

use std::collections::BTreeSet;
use std::net::{Ipv4Addr, SocketAddr, TcpListener};
use std::sync::{Mutex, PoisonError};

static GIVEN: Mutex<BTreeSet<u16>> = Mutex::new(BTreeSet::new());

/// A loopback port no other caller in this process has been given, for a
/// worker to listen on.
pub fn free_port() -> u16 {
    held_port().local_addr().unwrap().port()
}

/// A listener on a port no other caller in this process has been given: a port
/// "another program" holds, which no worker of another test was promised.
pub fn held_port() -> TcpListener {
    let mut given = GIVEN.lock().unwrap_or_else(PoisonError::into_inner);
    // Every candidate stays bound until a new port turns up, so the OS cannot
    // offer the same one again inside this loop.
    let mut held = Vec::new();
    let fresh = (0..1000).find_map(|_| {
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
        if given.insert(listener.local_addr().unwrap().port()) {
            return Some(listener);
        }
        held.push(listener);
        None
    });
    // None only if the OS offered 1000 ports this process had already used.
    fresh.unwrap()
}
