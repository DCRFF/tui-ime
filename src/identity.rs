//! 内部 PTY 前台进程身份镜像（tmux 兼容层，事件驱动）。
//!
//! tmux 只能看到 pane 的直接子进程（proxy），因此需要把内部 PTY 前台进程的
//! cwd 与程序名镜像出去：
//! - cwd：tmux `pane_current_path` 读 `/proc/<fg_pgrp>/cwd`，故把内部前台 cwd
//!   `chdir` 到 proxy 自身；
//! - 窗口名：tmux 3.5a `osdep_get_name` 读 `/proc/<pgrp>/cmdline` argv[0] 并
//!   经 `parse_window_name` 归一化；本模块用同一算法，再经后台 `tmux
//!   rename-window` 驱动（不进 I/O 路径）。
//!
//! 线程模型：I/O 线程仅向容量为 1 的通道 `try_send` 事件；watcher 线程
//! 空闲时阻塞 `recv()`（无定时器），活动后有限复查并在状态需要时于后台
//! 线程调用 tmux。

use std::env;
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::thread;
use std::time::{Duration, Instant};

use crate::window_name::parse_window_name;

/// 连续活动时两次 /proc 检查的最小间隔
const MIN_CHECK_INTERVAL: Duration = Duration::from_millis(25);
/// 一次 I/O 活动后的有限复查延迟（之后回到无限阻塞，不轮询）
const FOLLOW_UP_DELAYS: [Duration; 4] = [
    Duration::from_millis(20),
    Duration::from_millis(60),
    Duration::from_millis(150),
    Duration::from_millis(400),
];
/// 距上次活动超过该间隔视为「重新活跃」，触发一次 tmux 状态校正
const IDLE_GAP: Duration = Duration::from_millis(250);

/// I/O 线程持有的事件通知句柄（克隆安全；满时静默丢弃）
#[derive(Clone)]
pub struct IdentityNotifier {
    tx: SyncSender<()>,
}

impl IdentityNotifier {
    pub fn notify(&self) {
        let _ = self.tx.try_send(());
    }
}

/// watcher 入口：不在 tmux 内返回 None（不创建线程）
pub struct IdentityWatcher;

impl IdentityWatcher {
    pub fn spawn(child_pid: u32) -> Option<IdentityNotifier> {
        let tmux_pane = env::var("TMUX_PANE").ok().filter(|s| !s.is_empty())?;
        let (tx, rx) = mpsc::sync_channel(1);
        let watcher = Watcher::new(child_pid, tmux_pane);
        thread::Builder::new()
            .name("tui-ime-identity".to_string())
            .spawn(move || watcher.run(rx))
            .ok()?;
        Some(IdentityNotifier { tx })
    }
}

#[derive(Debug)]
struct Schedule {
    last_activity: Option<Instant>,
    last_check: Option<Instant>,
    immediate: bool,
    follow_up_idx: usize,
    reconcile: bool,
}

impl Schedule {
    fn new() -> Self {
        Self {
            last_activity: None,
            last_check: None,
            immediate: false,
            follow_up_idx: 0,
            reconcile: false,
        }
    }

    /// 记录一次 I/O 活动：重置复查序列；空闲间隔后重新活跃则标记 reconcile
    fn activity(&mut self, now: Instant) {
        let was_idle = self
            .last_activity
            .map_or(true, |t| now.duration_since(t) >= IDLE_GAP);
        self.last_activity = Some(now);
        self.immediate = true;
        self.follow_up_idx = 0;
        if was_idle {
            self.reconcile = true;
        }
    }

    fn allowed_at(&self, now: Instant) -> Instant {
        match self.last_check {
            Some(t) => (t + MIN_CHECK_INTERVAL).max(now),
            None => now,
        }
    }

    /// 下一次检查时刻；None = 无限期阻塞（无活动定时器）
    fn next_wake(&self, now: Instant) -> Option<Instant> {
        let allowed = self.allowed_at(now);
        if self.immediate {
            return Some(allowed);
        }
        let last_activity = self.last_activity?;
        let delay = FOLLOW_UP_DELAYS.get(self.follow_up_idx)?;
        Some(allowed.max(last_activity + *delay))
    }

    /// 到达 next_wake 时调用；Some(reconcile) 表示本次执行检查且是否需 tmux 校正
    fn begin_check(&mut self, now: Instant) -> Option<bool> {
        if self
            .last_check
            .is_some_and(|t| now.duration_since(t) < MIN_CHECK_INTERVAL)
        {
            return None;
        }
        let last_activity = self.last_activity?;
        let follow_due = FOLLOW_UP_DELAYS
            .get(self.follow_up_idx)
            .is_some_and(|d| now >= last_activity + *d);
        if !self.immediate && !follow_due {
            return None;
        }
        self.immediate = false;
        if follow_due {
            while let Some(delay) = FOLLOW_UP_DELAYS.get(self.follow_up_idx) {
                if now >= last_activity + *delay {
                    self.follow_up_idx += 1;
                } else {
                    break;
                }
            }
        }
        self.last_check = Some(now);
        Some(std::mem::take(&mut self.reconcile))
    }
}

