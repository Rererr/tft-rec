//! プレイヤーから頼まれた解析を、1 本ずつ低い優先度で順番に動かす。

use serde_json::{Value, json};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use tft_recorder::analyze::{Environment, analyze};
use tft_recorder::marks::Status;
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
};

struct Current {
    video: PathBuf,
    progress: f32,
    message: String,
}

#[derive(Default)]
struct State {
    current: Option<Current>,
    queue: VecDeque<PathBuf>,
    worker_running: bool,
}

#[derive(Clone, Default)]
pub struct Jobs {
    state: Arc<Mutex<State>>,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

fn file_name(video: &Path) -> String {
    video
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

impl Jobs {
    pub fn enqueue(&self, video: PathBuf) {
        let start_worker = {
            let mut state = lock(&self.state);
            let known = state.current.as_ref().is_some_and(|c| c.video == video)
                || state.queue.contains(&video);
            if known {
                return;
            }
            state.queue.push_back(video);
            !std::mem::replace(&mut state.worker_running, true)
        };
        if start_worker {
            let jobs = self.clone();
            std::thread::spawn(move || jobs.work());
        }
    }

    fn work(&self) {
        // この解析が、再生や他のアプリの邪魔にならないようにする（失敗しても解析は続けられる）
        let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) };
        loop {
            let path = {
                let mut state = lock(&self.state);
                let Some(video) = state.queue.pop_front() else {
                    state.worker_running = false;
                    state.current = None;
                    return;
                };
                state.current = Some(Current {
                    video: video.clone(),
                    progress: 0.0,
                    message: "準備しています".into(),
                });
                video
            };
            // 順番を待つ間に消された録画。解析すると、失敗の目印だけが残ってしまう
            if !path.exists() {
                continue;
            }
            let name = file_name(&path);
            let result = Environment::from_system().and_then(|env| {
                analyze(&path, &env, &mut |progress, message| {
                    if let Some(current) = lock(&self.state).current.as_mut() {
                        current.progress = progress;
                        current.message = message.to_owned();
                    }
                })
            });
            match result {
                Ok(marks) if marks.status == Status::Failed => {
                    eprintln!("{name}: 解析に失敗: {}", marks.note.unwrap_or_default());
                }
                Ok(_) => {}
                Err(e) => eprintln!("{name}: {e}"),
            }
        }
    }

    pub fn snapshot(&self) -> Value {
        let state = lock(&self.state);
        json!({
            "current": state.current.as_ref().map(|c| json!({
                "name": file_name(&c.video), "progress": c.progress, "message": c.message,
            })),
            "queue": state.queue.iter().map(|v| file_name(v)).collect::<Vec<_>>(),
        })
    }
}
