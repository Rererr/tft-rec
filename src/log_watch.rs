//! TFT.log を追尾して、試合の開始と終了を判定する。ゲームのプロセスには触れない。

use std::fs::File;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchEvent {
    Started,
    Ended,
}

/// 試合サーバーへの接続は `Browse: <IP>:<port>/...`、ロビーへの復帰は `Browse: /...` と記録される。
/// セット番号入りのモード名はパッチで変わるので判定に使わない。
pub fn parse_line(line: &str) -> Option<MatchEvent> {
    let (_, url) = line.split_once("LogNet: Browse: ")?;
    if url.starts_with('/') {
        Some(MatchEvent::Ended)
    } else {
        Some(MatchEvent::Started)
    }
}

pub struct LogTail {
    path: PathBuf,
    offset: u64,
    partial: Vec<u8>,
}

impl LogTail {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            offset: 0,
            partial: Vec::new(),
        }
    }

    pub fn exists(&self) -> bool {
        self.path.exists()
    }

    /// 前回以降に追記された行から、最後に起きた開始・終了を返す。
    pub fn poll(&mut self) -> std::io::Result<Option<MatchEvent>> {
        let mut file = match File::open(&self.path) {
            Ok(file) => file,
            // クライアントの起動直後はログの入れ替え中で存在しないことがある
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let len = file.metadata()?.len();
        if len < self.offset {
            // クライアントが再起動して新しいログになった
            self.offset = 0;
            self.partial.clear();
        }
        if len == self.offset {
            return Ok(None);
        }
        file.seek(SeekFrom::Start(self.offset))?;
        self.offset += file.read_to_end(&mut self.partial)? as u64;

        let Some(end) = self.partial.iter().rposition(|b| *b == b'\n') else {
            return Ok(None);
        };
        let rest = self.partial.split_off(end + 1);
        let complete = std::mem::replace(&mut self.partial, rest);
        Ok(String::from_utf8_lossy(&complete)
            .lines()
            .filter_map(parse_line)
            .next_back())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const CONNECT: &str = "[2026.12.28-16.34.23:018][668]LogNet: Browse: 192.0.2.1:7128/Mode_Bootstrap/Bootstrap?PlayerKey=x\n";
    const LOBBY: &str =
        "[2026.12.28-17.08.21:329][636]LogNet: Browse: /Mode_Bootstrap/Bootstrap?closed\n";

    #[test]
    fn connecting_to_server_starts_match() {
        assert_eq!(parse_line(CONNECT), Some(MatchEvent::Started));
    }

    #[test]
    fn returning_to_local_map_ends_match() {
        assert_eq!(parse_line(LOBBY), Some(MatchEvent::Ended));
    }

    #[test]
    fn duplicate_status_line_is_ignored() {
        let line = r#"LogGlobalStatus: UEngine::Browse Started Browse: "192.0.2.1:7128/Mode""#;
        assert_eq!(parse_line(line), None);
    }

    #[test]
    fn tail_handles_partial_lines_and_rotation() {
        let path = std::env::temp_dir().join(format!("tft-tail-{}.log", std::process::id()));
        let (head, rest) = CONNECT.split_at(60);
        std::fs::write(&path, head).unwrap();
        let mut tail = LogTail::new(path.clone());
        assert_eq!(tail.poll().unwrap(), None);

        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        f.write_all(rest.as_bytes()).unwrap();
        assert_eq!(tail.poll().unwrap(), Some(MatchEvent::Started));
        assert_eq!(tail.poll().unwrap(), None);
        drop(f);

        std::fs::write(&path, LOBBY).unwrap();
        assert_eq!(tail.poll().unwrap(), Some(MatchEvent::Ended));
        std::fs::remove_file(&path).unwrap();
        assert_eq!(tail.poll().unwrap(), None);
    }
}
