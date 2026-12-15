//! 单次应用会话内的提权会话。
//!
//! 首次特权操作通过 pkexec 启动一个本程序自身作为常驻 root 辅助进程
//! (隐藏参数 `--apt-manager-root-helper`)，后续安装/更新/卸载/刷新源
//! 都复用这条管道，不再重复弹出认证框。辅助进程的生命周期绑定当前应用:
//! 应用关闭时主动发送退出帧并关闭管道；即使应用异常退出，辅助进程读到
//! stdin EOF 也会立即终止正在执行的子进程并退出，不残留后台 root 进程。

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const HELPER_ARG: &str = "--apt-manager-root-helper";
const MAX_FRAME_LEN: usize = 64 * 1024 * 1024;

// 辅助进程协议标签:
// 父 -> 子: A = 执行 apt-get, W = 写入 sources.list, Q = 退出
// 子 -> 父: O = stdout 行, E = stderr 行, X = 命令结果(1 成功 / 0 失败)
const TAG_APT: u8 = b'A';
const TAG_WRITE_SOURCES: u8 = b'W';
const TAG_QUIT: u8 = b'Q';
const TAG_STDOUT: u8 = b'O';
const TAG_STDERR: u8 = b'E';
const TAG_EXIT: u8 = b'X';
const TAG_READY: u8 = b'R';

pub fn is_helper_invocation() -> bool {
    std::env::args_os()
        .nth(1)
        .map(|a| a.to_string_lossy() == HELPER_ARG)
        .unwrap_or(false)
}

/// 辅助进程入口(pkexec 以 root 身份运行本程序并带上隐藏参数)。
pub fn run_helper() -> i32 {
    let active_pid = Arc::new(AtomicI32::new(0));
    let (cmd_tx, cmd_rx) = mpsc::channel::<(u8, Vec<u8>)>();

    let active_reader = active_pid.clone();
    let reader_handle = thread::Builder::new()
        .name("priv-helper-in".into())
        .spawn(move || {
            let stdin = io::stdin();
            let mut input = BufReader::new(stdin.lock());
            loop {
                match read_frame(&mut input) {
                    Ok((TAG_QUIT, _)) | Err(_) => {
                        terminate_active(&active_reader);
                        std::process::exit(0);
                    }
                    Ok((tag, payload)) => {
                        if cmd_tx.send((tag, payload)).is_err() {
                            terminate_active(&active_reader);
                            std::process::exit(0);
                        }
                    }
                }
            }
        });
    if reader_handle.is_err() {
        return 1;
    }

    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    // 告知父进程 pkexec 认证已通过、辅助进程已就绪。
    // 父进程在收到该帧前不会向 stdin 写入命令帧,避免干扰 pkexec 自身认证流程。
    if write_frame(&mut out, TAG_READY, &[]).is_err() {
        return 0;
    }
    while let Ok((tag, payload)) = cmd_rx.recv() {
        let ok = match tag {
            TAG_APT => {
                let args = decode_args(&payload);
                let mut cmd = Command::new("apt-get");
                cmd.args(&args);
                let result = spawn_and_stream(
                    &mut cmd,
                    &mut |tag, line| {
                        if write_frame(&mut out, tag, line.as_bytes()).is_err() {
                            terminate_active(&active_pid);
                            std::process::exit(0);
                        }
                    },
                    |pid| active_pid.store(pid, Ordering::SeqCst),
                );
                active_pid.store(0, Ordering::SeqCst);
                match result {
                    Ok(ok) => ok,
                    Err(e) => {
                        let _ = write_frame(
                            &mut out,
                            TAG_STDERR,
                            format!("启动 apt-get 失败: {e}").as_bytes(),
                        );
                        false
                    }
                }
            }
            TAG_WRITE_SOURCES => match backup_and_write_sources(&payload) {
                Ok(()) => true,
                Err(msg) => {
                    let _ = write_frame(&mut out, TAG_STDERR, msg.as_bytes());
                    false
                }
            },
            other => {
                let _ = write_frame(
                    &mut out,
                    TAG_STDERR,
                    format!("未知辅助命令: {other}").as_bytes(),
                );
                false
            }
        };
        if write_frame(&mut out, TAG_EXIT, &[ok as u8]).is_err() {
            terminate_active(&active_pid);
            std::process::exit(0);
        }
    }
    0
}