#[derive(Debug)]
enum NamerState {
    Unclaimed,
    Owned { last_set_name: String },
    Disabled,
}

#[derive(Debug, PartialEq)]
enum NamerAction {
    None,
    Skip,
    Disable,
    Rename(String),
}

/// 纯决策：是否改名 / 让位 / 跳过（对应 spec §6.2）
fn decide(
    state: &NamerState,
    desired: &str,
    active: bool,
    window_name: &str,
    auto_rename: bool,
) -> NamerAction {
    match state {
        NamerState::Disabled => NamerAction::None,
        _ if !active => NamerAction::Skip,
        NamerState::Unclaimed => {
            if auto_rename {
                NamerAction::Rename(desired.to_string())
            } else {
                NamerAction::Disable
            }
        }
        NamerState::Owned { last_set_name } => {
            if window_name != last_set_name {
                NamerAction::Disable
            } else if desired != last_set_name {
                NamerAction::Rename(desired.to_string())
            } else {
                NamerAction::None
            }
        }
    }
}

struct Watcher {
    child_pid: u32,
    tmux_pane: String,
    last_cwd: Option<PathBuf>,
    last_fg: Option<String>,
    namer: NamerState,
}

impl Watcher {
    fn new(child_pid: u32, tmux_pane: String) -> Self {
        Self {
            child_pid,
            tmux_pane,
            last_cwd: None,
            last_fg: None,
            namer: NamerState::Unclaimed,
        }
    }

    fn run(mut self, rx: Receiver<()>) {
        let mut sched = Schedule::new();
        loop {
            let now = Instant::now();
            let wake = sched.next_wake(now);
            let got_event = match wake {
                None => match rx.recv() {
                    Ok(()) => true,
                    Err(_) => return,
                },
                Some(at) if at > now => match rx.recv_timeout(at - now) {
                    Ok(()) => true,
                    Err(RecvTimeoutError::Timeout) => false,
                    Err(RecvTimeoutError::Disconnected) => return,
                },
                Some(_) => rx.try_recv().is_ok(),
            };
            let now = Instant::now();
            if got_event {
                while rx.try_recv().is_ok() {}
                sched.activity(now);
            }
            if let Some(reconcile) = sched.begin_check(now) {
                self.check(reconcile);
            }
        }
    }

    /// 同步内部 PTY 前台进程的 cwd 与窗口名。
    /// 前台进程随时可能退出（读 stat 与读 cmdline/cwd 之间存在竞态），
    /// 所有失败静默忽略、保留上次有效值，下一轮检查自愈。
    fn check(&mut self, reconcile: bool) {
        let Some(pgid) = self.foreground_pgrp() else {
            return;
        };

        // cwd 镜像：跟随内部前台进程目录，tmux pane_current_path 即同步
        if let Ok(cwd) = fs::read_link(format!("/proc/{pgid}/cwd")) {
            if self.last_cwd.as_deref() != Some(cwd.as_path())
                && env::set_current_dir(&cwd).is_ok()
            {
                self.last_cwd = Some(cwd);
            }
        }

        let Some(name) = foreground_name(pgid) else {
            return;
        };
        let candidate = self.last_fg.as_deref() != Some(name.as_str());
        if candidate {
            self.last_fg = Some(name.clone());
        }
        if matches!(self.namer, NamerState::Disabled) {
            return;
        }
        if !candidate && !reconcile {
            return;
        }
        self.sync_tmux(&name);
    }

    /// 内部终端的前台进程组 id：读子进程 /proc/<pid>/stat 的 tpgid
    ///（字段 8）。等价于对 master fd 做 TIOCGPGRP，但无需 unsafe 持 fd。
    fn foreground_pgrp(&self) -> Option<i32> {
        let stat = fs::read_to_string(format!("/proc/{}/stat", self.child_pid)).ok()?;
        // comm（字段 2）可含空格/右括号：从最后一个 ')' 之后按空白切分，
        // 余下字段自 field 3 (state) 起，tpgid (field 8) 即索引 5
        let rest = &stat[stat.rfind(')')? + 1..];
        let tpgid: i32 = rest.split_whitespace().nth(5)?.parse().ok()?;
        (tpgid > 0).then_some(tpgid)
    }

