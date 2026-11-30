use crate::monitor::{Connection, Key, Traffic, Transfer};
use std::collections::{BTreeSet, HashMap, VecDeque};
use std::net::IpAddr;
use std::time::{Duration, Instant};

pub const WINDOW: Duration = Duration::from_secs(15 * 60);
const MAX_CONNECTIONS: usize = 8192;

#[derive(Default)]
pub struct Summary {
    pub apps: Vec<App>,
    pub closed: Vec<Closed>,
    pub limited: bool,
}

pub struct App {
    pub identity: String,
    pub name: String,
    pub totals: Traffic<u64>,
    pub measured: usize,
    pub count: usize,
    pub remotes: BTreeSet<IpAddr>,
}

pub struct Closed {
    pub key: Key,
    pub name: String,
    pub last_seen: Instant,
    pub totals: Traffic<u64>,
    pub measured: bool,
}

struct Entry {
    key: Key,
    name: String,
    app: String,
    last_seen: Instant,
    previous: Traffic<u64>,
    measured_at: Option<Instant>,
    totals: Traffic<u64>,
    samples: VecDeque<(Instant, Traffic<u64>)>,
    closed: bool,
}

#[derive(Default)]
pub struct History {
    open: HashMap<Key, Entry>,
    closed: VecDeque<Entry>,
    limited_at: Option<Instant>,
}

impl History {
    pub fn update(
        &mut self,
        now: Instant,
        connections: &[Connection],
        active: &HashMap<Key, Transfer>,
    ) -> Summary {
        let ended: BTreeSet<_> = connections
            .iter()
            .filter(|connection| ended(connection.state))
            .map(|connection| connection.key)
            .collect();
        for (_, mut entry) in self
            .open
            .extract_if(|key, _| !active.contains_key(key) || ended.contains(key))
        {
            entry.closed = true;
            self.closed.push_back(entry);
        }
        for connection in connections
            .iter()
            .filter(|connection| !ended.contains(&connection.key))
        {
            let key = connection.key;
            let name = &connection.process.name;
            let image = connection
                .process
                .image
                .as_ref()
                .map(|path| path.to_string_lossy().to_lowercase())
                .unwrap_or_else(|| format!("{name} · PID {}", key.pid));
            if self.open.get(&key).is_some_and(|entry| entry.app != image) {
                let mut entry = self.open.remove(&key).expect("entry exists");
                entry.closed = true;
                self.closed.push_back(entry);
            }
            let current = connection.transfer.totals;
            let entry = self.open.entry(key).or_insert_with(|| Entry {
                key,
                name: name.clone(),
                app: image,
                last_seen: now,
                previous: Traffic::default(),
                measured_at: None,
                totals: Traffic::default(),
                samples: VecDeque::new(),
                closed: false,
            });
            entry.last_seen = now;
            if connection.transfer.rate().is_some() {
                entry.measured_at = Some(now);
            }
            let delta = Traffic {
                down: current
                    .down
                    .checked_sub(entry.previous.down)
                    .unwrap_or(current.down),
                up: current
                    .up
                    .checked_sub(entry.previous.up)
                    .unwrap_or(current.up),
            };
            entry.previous = current;
            if delta.down != 0 || delta.up != 0 {
                entry.totals.down += delta.down;
                entry.totals.up += delta.up;
                entry.samples.push_back((now, delta));
            }
        }
        self.closed
            .retain(|entry| now.duration_since(entry.last_seen) <= WINDOW);
        if self.closed.len() > MAX_CONNECTIONS {
            self.closed
                .make_contiguous()
                .sort_unstable_by_key(|entry| entry.last_seen);
            self.closed.drain(..self.closed.len() - MAX_CONNECTIONS);
            self.limited_at = Some(now);
        }
        let mut summary = Summary {
            limited: self
                .limited_at
                .is_some_and(|time| now.duration_since(time) <= WINDOW),
            ..Summary::default()
        };
        let mut apps = HashMap::new();
        for entry in self.open.values_mut().chain(&mut self.closed) {
            while entry
                .samples
                .front()
                .is_some_and(|(time, _)| now.duration_since(*time) > WINDOW)
            {
                let (_, delta) = entry.samples.pop_front().expect("sample exists");
                entry.totals.down -= delta.down;
                entry.totals.up -= delta.up;
            }
            let measured = entry
                .measured_at
                .is_some_and(|time| now.duration_since(time) <= WINDOW);
            let app = apps.entry(&entry.app).or_insert_with(|| App {
                identity: entry.app.clone(),
                name: entry.name.clone(),
                totals: Traffic::default(),
                count: 0,
                measured: 0,
                remotes: BTreeSet::new(),
            });
            app.count += 1;
            app.measured += usize::from(measured);
            app.totals.down += entry.totals.down;
            app.totals.up += entry.totals.up;
            app.remotes.insert(entry.key.remote.ip());
            if entry.closed {
                summary.closed.push(Closed {
                    key: entry.key,
                    name: entry.name.clone(),
                    last_seen: entry.last_seen,
                    totals: entry.totals,
                    measured,
                });
            }
        }
        summary.apps = apps.into_values().collect();
        summary.apps.sort_unstable_by(|a, b| {
            (b.totals.down + b.totals.up)
                .cmp(&(a.totals.down + a.totals.up))
                .then(a.name.cmp(&b.name))
        });
        summary
            .closed
            .sort_unstable_by(|a, b| b.last_seen.cmp(&a.last_seen));
        summary
    }
}

fn ended(state: u32) -> bool {
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        MIB_TCP_STATE_CLOSED, MIB_TCP_STATE_DELETE_TCB, MIB_TCP_STATE_TIME_WAIT,
    };
    matches!(
        state as i32,
        MIB_TCP_STATE_CLOSED | MIB_TCP_STATE_DELETE_TCB | MIB_TCP_STATE_TIME_WAIT
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitor::Process;
    use std::sync::Arc;

    #[test]
    fn traffic_and_closed_connections_expire_after_the_rolling_window() {
        let mut history = History::default();
        let start = Instant::now();
        let key = Key {
            pid: 7,
            local: "127.0.0.1:42".parse().unwrap(),
            remote: "192.0.2.1:443".parse().unwrap(),
        };
        let mut transfer = Transfer::default();
        transfer.totals = Traffic { down: 100, up: 75 };
        transfer.history.push_back(crate::monitor::Sample {
            time: start,
            rate: Some(Traffic {
                down: 100.0,
                up: 75.0,
            }),
        });
        let active = HashMap::from([(key, transfer.clone())]);
        let connection = Connection {
            key,
            process: Arc::new(Process {
                name: "Test".into(),
                image: None,
            }),
            state: 5,
            transfer,
            traffic_error: None,
        };
        let summary = history.update(start, &[connection], &active);
        assert_eq!(summary.apps[0].totals.down, 100);
        let summary = history.update(start + Duration::from_secs(1), &[], &HashMap::new());
        assert_eq!(summary.closed[0].key, key);
        assert_eq!(summary.closed[0].totals.up, 75);
        assert!(summary.closed[0].measured);
        let summary = history.update(
            start + WINDOW + Duration::from_secs(1),
            &[],
            &HashMap::new(),
        );
        assert!(summary.apps.is_empty() && summary.closed.is_empty());
    }
}
