//! 壁纸子进程控制(Tauri 已移除,只保留 GPUI 前端需要的最小接口)。

use std::io::Write;
use std::process::{Child, ChildStdin};
use std::sync::Mutex;

use crate::ipc::Command;

pub struct ChildCtl {
    child: Child,
    stdin: Mutex<ChildStdin>,
}

impl ChildCtl {
    pub fn from_child(child: Child, stdin: ChildStdin) -> Self {
        Self {
            child,
            stdin: Mutex::new(stdin),
        }
    }

    /// 直接下发拼好的 JSON 行(serde 默认值兜底)。
    pub fn send_raw(&self, line: &str) -> Result<(), String> {
        let mut w = self.stdin.lock().map_err(|e| e.to_string())?;
        w.write_all(line.as_bytes())
            .and_then(|_| w.write_all(b"\n"))
            .and_then(|_| w.flush())
            .map_err(|e| e.to_string())
    }

    #[allow(dead_code)]
    pub fn send(&self, cmd: &Command) -> Result<(), String> {
        let line = serde_json::to_string(cmd).map_err(|e| e.to_string())?;
        self.send_raw(&line)
    }

    pub fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    pub fn kill_and_wait(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
