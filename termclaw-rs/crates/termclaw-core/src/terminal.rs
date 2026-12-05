//! Headless terminal mirror (replaces @xterm/headless + addon-serialize in session.js).
//! Feeds PTY output into a vt100 parser so the backend can answer `serialize` (reattach
//! snapshot), MCP `read_output` (`lines`), OSC 7 cwd tracking and bracketed-paste queries.

use std::num::NonZeroU16;

pub const SCROLLBACK: usize = 5000;
pub const SERIALIZE_SCROLLBACK: usize = 2000;

#[derive(Default)]
pub struct Events {
    pub cwd: Option<String>,
    pub title: Option<String>,
    pub bells: u64,
}

impl vt100::Callbacks for Events {
    fn audible_bell(&mut self, _: &mut vt100::Screen) {
        self.bells += 1;
    }
    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        self.title = Some(String::from_utf8_lossy(title).into_owned());
    }
    fn unhandled_osc(&mut self, _: &mut vt100::Screen, params: &[&[u8]]) {
        // OSC 7 ; file://host/path  (params are split on ';')
        if params.first() == Some(&&b"7"[..]) && params.len() >= 2 {
            let url = String::from_utf8_lossy(&params[1..].join(&b';')).into_owned();
            if let Some(p) = osc7_path(&url) {
                self.cwd = Some(p);
            }
        }
    }
}

fn osc7_path(url: &str) -> Option<String> {
    let rest = url.strip_prefix("file://")?;
    let path = &rest[rest.find('/')?..];
    Some(percent_decode(path))
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub struct Terminal {
    parser: vt100::Parser<Events>,
}

fn nz(v: u16) -> NonZeroU16 {
    NonZeroU16::new(v.max(1)).unwrap()
}

impl Terminal {
    pub fn new(cols: u16, rows: u16) -> Self {
        Self { parser: vt100::Parser::new_with_callbacks(nz(rows), nz(cols), SCROLLBACK, Events::default()) }
    }

    pub fn write(&mut self, data: &str) {
        self.parser.process(data.as_bytes());
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.parser.screen_mut().set_size(nz(rows), nz(cols));
    }

    pub fn events(&self) -> &Events {
        self.parser.callbacks()
    }

    pub fn bracketed_paste(&self) -> bool {
        self.parser.screen().bracketed_paste()
    }

    pub fn alternate_screen(&self) -> bool {
        self.parser.screen().alternate_screen()
    }

    /// Current 0-based cursor position `(row, col)`.
    pub fn cursor_position(&self) -> (u16, u16) {
        self.parser.screen().cursor_position()
    }

    /// Scrollback rows (oldest first) as plain text, at most `max` rows.
    fn scrollback_rows(&mut self, max: usize) -> Vec<String> {
        let screen = self.parser.screen_mut();
        let (rows, cols) = screen.size();
        let rows = rows.get() as usize;
        screen.set_scrollback(usize::MAX);
        let total = screen.scrollback();
        let mut offset = total;
        let mut out = Vec::with_capacity(total);
        while offset > 0 {
            screen.set_scrollback(offset);
            let n = offset.min(rows);
            out.extend(screen.rows(0, cols.get()).take(n).map(|r| r.trim_end().to_string()));
            offset -= n;
        }
        screen.set_scrollback(0);
        let skip = out.len().saturating_sub(max);
        out.split_off(skip)
    }

    /// Escape-sequence snapshot that recreates scrollback + screen + input modes in xterm.js.
    pub fn serialize(&mut self) -> String {
        let back = self.scrollback_rows(SERIALIZE_SCROLLBACK);
        let rows = self.parser.screen().size().0.get() as usize;
        let mut s = String::new();
        if !back.is_empty() {
            s.push_str(&back.join("\r\n"));
            // push every scrollback row off the visible screen before repainting it
            s.push_str(&"\r\n".repeat(rows));
        }
        s.push_str(&self.parser.screen().contents_formatted());
        s.push_str(&self.parser.screen().input_mode_formatted());
        s
    }

    /// Last `n` non-trailing-blank lines (scrollback + screen) as plain text.
    pub fn lines(&mut self, n: usize) -> Vec<String> {
        let mut all = self.scrollback_rows(SCROLLBACK);
        let cols = self.parser.screen().size().1.get();
        all.extend(self.parser.screen().rows(0, cols).map(|r| r.trim_end().to_string()));
        while all.last().is_some_and(|l| l.is_empty()) {
            all.pop();
        }
        let skip = all.len().saturating_sub(n);
        all.split_off(skip)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_lines_across_scrollback() {
        let mut t = Terminal::new(20, 3);
        for i in 0..10 {
            t.write(&format!("line {i}\r\n"));
        }
        assert_eq!(t.lines(3), vec!["line 7", "line 8", "line 9"]);
        assert_eq!(t.lines(100).len(), 10);
    }

    #[test]
    fn serialize_replays_into_fresh_parser() {
        let mut t = Terminal::new(20, 3);
        for i in 0..6 {
            t.write(&format!("\x1b[31mrow{i}\x1b[0m\r\n"));
        }
        t.write("\x1b[?2004h$ ");
        let snap = t.serialize();
        let mut u = Terminal::new(20, 3);
        u.write(&snap);
        assert_eq!(u.lines(100), t.lines(100));
        assert!(u.bracketed_paste());
        assert_eq!(u.parser.screen().cursor_position(), t.parser.screen().cursor_position());
    }

    #[test]
    fn osc7_cwd_and_title() {
        let mut t = Terminal::new(20, 3);
        t.write("\x1b]7;file://mac.local/Users/me/My%20Dir\x07\x1b]0;hello\x07\x07");
        assert_eq!(t.events().cwd.as_deref(), Some("/Users/me/My Dir"));
        assert_eq!(t.events().title.as_deref(), Some("hello"));
        assert_eq!(t.events().bells, 1);
    }

    #[test]
    fn resize_keeps_content() {
        let mut t = Terminal::new(20, 5);
        t.write("abc\r\ndef\r\n");
        t.resize(40, 2);
        t.resize(10, 8);
        assert!(t.lines(10).iter().any(|l| l == "def"));
    }
}
