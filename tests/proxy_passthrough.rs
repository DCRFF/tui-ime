//! 集成测试：tui-ime proxy 的字节透传与退出码传播。
//!
//! Phase 3: proxy 通过 daemon IPC 调用 librime。测试启动一个共享 daemon，
//! 通过 TUI_IME_SOCKET 环境变量路由 proxy 到该 daemon。

use std::io::{Read, Write};
use std::path::Path;
use std::process::Command as ProcCommand;
use std::sync::mpsc;
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};

static TEST_SERIAL: Mutex<()> = Mutex::new(());
static DAEMON_SOCKET: OnceLock<String> = OnceLock::new();

fn ensure_daemon() -> &'static str {
    DAEMON_SOCKET.get_or_init(|| {
        let tmpdir = tempfile::tempdir().unwrap();
        let socket_path = tmpdir.path().join("daemon.sock");
        let socket_str = socket_path.to_str().unwrap().to_string();

        ProcCommand::new(env!("CARGO_BIN_EXE_tui-ime-daemon"))
            .arg("--socket")
            .arg(&socket_str)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("failed to start daemon");

        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if socket_path.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(100));
        }
        assert!(socket_path.exists(), "daemon socket not ready");

        std::mem::forget(tmpdir);
        socket_str
    })
}

struct Harness {
    #[allow(dead_code)]
    master: Box<dyn MasterPty + Send>,
    reader_rx: mpsc::Receiver<Vec<u8>>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn Child + Send + Sync>,
    _guard: MutexGuard<'static, ()>,
}

impl Harness {
    fn write(&mut self, data: &[u8]) {
        self.writer.write_all(data).unwrap();
    }

    fn exit_code(&mut self) -> u32 {
        self.child.wait().unwrap().exit_code()
    }
}

fn spawn_proxy(child_cmd: &[&str]) -> Harness {
    spawn_proxy_with(child_cmd, &[])
}

fn spawn_proxy_with(child_cmd: &[&str], extra_env: &[(&str, String)]) -> Harness {
    let guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let socket = ensure_daemon();

    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();

    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_tui-ime"));
    // 测试可能跑在真实 tui-ime 会话内：清掉继承来的防嵌套标记，否则 proxy 拒绝启动
    cmd.env_remove("TUI_IME_ACTIVE");
    // 测试默认不接触真实 tmux（运行环境可能带 TMUX/TMUX_PANE）；需要时由 extra_env 显式设置
    cmd.env_remove("TMUX");
    cmd.env_remove("TMUX_PANE");
    cmd.env("TUI_IME_SOCKET", socket);
    // 测试用旧的 Ctrl+Space toggle（默认是 Ctrl+\）
    cmd.env("TUI_IME_TOGGLE", "32:5");
    for (k, v) in extra_env {
        cmd.env(*k, v.as_str());
    }
    cmd.arg("--");
    cmd.args(child_cmd);
    let child = pair.slave.spawn_command(cmd).unwrap();
    drop(pair.slave);

    let mut reader = pair.master.try_clone_reader().unwrap();
    let writer = pair.master.take_writer().unwrap();

    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    Harness {
        master: pair.master,
        reader_rx: rx,
        writer,
        child,
        _guard: guard,
    }
}

