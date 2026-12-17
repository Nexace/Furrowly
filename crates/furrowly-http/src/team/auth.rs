//! Team listener checks before a key is trusted: Host, Origin, and the per-peer failure
//! window that turns brute force into 429s.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::http::header::{HOST, ORIGIN};
use axum::http::{HeaderMap, Uri};

use crate::guard::is_extension;

/// This many failures from one peer within [`WINDOW`] block it for [`BLOCK`].
pub(crate) const MAX_FAILURES: usize = 10;
pub(crate) const WINDOW: Duration = Duration::from_secs(60);
pub(crate) const BLOCK: Duration = Duration::from_secs(300);
/// Peers tracked at once; past this the stalest unblocked one is forgotten.
const MAX_PEERS: usize = 4096;

/// The `Host` values the listener answers to: each `team.public_hosts` entry, plus
/// `<entry>:<bind port>` for an entry without a port. Lowercase.
pub(crate) fn allowed_hosts(public_hosts: &[String], local: SocketAddr) -> Vec<String> {
    let mut names: Vec<String> = public_hosts
        .iter()
        .map(|h| h.to_ascii_lowercase())
        .collect();
    // A loopback bind needs no public names (a reverse proxy on the same host).
    if names.is_empty() && local.ip().is_loopback() {
        names = vec!["127.0.0.1".into(), "localhost".into(), "[::1]".into()];
    }
    let mut hosts = Vec::new();
    for name in names {
        if !has_port(&name) {
            hosts.push(format!("{name}:{}", local.port()));
        }
        hosts.push(name);
    }
    hosts
}

fn has_port(host: &str) -> bool {
    host.rsplit_once(':').is_some_and(|(name, port)| {
        !port.is_empty()
            && port.bytes().all(|b| b.is_ascii_digit())
            && (!name.starts_with('[') || name.ends_with(']'))
    })
}

/// A single `Host` in `hosts` (any case), and the absolute-form target, if any, too.
pub(crate) fn host_ok(hosts: &[String], headers: &HeaderMap, uri: &Uri) -> bool {
    let ok = |s: &str| hosts.iter().any(|h| h.eq_ignore_ascii_case(s));
    let mut values = headers.get_all(HOST).iter();
    let (Some(host), None) = (values.next(), values.next()) else {
        return false;
    };
    host.to_str().is_ok_and(ok) && uri.authority().is_none_or(|a| ok(a.as_str()))
}

/// No `Origin` (an API client), or one browser-extension origin. `Sec-Fetch-Site:
/// cross-site|same-site` is refused unless the origin is an extension.
pub(crate) fn origin_ok(headers: &HeaderMap) -> bool {
    let mut origins = headers.get_all(ORIGIN).iter();
    let extension = match (origins.next(), origins.next()) {
        (None, _) => false,
        (Some(o), None) if o.to_str().is_ok_and(is_extension) => true,
        _ => return false,
    };
    let cross = headers.get_all("sec-fetch-site").iter().any(|v| {
        v.as_bytes().eq_ignore_ascii_case(b"cross-site")
            || v.as_bytes().eq_ignore_ascii_case(b"same-site")
    });
    extension || !cross
}

/// The unit a failure counts against: an IPv4 address, or an IPv6 /64 (one host can hold a
/// whole /64, so single addresses would make the window useless).
pub(crate) fn peer_key(ip: IpAddr) -> IpAddr {
    match ip.to_canonical() {
        IpAddr::V6(v6) => {
            let mut s = v6.segments();
            s[4..].fill(0);
            IpAddr::V6(Ipv6Addr::from(s))
        }
        v4 => v4,
    }
}

#[derive(Default)]
struct Peer {
    /// The most recent failures, at most [`MAX_FAILURES`].
    failures: VecDeque<Instant>,
    blocked_until: Option<Instant>,
    /// The block's first refusal was audited.
    block_audited: bool,
}

