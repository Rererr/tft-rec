//! 録画が終わったあとの解析を、別プロセス（`tft-player --analyze`）で 1 本ずつ低い優先度で動かす。
//! 常駐側は子プロセスを起動して終わりを待つだけで、解析の負荷を持たない。次の試合が始まったら、
//! 自分が起動した子プロセスだけを止めて、その録画を先頭に戻す。

use std::collections::VecDeque;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const IDLE_PRIORITY_CLASS: u32 = 0x0000_0040;

pub struct AnalysisQueue {
    command: Box<dyn Fn(&Path) -> Command + Send>,
    queue: VecDeque<PathBuf>,
    running: Option<(Child, PathBuf)>,
}

impl AnalysisQueue {
    /// `command` は録画のパスを受け取り、解析を行うコマンドを返す。
    pub fn new(command: Box<dyn Fn(&Path) -> Command + Send>) -> Self {
        Self {
            command,
            queue: VecDeque::new(),
            running: None,
        }
    }

    /// `player` の `--analyze` で解析する。
    pub fn with_player(player: PathBuf) -> Self {
        Self::new(Box::new(move |video| {
            let mut command = Command::new(&player);
            command.arg("--analyze").arg(video);
            command
        }))
    }

    pub fn enqueue(&mut self, video: PathBuf) {
        if self.queue.contains(&video) || self.running.as_ref().is_some_and(|(_, v)| *v == video) {
            return;
        }
        self.queue.push_back(video);
    }

    /// 解析が動いているか、待っているものがあるか。
    pub fn busy(&self) -> bool {
        self.running.is_some() || !self.queue.is_empty()
    }

    /// 1 秒ごとに呼ぶ。起きたことを日本語の 1 行ずつで返す。
    pub fn tick(&mut self, in_match: bool) -> Vec<String> {
        let mut log = Vec::new();
        if in_match {
            if let Some((mut child, video)) = self.running.take() {
                let _ = child.kill();
                let _ = child.wait();
                log.push(format!(
                    "試合が始まったため、{} の解析を中断しました（あとでやり直します）",
                    display(&video)
                ));
                self.queue.push_front(video);
            }
            return log;
        }
        if let Some((child, video)) = &mut self.running {
            match child.try_wait() {
                Ok(None) => return log,
                Ok(Some(status)) if status.success() => {
                    log.push(format!("{} の解析が終わりました", display(video)));
                }
                Ok(Some(status)) => log.push(format!(
                    "{} の解析が失敗しました（{status}）",
                    display(video)
                )),
                Err(e) => log.push(format!(
                    "{} の解析の状態を取得できません: {e}",
                    display(video)
                )),
            }
            self.running = None;
        }
        while self.running.is_none() {
            let Some(video) = self.queue.pop_front() else {
                break;
            };
            let mut command = (self.command)(&video);
            command.creation_flags(CREATE_NO_WINDOW | IDLE_PRIORITY_CLASS);
            match command.spawn() {
                Ok(child) => self.running = Some((child, video)),
                Err(e) => log.push(format!("{} の解析を始められません: {e}", display(&video))),
            }
        }
        log
    }
}

fn display(video: &Path) -> String {
    video
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn quick() -> Box<dyn Fn(&Path) -> Command + Send> {
        Box::new(|_| {
            let mut command = Command::new("cmd");
            command.args(["/C", "exit", "0"]);
            command
        })
    }

    fn slow() -> Box<dyn Fn(&Path) -> Command + Send> {
        Box::new(|_| {
            let mut command = Command::new("ping");
            command.args(["-n", "60", "127.0.0.1"]);
            command
        })
    }

    #[test]
    fn queued_recordings_run_one_at_a_time_in_order() {
        let mut queue = AnalysisQueue::new(quick());
        queue.enqueue(PathBuf::from("a.mp4"));
        queue.enqueue(PathBuf::from("b.mp4"));
        queue.enqueue(PathBuf::from("a.mp4"));
        let mut finished = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(20);
        while queue.busy() && Instant::now() < deadline {
            finished.extend(
                queue
                    .tick(false)
                    .into_iter()
                    .filter(|l| l.contains("終わりました")),
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(
            finished,
            ["a.mp4 の解析が終わりました", "b.mp4 の解析が終わりました"]
        );
    }

    #[test]
    fn match_start_stops_the_child_and_requeues_it_first() {
        let mut queue = AnalysisQueue::new(slow());
        queue.enqueue(PathBuf::from("a.mp4"));
        queue.enqueue(PathBuf::from("b.mp4"));
        queue.tick(false);
        assert!(queue.running.is_some());
        let log = queue.tick(true);
        assert!(log[0].contains("中断"), "{log:?}");
        assert!(queue.running.is_none());
        assert_eq!(
            queue.queue,
            [PathBuf::from("a.mp4"), PathBuf::from("b.mp4")]
        );
        // 試合中は始めない
        assert!(queue.tick(true).is_empty());
        assert!(queue.running.is_none());
        queue.tick(false);
        assert!(queue.running.is_some());
        let (mut child, _) = queue.running.take().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
    }

    #[test]
    fn missing_program_is_reported_and_skipped() {
        let mut queue = AnalysisQueue::with_player(PathBuf::from("C:/no/such/tft-player.exe"));
        queue.enqueue(PathBuf::from("a.mp4"));
        let log = queue.tick(false);
        assert!(log[0].contains("始められません"), "{log:?}");
        assert!(!queue.busy());
    }
}
