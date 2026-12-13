use super::*;

// Resolution already spent part of the worker budget. Recompute each share
// from the same outer deadline so early failures return their unused time.
fn attempt_deadline(now: Instant, deadline: Instant, untried: usize) -> Option<Instant> {
    let remaining = deadline.checked_duration_since(now)?;
    let share = remaining.checked_div(u32::try_from(untried).ok()?)?;
    (!share.is_zero()).then(|| now + share)
}

impl WorkerControl {
    pub(super) fn try_addresses<T>(
        &self,
        addresses: &[SocketAddr],
        deadline: Instant,
        mut connect: impl FnMut(SocketAddr, Instant, &Cancellation) -> Result<T>,
    ) -> Result<T> {
        for (index, &address) in addresses.iter().enumerate() {
            let Some(limit) = attempt_deadline(Instant::now(), deadline, addresses.len() - index)
            else {
                break;
            };
            let cancellation = self.attempt()?;
            if let Ok(records) = connect(address, limit, &cancellation) {
                return Ok(records);
            }
        }
        anyhow::bail!("relay endpoints unavailable")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;
    use tokio::io::AsyncReadExt;

    const FIRST: SocketAddr = SocketAddr::new(std::net::IpAddr::V6(Ipv6Addr::LOCALHOST), 443);
    const SECOND: SocketAddr =
        SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 443);

    #[test]
    fn resolution_and_early_failure_only_spend_the_time_they_use() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let deadline = start + CONNECT_BUDGET;
        // One second of DNS leaves nine for three addresses. The first has
        // until t=4 but fails at t=2, leaving eight for the other two.
        assert_eq!(attempt_deadline(at(1), deadline, 3), Some(at(4)));
        assert_eq!(attempt_deadline(at(2), deadline, 2), Some(at(6)));
        assert_eq!(attempt_deadline(at(6), deadline, 1), Some(at(10)));
        assert_eq!(attempt_deadline(at(10), deadline, 1), None);
        assert_eq!(attempt_deadline(at(11), deadline, 1), None);
    }

    #[test]
    fn one_address_keeps_the_original_deadline() {
        let deadline = Instant::now() + CONNECT_BUDGET;
        let observed = WorkerControl::default()
            .try_addresses(&[FIRST], deadline, |address, limit, _| Ok((address, limit)))
            .unwrap();
        assert_eq!(observed, (FIRST, deadline));
    }

    #[test]
    fn consecutive_failures_use_fresh_attempts_and_return_the_existing_error() {
        let mut attempts = Vec::new();
        let deadline = Instant::now() + CONNECT_BUDGET;
        let result: Result<()> = WorkerControl::default().try_addresses(
            &[FIRST, SECOND],
            deadline,
            |address, limit, cancellation| {
                let _attempt = cancellation.begin().unwrap();
                attempts.push((address, limit));
                anyhow::bail!("synthetic connection failure")
            },
        );
        assert_eq!(
            result.unwrap_err().to_string(),
            "relay endpoints unavailable"
        );
        assert_eq!(attempts.len(), 2);
        assert_eq!(attempts[0].0, FIRST);
        assert!(attempts[0].1 < deadline);
        assert_eq!(attempts[1], (SECOND, deadline));
    }

    #[test]
    fn expired_budget_never_starts_a_connection() {
        let result: Result<()> =
            WorkerControl::default().try_addresses(&[FIRST, SECOND], Instant::now(), |_, _, _| {
                panic!("dialed after the deadline")
            });
        assert_eq!(
            result.unwrap_err().to_string(),
            "relay endpoints unavailable"
        );
    }

    #[test]
    fn cancellation_stops_fallback() {
        let control = WorkerControl::default();
        let result: Result<()> = control.try_addresses(
            &[FIRST, SECOND],
            Instant::now() + CONNECT_BUDGET,
            |address, _, _| {
                assert_eq!(address, FIRST);
                control.cancel();
                anyhow::bail!("interrupted")
            },
        );
        assert_eq!(result.unwrap_err().to_string(), "relay worker stopped");
    }

    #[test]
    fn silent_tls_peer_leaves_a_turn_for_the_working_relay() {
        // Use explicit resolver output. Neither DNS order nor a refused TCP
        // connection proves that the first attempt really stalled in TLS.
        let (relay, endpoint, good, silent) = (0..8)
            .find_map(|_| {
                let relay = transport::test_support::Relay::start_literal();
                let endpoint = relay.configuration().parse().unwrap();
                let good = endpoint
                    .resolve(&Cancellation::default(), Instant::now() + CONNECT_BUDGET)
                    .unwrap()[0];
                match TcpListener::bind((Ipv6Addr::LOCALHOST, good.port())) {
                    Ok(listener) => Some((relay, endpoint, good, listener)),
                    Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => None,
                    Err(error) => panic!("bind silent address: {error}"),
                }
            })
            .expect("no free dual-stack fixture port");
        let first = silent.local_addr().unwrap();
        silent.set_nonblocking(true).unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let result = std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                WorkerControl::default().try_addresses(
                    &[first, good],
                    Instant::now() + CONNECT_BUDGET,
                    |address, deadline, cancellation| {
                        websocket::connect_cancellable(
                            &endpoint,
                            address,
                            websocket::Role::Host,
                            &[1; 32],
                            &[2; 32],
                            deadline,
                            cancellation,
                        )
                    },
                )
            });
            // Bound a broken fixture even if the worker fails before dialing.
            let peer = runtime.block_on(async {
                tokio::time::timeout(Duration::from_secs(60), async {
                    let listener = tokio::net::TcpListener::from_std(silent).unwrap();
                    let (mut stream, _) = listener.accept().await.unwrap();
                    stream.read_exact(&mut [0; 1]).await.unwrap();
                    stream
                })
                .await
                .expect("the first address did not receive a TLS byte")
            });
            let result = worker.join().unwrap();
            drop(peer);
            result
        });
        let _connection = result.expect("the second address must finish TLS and upgrade");
        assert!(!relay.captured().is_empty());
    }
}
