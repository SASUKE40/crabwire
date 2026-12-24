//! Server-sent events parser, shared with the Claude Code channel. Bytes may be split anywhere.

use crate::{Error, Result};

/// Large enough for a `drop.put` job.
const MAX_FRAME: usize = 32 * 1024 * 1024;

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Frame {
    pub event: Option<String>,
    pub id: Option<String>,
    /// `data` lines joined with a newline; `None` without any.
    pub data: Option<String>,
}

#[derive(Default)]
pub struct Parser {
    line: Vec<u8>,
    frame: Frame,
    size: usize,
}

impl Parser {
    pub fn feed(&mut self, chunk: &[u8]) -> Result<Vec<Frame>> {
        let mut out = vec![];
        for part in chunk.split_inclusive(|b| *b == b'\n') {
            self.size += part.len();
            if self.size > MAX_FRAME {
                return Err(Error::upstream("the event stream sent an oversized frame"));
            }
            self.line.extend_from_slice(part);
            if part.ends_with(b"\n") {
                let line = std::mem::take(&mut self.line);
                let line = String::from_utf8_lossy(&line);
                self.accept(line.trim_end_matches('\n').trim_end_matches('\r'), &mut out);
            }
        }
        Ok(out)
    }

    fn accept(&mut self, line: &str, out: &mut Vec<Frame>) {
        if line.is_empty() {
            self.size = 0;
            let frame = std::mem::take(&mut self.frame);
            if frame != Frame::default() {
                out.push(frame);
            }
            return;
        }
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => self.frame.event = Some(value.into()),
            "id" => self.frame.id = Some(value.into()),
            "data" => match &mut self.frame.data {
                Some(data) => {
                    data.push('\n');
                    data.push_str(value);
                }
                none => *none = Some(value.into()),
            },
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn any_split_gives_the_same_frames() {
        let text =
            ": hi\r\n\r\nretry: 3000\nid: 7\r\nevent: item\r\ndata: h\u{e9}llo \u{1f980}\ndata:  two\r\n\r\ndata\n\n";
        let want = [
            Frame { event: Some("item".into()), id: Some("7".into()), data: Some("h\u{e9}llo \u{1f980}\n two".into()) },
            Frame { data: Some(String::new()), ..Frame::default() },
        ];
        for size in 1..text.len() {
            let mut parser = Parser::default();
            let got: Vec<_> = text.as_bytes().chunks(size).flat_map(|c| parser.feed(c).unwrap()).collect();
            assert_eq!(got, want, "chunks of {size}");
        }
    }

    #[test]
    fn frames_are_bounded() {
        let mut parser = Parser::default();
        let chunk = vec![b'x'; MAX_FRAME];
        assert!(parser.feed(&chunk).is_ok());
        assert!(parser.feed(b"x").is_err());
    }
}