/// 辅助进程收到退出帧或父进程关闭管道时:杀掉正在执行的 apt 子进程组并退出。
fn terminate_active(active_pid: &AtomicI32) {
    let pid = active_pid.load(Ordering::SeqCst);
    if pid > 0 {
        unsafe {
            libc::kill(-pid, libc::SIGKILL);
            libc::kill(pid, libc::SIGKILL);
        }
    }
}

/// 在父进程中执行一个特权操作;首次调用会通过 pkexec 启动辅助进程。
/// 成功返回 Ok(apt 退出状态是否为 0);通信/认证失败返回 Err。
fn execute_in_session(
    tag: u8,
    payload: Vec<u8>,
    on_line: &mut dyn FnMut(String),
) -> Result<bool, String> {
    let mut retried = false;
    loop {
        let session = acquire_session()?;
        let _op_guard = match session.op_lock.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        if !session.alive.load(Ordering::Acquire) {
            if !retried {
                retried = true;
                continue;
            }
            return Err("提权会话已结束".to_string());
        }
        match session.run_command(tag, &payload, on_line) {
            Ok(success) => return Ok(success),
            Err(err) => {
                session.mark_dead();
                remove_session_if_same(&session);
                let stderr = session.take_stderr();
                for line in stderr.lines().filter(|l| !l.trim().is_empty()) {
                    on_line(line.to_string());
                }
                let msg = format!("提权会话失败: {err}");
                on_line(msg.clone());
                return Err(msg);
            }
        }
    }
}

/// 异步执行 apt 变更操作,逐行回调输出,结束时回调结果。
/// root 直接执行;普通用户复用应用级提权会话(首次 pkexec 认证,后续免认证)。
pub fn run_apt_op(
    args: Vec<String>,
    on_line: impl Fn(String) + Send + 'static,
    on_done: impl FnOnce(bool) + Send + 'static,
) {
    if let Err(e) = thread::Builder::new().name("apt-op".into()).spawn(move || {
        let ok = {
            let mut emit = |line: String| on_line(line);
            if is_root() {
                match run_direct_apt(&args, &mut emit) {
                    Ok(ok) => ok,
                    Err(e) => {
                        emit(e);
                        false
                    }
                }
            } else {
                match execute_in_session(TAG_APT, encode_args(&args), &mut emit) {
                    Ok(ok) => ok,
                    Err(_) => false,
                }
            }
        };
        on_done(ok);
    }) {
        eprintln!("failed to spawn apt-op thread: {e}");
    }
}

/// 同步执行 apt 操作并收集输出(供刷新软件源等需要结果的场景)。
pub fn run_apt_sync(args: &[String]) -> (bool, String) {
    let mut lines: Vec<String> = Vec::new();
    let ok = {
        let mut emit = |line: String| lines.push(line);
        if is_root() {
            match run_direct_apt(args, &mut emit) {
                Ok(ok) => ok,
                Err(e) => {
                    emit(e);
                    false
                }
            }
        } else {
            match execute_in_session(TAG_APT, encode_args(args), &mut emit) {
                Ok(ok) => ok,
                Err(_) => false,
            }
        }
    };
    (ok, lines.join("\n"))
}

