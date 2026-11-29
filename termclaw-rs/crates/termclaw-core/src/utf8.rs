//! Streaming UTF-8 decoding: PTY reads can split a multi-byte sequence across chunks.
//! The decoder holds back an incomplete trailing sequence (max 3 bytes) until the next chunk.

#[derive(Default)]
pub struct Utf8Decoder {
    pending: Vec<u8>,
}

impl Utf8Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Decodes `input`, prefixed by any bytes held back from the previous call.
    /// Invalid sequences become U+FFFD; an incomplete tail is kept for later.
    pub fn decode(&mut self, input: &[u8]) -> String {
        let mut buf = std::mem::take(&mut self.pending);
        buf.extend_from_slice(input);
        let cut = incomplete_tail_start(&buf);
        self.pending = buf.split_off(cut);
        match String::from_utf8(buf) {
            Ok(s) => s,
            Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
        }
    }

    /// Flushes held-back bytes (e.g. at EOF) as replacement characters.
    pub fn finish(&mut self) -> String {
        let rest = std::mem::take(&mut self.pending);
        String::from_utf8_lossy(&rest).into_owned()
    }
}

/// Index where an incomplete (but so far valid-looking) trailing sequence starts, or `len`.
fn incomplete_tail_start(b: &[u8]) -> usize {
    let n = b.len();
    for i in 1..=n.min(3) {
        let c = b[n - i];
        if c & 0xC0 == 0x80 {
            continue; // continuation byte, keep looking for the lead byte
        }
        let need = match c {
            0xC2..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF4 => 4,
            _ => 1, // ASCII or invalid lead: nothing to hold back
        };
        return if need > i { n - i } else { n };
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passes_ascii_through() {
        let mut d = Utf8Decoder::new();
        assert_eq!(d.decode(b"hello"), "hello");
        assert_eq!(d.finish(), "");
    }

    #[test]
    fn joins_split_sequences_at_every_boundary() {
        let text = "aä€😀z";
        let bytes = text.as_bytes();
        for split in 0..=bytes.len() {
            let mut d = Utf8Decoder::new();
            let mut out = d.decode(&bytes[..split]);
            out += &d.decode(&bytes[split..]);
            assert_eq!(out, text, "split at {split}");
        }
    }

    #[test]
    fn byte_by_byte() {
        let text = "日本語 🎉 ok";
        let mut d = Utf8Decoder::new();
        let out: String = text.as_bytes().iter().map(|b| d.decode(&[*b])).collect();
        assert_eq!(out, text);
    }

    #[test]
    fn invalid_bytes_become_replacement() {
        let mut d = Utf8Decoder::new();
        assert_eq!(d.decode(b"a\xFFb"), "a\u{FFFD}b");
        // stray continuation byte at the end is not held back forever
        assert_eq!(d.decode(b"x\x80"), "x\u{FFFD}");
    }

    #[test]
    fn finish_flushes_truncated_tail() {
        let mut d = Utf8Decoder::new();
        assert_eq!(d.decode(&"€".as_bytes()[..2]), "");
        assert_eq!(d.finish(), "\u{FFFD}");
    }
}