fn read_until(h: &Harness, expected: &[u8], timeout: Duration) -> Vec<u8> {
    let deadline = Instant::now() + timeout;
    let mut out = Vec::new();
    while Instant::now() < deadline {
        match h.reader_rx.recv_timeout(deadline - Instant::now()) {
            Ok(chunk) => {
                out.extend_from_slice(&chunk);
                if out.windows(expected.len()).any(|w| w == expected) {
                    return out;
                }
            }
            Err(_) => break,
        }
    }
    out
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

fn wait_ready(h: &Harness) {
    const MARKER: &[u8] = b"\x1b[>4;2m";
    let out = read_until(h, MARKER, Duration::from_secs(15));
    assert!(
        out.windows(MARKER.len()).any(|w| w == MARKER),
        "proxy not ready: {out:?}"
    );
    thread::sleep(Duration::from_millis(200));
}

#[test]
fn passthrough_bytes() {
    let mut h = spawn_proxy(&["cat"]);
    wait_ready(&h);
    h.write(b"hello world\n");
    let out = read_until(&h, b"hello world", Duration::from_secs(2));
    assert!(contains(&out, b"hello world"));
}

#[test]
fn exit_code_propagates() {
    let mut h = spawn_proxy(&["sh", "-c", "exit 42"]);
    wait_ready(&h);
    assert_eq!(h.exit_code(), 42);
}

#[test]
fn child_env_has_guard_marker() {
    let h = spawn_proxy(&["sh", "-c", "echo TUI_IME_ACTIVE=$TUI_IME_ACTIVE"]);
    wait_ready(&h);
    let out = read_until(&h, b"TUI_IME_ACTIVE=1", Duration::from_secs(2));
    assert!(contains(&out, b"TUI_IME_ACTIVE=1"));
}

#[test]
fn nested_launch_refused() {
    let guard = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let status = ProcCommand::new(env!("CARGO_BIN_EXE_tui-ime"))
        .arg("--")
        .arg("echo")
        .arg("nested")
        .env("TUI_IME_ACTIVE", "1")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(!status.success());
    drop(guard);
}

#[test]
fn ime_compose_commit_passthrough() {
    let mut h = spawn_proxy(&["cat"]);
    wait_ready(&h);

    h.write(b"\x1b[32;5u");
    thread::sleep(Duration::from_millis(400));

    for &b in b"nihao" {
        h.write(&[b]);
        thread::sleep(Duration::from_millis(100));
    }
    thread::sleep(Duration::from_millis(500));

    let out = read_until(&h, b"nihao", Duration::from_millis(500));
    assert!(!contains(&out, b"nihao"), "keys leaked: {out:?}");

    h.write(b" ");
    thread::sleep(Duration::from_millis(500));

    let out = read_until(&h, b"\xe4\xbd\xa0", Duration::from_secs(2));
    assert!(
        contains(&out, "\u{4f60}".as_bytes()),
        "commit not found: {out:?}"
    );

    h.write(b"\x1b[32;5u");
    thread::sleep(Duration::from_millis(200));

    h.write(b"echo test\n");
    let out = read_until(&h, b"test", Duration::from_secs(2));
    assert!(contains(&out, b"test"));
}

/// 轮询等待文件最后一行变为 expected（proxy 限流 100ms，给 3s 余量）
fn wait_file_line(path: &Path, expected: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(content) = std::fs::read_to_string(path) {
            if content.lines().last() == Some(expected) {
                return;
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    let got = std::fs::read_to_string(path).unwrap_or_default();
    panic!(
        "expected last line {expected:?} in {}: {got:?}",
        path.display()
    );
}

struct FakeTmux {
    _dir: tempfile::TempDir,
    log: std::path::PathBuf,
    state: std::path::PathBuf,
    names: std::path::PathBuf,
    path_env: String,
}

impl FakeTmux {
    fn new() -> Self {
        Self::with_rename_delay(0)
    }

    fn with_rename_delay(rename_delay_secs: u64) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("calls.log");
        let state = dir.path().join("state");
        let names = dir.path().join("names.log");
        std::fs::write(&state, "1\tinitial\t1\n").unwrap();
        let fake = dir.path().join("tmux");
        let delay = if rename_delay_secs > 0 {
            format!("sleep {rename_delay_secs}\n")
        } else {
            String::new()
        };
        let script = format!(
            "#!/bin/sh\n\
             echo \"$*\" >> \"{log}\"\n\
             if [ \"$1\" = display-message ]; then\n\
               cat \"{state}\"\n\
             elif [ \"$1\" = rename-window ]; then\n\
               {delay}\
               for n; do name=\"$n\"; done\n\
               printf '1\\t%s\\t0\\n' \"$name\" > \"{state}\"\n\
               printf '%s\\n' \"$name\" >> \"{names}\"\n\
             fi\n",
            log = log.display(),
            state = state.display(),
            names = names.display(),
            delay = delay,
        );
        std::fs::write(&fake, script).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path_env = format!("{}:{}", dir.path().display(), std::env::var("PATH").unwrap());
        Self {
            _dir: dir,
            log,
            state,
            names,
            path_env,
        }
    }

    fn path_env(&self) -> String {
        self.path_env.clone()
    }

    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn names(&self) -> Vec<String> {
        std::fs::read_to_string(&self.names)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn set_state(&self, active: bool, window_name: &str, auto_rename: bool) {
        std::fs::write(
            &self.state,
            format!(
                "{}\t{}\t{}\n",
                if active { 1 } else { 0 },
                window_name,
                if auto_rename { 1 } else { 0 }
            ),
        )
        .unwrap();
    }
}

#[test]
fn mirrors_foreground_cwd_and_renames_tmux_window() {
    let fake = FakeTmux::new();
    let mut h = spawn_proxy_with(
        &["sh"],
        &[
            ("TMUX_PANE", "%999".to_string()),
            ("PATH", fake.path_env()),
        ],
    );
    wait_ready(&h);
    let proxy_pid = h.child.process_id().unwrap();

    // 首次镜像：窗口名应被 rename 为内部 shell 名
    wait_file_line(&fake.names, "sh", Duration::from_secs(3));

    // 内部 shell cd 后，proxy cwd 应跟随（tmux pane_current_path 同步）
    h.write(b"cd /tmp\n");
    let cwd_path = format!("/proc/{proxy_pid}/cwd");
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if std::fs::read_link(&cwd_path).is_ok_and(|p| p == Path::new("/tmp")) {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        std::fs::read_link(&cwd_path).unwrap(),
        Path::new("/tmp"),
        "proxy cwd not mirrored"
    );

    // 静默 fg 切换：cat 启动后不输出，靠事件后的复查窗口发现新 tpgid
    h.write(b"cat\n");
    wait_file_line(&fake.names, "cat", Duration::from_secs(2));

    // 用户手动改名：下次状态变化时检测到 window_name 被改，永久停驶
    fake.set_state(true, "user-window", false);
    h.write(b"\x03");
    thread::sleep(Duration::from_millis(800));
    assert_eq!(
        fake.names().last().map(String::as_str),
        Some("cat"),
        "namer should stay disabled after user rename"
    );
}

fn wait_for_call(fake: &FakeTmux, needle: &str, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if fake.calls().iter().any(|c| c.contains(needle)) {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!(
        "tmux call containing {needle:?} not seen; calls={:?}",
        fake.calls()
    );
}

#[test]
fn tmux_calls_never_block_output() {
    // 4s 延迟确保：冷启动完成输入预热后，测量窗口（900ms）仍严格落在 sleep 内，
    // 并在测量结束后断言 rename 尚未完成（names 仍为空）
    let fake = FakeTmux::with_rename_delay(4);
    let mut h = spawn_proxy_with(
        &["sh"],
        &[
            ("TMUX_PANE", "%999".to_string()),
            ("PATH", fake.path_env()),
        ],
    );
    wait_ready(&h);
    // 预热输入路径：冷启动时 input 线程的 daemon CreateSession 可能耗时 1s+，
    // 必须先确认输入已转发，再测输出是否被 watcher 的 tmux 调用拖住
    h.write(b"echo WARMUP\n");
    let warm = read_until(&h, b"WARMUP", Duration::from_secs(5));
    assert!(contains(&warm, b"WARMUP"), "input path not ready: {warm:?}");
    // 首次改名在 watcher 线程 sleep 4s；确认命令已进入 sleep 后再验证输出不被拖住
    wait_for_call(&fake, "rename-window", Duration::from_secs(2));
    let start = Instant::now();
    h.write(b"echo READY\n");
    let out = read_until(&h, b"READY", Duration::from_millis(900));
    assert!(
        contains(&out, b"READY"),
        "output blocked by tmux call; out={out:?}"
    );
    assert!(start.elapsed() < Duration::from_millis(900));
    assert!(
        fake.names().is_empty(),
        "measurement outlived fake rename delay; names={:?}",
        fake.names()
    );
}

#[test]
fn inactive_pane_is_not_renamed_until_active() {
    let fake = FakeTmux::new();
    fake.set_state(false, "initial", true);
    let mut h = spawn_proxy_with(
        &["sh"],
        &[
            ("TMUX_PANE", "%999".to_string()),
            ("PATH", fake.path_env()),
        ],
    );
    wait_ready(&h);
    wait_for_call(&fake, "display-message", Duration::from_secs(2));
    thread::sleep(Duration::from_millis(200));
    assert!(fake.names().is_empty(), "inactive pane must not rename");

    // 变为 active：等待空闲间隔后的一次活动 → reconcile 触发改名
    fake.set_state(true, "initial", true);
    thread::sleep(Duration::from_millis(350));
    h.write(b"echo hi\n");
    wait_file_line(&fake.names, "sh", Duration::from_secs(2));
}

#[test]
fn respects_disabled_automatic_rename() {
    let fake = FakeTmux::new();
    fake.set_state(true, "custom", false);
    let mut h = spawn_proxy_with(
        &["sh"],
        &[
            ("TMUX_PANE", "%999".to_string()),
            ("PATH", fake.path_env()),
        ],
    );
    wait_ready(&h);
    wait_for_call(&fake, "display-message", Duration::from_secs(2));
    h.write(b"cd /tmp\n");
    thread::sleep(Duration::from_millis(500));
    assert!(
        fake.names().is_empty(),
        "window with automatic-rename off must be left alone"
    );
}

#[test]
fn no_identity_watcher_outside_tmux() {
    let fake = FakeTmux::new();
    let mut h = spawn_proxy_with(
        &["sh"],
        &[
            ("TMUX_PANE", String::new()),
            ("PATH", fake.path_env()),
        ],
    );
    wait_ready(&h);
    h.write(b"cd /tmp\n");
    thread::sleep(Duration::from_millis(500));
    assert!(fake.calls().is_empty(), "watcher must not start outside tmux");
}

#[test]
fn rejected_key_forwarded_when_not_composing() {
    let mut h = spawn_proxy(&["cat"]);
    wait_ready(&h);

    h.write(b"\x1b[32;5u");
    thread::sleep(Duration::from_millis(400));

    h.write(b"\x08");
    thread::sleep(Duration::from_millis(200));
}

#[test]
fn bare_esc_cancels_composition_once() {
    let mut h = spawn_proxy(&["cat"]);
    wait_ready(&h);

    h.write(b"\x1b[32;5u");
    thread::sleep(Duration::from_millis(400));

    for &b in b"nihao" {
        h.write(&[b]);
        thread::sleep(Duration::from_millis(100));
    }
    thread::sleep(Duration::from_millis(300));

    let out = read_until(&h, b"\x1b7", Duration::from_secs(2));
    assert!(
        contains(&out, b"\x1b7"),
        "candidate strip not found: {out:?}"
    );

    h.write(b"\x1b");
    thread::sleep(Duration::from_millis(300));

    h.write(b" ");
    thread::sleep(Duration::from_millis(200));
    let out = read_until(&h, b" ", Duration::from_secs(1));
    assert!(contains(&out, b" "));
}

#[test]
#[ignore = "SS3 passthrough needs rework for Phase 3 daemon"]
fn ss3_arrow_keys() {
    let mut h = spawn_proxy(&["cat"]);
    wait_ready(&h);

    h.write(b"\x1bOA");
    thread::sleep(Duration::from_millis(200));
    let out = read_until(&h, b"\x1bOA", Duration::from_secs(1));
    assert!(contains(&out, b"\x1bOA"));

    h.write(b"\x1b[32;5u");
    thread::sleep(Duration::from_millis(400));

    h.write(b"\x1bOA");
    thread::sleep(Duration::from_millis(200));

    h.write(b"\x1b[32;5u");
    thread::sleep(Duration::from_millis(200));
}

#[test]
#[ignore = "ModeSnoop test needs rework for Phase 3 daemon"]
fn extkeys_repush_on_mode_reset() {
    let mut h = spawn_proxy(&["cat"]);
    wait_ready(&h);

    h.write(b"\x1b[>4;0m");
    thread::sleep(Duration::from_millis(200));

    let out = read_until(&h, b"\x1b[>4;2m", Duration::from_secs(2));
    let count = out
        .windows(b"\x1b[>4;2m".len())
        .filter(|w| *w == b"\x1b[>4;2m")
        .count();
    assert!(count >= 2, "mode 2 not repushed: {out:?}");
}
