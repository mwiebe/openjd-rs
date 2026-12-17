// Copyright Amazon.com, Inc. or its affiliates. All Rights Reserved.
// Copyright by contributors to this project.
// SPDX-License-Identifier: (Apache-2.0 OR MIT)

//! Endpoint allocation for Services run by `openjd run` (How Jobs Are Run
//! "Service lifecycle" constraint 1 and "Services").
//!
//! This is the **local runner's** policy, not the specification's: `openjd
//! run` is the scheduler and the only host, so every Service is given the
//! loopback address to bind and is reached on it. For each declared port of a Service
//! the allocator picks a free port on `127.0.0.1` in the port's `protocol`
//! — a TCP port by binding a `TcpListener`, a UDP port by binding a
//! `UdpSocket` (or honors a `<ServicePort>.port` request the same way) —
//! and sets `bindAddress` and `connectAddress` both to `127.0.0.1`. A
//! distributed scheduler would choose differently (a wildcard
//! `bindAddress`, a routable hostname for `connectAddress`).
//!
//! Per Template Schemas §9.3, both addresses are *bare* addresses — a
//! hostname, an IPv4 literal, or an unbracketed IPv6 literal — never a
//! `host:port` string and never a bracketed IPv6 literal; templates join an
//! address and a port with `join_host_port`.
//!
//! The allocation table lives for the whole run so that two Services never
//! receive the same port number in one run, even when one of them has
//! already released it: a Task that resolved the old endpoint could
//! otherwise connect to the wrong Service. A port a Service *requested*
//! (`<ServicePort>.port`) is the one exception: a new Service Session of the
//! same Service asks for the same number again, and receives it (bound once
//! more to confirm it is free) — the number was always that Service's, so
//! no stale endpoint can point elsewhere. TCP and UDP numbers are separate
//! spaces (§9.3 item 3): the table is kept per protocol, so a TCP port and a
//! UDP port of the same number are independent allocations.
//!
//! Every number is also recorded in the run's [`HostPorts`], the record the
//! Task Sessions allocate their daemons' ports from (RFC 0014, Template
//! Schemas §4.6.1), so a daemon is never given a Service's number, held or
//! released; and a number a daemon holds is never given to a Service.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener, UdpSocket};

use openjd_model::job::service_symbols::{ServiceEndpoint, ServiceEndpoints};
use openjd_model::job::{Document, Service, ServicePortProtocol};
use openjd_sessions::HostPorts;

/// The loopback address every Service of a local run is given to bind
/// (`bindAddress`) and is reached at (`connectAddress`).
pub(super) const LOOPBACK: Ipv4Addr = Ipv4Addr::LOCALHOST;

/// The Service a port number was handed to: its document and name.
type Owner = (Document, String);

/// Allocates loopback TCP and UDP ports for the Services of one run.
#[derive(Debug, Default)]
pub(super) struct PortAllocator {
    /// Every port number handed out during the run, per protocol
    /// (`(protocol, port)`), and the Service that received it. A number is
    /// never handed out again — except a requested one, to the same Service
    /// in a new Session.
    allocated: BTreeMap<(ServicePortProtocol, u16), Owner>,
    /// The host's record, shared with the run's Task Sessions: every number
    /// in `allocated` is reserved in it, and the numbers it holds besides
    /// are daemons' (RFC 0014).
    host: HostPorts,
}

impl PortAllocator {
    /// An allocator that records its numbers in, and avoids the daemons'
    /// numbers of, `host`.
    pub(super) fn with_host_ports(host: HostPorts) -> Self {
        Self {
            allocated: BTreeMap::new(),
            host,
        }
    }