/// 写入 /etc/apt/sources.list(自动备份原文件),复用提权会话。
pub fn write_sources(content: &str) -> Result<(), String> {
    if is_root() {
        return backup_and_write_sources(content.as_bytes());
    }
    let mut lines: Vec<String> = Vec::new();
    let result = {
        let mut emit = |line: String| lines.push(line);
        execute_in_session(TAG_WRITE_SOURCES, content.as_bytes().to_vec(), &mut emit)
    };
    match result {
        Ok(true) => Ok(()),
        Ok(false) => {
            let joined = lines.join("\n");
            if joined.is_empty() {
                Err("写入失败".to_string())
            } else {
                Err(joined)
            }
        }
        Err(e) => {
            if lines.is_empty() {
                Err(e)
            } else {
                Err(lines.join("\n"))
            }
        }
    }
}

/// 关闭并释放当前提权会话(应用退出时调用)。
pub fn shutdown() {
    let session = {
        let mut guard = match SESSION.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        guard.take()
    };
    if let Some(session) = session {
        session.shutdown();
    }
}

fn is_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

// ---- 会话管理 ----

static SESSION: Mutex<Option<Arc<Session>>> = Mutex::new(None);

struct Session {
    op_lock: Mutex<()>,
    stdin: Mutex<Option<ChildStdin>>,
    stdout: Mutex<BufReader<ChildStdout>>,
    child: Mutex<Child>,
    stderr_lines: Arc<Mutex<Vec<String>>>,
    stderr_thread: Mutex<Option<thread::JoinHandle<()>>>,
    alive: AtomicBool,
    ready: AtomicBool,
}

impl Session {
    fn spawn() -> Result<Self, String> {
        let exe = std::env::current_exe().map_err(|e| format!("获取程序路径失败: {e}"))?;
        let mut cmd = Command::new("pkexec");
        cmd.arg(&exe)
            .arg(HELPER_ARG)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| format!("启动 pkexec 失败: {e}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "无法获取 pkexec stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "无法获取 pkexec stdout".to_string())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "无法获取 pkexec stderr".to_string())?;

