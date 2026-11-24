//! The event log: one JSON object per line (FR-020), `t_ms` counted from
//! time 0 on a monotonic clock. Events before time 0 are held until it is
//! known, then written with negative `t_ms`.

use std::io::Write;

use serde_json::{Map, Value};
use tokio::time::Instant;

pub struct EventLog {
    out: Box<dyn Write + Send>,
    /// Time 0, once known.
    t0: Option<Instant>,
    /// Events before time 0: when they happened, and the event.
    held: Vec<(Instant, Map<String, Value>)>,
}

impl EventLog {
    pub fn new(out: Box<dyn Write + Send>) -> EventLog {
        EventLog {
            out,
            t0: None,
            held: Vec::new(),
        }
    }

    /// Fix time 0 and write the events held until now.
    pub fn start(&mut self, t0: Instant) -> std::io::Result<()> {
        self.t0 = Some(t0);
        for (at, fields) in std::mem::take(&mut self.held) {
            self.write(at, fields)?;
        }
        self.out.flush()
    }

    /// Milliseconds since time 0 (negative before it); `None` until known.
    pub fn now_ms(&self) -> Option<i64> {
        self.t0.map(|t0| ms_between(t0, Instant::now()))
    }

    /// Record an event; `fields` must be a JSON object (anything else is
    /// recorded under `data`).
    pub fn emit(&mut self, event: &str, fields: Value) -> std::io::Result<()> {
        let mut map = Map::new();
        map.insert("t_ms".into(), Value::Null);
        map.insert("event".into(), Value::from(event));
        match fields {
            Value::Object(o) => map.extend(o),
            Value::Null => {}
            other => {
                map.insert("data".into(), other);
            }
        }
        let now = Instant::now();
        match self.t0 {
            None => {
                self.held.push((now, map));
                Ok(())
            }
            Some(_) => {
                self.write(now, map)?;
                self.out.flush()
            }
        }
    }

    fn write(&mut self, at: Instant, mut fields: Map<String, Value>) -> std::io::Result<()> {
        if let Some(t0) = self.t0 {
            fields.insert("t_ms".into(), Value::from(ms_between(t0, at)));
        }
        serde_json::to_writer(&mut self.out, &fields)?;
        self.out.write_all(b"\n")
    }

    /// Write anything still held (time 0 never came) and flush.
    pub fn finish(&mut self) -> std::io::Result<()> {
        if self.t0.is_none() {
            let first = self.held.first().map(|(at, _)| *at);
            if let Some(first) = first {
                self.start(first)?;
            }
        }
        self.out.flush()
    }
}

fn ms_between(t0: Instant, at: Instant) -> i64 {
    if at >= t0 {
        (at - t0).as_millis() as i64
    } else {
        -((t0 - at).as_millis() as i64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);
    impl Write for Shared {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn held_until_time_zero_then_negative() {
        let buf = Shared::default();
        let mut log = EventLog::new(Box::new(buf.clone()));
        log.emit("connect", serde_json::json!({"conn": 0})).unwrap();
        assert!(buf.0.lock().unwrap().is_empty());
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        log.start(Instant::now()).unwrap();
        log.emit("sent", serde_json::json!({"tx": "a"})).unwrap();
        let text = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["event"], "connect");
        assert!(lines[0]["t_ms"].as_i64().unwrap() <= -20);
        assert!(lines[1]["t_ms"].as_i64().unwrap() >= 0);
        assert_eq!(lines[1]["tx"], "a");
    }
}
