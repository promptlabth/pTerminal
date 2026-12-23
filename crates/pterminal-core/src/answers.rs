//! What an agent said, read from the end of its transcript (JSONL, as Claude
//! Code writes it).

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

/// How far back the first read goes. Tool results between two answers can be
/// several megabytes, screenshots above all.
const TAIL: u64 = 8 * 1024 * 1024;

/// The last answers of one transcript, kept up to date as it grows.
pub struct Answers {
    path: PathBuf,
    max: usize,
    /// Everything before this has been read.
    read_to: u64,
    /// Oldest first.
    pub texts: Vec<String>,
}

impl Answers {
    pub fn new(path: PathBuf, max: usize) -> Self {
        Self { path, max, read_to: 0, texts: Vec::new() }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Reads what was added since the last call. A file that cannot be read
    /// changes nothing.
    pub fn update(&mut self) {
        let _ = self.read_new();
    }

    fn read_new(&mut self) -> std::io::Result<()> {
        let mut f = std::fs::File::open(&self.path)?;
        let len = f.metadata()?.len();
        if len < self.read_to {
            // Written anew.
            (self.read_to, self.texts) = (0, Vec::new());
        }
        let start = self.read_to.max(len.saturating_sub(TAIL));
        f.seek(SeekFrom::Start(start))?;
        let mut new = Vec::new();
        f.take(len - start).read_to_end(&mut new)?;
        // A line still being written waits for its end.
        let Some(end) = new.iter().rposition(|b| *b == b'\n') else { return Ok(()) };
        self.read_to = start + end as u64 + 1;
        self.texts.extend(recent(&String::from_utf8_lossy(&new[..end]), self.max));
        let extra = self.texts.len().saturating_sub(self.max);
        self.texts.drain(..extra);
        Ok(())
    }
}

/// The last `max` answers in `tail`, oldest first. Its first line may be cut
/// short.
fn recent(tail: &str, max: usize) -> Vec<String> {
    let mut found = Vec::new();
    for line in tail.lines().rev() {
        if found.len() == max {
            break;
        }
        // Most of a transcript is tool traffic; skip parsing it.
        if !line.contains("\"assistant\"") || !line.contains("\"text\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else { continue };
        if v["type"] != "assistant" || v["isSidechain"] == true {
            continue;
        }
        let text = v["message"]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|c| c["type"] == "text")
            .filter_map(|c| c["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        if !text.trim().is_empty() {
            found.push(text);
        }
    }
    found.reverse();
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_come_out_in_order_without_tool_traffic_or_subagents() {
        let log = [
            r#"cut": "assistant", "text"}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"one"}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"text","text":"assistant"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","name":"text"}]}}"#,
            r#"{"type":"assistant","isSidechain":true,"message":{"content":[{"type":"text","text":"sub"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":"สอง"},{"type":"text","text":"b"}]}}"#,
            r#"{"type":"assistant","message":{"content":[{"type":"text","text":" "}]}}"#,
        ]
        .join("\n");
        assert_eq!(recent(&log, 9), ["one", "สอง\n\nb"]);
        assert_eq!(recent(&log, 1), ["สอง\n\nb"]);
    }

    #[test]
    fn a_growing_transcript_is_read_on_from_where_it_was() {
        use std::io::Write;
        let said = |t: &str| format!(r#"{{"type":"assistant","message":{{"content":[{{"type":"text","text":"{t}"}}]}}}}"#);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.jsonl");
        let mut a = Answers::new(path.clone(), 2);
        a.update();
        assert!(a.texts.is_empty(), "no file yet");

        // The answer is still found behind a few megabytes of tool results.
        std::fs::write(&path, format!("{}\n{}\n", said("one"), "x".repeat(5 << 20))).unwrap();
        a.update();
        assert_eq!(a.texts, ["one"]);

        let mut f = std::fs::File::options().append(true).open(&path).unwrap();
        let (two, three) = (said("two"), said("three"));
        write!(f, "{two}\n{}", &three[..20]).unwrap();
        a.update();
        a.update();
        assert_eq!(a.texts, ["one", "two"], "half a line is not lost or read twice");
        writeln!(f, "{}", &three[20..]).unwrap();
        a.update();
        assert_eq!(a.texts, ["two", "three"]);

        std::fs::write(&path, said("new") + "\n").unwrap();
        a.update();
        assert_eq!(a.texts, ["new"]);
    }
}
