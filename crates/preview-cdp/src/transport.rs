//! DevTools protocol transport over `--remote-debugging-pipe`: JSON messages, each terminated
//! by a NUL byte.
//!
//! Adapted from `graiz/KittyBrowser` v0.4.0 `src/engine/cdp.rs` (MIT, Copyright (c) 2026
//! Gregory Raiz).

use serde_json::{Value, json};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};

pub(crate) struct Sender {
    pipe: File,
}

impl Sender {
    pub(crate) fn new(pipe: File) -> Self {
        Sender { pipe }
    }

    /// Sends command `id`. `session` targets an attached target; without it the command goes to
    /// the browser itself.
    pub(crate) fn send(
        &mut self,
        id: u64,
        method: &str,
        params: Value,
        session: Option<&str>,
    ) -> io::Result<()> {
        let mut message = json!({"id": id, "method": method, "params": params});
        if let Some(session) = session {
            message["sessionId"] = json!(session);
        }
        let mut bytes = serde_json::to_vec(&message)?;
        bytes.push(0);
        self.pipe.write_all(&bytes)
    }
}

pub(crate) struct Receiver {
    pipe: BufReader<File>,
    buf: Vec<u8>,
}

impl Receiver {
    pub(crate) fn new(pipe: File) -> Self {
        Receiver {
            pipe: BufReader::with_capacity(1 << 16, pipe),
            buf: Vec::new(),
        }
    }

    /// The next message, or `None` once the browser has closed the pipe.
    pub(crate) fn recv(&mut self) -> io::Result<Option<Value>> {
        self.buf.clear();
        if self.pipe.read_until(0, &mut self.buf)? == 0 {
            return Ok(None);
        }
        if self.buf.last() == Some(&0) {
            self.buf.pop();
        }
        Ok(Some(serde_json::from_slice(&self.buf)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nul_delimited_round_trip_then_eof() {
        let path = std::env::temp_dir().join(format!(
            "preview-cdp-transport-{}-{:x}",
            std::process::id(),
            rand::random::<u64>()
        ));
        struct Remove(std::path::PathBuf);
        impl Drop for Remove {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        let _guard = Remove(path.clone());
        let mut sender = Sender::new(File::create(&path).unwrap());
        sender
            .send(1, "Page.enable", json!({}), Some("S1"))
            .unwrap();
        sender
            .send(2, "Browser.close", json!({"x": "a\u{0}b"}), None)
            .unwrap();
        drop(sender);
        let raw = std::fs::read(&path).unwrap();
        assert_eq!(raw.iter().filter(|&&b| b == 0).count(), 2);

        let mut receiver = Receiver::new(File::open(&path).unwrap());
        let first = receiver.recv().unwrap().unwrap();
        assert_eq!(first["id"], 1);
        assert_eq!(first["method"], "Page.enable");
        assert_eq!(first["sessionId"], "S1");
        let second = receiver.recv().unwrap().unwrap();
        assert_eq!(second["params"]["x"], "a\u{0}b");
        assert!(second.get("sessionId").is_none());
        assert!(receiver.recv().unwrap().is_none());
    }
}