impl Peer {
    fn last(&self) -> Option<Instant> {
        self.failures.back().copied()
    }

    /// Drops a finished block and failures older than the window.
    fn expire(&mut self, now: Instant) {
        if self.blocked_until.is_some_and(|until| until <= now) {
            *self = Peer::default();
        }
        while self
            .failures
            .front()
            .is_some_and(|t| now.duration_since(*t) >= WINDOW)
        {
            self.failures.pop_front();
        }
    }

    fn idle(&self) -> bool {
        self.blocked_until.is_none() && self.failures.is_empty()
    }
}

/// Failed sign-ins per peer: [`MAX_FAILURES`] within [`WINDOW`] → refused for [`BLOCK`].
/// Bounded: at most [`MAX_PEERS`] entries, each holding at most [`MAX_FAILURES`] instants.
#[derive(Default)]
pub(crate) struct FailureWindow {
    peers: Mutex<HashMap<IpAddr, Peer>>,
}

impl FailureWindow {
    /// The time left on `ip`'s block, if blocked, and whether this is the block's first
    /// refusal (the only one audited).
    pub(crate) fn blocked(&self, ip: IpAddr, now: Instant) -> Option<(Duration, bool)> {
        let mut peers = self.peers.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(peer) = peers.get_mut(&peer_key(ip)) else {
            // A new peer while every tracked peer is blocked waits too: blocks are never
            // evicted, so a flood of addresses cannot lift one.
            return full_of_blocked(&mut peers, now).then_some((BLOCK, false));
        };
        peer.expire(now);
        let until = peer.blocked_until?;
        let first = !peer.block_audited;
        peer.block_audited = true;
        Some((until.duration_since(now), first))
    }

    /// Records a failure from `ip`. Returns whether to audit it: failures while blocked are
    /// neither counted nor audited, so a flood writes a bounded number of rows.
    pub(crate) fn fail(&self, ip: IpAddr, now: Instant) -> bool {
        let key = peer_key(ip);
        let mut peers = self.peers.lock().unwrap_or_else(PoisonError::into_inner);
        if !peers.contains_key(&key) && peers.len() >= MAX_PEERS && !make_room(&mut peers, now) {
            return false;
        }
        let peer = peers.entry(key).or_default();
        peer.expire(now);
        if peer.blocked_until.is_some() {
            return false;
        }
        if peer.failures.len() == MAX_FAILURES {
            peer.failures.pop_front();
        }
        peer.failures.push_back(now);
        if peer.failures.len() >= MAX_FAILURES {
            peer.blocked_until = Some(now + BLOCK);
        }
        true
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.peers.lock().unwrap().len()
    }
}

fn forget_expired(peers: &mut HashMap<IpAddr, Peer>, now: Instant) {
    peers.retain(|_, p| {
        p.expire(now);
        !p.idle()
    });
}

/// Forgets expired peers, then (if still full) the unblocked peer whose last failure is the
/// oldest. False when every tracked peer is blocked: no block is ever evicted.
fn make_room(peers: &mut HashMap<IpAddr, Peer>, now: Instant) -> bool {
    forget_expired(peers, now);
    if peers.len() < MAX_PEERS {
        return true;
    }
    let victim = peers
        .iter()
        .filter(|(_, p)| p.blocked_until.is_none())
        .min_by_key(|(_, p)| p.last())
        .map(|(k, _)| *k);
    victim.is_some_and(|k| peers.remove(&k).is_some())
}

fn full_of_blocked(peers: &mut HashMap<IpAddr, Peer>, now: Instant) -> bool {
    if peers.len() < MAX_PEERS {
        return false;
    }
    forget_expired(peers, now);
    peers.len() >= MAX_PEERS && peers.values().all(|p| p.blocked_until.is_some())
}