    /// Allocate an endpoint for every declared port of `service`, in
    /// declaration order.
    ///
    /// A port entry with a requested `port` is bound once, in its
    /// `protocol`, to confirm it is available; one without is assigned a
    /// free port by binding `127.0.0.1:0` with a socket of that protocol.
    /// The socket is closed immediately — the Service's own process binds
    /// it next — so another process could in principle take the port in
    /// between; RFC 0009 treats that as an instance failure (`onRun` exits
    /// before READY) that a new Service Session, with new ports, recovers
    /// from.
    ///
    /// # Errors
    ///
    /// A requested port that is already allocated, in the same protocol, to
    /// another Service of this run, or that cannot be bound on the loopback
    /// interface. Both are *start failures* of the Service (How Jobs Are
    /// Run "Service failure and restart").
    pub(super) fn allocate(&mut self, service: &Service) -> Result<ServiceEndpoints, String> {
        self.allocate_with(service, &mut bind_loopback)
    }

    /// [`allocate`](Self::allocate) with `bind` in place of the loopback
    /// bind: `bind(protocol, port)` confirms a requested `port`, or picks a
    /// free one for `0`, and returns the bound number.
    fn allocate_with(
        &mut self,
        service: &Service,
        bind: &mut dyn FnMut(ServicePortProtocol, u16) -> std::io::Result<u16>,
    ) -> Result<ServiceEndpoints, String> {
        let owner: Owner = (service.document.clone(), service.name.clone());
        let mut ports = Vec::with_capacity(service.ports.len());
        // Allocate into a local set first so a failure part-way through
        // does not leave the earlier ports of this Service marked as taken.
        let mut taken: Vec<(ServicePortProtocol, u16)> = Vec::new();
        // The numbers this call recorded in the host's record, released
        // again if it fails part-way. A number is recorded the moment it is
        // chosen, so a daemon allocating at the same time cannot be given it
        // too.
        let mut recorded: Vec<(ServicePortProtocol, u16)> = Vec::new();
        let result =
            self.allocate_ports(service, &owner, bind, &mut taken, &mut recorded, &mut ports);
        if let Err(e) = result {
            for (protocol, port) in recorded {
                self.host.release(protocol, port);
            }
            return Err(e);
        }
        self.allocated
            .extend(taken.into_iter().map(|k| (k, owner.clone())));
        Ok(ServiceEndpoints::new(service.name.clone(), ports))
    }

    /// The loop of [`allocate_with`](Self::allocate_with): choose a number
    /// for each declared port of `service`, push it to `taken` and its
    /// endpoint to `ports`, and push to `recorded` each number newly recorded
    /// in the host's record.
    fn allocate_ports(
        &self,
        service: &Service,
        owner: &Owner,
        bind: &mut dyn FnMut(ServicePortProtocol, u16) -> std::io::Result<u16>,
        taken: &mut Vec<(ServicePortProtocol, u16)>,
        recorded: &mut Vec<(ServicePortProtocol, u16)>,
        ports: &mut Vec<(String, ServiceEndpoint)>,
    ) -> Result<(), String> {
        for declared in &service.ports {
            let protocol = declared.protocol;
            // A number a daemon holds is in the host's record, so
            // recording it below fails and another is tried.
            let is_used = |port: u16, taken: &[(ServicePortProtocol, u16)]| {
                self.allocated.contains_key(&(protocol, port)) || taken.contains(&(protocol, port))
            };
            let port = match declared.port {
                Some(requested) => {
                    // A number this Service received before (an earlier
                    // Session of it) is its own to request again.
                    let previous = self.allocated.get(&(protocol, requested));
                    let other_owner = previous.is_some_and(|o| o != owner);
                    if other_owner || taken.contains(&(protocol, requested)) {
                        return Err(format!(
                            "Service '{}' port '{}' requests {protocol} port {requested}, which is \
                             already allocated to another Service of this run",
                            service.name, declared.name
                        ));
                    }
                    if previous.is_none() {
                        if !self.host.reserve(protocol, requested) {
                            return Err(format!(
                                "Service '{}' port '{}' requests {protocol} port {requested}, \
                                 which a daemon of this run holds",
                                service.name, declared.name
                            ));
                        }
                        recorded.push((protocol, requested));
                    }
                    bind(protocol, requested).map_err(|e| {
                        format!(
                            "Service '{}' port '{}' requests {protocol} port {requested}, which is \
                             not available on {LOOPBACK}: {e}",
                            service.name, declared.name
                        )
                    })?
                }
                None => {
                    let mut bind_free = || {
                        bind(protocol, 0).map_err(|e| {
                            format!(
                                "Service '{}' port '{}': failed to allocate a free {protocol} port \
                                 on {LOOPBACK}: {e}",
                                service.name, declared.name
                            )
                        })
                    };
                    let mut candidate = bind_free()?;
                    // The OS hands out ephemeral ports it believes free; it
                    // may return one this run already allocated and
                    // released, or one a daemon has just been given. Try
                    // again until the number is new and recorded.
                    let mut tries = 0;
                    while is_used(candidate, taken) || !self.host.reserve(protocol, candidate) {
                        tries += 1;
                        if tries > 64 {
                            return Err(format!(
                                "Service '{}' port '{}': could not find a free {protocol} port on \
                                 {LOOPBACK} not yet used by this run",
                                service.name, declared.name
                            ));
                        }
                        candidate = bind_free()?;
                    }
                    recorded.push((protocol, candidate));
                    candidate
                }
            };
            taken.push((protocol, port));
            ports.push((
                declared.name.clone(),
                ServiceEndpoint {
                    port,
                    protocol,
                    bind_address: LOOPBACK.to_string(),
                    connect_address: LOOPBACK.to_string(),
                },
            ));
        }
        Ok(())
    }