        let stderr_lines = Arc::new(Mutex::new(Vec::new()));
        let lines_clone = stderr_lines.clone();
        let stderr_thread = thread::Builder::new()
            .name("priv-stderr".into())
            .spawn(move || {
                let mut reader = BufReader::new(stderr);
                let mut buf = Vec::new();
                loop {
                    buf.clear();
                    match reader.read_until(b'\n', &mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            while matches!(buf.last(), Some(&b'\n') | Some(&b'\r')) {
                                buf.pop();
                            }
                            let line = String::from_utf8_lossy(&buf).into_owned();
                            if let Ok(mut guard) = lines_clone.lock() {
                                guard.push(line);
                            }
                        }
                    }
                }
            })
            .ok();

        Ok(Session {
            op_lock: Mutex::new(()),
            stdin: Mutex::new(Some(stdin)),
            stdout: Mutex::new(BufReader::new(stdout)),
            child: Mutex::new(child),
            stderr_lines,
            stderr_thread: Mutex::new(stderr_thread),
            alive: AtomicBool::new(true),
            ready: AtomicBool::new(false),
        })
    }

    fn is_alive(&self) -> bool {
        if !self.alive.load(Ordering::Acquire) {
            return false;
        }
        let mut child = match self.child.try_lock() {
            Ok(g) => g,
            Err(_) => return true,
        };
        match child.try_wait() {
            Ok(None) => true,
            _ => {
                self.alive.store(false, Ordering::Release);
                false
            }
        }
    }

    fn run_command(
        &self,
        tag: u8,
        payload: &[u8],
        on_line: &mut dyn FnMut(String),
    ) -> Result<bool, String> {
        let mut stdout = match self.stdout.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        // 首次使用:等待 pkexec 完成认证且辅助进程发出就绪帧后再发送命令。
        // pkexec 认证失败/被取消时会直接关闭 stdout,这里读到 EOF。
        if !self.ready.load(Ordering::Acquire) {
            let (rtag, _) = read_frame(&mut *stdout).map_err(|e| format!("提权认证未完成: {e}"))?;
            if rtag != TAG_READY {
                return Err(format!("提权辅助进程响应异常: {rtag}"));
            }
            self.ready.store(true, Ordering::Release);
        }

        {
            let mut guard = match self.stdin.lock() {
                Ok(g) => g,
                Err(poisoned) => poisoned.into_inner(),
            };
            let stdin = guard
                .as_mut()
                .ok_or_else(|| "提权会话输入已关闭".to_string())?;
            write_frame(stdin, tag, payload).map_err(|e| format!("写入提权会话失败: {e}"))?;
        }

        loop {
            let (rtag, data) =
                read_frame(&mut *stdout).map_err(|e| format!("读取提权会话失败: {e}"))?;
            match rtag {
                TAG_STDOUT | TAG_STDERR => {
                    on_line(String::from_utf8_lossy(&data).into_owned());
                }
                TAG_EXIT => return Ok(data.first() == Some(&1)),
                other => return Err(format!("未知提权会话响应: {other}")),
            }
        }
    }

    fn mark_dead(&self) {
        self.alive.store(false, Ordering::Release);
        if let Ok(mut guard) = self.stdin.lock() {
            guard.take();
        }
        if let Ok(mut child) = self.child.lock() {
            match child.try_wait() {
                Ok(Some(_)) => {}
                _ => {
                    let _ = child.kill();
                    let _ = child.try_wait();
                }
            }
        }
    }

    fn take_stderr(&self) -> String {
        if let Ok(mut guard) = self.stderr_thread.lock() {
            if let Some(handle) = guard.take() {
                let _ = handle.join();
            }
        }
        let mut lines = match self.stderr_lines.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };
        let text = lines.join("\n");
        lines.clear();
        text
    }

    fn shutdown(&self) {
        self.alive.store(false, Ordering::Release);
        if let Ok(mut guard) = self.stdin.lock() {
            if let Some(mut stdin) = guard.take() {
                let _ = write_frame(&mut stdin, TAG_QUIT, &[]);
            }
        }
        let deadline = Instant::now() + Duration::from_millis(300);
        if let Ok(mut child) = self.child.lock() {
            loop {
                match child.try_wait() {
                    Ok(Some(_)) | Err(_) => break,
                    Ok(None) => {
                        if Instant::now() >= deadline {
                            let _ = child.kill();
                            let _ = child.try_wait();
                            break;
                        }
                        thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        }
        let _ = self.take_stderr();
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // 关闭 stdin,让可能仍存活的辅助进程收到 EOF 后退出
        if let Ok(mut guard) = self.stdin.lock() {
            guard.take();
        }
    }
}

fn acquire_session() -> Result<Arc<Session>, String> {
    let mut guard = match SESSION.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Some(session) = guard.as_ref() {
        if session.is_alive() {
            return Ok(session.clone());
        }
    }
    if let Some(old) = guard.take() {
        old.mark_dead();
    }
    let session = Arc::new(Session::spawn()?);
    *guard = Some(session.clone());
    Ok(session)
}

fn remove_session_if_same(session: &Arc<Session>) {
    let mut guard = match SESSION.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    if let Some(current) = guard.as_ref() {
        if Arc::ptr_eq(current, session) {
            guard.take();
        }
    }
}

// ---- 命令执行 ----

fn run_direct_apt(args: &[String], on_line: &mut dyn FnMut(String)) -> Result<bool, String> {
    let mut cmd = Command::new("apt-get");
    cmd.args(args);
    let mut emit = |_tag: u8, line: String| on_line(line);
    spawn_and_stream(&mut cmd, &mut emit, |_pid| {}).map_err(|e| format!("启动 apt-get 失败: {e}"))
}

/// 启动子进程并把 stdout/stderr 逐行回调;子进程作为独立进程组便于整体终止。
fn spawn_and_stream(
    cmd: &mut Command,
    on_line: &mut dyn FnMut(u8, String),
    on_spawn: impl FnOnce(i32),
) -> Result<bool, String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            libc::setpgid(0, 0);
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| e.to_string())?;
    on_spawn(child.id() as i32);

    let (tx, rx) = mpsc::channel::<(u8, Vec<u8>)>();
    if let Some(stdout) = child.stdout.take() {
        spawn_reader(stdout, TAG_STDOUT, tx.clone());
    }
    if let Some(stderr) = child.stderr.take() {
        spawn_reader(stderr, TAG_STDERR, tx.clone());
    }
    drop(tx);
    for (tag, data) in rx {
        let line = String::from_utf8_lossy(&data).into_owned();
        on_line(tag, line);
    }
    let status = child
        .wait()
        .map_err(|e| format!("等待子进程退出失败: {e}"))?;
    Ok(status.success())
}