/// Audit rows for requests without a verified key, all peers together: [`AUDIT_PER_SEC`] a
/// second in bursts of [`AUDIT_BURST`]. Refusals past it are only counted, for a summary row.
pub(crate) struct AuditGate {
    state: Mutex<GateState>,
}

struct GateState {
    tokens: f64,
    at: Instant,
    suppressed: u64,
}

const AUDIT_PER_SEC: f64 = 5.0;
const AUDIT_BURST: f64 = 20.0;

impl Default for AuditGate {
    fn default() -> AuditGate {
        AuditGate {
            state: Mutex::new(GateState {
                tokens: AUDIT_BURST,
                at: Instant::now(),
                suppressed: 0,
            }),
        }
    }
}

impl AuditGate {
    /// Whether to write one more unauthenticated row now.
    pub(crate) fn admit(&self, now: Instant) -> bool {
        let mut g = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let elapsed = now.saturating_duration_since(g.at).as_secs_f64();
        g.tokens = (g.tokens + elapsed * AUDIT_PER_SEC).min(AUDIT_BURST);
        g.at = now;
        if g.tokens >= 1.0 {
            g.tokens -= 1.0;
            true
        } else {
            g.suppressed += 1;
            false
        }
    }

    /// The refusals not written since the last call.
    pub(crate) fn take_suppressed(&self) -> u64 {
        std::mem::take(
            &mut self
                .state
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .suppressed,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;

    fn h(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut m = HeaderMap::new();
        for (k, v) in pairs {
            m.append(*k, v.parse().unwrap());
        }
        m
    }

    #[test]
    fn hosts_with_and_without_the_bind_port() {
        let local: SocketAddr = "0.0.0.0:8443".parse().unwrap();
        let hosts = allowed_hosts(
            &["Team.LAN".into(), "a.lan:9000".into(), "[fe80::1]".into()],
            local,
        );
        let uri: Uri = "/x".parse().unwrap();
        for ok in [
            "team.lan",
            "TEAM.lan:8443",
            "a.lan:9000",
            "[fe80::1]",
            "[fe80::1]:8443",
        ] {
            assert!(host_ok(&hosts, &h(&[("host", ok)]), &uri), "{ok}");
        }
        for bad in [
            "a.lan",
            "a.lan:8443",
            "team.lan:1",
            "evil.example",
            "team.lan.",
            "",
        ] {
            assert!(!host_ok(&hosts, &h(&[("host", bad)]), &uri), "{bad}");
        }
        assert!(!host_ok(
            &hosts,
            &h(&[("host", "team.lan"), ("host", "team.lan")]),
            &uri
        ));
        let abs: Uri = "http://evil.example/x".parse().unwrap();
        assert!(!host_ok(&hosts, &h(&[("host", "team.lan")]), &abs));
        assert!(
            allowed_hosts(&[], local).is_empty(),
            "off loopback, nothing by default"
        );
        let lo = allowed_hosts(&[], "127.0.0.1:7".parse().unwrap());
        assert!(lo.contains(&"localhost:7".to_owned()) && lo.contains(&"[::1]:7".to_owned()));
    }

    #[test]
    fn origin_rules() {
        assert!(origin_ok(&h(&[])));
        assert!(origin_ok(&h(&[
            ("origin", "moz-extension://ab-12"),
            ("sec-fetch-site", "cross-site")
        ])));
        for bad in [
            "https://evil.example",
            "null",
            "http://127.0.0.1:1",
            "chrome-extension://",
        ] {
            assert!(!origin_ok(&h(&[("origin", bad)])), "{bad}");
        }
        assert!(!origin_ok(&h(&[("sec-fetch-site", "same-site")])));
    }

    #[test]
    fn ipv6_counts_per_slash_64_and_mapped_v4_as_v4() {
        let a: IpAddr = "2001:db8:1:2:aaaa::1".parse().unwrap();
        let b: IpAddr = "2001:db8:1:2:bbbb::2".parse().unwrap();
        let other: IpAddr = "2001:db8:1:3::1".parse().unwrap();
        assert_eq!(peer_key(a), peer_key(b));
        assert_ne!(peer_key(a), peer_key(other));
        let mapped: IpAddr = "::ffff:10.0.0.1".parse().unwrap();
        assert_eq!(peer_key(mapped), IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)));

        let w = FailureWindow::default();
        let now = Instant::now();
        for i in 0..MAX_FAILURES {
            let ip = if i % 2 == 0 { a } else { b };
            assert!(w.blocked(ip, now).is_none());
            assert!(w.fail(ip, now));
        }
        assert_eq!(w.blocked(b, now), Some((BLOCK, true)));
        assert_eq!(w.blocked(a, now), Some((BLOCK, false)), "audited once");
        assert!(w.blocked(other, now).is_none());
        assert!(!w.fail(a, now), "not counted or audited while blocked");
        let later = now + BLOCK;
        assert!(w.blocked(a, later).is_none(), "the block ends");
    }

