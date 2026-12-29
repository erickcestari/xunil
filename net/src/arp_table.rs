use core::net::Ipv4Addr;
use core::time::Duration;

const MAX_ENTRIES: usize = 16;

/// How long to trust an answer, since a host's MAC can change.
const LIFETIME: Duration = Duration::from_secs(60);

/// How long to wait for an answer before asking again.
const RETRY: Duration = Duration::from_secs(1);

/// Which MAC each IP on our network has.
pub struct ArpTable {
    entries: [Option<Entry>; MAX_ENTRIES],
}

#[derive(Clone, Copy)]
struct Entry {
    ip: Ipv4Addr,
    /// `None` while we wait for the answer.
    mac: Option<[u8; 6]>,
    /// When we learned `mac`, or when we last asked.
    since: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lookup {
    Found([u8; 6]),
    /// The caller must send a request for it now.
    Ask,
    /// A request was sent a moment ago.
    Wait,
}

impl ArpTable {
    pub const fn new() -> Self {
        Self {
            entries: [None; MAX_ENTRIES],
        }
    }

    pub fn lookup(&mut self, ip: Ipv4Addr, now: Duration) -> Lookup {
        if let Some(entry) = self.find(ip) {
            let age = now.saturating_sub(entry.since);
            match entry.mac {
                Some(mac) if age < LIFETIME => return Lookup::Found(mac),
                None if age < RETRY => return Lookup::Wait,
                _ => {}
            }
        }
        self.insert(Entry {
            ip,
            mac: None,
            since: now,
        });
        Lookup::Ask
    }

    /// Stores the MAC of `ip`, in place of any earlier one.
    pub fn learn(&mut self, ip: Ipv4Addr, mac: [u8; 6], now: Duration) {
        self.insert(Entry {
            ip,
            mac: Some(mac),
            since: now,
        });
    }

    pub fn contains(&self, ip: Ipv4Addr) -> bool {
        self.find(ip).is_some()
    }

    fn find(&self, ip: Ipv4Addr) -> Option<&Entry> {
        self.entries.iter().flatten().find(|entry| entry.ip == ip)
    }

    /// Replaces the entry for the same IP, or else a free or the oldest one.
    fn insert(&mut self, new: Entry) {
        let slot = self
            .entries
            .iter_mut()
            .min_by_key(|slot| match slot {
                Some(entry) if entry.ip == new.ip => (0, Duration::ZERO),
                None => (1, Duration::ZERO),
                Some(entry) => (2, entry.since),
            })
            .expect("the ARP table has no entries at all");
        *slot = Some(new);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IP: Ipv4Addr = Ipv4Addr::new(10, 0, 0, 1);
    const MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 0x01];
    const OTHER_MAC: [u8; 6] = [0x02, 0, 0, 0, 0, 0x09];

    const fn at(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    #[test]
    fn asks_once_a_second_until_it_learns() {
        let mut table = ArpTable::new();
        assert_eq!(table.lookup(IP, at(0)), Lookup::Ask);
        assert_eq!(table.lookup(IP, at(999)), Lookup::Wait);
        assert_eq!(table.lookup(IP, at(1000)), Lookup::Ask);
        assert_eq!(table.lookup(IP, at(1999)), Lookup::Wait);
        table.learn(IP, MAC, at(2000));
        assert_eq!(table.lookup(IP, at(2000)), Lookup::Found(MAC));
    }

    #[test]
    fn asks_again_when_an_answer_is_old() {
        let mut table = ArpTable::new();
        table.learn(IP, MAC, at(0));
        assert_eq!(table.lookup(IP, at(59_999)), Lookup::Found(MAC));
        assert_eq!(table.lookup(IP, at(60_000)), Lookup::Ask);
    }

    #[test]
    fn a_newer_mac_replaces_the_old_one() {
        let mut table = ArpTable::new();
        table.learn(IP, MAC, at(0));
        table.learn(IP, OTHER_MAC, at(1));
        assert_eq!(table.lookup(IP, at(2)), Lookup::Found(OTHER_MAC));
    }

    #[test]
    fn a_full_table_drops_its_oldest_entry() {
        let mut table = ArpTable::new();
        let ip = |index: usize| Ipv4Addr::new(10, 0, 0, index as u8);
        for index in 0..MAX_ENTRIES {
            table.learn(ip(index), MAC, at(index as u64));
        }
        table.learn(ip(0), MAC, at(100));
        table.learn(ip(MAX_ENTRIES), MAC, at(101));
        assert!(table.contains(ip(0)));
        assert!(!table.contains(ip(1)));
        assert!(table.contains(ip(2)));
    }
}