fn spawn_reader<R: Read + Send + 'static>(stream: R, tag: u8, tx: Sender<(u8, Vec<u8>)>) {
    let _ = thread::Builder::new()
        .name("priv-read".into())
        .spawn(move || {
            let mut reader = BufReader::new(stream);
            let mut buf = Vec::new();
            loop {
                buf.clear();
                match reader.read_until(b'\n', &mut buf) {
                    Ok(0) => break,
                    Ok(_) => {
                        while matches!(buf.last(), Some(&b'\n') | Some(&b'\r')) {
                            buf.pop();
                        }
                        if tx.send((tag, buf.clone())).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
}

fn backup_and_write_sources(content: &[u8]) -> Result<(), String> {
    const SOURCES_PATH: &str = "/etc/apt/sources.list";
    const BACKUP_PATH: &str = "/etc/apt/sources.list.bak";
    if Path::new(SOURCES_PATH).exists() {
        fs::copy(SOURCES_PATH, BACKUP_PATH).map_err(|e| format!("备份失败: {e}"))?;
    }
    fs::write(SOURCES_PATH, content).map_err(|e| format!("写入失败: {e}"))
}

// ---- 协议编解码 ----

fn write_frame<W: Write>(w: &mut W, tag: u8, payload: &[u8]) -> io::Result<()> {
    let len = u32::try_from(payload.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame too large"))?;
    let mut header = [0u8; 5];
    header[0] = tag;
    header[1..].copy_from_slice(&len.to_be_bytes());
    w.write_all(&header)?;
    w.write_all(payload)?;
    w.flush()
}

fn read_frame<R: Read>(r: &mut R) -> io::Result<(u8, Vec<u8>)> {
    let mut header = [0u8; 5];
    r.read_exact(&mut header)?;
    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if len > MAX_FRAME_LEN {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "frame too large",
        ));
    }
    let mut payload = vec![0u8; len];
    r.read_exact(&mut payload)?;
    Ok((header[0], payload))
}

fn encode_args(args: &[String]) -> Vec<u8> {
    let mut payload = Vec::new();
    for (i, arg) in args.iter().enumerate() {
        if i > 0 {
            payload.push(0);
        }
        payload.extend_from_slice(arg.as_bytes());
    }
    payload
}

fn decode_args(payload: &[u8]) -> Vec<String> {
    if payload.is_empty() {
        return Vec::new();
    }
    payload
        .split(|&b| b == 0)
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_roundtrip() {
        let mut buf = Vec::new();
        write_frame(&mut buf, TAG_APT, b"hello\0world").expect("write frame");
        let mut cursor = &buf[..];
        let (tag, payload) = read_frame(&mut cursor).expect("read frame");
        assert_eq!(tag, TAG_APT);
        assert_eq!(payload, b"hello\0world");
        assert!(read_frame(&mut cursor).is_err());
    }

    #[test]
    fn args_roundtrip() {
        let args = vec![
            "install".to_string(),
            "-y".to_string(),
            "foo bar".to_string(),
            "--option=a\tb".to_string(),
        ];
        let encoded = encode_args(&args);
        assert_eq!(decode_args(&encoded), args);
        assert!(decode_args(&[]).is_empty());
    }
}