    #[test]
    fn window_slides() {
        let w = FailureWindow::default();
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let t0 = Instant::now();
        for _ in 0..MAX_FAILURES - 1 {
            w.fail(ip, t0);
        }
        w.fail(ip, t0 + WINDOW);
        assert!(
            w.blocked(ip, t0 + WINDOW).is_none(),
            "the first nine left the window"
        );
        let w = FailureWindow::default();
        for _ in 0..MAX_FAILURES - 1 {
            w.fail(ip, t0);
        }
        let late = t0 + WINDOW - Duration::from_secs(1);
        w.fail(ip, late);
        assert!(w.blocked(ip, late).is_some());
    }

    #[test]
    fn peer_map_is_bounded() {
        let w = FailureWindow::default();
        let now = Instant::now();
        for i in 0..(MAX_PEERS as u32 + 100) {
            w.fail(IpAddr::V4(Ipv4Addr::from(i)), now);
        }
        assert!(w.len() <= MAX_PEERS);
        // A blocked peer survives the eviction of unblocked ones.
        let w = FailureWindow::default();
        let bad = IpAddr::V4(Ipv4Addr::new(9, 9, 9, 9));
        for _ in 0..MAX_FAILURES {
            w.fail(bad, now);
        }
        for i in 0..(MAX_PEERS as u32 + 10) {
            w.fail(IpAddr::V4(Ipv4Addr::from(i)), now);
        }
        assert!(w.blocked(bad, now).is_some());
    }

    #[test]
    fn blocks_survive_a_full_map() {
        let w = FailureWindow::default();
        let now = Instant::now();
        for i in 0..MAX_PEERS as u32 {
            for _ in 0..MAX_FAILURES {
                w.fail(IpAddr::V4(Ipv4Addr::from(i)), now);
            }
        }
        let new = IpAddr::V4(Ipv4Addr::new(200, 0, 0, 1));
        assert_eq!(
            w.blocked(new, now),
            Some((BLOCK, false)),
            "waits, unaudited"
        );
        assert!(!w.fail(new, now), "not recorded");
        assert!(w.blocked(IpAddr::V4(Ipv4Addr::from(7)), now).is_some());
        // Once the blocks end, new peers are tracked again.
        let later = now + BLOCK;
        assert!(w.blocked(new, later).is_none());
        assert!(w.fail(new, later));
    }

    #[test]
    fn audit_gate_bursts_then_counts() {
        let g = AuditGate::default();
        let t = Instant::now();
        for _ in 0..20 {
            assert!(g.admit(t));
        }
        assert!(!g.admit(t));
        assert!(!g.admit(t));
        assert_eq!(g.take_suppressed(), 2);
        assert_eq!(g.take_suppressed(), 0);
        assert!(g.admit(t + Duration::from_millis(200)), "5 a second");
        assert!(!g.admit(t + Duration::from_millis(200)));
    }
}