    /// Before any Service starts: check the requested ports of `services`
    /// (the Services the selection may start) for two that pin the same
    /// `(protocol, port)` number, and reserve every pinned number for its
    /// owner. The allocation table lives for the whole run, so two Services
    /// pinning one number can never both start, whatever their scopes. A
    /// pinned port the scheduler cannot provide on the chosen host is a
    /// start failure, where relocation to another host may succeed (Template
    /// Schemas §9.3 item 2); the single-host runner has no other host, knows
    /// both pins up front, and fails before launching either. The error is
    /// the one [`allocate`](Self::allocate) would raise for the second of
    /// them, plus the holder. The reservation means a free port
    /// handed to an earlier-starting Service never takes a number a later one
    /// has pinned (which would read, wrongly, as a pin collision). Nothing is
    /// reserved when the check fails.
    pub(super) fn reserve_requested(&mut self, services: &[Service]) -> Result<(), String> {
        let mut requested: BTreeMap<(ServicePortProtocol, u16), (Owner, String)> = BTreeMap::new();
        for service in services {
            let owner: Owner = (service.document.clone(), service.name.clone());
            // An external Service is named with its document, as everywhere.
            let label = |port_name: &str| {
                format!(
                    "Service '{}'{} port '{port_name}'",
                    service.name,
                    super::services::origin_suffix(&service.document)
                )
            };
            for declared in &service.ports {
                let Some(port) = declared.port else {
                    continue;
                };
                let protocol = declared.protocol;
                if let Some((_, holder)) = requested.get(&(protocol, port)) {
                    return Err(format!(
                        "{} requests {protocol} port {port}, which is already allocated to \
                         another Service of this run ({holder})",
                        label(&declared.name)
                    ));
                }
                requested.insert((protocol, port), (owner.clone(), label(&declared.name)));
            }
        }
        // This runs before any Session of the run, so no daemon holds a
        // number yet and every pin is recorded; a pin the record already
        // holds, from an earlier call, is this run's own.
        for (key, (owner, _)) in requested {
            let _newly_recorded = self.host.reserve(key.0, key.1);
            self.allocated.entry(key).or_insert(owner);
        }
        Ok(())
    }
}

/// Bind `127.0.0.1:port` (port 0 = any free port) with a socket of
/// `protocol`, return the bound port, and release the socket.
fn bind_loopback(protocol: ServicePortProtocol, port: u16) -> std::io::Result<u16> {
    let addr = SocketAddrV4::new(LOOPBACK, port);
    match protocol {
        ServicePortProtocol::Tcp => Ok(TcpListener::bind(addr)?.local_addr()?.port()),
        ServicePortProtocol::Udp => Ok(UdpSocket::bind(addr)?.local_addr()?.port()),
    }
}