    fn query_tmux(&self) -> Option<(bool, String, bool)> {
        let out = Command::new("tmux")
            .args([
                "display-message",
                "-p",
                "-t",
                &self.tmux_pane,
                "#{pane_active}\t#{window_name}\t#{automatic-rename}",
            ])
            .output()
            .ok()?;
        if !out.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&out.stdout);
        let line = text.lines().next()?;
        let mut parts = line.splitn(3, '\t');
        let active = parts.next()? == "1";
        let window_name = parts.next()?.to_string();
        let auto_rename = parts.next()? == "1";
        Some((active, window_name, auto_rename))
    }

    fn sync_tmux(&mut self, desired: &str) {
        let Some((active, window_name, auto_rename)) = self.query_tmux() else {
            self.namer = NamerState::Disabled;
            return;
        };
        match decide(&self.namer, desired, active, &window_name, auto_rename) {
            NamerAction::None | NamerAction::Skip => {}
            NamerAction::Disable => self.namer = NamerState::Disabled,
            NamerAction::Rename(name) => {
                let ok = Command::new("tmux")
                    .args(["rename-window", "-t", &self.tmux_pane, "--", &name])
                    .status()
                    .is_ok_and(|s| s.success());
                if ok {
                    self.namer = NamerState::Owned {
                        last_set_name: name,
                    };
                } else {
                    self.namer = NamerState::Disabled;
                }
            }
        }
    }
}

/// 内部前台程序名：argv[0] → parse_window_name；失败回退 comm
fn foreground_name(pgid: i32) -> Option<String> {
    if let Ok(raw) = fs::read(format!("/proc/{pgid}/cmdline")) {
        if let Some(first) = raw.split(|b| *b == 0).next() {
            if !first.is_empty() {
                let argv0 = String::from_utf8_lossy(first);
                if let Some(name) = parse_window_name(&argv0) {
                    return Some(name);
                }
            }
        }
    }
    let comm = fs::read_to_string(format!("/proc/{pgid}/comm")).ok()?;
    parse_window_name(comm.trim())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn schedule_idle_never_wakes() {
        let s = Schedule::new();
        assert_eq!(s.next_wake(Instant::now()), None);
    }

    #[test]
    fn schedule_activity_then_followups_then_sleeps() {
        let t0 = Instant::now();
        let mut s = Schedule::new();
        s.activity(t0);
        assert_eq!(s.next_wake(t0), Some(t0));
        assert_eq!(s.begin_check(t0), Some(true)); // 首次活动按空闲后处理 → reconcile

        let mut now = t0;
        let mut checks = 1;
        while let Some(wake) = s.next_wake(now) {
            let at = wake.max(now);
            if s.begin_check(at).is_some() {
                checks += 1;
            }
            now = at + Duration::from_millis(1);
            assert!(checks <= 10, "follow-up sequence did not terminate");
        }
        assert!(checks >= 2, "expected follow-up checks, got {checks}");
        assert_eq!(s.next_wake(now), None);
    }

    #[test]
    fn schedule_coalesces_continuous_activity() {
        let t0 = Instant::now();
        let mut s = Schedule::new();
        s.activity(t0);
        assert_eq!(s.begin_check(t0), Some(true));

        s.activity(t0 + Duration::from_millis(10));
        assert_eq!(s.begin_check(t0 + Duration::from_millis(10)), None);
        assert_eq!(
            s.next_wake(t0 + Duration::from_millis(10)),
            Some(t0 + Duration::from_millis(25))
        );
        assert!(s.begin_check(t0 + Duration::from_millis(25)).is_some());
    }

    #[test]
    fn schedule_marks_reconcile_only_after_idle_gap() {
        let t0 = Instant::now();
        let mut s = Schedule::new();
        s.activity(t0);
        assert_eq!(s.begin_check(t0), Some(true));

        // 间隔不足 IDLE_GAP：不产生 reconcile
        s.activity(t0 + IDLE_GAP - Duration::from_millis(1));
        let at = s.next_wake(t0 + IDLE_GAP).unwrap();
        assert_eq!(s.begin_check(at), Some(false));

        // 间隔超过 IDLE_GAP：下一次检查带 reconcile
        s.activity(t0 + Duration::from_millis(1000));
        let at = s.next_wake(t0 + Duration::from_millis(1000)).unwrap();
        assert_eq!(s.begin_check(at), Some(true));
    }

    #[test]
    fn decide_matches_native_semantics() {
        let unclaimed = NamerState::Unclaimed;
        assert!(matches!(
            decide(&unclaimed, "zsh", true, "tui-ime", true),
            NamerAction::Rename(n) if n == "zsh"
        ));
        assert!(matches!(
            decide(&unclaimed, "zsh", true, "custom", false),
            NamerAction::Disable
        ));
        assert!(matches!(
            decide(&unclaimed, "zsh", false, "tui-ime", true),
            NamerAction::Skip
        ));

        let owned = NamerState::Owned {
            last_set_name: "zsh".to_string(),
        };
        assert!(matches!(
            decide(&owned, "cat", true, "zsh", false),
            NamerAction::Rename(n) if n == "cat"
        ));
        assert!(matches!(
            decide(&owned, "zsh", true, "user-window", false),
            NamerAction::Disable
        ));
        assert!(matches!(
            decide(&owned, "zsh", true, "zsh", false),
            NamerAction::None
        ));
        assert!(matches!(
            decide(&owned, "cat", false, "zsh", false),
            NamerAction::Skip
        ));

        let disabled = NamerState::Disabled;
        assert!(matches!(
            decide(&disabled, "zsh", true, "tui-ime", true),
            NamerAction::None
        ));
    }
}
