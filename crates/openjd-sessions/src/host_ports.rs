// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! One record of the port numbers in use on a Worker Host, shared by the
//! allocators of that host's Sessions (RFC 0014, Template Schemas §4.6.1).
//!
//! A daemon's `ports` are allocated by the runtime on `127.0.0.1`, and a
//! Service Session's (RFC 0009) by the scheduler. §4.6.1 asks the two to
//! allocate from one record of the numbers in use on the host, so that a
//! daemon is never given a number a Service Session holds, nor one a
//! Service Session of the same Job released while a Task may still hold
//! its old endpoint ("Service lifecycle" constraint 7). [`HostPorts`] is
//! that record: a caller that allocates Service ports records each number
//! with [`HostPorts::reserve`], and gives every [`Session`](crate::Session)
//! on the host the same record with
//! [`Session::with_host_ports`](crate::Session::with_host_ports). A
//! Session without one uses a record of its own.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, UdpSocket};
use std::sync::{Arc, Mutex};

use openjd_model::job::ServicePortProtocol;

/// How many free numbers the operating system may hand back that the record
/// already holds before allocation gives up.
const MAX_ALLOCATION_TRIES: usize = 64;

/// Who holds a recorded number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Holder {
    /// Recorded by the caller with [`HostPorts::reserve`].
    Reserved,
    /// Allocated to a daemon by a Session, until the Session exits its
    /// Environment.
    Daemon,
}

/// A shared record of the port numbers in use on one Worker Host, per
/// protocol. Cloning it shares the record.
///
/// ```
/// use openjd_model::job::ServicePortProtocol;
/// use openjd_sessions::HostPorts;
///
/// let ports = HostPorts::new();
/// assert!(ports.reserve(ServicePortProtocol::Tcp, 8080));
/// assert!(!ports.reserve(ServicePortProtocol::Tcp, 8080));
/// assert!(ports.contains(ServicePortProtocol::Tcp, 8080));
/// // TCP and UDP numbers are separate spaces.
/// assert!(!ports.contains(ServicePortProtocol::Udp, 8080));
/// ```
#[derive(Debug, Clone, Default)]
pub struct HostPorts {
    in_use: Arc<Mutex<BTreeMap<(ServicePortProtocol, u16), Holder>>>,
}

impl HostPorts {
    /// An empty record.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<(ServicePortProtocol, u16), Holder>> {
        // The map has no invariant across entries, so a poisoned lock is
        // recovered.
        self.in_use.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Record `port` as in use, for a number the caller allocated, such as a
    /// Service Session's. No daemon is given a recorded number. A reserved
    /// number stays recorded until [`release`](Self::release). Returns
    /// `false`, and changes nothing, when the number is already recorded.
    pub fn reserve(&self, protocol: ServicePortProtocol, port: u16) -> bool {
        use std::collections::btree_map::Entry;
        match self.lock().entry((protocol, port)) {
            Entry::Occupied(_) => false,
            Entry::Vacant(v) => {
                v.insert(Holder::Reserved);
                true
            }
        }
    }

    /// Whether `port` is recorded, by [`reserve`](Self::reserve) or as a
    /// daemon's.
    #[must_use]
    pub fn contains(&self, protocol: ServicePortProtocol, port: u16) -> bool {
        self.lock().contains_key(&(protocol, port))
    }

    /// Remove `port` from the record. A number that is not recorded is
    /// ignored.
    pub fn release(&self, protocol: ServicePortProtocol, port: u16) {
        self.lock().remove(&(protocol, port));
    }

    /// Allocate a number for a daemon's port on `127.0.0.1`: one the
    /// operating system reports free for `protocol`, by binding a socket
    /// to port 0, and that the record does not hold. The number is recorded
    /// as the daemon's until [`release`](Self::release). The socket is
    /// closed at once, since the daemon binds the number next, so another
    /// process may take it in between; Template Schemas §4.6 item 4's
    /// re-entry recovers from that.
    pub(crate) fn allocate_loopback(&self, protocol: ServicePortProtocol) -> std::io::Result<u16> {
        self.allocate_with(protocol, &mut |protocol| bind_free_loopback(protocol))
    }

    /// [`allocate_loopback`](Self::allocate_loopback) with `bind` in place
    /// of the loopback bind.
    fn allocate_with(
        &self,
        protocol: ServicePortProtocol,
        bind: &mut dyn FnMut(ServicePortProtocol) -> std::io::Result<u16>,
    ) -> std::io::Result<u16> {
        for _ in 0..MAX_ALLOCATION_TRIES {
            let candidate = bind(protocol)?;
            use std::collections::btree_map::Entry;
            if let Entry::Vacant(v) = self.lock().entry((protocol, candidate)) {
                v.insert(Holder::Daemon);
                return Ok(candidate);
            }
        }
        Err(std::io::Error::other(format!(
            "the operating system offered {MAX_ALLOCATION_TRIES} free {protocol} ports on \
             127.0.0.1 that are all already in use on this host"
        )))
    }
}

/// Bind `127.0.0.1:0` with a socket of `protocol` and return the number the
/// operating system chose. The socket is closed on return.
fn bind_free_loopback(protocol: ServicePortProtocol) -> std::io::Result<u16> {
    let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0);
    match protocol {
        ServicePortProtocol::Tcp => Ok(TcpListener::bind(addr)?.local_addr()?.port()),
        ServicePortProtocol::Udp => Ok(UdpSocket::bind(addr)?.local_addr()?.port()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocation_skips_recorded_numbers_and_records_its_own() {
        let ports = HostPorts::new();
        assert!(ports.reserve(ServicePortProtocol::Tcp, 1000));
        let mut offers = vec![1000, 1000, 1001].into_iter();
        let got = ports
            .allocate_with(ServicePortProtocol::Tcp, &mut |_| {
                Ok(offers.next().unwrap())
            })
            .unwrap();
        assert_eq!(got, 1001);
        assert!(ports.contains(ServicePortProtocol::Tcp, 1001));
        // A daemon's number is not reserved again.
        assert!(!ports.reserve(ServicePortProtocol::Tcp, 1001));
        ports.release(ServicePortProtocol::Tcp, 1001);
        assert!(!ports.contains(ServicePortProtocol::Tcp, 1001));
    }

    #[test]
    fn allocation_gives_up_after_the_try_limit() {
        let ports = HostPorts::new();
        assert!(ports.reserve(ServicePortProtocol::Udp, 7));
        let mut calls = 0;
        let err = ports
            .allocate_with(ServicePortProtocol::Udp, &mut |_| {
                calls += 1;
                Ok(7)
            })
            .unwrap_err();
        assert_eq!(calls, MAX_ALLOCATION_TRIES);
        assert_eq!(
            err.to_string(),
            "the operating system offered 64 free UDP ports on 127.0.0.1 that are all already \
             in use on this host"
        );
    }

    #[test]
    fn a_bind_error_is_returned() {
        let ports = HostPorts::new();
        let err = ports
            .allocate_with(ServicePortProtocol::Tcp, &mut |_| {
                Err(std::io::Error::other("no loopback"))
            })
            .unwrap_err();
        assert_eq!(err.to_string(), "no loopback");
    }

    #[test]
    fn loopback_allocation_binds_each_protocol() {
        let ports = HostPorts::new();
        for protocol in [ServicePortProtocol::Tcp, ServicePortProtocol::Udp] {
            let port = ports.allocate_loopback(protocol).unwrap();
            assert_ne!(port, 0);
            assert!(ports.contains(protocol, port));
        }
    }
}