/// `name → 127.0.0.1:port, …` for log lines, with `/udp` after a UDP
/// port's address so an operator can tell the protocol; a TCP port is
/// unsuffixed.
pub(super) fn describe_endpoints(endpoints: &ServiceEndpoints) -> String {
    endpoints
        .ports
        .iter()
        .map(|(name, e)| {
            let suffix = match e.protocol {
                ServicePortProtocol::Tcp => "",
                ServicePortProtocol::Udp => "/udp",
            };
            format!("{name} -> {}:{}{suffix}", e.connect_address, e.port)
        })
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use openjd_model::job::{
        Action, CompletedTasksPolicy, ServiceActions, ServiceHealthCheck, ServicePort,
        ServiceRestartPolicy, ServiceScript,
    };

    fn service(name: &str, ports: &[(&str, Option<u16>)]) -> Service {
        service_with_protocols(
            name,
            &ports
                .iter()
                .map(|(n, p)| (*n, *p, ServicePortProtocol::Tcp))
                .collect::<Vec<_>>(),
        )
    }

    fn service_with_protocols(
        name: &str,
        ports: &[(&str, Option<u16>, ServicePortProtocol)],
    ) -> Service {
        Service {
            name: name.into(),
            description: None,
            document: Default::default(),
            placement: Default::default(),
            scope: openjd_model::job::ServiceScope::AllSteps,
            dependencies: None,
            host_requirements: None,
            environment_parameters: None,
            environment_statuses: None,
            discarded_host_requirements: Vec::new(),
            ports: ports
                .iter()
                .map(|(n, p, protocol)| ServicePort {
                    name: (*n).into(),
                    port: *p,
                    protocol: *protocol,
                })
                .collect(),
            health_check: ServiceHealthCheck::Stdout {
                readiness_timeout_seconds: 1,
                health_interval_seconds: None,
                failure_threshold: 3,
            },
            restart_policy: ServiceRestartPolicy {
                max_restarts: 0,
                completed_tasks: Some(CompletedTasksPolicy::Rerun),
            },
            variables: None,
            script: ServiceScript {
                let_bindings: None,
                actions: ServiceActions {
                    on_enter: None,
                    on_run: Action {
                        command: openjd_expr::FormatString::new("x").unwrap(),
                        args: None,
                        timeout: None,
                        cancelation: None,
                    },
                    on_health_check: None,
                    on_exit: None,
                },
                embedded_files: None,
            },
            resolved_symtab: openjd_expr::SerializedSymbolTable::from_value(
                serde_json::Value::Array(Vec::new()),
            ),
        }
    }

    #[test]
    fn allocates_distinct_loopback_ports_in_declaration_order() {
        let mut alloc = PortAllocator::default();
        let a = alloc
            .allocate(&service("A", &[("main", None), ("metrics", None)]))
            .unwrap();
        let b = alloc.allocate(&service("B", &[("main", None)])).unwrap();
        assert_eq!(a.name, "A");
        assert_eq!(a.ports[0].0, "main");
        assert_eq!(a.ports[1].0, "metrics");
        let mut all: Vec<u16> = a
            .ports
            .iter()
            .chain(b.ports.iter())
            .map(|(_, e)| e.port)
            .collect();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), 3, "ports must be distinct within a run");
        for (_, e) in a.ports.iter().chain(b.ports.iter()) {
            assert_eq!(e.bind_address, "127.0.0.1");
            assert_eq!(e.connect_address, "127.0.0.1");
            assert_ne!(e.port, 0);
        }
    }

    #[test]
    fn honors_a_requested_port_and_rejects_a_duplicate_request() {
        let mut alloc = PortAllocator::default();
        let free = bind_loopback(ServicePortProtocol::Tcp, 0).unwrap();
        let a = alloc
            .allocate(&service("A", &[("main", Some(free))]))
            .unwrap();
        assert_eq!(a.ports[0].1.port, free);
        let err = alloc
            .allocate(&service("B", &[("main", Some(free))]))
            .unwrap_err();
        assert_eq!(
            err,
            format!(
                "Service 'B' port 'main' requests TCP port {free}, which is already allocated to \
                 another Service of this run"
            )
        );
    }

    /// A new Session of the same Service asks for its pinned number again
    /// and receives it; another Service still cannot.
    #[test]
    fn a_service_may_request_its_own_pinned_port_again() {
        let mut alloc = PortAllocator::default();
        let free = bind_loopback(ServicePortProtocol::Tcp, 0).unwrap();
        let svc = service("A", &[("main", Some(free))]);
        assert_eq!(alloc.allocate(&svc).unwrap().ports[0].1.port, free);
        assert_eq!(alloc.allocate(&svc).unwrap().ports[0].1.port, free);
        // The same name from another document is another Service.
        let mut other = service("A", &[("main", Some(free))]);
        other.document = Document::EnvironmentTemplate {
            index: 0,
            label: Some("env.yaml".into()),
        };
        let err = alloc.allocate(&other).unwrap_err();
        assert!(
            err.ends_with("already allocated to another Service of this run"),
            "{err}"
        );
    }

    /// A free port number the OS hands out again after this run released it
    /// is skipped: the run never reuses a number (a Task holding the old
    /// endpoint could otherwise reach the wrong Service).
    #[test]
    fn a_free_port_number_this_run_already_used_is_not_handed_out_again() {
        let mut alloc = PortAllocator::default();
        // The "OS" offers 40001 twice, then 40002.
        let mut offers = vec![40002u16, 40001, 40001].into_iter().collect::<Vec<_>>();
        let mut bind = |_: ServicePortProtocol, port: u16| -> std::io::Result<u16> {
            assert_eq!(port, 0);
            Ok(offers.pop().unwrap())
        };
        let first = alloc
            .allocate_with(&service("A", &[("main", None)]), &mut bind)
            .unwrap();
        assert_eq!(first.ports[0].1.port, 40001);
        let second = alloc
            .allocate_with(&service("B", &[("main", None)]), &mut bind)
            .unwrap();
        assert_eq!(
            second.ports[0].1.port, 40002,
            "40001 was offered again and must be skipped"
        );
        assert!(offers.is_empty());
    }

    /// RFC 0014 (Template Schemas §4.6.1): the run's daemons and Services
    /// share one record. A number a daemon holds is skipped by free
    /// allocation and refused to a request; every number handed out is
    /// recorded at once; and a failure part-way releases what this call
    /// recorded.
    #[test]
    fn the_host_record_is_shared_with_the_daemons() {
        let host = HostPorts::new();
        let mut alloc = PortAllocator::with_host_ports(host.clone());
        // A daemon holds 40001.
        assert!(host.reserve(ServicePortProtocol::Tcp, 40001));
        let mut offers = vec![40002u16, 40001];
        let mut bind = |_: ServicePortProtocol, port: u16| -> std::io::Result<u16> {
            Ok(if port == 0 {
                offers.pop().unwrap()
            } else {
                port
            })
        };
        let a = alloc
            .allocate_with(&service("A", &[("main", None)]), &mut bind)
            .unwrap();
        assert_eq!(a.ports[0].1.port, 40002);
        assert!(host.contains(ServicePortProtocol::Tcp, 40002));
        let err = alloc
            .allocate_with(&service("B", &[("main", Some(40001))]), &mut bind)
            .unwrap_err();
        assert_eq!(
            err,
            "Service 'B' port 'main' requests TCP port 40001, which a daemon of this run holds"
        );
        // A failure on the second port releases the first one's number.
        let mut failing = |_: ServicePortProtocol, port: u16| -> std::io::Result<u16> {
            if port == 0 {
                Ok(40010)
            } else {
                Err(std::io::Error::other("in use"))
            }
        };
        assert!(alloc
            .allocate_with(
                &service("C", &[("free", None), ("pinned", Some(40011))]),
                &mut failing
            )
            .is_err());
        assert!(!host.contains(ServicePortProtocol::Tcp, 40010));
        assert!(!host.contains(ServicePortProtocol::Tcp, 40011));
        // The daemon's number is untouched.
        assert!(host.contains(ServicePortProtocol::Tcp, 40001));
    }

    /// A pinned number is reserved up front, so free allocation never
    /// takes it and the pin's owner still receives it.
    #[test]
    fn reserved_requested_ports_are_skipped_by_free_allocation() {
        let mut alloc = PortAllocator::default();
        let pinned = service("A", &[("main", Some(47555))]);
        alloc
            .reserve_requested(std::slice::from_ref(&pinned))
            .unwrap();
        // The "OS" offers the pinned number first, then another.
        let mut offers = vec![47556u16, 47555];
        let mut bind = |_: ServicePortProtocol, port: u16| -> std::io::Result<u16> {
            Ok(if port == 0 {
                offers.pop().unwrap()
            } else {
                port
            })
        };
        let free = alloc
            .allocate_with(&service("B", &[("main", None)]), &mut bind)
            .unwrap();
        assert_eq!(free.ports[0].1.port, 47556);
        let a = alloc.allocate_with(&pinned, &mut bind).unwrap();
        assert_eq!(a.ports[0].1.port, 47555);
    }

    /// The free-port retry gives up, with its own message, when the OS keeps
    /// offering numbers this run already used.
    #[test]
    fn free_allocation_gives_up_after_the_retry_cap() {
        let mut alloc = PortAllocator::default();
        let mut bind = |_: ServicePortProtocol, _: u16| -> std::io::Result<u16> { Ok(40001) };
        alloc
            .allocate_with(&service("A", &[("main", None)]), &mut bind)
            .unwrap();
        let mut calls = 0;
        let mut bind = |_: ServicePortProtocol, _: u16| -> std::io::Result<u16> {
            calls += 1;
            Ok(40001)
        };
        let err = alloc
            .allocate_with(&service("B", &[("main", None)]), &mut bind)
            .unwrap_err();
        assert_eq!(
            err,
            "Service 'B' port 'main': could not find a free TCP port on 127.0.0.1 not yet used \
             by this run"
        );
        assert_eq!(calls, 65, "one bind plus 64 retries");
    }

    /// Two free ports of one Service are distinct even when the OS offers
    /// the same number twice in a row.
    #[test]
    fn two_free_ports_of_one_service_are_distinct() {
        let mut alloc = PortAllocator::default();
        let mut offers = vec![40002u16, 40001, 40001];
        let mut bind =
            |_: ServicePortProtocol, _: u16| -> std::io::Result<u16> { Ok(offers.pop().unwrap()) };
        let e = alloc
            .allocate_with(&service("A", &[("a", None), ("b", None)]), &mut bind)
            .unwrap();
        assert_eq!((e.ports[0].1.port, e.ports[1].1.port), (40001, 40002));
    }

    #[test]
    fn a_requested_port_held_by_another_process_is_a_start_failure() {
        let mut alloc = PortAllocator::default();
        let holder = TcpListener::bind(SocketAddrV4::new(LOOPBACK, 0)).unwrap();
        let held = holder.local_addr().unwrap().port();
        let err = alloc
            .allocate(&service("A", &[("main", Some(held))]))
            .unwrap_err();
        assert!(
            err.starts_with(&format!(
                "Service 'A' port 'main' requests TCP port {held}, which is not available on \
                 127.0.0.1: "
            )),
            "{err}"
        );
        // Nothing was recorded for the failed Service.
        assert!(alloc.allocated.is_empty());
    }

    #[test]
    fn allocates_a_udp_port_in_the_udp_space() {
        let mut alloc = PortAllocator::default();
        let e = alloc
            .allocate(&service_with_protocols(
                "Sink",
                &[
                    ("ingest", None, ServicePortProtocol::Udp),
                    ("api", None, ServicePortProtocol::Tcp),
                ],
            ))
            .unwrap();
        assert_eq!(e.ports[0].0, "ingest");
        assert_eq!(e.ports[0].1.protocol, ServicePortProtocol::Udp);
        assert_ne!(e.ports[0].1.port, 0);
        assert_eq!(e.ports[1].1.protocol, ServicePortProtocol::Tcp);
        // The allocated UDP number is free to bind as UDP again (released)
        // and was never reserved as TCP.
        assert!(alloc
            .allocated
            .contains_key(&(ServicePortProtocol::Udp, e.ports[0].1.port)));
        assert!(!alloc
            .allocated
            .contains_key(&(ServicePortProtocol::Tcp, e.ports[0].1.port)));
    }

    #[test]
    fn the_same_number_may_be_requested_as_tcp_and_udp() {
        let mut alloc = PortAllocator::default();
        let n = bind_loopback(ServicePortProtocol::Tcp, 0).unwrap();
        // Make sure the UDP side is free too; if not, pick another number.
        let n = if bind_loopback(ServicePortProtocol::Udp, n).is_ok() {
            n
        } else {
            return;
        };
        let e = alloc
            .allocate(&service_with_protocols(
                "Resolver",
                &[
                    ("tcp", Some(n), ServicePortProtocol::Tcp),
                    ("udp", Some(n), ServicePortProtocol::Udp),
                ],
            ))
            .unwrap();
        assert_eq!(e.ports[0].1.port, n);
        assert_eq!(e.ports[1].1.port, n);
        // A second UDP request for the number is a duplicate in its space.
        let err = alloc
            .allocate(&service_with_protocols(
                "Other",
                &[("udp", Some(n), ServicePortProtocol::Udp)],
            ))
            .unwrap_err();
        assert_eq!(
            err,
            format!(
                "Service 'Other' port 'udp' requests UDP port {n}, which is already allocated to \
                 another Service of this run"
            )
        );
    }

    #[test]
    fn a_requested_udp_port_held_by_another_process_is_a_start_failure() {
        let mut alloc = PortAllocator::default();
        let holder = UdpSocket::bind(SocketAddrV4::new(LOOPBACK, 0)).unwrap();
        let held = holder.local_addr().unwrap().port();
        let err = alloc
            .allocate(&service_with_protocols(
                "A",
                &[("dgram", Some(held), ServicePortProtocol::Udp)],
            ))
            .unwrap_err();
        assert!(
            err.starts_with(&format!(
                "Service 'A' port 'dgram' requests UDP port {held}, which is not available on \
                 127.0.0.1: "
            )),
            "{err}"
        );
        assert!(alloc.allocated.is_empty());
    }

    #[test]
    fn describes_endpoints_for_logs() {
        let e = ServiceEndpoints::new(
            "A",
            vec![
                (
                    "main".into(),
                    ServiceEndpoint {
                        port: 1234,
                        protocol: ServicePortProtocol::Tcp,
                        bind_address: "127.0.0.1".into(),
                        connect_address: "127.0.0.1".into(),
                    },
                ),
                (
                    "metrics".into(),
                    ServiceEndpoint {
                        port: 1235,
                        protocol: ServicePortProtocol::Udp,
                        bind_address: "127.0.0.1".into(),
                        connect_address: "127.0.0.1".into(),
                    },
                ),
            ],
        );
        assert_eq!(
            describe_endpoints(&e),
            "main -> 127.0.0.1:1234, metrics -> 127.0.0.1:1235/udp"
        );
    }

    #[test]
    fn requested_port_conflicts_are_found_before_any_start() {
        // Distinct numbers, and the same number in different protocols,
        // are fine.
        let ok = [
            service("A", &[("main", Some(47200))]),
            service("B", &[("main", Some(47201)), ("free", None)]),
            service_with_protocols("C", &[("u", Some(47200), ServicePortProtocol::Udp)]),
        ];
        assert_eq!(PortAllocator::default().reserve_requested(&ok), Ok(()));
        // The same TCP number twice: the second Service is named, as the
        // allocator would name it when it started, plus the holder.
        let clash = [
            service("A", &[("main", Some(47200))]),
            service("B", &[("api", Some(47200))]),
        ];
        let mut alloc = PortAllocator::default();
        assert_eq!(
            alloc.reserve_requested(&clash),
            Err(
                "Service 'B' port 'api' requests TCP port 47200, which is already allocated to \
                 another Service of this run (Service 'A' port 'main')"
                    .to_string()
            )
        );
        // Nothing was reserved by the failed check.
        assert!(alloc.allocated.is_empty());
    }
}
