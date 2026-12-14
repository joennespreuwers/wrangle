//! The event stream: one gap-free sequence for the whole daemon, a bounded
//! ring buffer for clients that reconnect, and per-connection subscribers.

use crossbeam_channel::Sender;
use std::collections::VecDeque;
use std::sync::Mutex;
use wrangle_api::{Event, EventEnvelope, Notification, SubscribeParams, Subscribed, Topic};

/// Events kept for `since_seq` catch-up.
pub const RING: usize = 20_000;

pub struct Bus {
    inner: Mutex<Inner>,
}

struct Inner {
    /// The number before this daemon's first event.
    base: u64,
    seq: u64,
    ring: VecDeque<EventEnvelope>,
    subs: Vec<Sub>,
}

struct Sub {
    conn: u64,
    topics: Vec<Topic>,
    owner: Option<String>,
    /// The connection's outgoing lines.
    tx: Sender<String>,
}

impl Sub {
    fn wants(&self, e: &Event) -> bool {
        wants(&self.topics, self.owner.as_deref(), e)
    }
}

/// Does a subscription to `topics` (all when empty) and `owner` (one job,
/// or all) receive `e`?
pub fn wants(topics: &[Topic], owner: Option<&str>, e: &Event) -> bool {
    (topics.is_empty() || topics.contains(&e.topic()))
        && match owner {
            Some(o) => e.owner() == Some(o),
            None => true,
        }
}

fn line(env: &EventEnvelope) -> String {
    let n = Notification {
        jsonrpc: "2.0".into(),
        method: wrangle_api::EVENT_NOTIFICATION.into(),
        params: serde_json::to_value(env).expect("event serialises"),
    };
    let mut s = serde_json::to_string(&n).expect("notification serialises");
    s.push('\n');
    s
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

impl Default for Bus {
    fn default() -> Self {
        Bus::starting_at(0)
    }
}

impl Bus {
    /// A bus whose first event is `base + 1`. The daemon starts at the time
    /// it started, in microseconds, so sequence numbers keep growing across
    /// restarts and a client from before one sees that it missed events.
    pub fn starting_at(base: u64) -> Self {
        Bus {
            inner: Mutex::new(Inner {
                base,
                seq: base,
                ring: VecDeque::new(),
                subs: Vec::new(),
            }),
        }
    }
}

impl Bus {
    pub fn publish(&self, event: Event) -> u64 {
        let mut g = self.inner.lock().expect("bus");
        g.seq += 1;
        let env = EventEnvelope {
            seq: g.seq,
            time: now(),
            event,
        };
        let mut text = None;
        g.subs.retain(|s| {
            if !s.wants(&env.event) {
                return true;
            }
            let t = text.get_or_insert_with(|| line(&env));
            // A closed connection drops its subscription, and so does one
            // that stopped reading: its queue is full (see `server::QUEUE`).
            // Nothing here ever waits for a client.
            s.tx.try_send(t.clone()).is_ok()
        });
        if g.ring.len() == RING {
            g.ring.pop_front();
        }
        g.ring.push_back(env);
        g.seq
    }

    pub fn last_seq(&self) -> u64 {
        self.inner.lock().expect("bus").seq
    }

    /// Registers (or replaces) the subscription of `conn`, first queueing
    /// the buffered events after `since_seq`.
    pub fn subscribe(&self, conn: u64, p: &SubscribeParams, tx: Sender<String>) -> Subscribed {
        let mut g = self.inner.lock().expect("bus");
        g.subs.retain(|s| s.conn != conn);
        let sub = Sub {
            conn,
            topics: p.topics.clone(),
            owner: p.job_id.clone(),
            tx,
        };
        let mut missed = false;
        if let Some(mut since) = p.since_seq {
            // 0: everything this daemon has.
            if since == 0 {
                since = g.base;
            }
            // Higher than anything published: the client's number came from
            // somewhere else (a clock that went back between restarts). It
            // may have missed anything; send all that is left.
            if since > g.seq {
                missed = true;
                since = g.base;
            }
            let oldest = g.ring.front().map_or(g.seq.saturating_add(1), |e| e.seq);
            missed |= since.saturating_add(1) < oldest && since < g.seq;
            for env in g.ring.iter().filter(|e| e.seq > since) {
                if sub.wants(&env.event) && sub.tx.try_send(line(env)).is_err() {
                    // Its queue is full: the client isn't reading.
                    return Subscribed {
                        seq: g.seq,
                        missed: true,
                    };
                }
            }
        }
        let seq = g.seq;
        g.subs.push(sub);
        Subscribed { seq, missed }
    }

    pub fn unsubscribe(&self, conn: u64) {
        self.inner
            .lock()
            .expect("bus")
            .subs
            .retain(|s| s.conn != conn);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wrangle_api::JobState;

    fn ev(id: &str) -> Event {
        Event::JobState {
            job_id: id.into(),
            state: JobState::Running,
            resumed: false,
            reason: None,
            refusal: None,
        }
    }

    #[test]
    fn filters_and_replay() {
        let bus = Bus::default();
        bus.publish(ev("a"));
        bus.publish(ev("b"));
        let (tx, rx) = crossbeam_channel::unbounded();
        let s = bus.subscribe(
            1,
            &SubscribeParams {
                topics: vec![Topic::Jobs],
                job_id: Some("b".into()),
                since_seq: Some(0),
            },
            tx,
        );
        assert_eq!(s.seq, 2);
        assert!(!s.missed);
        bus.publish(ev("a"));
        bus.publish(ev("b"));
        let got: Vec<String> = rx.try_iter().collect();
        assert_eq!(got.len(), 2, "{got:?}");
        assert!(got[0].contains("\"seq\":2") && got[1].contains("\"seq\":4"));
        bus.unsubscribe(1);
        bus.publish(ev("b"));
        assert!(rx.try_recv().is_err());
    }
}
