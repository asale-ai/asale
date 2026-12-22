//! Downstream HTTP framing only. Never send these comments through wsrelay.
pub const HEARTBEAT: &[u8] = b": keep-alive\n\n";

/// The start of a stream and a completed blank line are safe insertion points.
/// Keep the last three bytes across transport reads for LF and CRLF streams.
#[derive(Default)]
pub struct Boundary {
    tail: [u8; 3],
    started: bool,
}

impl Boundary {
    pub fn observe(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.started = true;
        let n = bytes.len().min(3);
        self.tail.rotate_left(n);
        self.tail[3 - n..].copy_from_slice(&bytes[bytes.len() - n..]);
    }

    pub fn safe(&self) -> bool {
        !self.started || self.tail.ends_with(b"\n\n") || self.tail == *b"\n\r\n"
    }
}

#[test]
fn split_events() {
    for newline in ["\n", "\r\n"] {
        let mut b = Boundary::default();
        assert!(b.safe());
        let event = format!("event: response{newline}data: 你好{newline}{newline}");
        for (i, byte) in event.bytes().enumerate() {
            b.observe(&[byte]);
            assert_eq!(b.safe(), i + 1 == event.len());
        }
        b.observe(b"data: 1\n\ndata: 2");
        assert!(!b.safe());
    }
}
