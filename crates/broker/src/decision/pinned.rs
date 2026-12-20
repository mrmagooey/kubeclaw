//! `PinnedResolver`: the only name resolution a reqwest client of the broker performs. The decision resolves and
//! checks the addresses itself, pins the surviving list under the host name for the duration of the request, and the
//! client dials exactly that list in order. An unpinned name fails closed: there is no system lookup behind it.
//!
//! One instance belongs to exactly one client: the static client, each public entry's client and the dynamic
//! client apply different address policies, so they never share a pin board.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};

struct Pin {
    dial: Vec<SocketAddr>,
    refs: usize,
}

type Board = Arc<Mutex<HashMap<String, Pin>>>;

fn key(host: &str) -> String {
    host.to_ascii_lowercase()
}

/// A per-client-instance pin board implementing `reqwest::dns::Resolve`.
pub struct PinnedResolver {
    board: Board,
}

impl PinnedResolver {
    pub fn new() -> Arc<PinnedResolver> {
        Arc::new(PinnedResolver {
            board: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    /// Records `dial` for `host` until the guard (and every other guard for the host) is dropped. While several
    /// requests to one host are in flight the latest list wins; every list on one board passed the same policy.
    pub fn pin(&self, host: &str, dial: &[SocketAddr]) -> PinGuard {
        let key = key(host);
        let mut board = self.board.lock().unwrap();
        let refs = board.get(&key).map_or(0, |p| p.refs);
        board.insert(
            key.clone(),
            Pin {
                dial: dial.to_vec(),
                refs: refs + 1,
            },
        );
        PinGuard {
            board: self.board.clone(),
            key,
        }
    }

    fn lookup(&self, name: &str) -> io::Result<Vec<SocketAddr>> {
        let board = self.board.lock().unwrap();
        match board.get(&key(name)) {
            Some(pin) => Ok(pin.dial.clone()),
            None => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no pinned address for this host",
            )),
        }
    }
}

impl Resolve for PinnedResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let answer = self.lookup(name.as_str());
        Box::pin(async move {
            let list = answer?;
            let addrs: Addrs = Box::new(list.into_iter());
            Ok(addrs)
        })
    }
}

/// Unpins on drop, reference counted: the pin goes only when the last guard for the host is gone.
pub struct PinGuard {
    board: Board,
    key: String,
}

impl Drop for PinGuard {
    fn drop(&mut self) {
        let mut board = self.board.lock().unwrap();
        let last = match board.get_mut(&self.key) {
            Some(pin) => {
                pin.refs = pin.refs.saturating_sub(1);
                pin.refs == 0
            }
            None => false,
        };
        if last {
            board.remove(&self.key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(host: &str) -> Name {
        host.parse().unwrap()
    }

    fn addrs(list: &[&str]) -> Vec<SocketAddr> {
        list.iter().map(|a| a.parse().unwrap()).collect()
    }

    async fn answer(resolver: &PinnedResolver, host: &str) -> io::Result<Vec<SocketAddr>> {
        match resolver.resolve(name(host)).await {
            Ok(it) => Ok(it.collect()),
            Err(e) => Err(*e.downcast::<io::Error>().expect("an io::Error")),
        }
    }

    #[tokio::test]
    async fn unpinned_name_fails_closed() {
        let resolver = PinnedResolver::new();
        let err = answer(&resolver, "localhost").await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert_eq!(err.to_string(), "no pinned address for this host");
    }

    #[tokio::test]
    async fn pin_returns_exactly_the_list_in_order() {
        let resolver = PinnedResolver::new();
        let list = addrs(&["10.0.0.9:443", "10.0.0.1:443"]);
        let _guard = resolver.pin("a.test", &list);
        assert_eq!(answer(&resolver, "a.test").await.unwrap(), list);
        assert_eq!(answer(&resolver, "A.TEST").await.unwrap(), list);
    }

    #[tokio::test]
    async fn guard_drop_unpins_only_when_last() {
        let resolver = PinnedResolver::new();
        let list = addrs(&["10.0.0.1:443"]);
        let first = resolver.pin("a.test", &list);
        let second = resolver.pin("a.test", &list);
        drop(first);
        assert_eq!(answer(&resolver, "a.test").await.unwrap(), list);
        drop(second);
        assert!(answer(&resolver, "a.test").await.is_err());
    }

    #[tokio::test]
    async fn latest_list_wins_while_pinned() {
        let resolver = PinnedResolver::new();
        let one = addrs(&["10.0.0.1:443"]);
        let two = addrs(&["10.0.0.2:443", "10.0.0.3:443"]);
        let first = resolver.pin("a.test", &one);
        let _second = resolver.pin("a.test", &two);
        assert_eq!(answer(&resolver, "a.test").await.unwrap(), two);
        drop(first);
        assert_eq!(answer(&resolver, "a.test").await.unwrap(), two);
    }

    #[tokio::test]
    async fn guard_of_one_host_never_unpins_another() {
        let resolver = PinnedResolver::new();
        let list = addrs(&["10.0.0.1:443"]);
        let a = resolver.pin("a.test", &list);
        let _b = resolver.pin("b.test", &list);
        drop(a);
        assert!(answer(&resolver, "a.test").await.is_err());
        assert_eq!(answer(&resolver, "b.test").await.unwrap(), list);
    }

    #[tokio::test]
    async fn separate_resolvers_never_share_pins() {
        let one = PinnedResolver::new();
        let other = PinnedResolver::new();
        let list = addrs(&["10.0.0.1:443"]);
        let _guard = one.pin("a.test", &list);
        assert_eq!(answer(&one, "a.test").await.unwrap(), list);
        let err = answer(&other, "a.test").await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
    }
}
