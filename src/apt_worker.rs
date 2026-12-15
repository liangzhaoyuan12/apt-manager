use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::thread;

use crate::apt_index;

/// 包列表中的单个条目(快照)
#[derive(Debug, Clone)]
pub struct PkgInfo {
    pub name: String,
    pub version: String, // 候选版本
    #[allow(dead_code)]
    pub installed_version: String,
    pub summary: String,
    pub installed: bool,
    pub upgradable: bool,
    /// desktop 文件 Icon 字段(绝对路径或图标名),无 desktop/无 Icon 时为空
    pub icon: String,
}

/// 包详情(详情页用)
#[derive(Debug, Clone)]
pub struct PkgDetail {
    pub name: String,             // 包名
    pub display_name: String,     // 应用名(desktop 文件 Name,未找到时回退包名)
    pub candidate_version: String,
    pub installed_version: String,
    pub summary: String,
    pub description: String,
    pub section: String,
    pub installed_size: u64,      // 安装后占用(字节)
    pub package_size: u64,        // deb 包大小(字节)
    pub maintainer: String,
    pub architecture: String,
    pub homepage: String,
    pub download_url: String,     // 完整下载地址
    pub date: String,             // 更新时间(已安装包取 dpkg info 文件 mtime)
    pub desktop_file: String,     // 桌面文件路径
    pub exec_command: String,     // 执行命令(desktop Exec)
    pub icon: String,             // 图标(desktop Icon 字段:绝对路径或图标名)
    pub exec_path: String,        // 执行路径(Exec 第一个词)
    pub depends: String,          // 依赖(原始 Depends 字段)
    pub installed: bool,
    pub upgradable: bool,
}

/// 后台工作线程请求
enum Req {
    Snapshot(Sender<Arc<Vec<PkgInfo>>>),
    Detail {
        name: String,
        reply: Sender<Option<PkgDetail>>,
    },
}

/// 与 UI 线程通信的句柄
pub struct AptWorker {
    tx: Sender<Req>,
}

impl AptWorker {
    /// 启动后台线程并立即开始加载快照
    pub fn start() -> Self {
        let (tx, rx) = channel::<Req>();
        thread::Builder::new()
            .name("apt-worker".into())
            .spawn(move || worker_loop(rx))
            .expect("failed to spawn apt worker thread");
        AptWorker { tx }
    }

    /// 异步请求包快照,完成后在主线程回调。
    /// 回调用 Arc 共享:三个列表页复用同一份数据,免去 69k 条目 ×3 的深拷贝。
    /// glib 0.22 无 MainContext::channel:std mpsc + 主循环 timeout 轮询。
    pub fn request_snapshot(&self, cb: impl FnOnce(Arc<Vec<PkgInfo>>) + 'static) {
        let (reply_tx, reply_rx) = channel::<Arc<Vec<PkgInfo>>>();
        let _ = self.tx.send(Req::Snapshot(reply_tx));
        let mut cb = Some(cb);
        glib::timeout_add_local(std::time::Duration::from_millis(40), move || {
            match reply_rx.try_recv() {
                Ok(data) => {
                    if let Some(cb) = cb.take() {
                        cb(data);
                    }
                    glib::ControlFlow::Break
                }
                Err(_) => glib::ControlFlow::Continue,
            }
        });
    }

    /// 异步请求包详情,完成后在主线程回调
    pub fn request_detail(&self, name: String, cb: impl FnOnce(Option<PkgDetail>) + 'static) {
        let (reply_tx, reply_rx) = channel::<Option<PkgDetail>>();
        let _ = self.tx.send(Req::Detail {
            name,
            reply: reply_tx,
        });
        let mut cb = Some(cb);
        glib::timeout_add_local(std::time::Duration::from_millis(40), move || {
            match reply_rx.try_recv() {
                Ok(data) => {
                    if let Some(cb) = cb.take() {
                        cb(data);
                    }
                    glib::ControlFlow::Break
                }
                Err(_) => glib::ControlFlow::Continue,
            }
        });
    }
}

fn worker_loop(rx: Receiver<Req>) {
    // 不缓存 apt 状态:每次快照都重读 /var/lib/apt/lists 与 dpkg status,
    // 否则 apt-get update/install 之后列表拿到的还是旧数据。
    while let Ok(req) = rx.recv() {
        match req {
            Req::Snapshot(reply) => {
                // 图标映射随每次快照重建:安装/卸载后新包的 desktop 图标能同步进来
                let icons = build_icon_map();
                let snap = Arc::new(build_snapshot(&icons));
                let _ = reply.send(snap);
            }
            Req::Detail { name, reply } => {
                let _ = reply.send(build_detail(&name));
            }
        }
    }
}

/// 全量快照:已安装集合 ∪ 仓库可用包,按包名排序
fn build_snapshot(icons: &HashMap<String, String>) -> Vec<PkgInfo> {
    let facts = apt_index::load();

    let mut names: Vec<&str> = Vec::with_capacity(facts.candidate.len() + facts.installed.len());
    names.extend(facts.candidate.keys().map(String::as_str));
    names.extend(facts.installed.keys().map(String::as_str));
    names.sort_unstable();
    names.dedup();

    let mut out = Vec::with_capacity(names.len());
    for name in names {
        let inst = facts.installed.get(name);
        let cand = facts.candidate.get(name);

        let installed = inst.is_some();
        let installed_version = inst.map(|i| i.version.clone()).unwrap_or_default();
        // 本地装的包(已下架/自编译)没有仓库记录时,版本列回退到已安装版本
        let version = cand
            .map(|c| c.version.clone())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| installed_version.clone());

        let upgradable = match (inst, cand) {
            (Some(i), Some(c)) => apt_index::vercmp(&c.version, &i.version) == Ordering::Greater,
            _ => false,
        };

        let summary = cand
            .map(|c| c.summary.clone())
            .filter(|s| !s.is_empty())
            .or_else(|| inst.map(|i| i.summary.clone()))
            .unwrap_or_default();

        let icon = if installed {
            icons.get(name).cloned().unwrap_or_default()
        } else {
            String::new()
        };

        out.push(PkgInfo {
            name: name.to_string(),
            version,
            installed_version,
            summary,
            installed,
            upgradable,
            icon,
        });
    }
    out
}

/// 扫描全部已安装包的 dpkg 文件清单,提取各包第一个 desktop 文件的 Icon 字段。
/// 包名 → Icon(绝对路径或图标名)。仅已安装包有本地清单。
fn build_icon_map() -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Ok(rd) = std::fs::read_dir("/var/lib/dpkg/info") else {
        return map;
    };
    for entry in rd.flatten() {
        let fname = entry.file_name();
        let fname = fname.to_string_lossy();
        let Some(pkg) = fname.strip_suffix(".list") else {
            continue;
        };
        let Ok(list) = std::fs::read_to_string(entry.path()) else {
            continue;
        };
        // 与 find_desktop_file 同规则:取第一个 /usr/share/applications/*.desktop
        let Some(df) = list
            .lines()
            .find(|p| p.starts_with("/usr/share/applications/") && p.ends_with(".desktop"))
            .map(str::to_string)
        else {
            continue;
        };
        if let Some(d) = parse_desktop(&df) {
            if !d.icon.is_empty() {
                map.insert(pkg.to_string(), d.icon);
            }
        }
    }
    map
}

/// 取字段:候选记录优先,回退已安装记录
fn pick(cand: Option<&apt_index::Record>, inst: Option<&apt_index::Record>, f: fn(&apt_index::Record) -> &str) -> String {
    cand.map(f)
        .filter(|s| !s.is_empty())
        .or_else(|| inst.map(f).filter(|s| !s.is_empty()))
        .unwrap_or("")
        .to_string()
}

fn build_detail(name: &str) -> Option<PkgDetail> {
    let facts = apt_index::detail(name);
    let cand = facts.candidate.as_ref();
    let inst = facts.installed_record.as_ref();
    if cand.is_none() && inst.is_none() {
        return None;
    }

    let pkg_name = cand
        .map(|r| r.name.clone())
        .or_else(|| inst.map(|r| r.name.clone()))
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| name.to_string());

    let installed = inst.is_some();
    // 候选:仓库里有就用仓库的,否则回退已安装版本
    let candidate_version = cand
        .map(|r| r.version.clone())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| facts.installed_version.clone());

    let upgradable = installed
        && cand.is_some()
        && apt_index::vercmp(&candidate_version, &facts.installed_version) == Ordering::Greater;

    // 桌面文件信息(仅已安装包有本地文件)
    let zh = crate::i18n::current_is_zh();
    let mut desktop_file = String::new();
    let mut display_name = pkg_name.clone();
    let mut exec_command = String::new();
    let mut icon = String::new();
    if installed {
        if let Some(list) = installed_file_list(&pkg_name) {
            if let Some(df) = find_desktop_file(&list) {
                if let Some(d) = parse_desktop(&df) {
                    display_name = localize_name(&d, zh);
                    exec_command = d.exec;
                    icon = d.icon;
                    desktop_file = df;
                }
            }
        }
    }

    // 更新时间:仓库索引里的 Date 不可靠(Deepin 等镜像没有),已安装包用
    // dpkg info 文件 mtime 近似
    let date = if installed {
        fmt_file_mtime(&format!("/var/lib/dpkg/info/{pkg_name}.list")).unwrap_or_default()
    } else {
        String::new()
    };

    // 安装后占用:apt 内部是 KB,这里统一成字节(与旧版 rust-apt 行为一致)
    let installed_size = inst
        .map(|r| r.installed_size_kb * 1024)
        .or_else(|| cand.map(|r| r.installed_size_kb * 1024))
        .filter(|&sz| sz > 0)
        .unwrap_or(0);

    let download_url = match cand {
        Some(r) if !r.filename.is_empty() && !r.archive_uri.is_empty() => {
            format!("{}/{}", r.archive_uri.trim_end_matches('/'), r.filename)
        }
        _ => String::new(),
    };

    Some(PkgDetail {
        name: pkg_name,
        display_name,
        candidate_version,
        installed_version: facts.installed_version.clone(),
        summary: pick(cand, inst, |r| &r.summary),
        description: pick(cand, inst, |r| &r.description),
        section: pick(cand, inst, |r| &r.section),
        installed_size,
        package_size: cand.map(|r| r.size).unwrap_or(0),
        maintainer: pick(cand, inst, |r| &r.maintainer),
        architecture: cand
            .map(|r| r.arch.clone())
            .filter(|a| !a.is_empty())
            .unwrap_or_else(|| facts.installed_arch.clone()),
        homepage: pick(cand, inst, |r| &r.homepage),
        download_url,
        date,
        desktop_file,
        exec_command: exec_command.clone(),
        icon,
        exec_path: exec_command.split_whitespace().next().unwrap_or("").to_string(),
        depends: pick(cand, inst, |r| &r.depends),
        installed,
        upgradable,
    })
}

/// 已安装包的文件清单(dpkg -L 等价:读 /var/lib/dpkg/info/<name>.list)
fn installed_file_list(name: &str) -> Option<Vec<String>> {
    let path = format!("/var/lib/dpkg/info/{name}.list");
    std::fs::read_to_string(&path)
        .ok()
        .map(|s| s.lines().map(|l| l.trim_end().to_string()).collect())
}

/// 在包文件清单里找 /usr/share/applications/ 下的第一个 .desktop
fn find_desktop_file(list: &[String]) -> Option<String> {
    list.iter()
        .find(|p| p.starts_with("/usr/share/applications/") && p.ends_with(".desktop"))
        .cloned()
}

/// desktop 文件关键字段
struct DesktopInfo {
    name: String,
    name_zh: String,
    exec: String,
    icon: String,
}

/// 解析 desktop 文件:Name / Name[zh_CN] / Exec / Icon。
/// 只读 [Desktop Entry] 段之前的公共键;读不到或无 Name 返回 None。
fn parse_desktop(path: &str) -> Option<DesktopInfo> {
    let content = std::fs::read_to_string(path).ok()?;
    let mut name_plain = String::new();
    let mut name_zh = String::new();
    let mut exec = String::new();
    let mut icon = String::new();
    let mut in_entry = false;
    for line in content.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            // 只取 [Desktop Entry] 段:读到后续段(Action/Shell)立即停止,防其键覆盖
            if in_entry {
                break;
            }
            in_entry = line == "[Desktop Entry]";
            continue;
        }
        // 段外内容(注释/续行前的空行)不参与解析;续行(缩进)按无效行跳过
        if !in_entry || line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        let v = v.trim();
        match k.trim() {
            "Exec" => exec = v.to_string(),
            "Icon" if icon.is_empty() => icon = v.to_string(),
            "Name" if name_plain.is_empty() => name_plain = v.to_string(),
            "Name[zh_CN]" if name_zh.is_empty() => name_zh = v.to_string(),
            _ => {}
        }
    }
    if name_plain.is_empty() && name_zh.is_empty() {
        None
    } else {
        Some(DesktopInfo { name: name_plain, name_zh, exec, icon })
    }
}

/// 显示名:中文界面取 Name[zh_CN],缺失回退 Name。
fn localize_name(d: &DesktopInfo, zh: bool) -> String {
    if zh && !d.name_zh.is_empty() {
        d.name_zh.clone()
    } else {
        d.name.clone()
    }
}

/// 文件 mtime 格式化为 "YYYY-MM-DD HH:MM:SS"(本地时区)
fn fmt_file_mtime(path: &str) -> Option<String> {
    let secs = std::fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs() as libc::time_t;
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        let mut t = secs;
        if libc::localtime_r(&mut t, &mut tm).is_null() {
            return None;
        }
        let mut buf = [0u8; 64];
        let fmt = b"%Y-%m-%d %H:%M:%S\0";
        let n = libc::strftime(
            buf.as_mut_ptr() as *mut libc::c_char,
            buf.len(),
            fmt.as_ptr() as *const libc::c_char,
            &tm,
        );
        if n == 0 {
            return None;
        }
        Some(String::from_utf8_lossy(&buf[..n]).to_string())
    }
}

// ---- 变更操作:pkexec apt-get ----

/// 执行 dry-run 并解析出要被删除的包列表。
/// dry-run 不需要管理员权限,直接返回 (包名列表, 是否成功)。
pub fn dry_run_autoremove() -> (Vec<String>, bool) {
    let output = std::process::Command::new("apt-get")
        .args(["autoremove", "--dry-run"])
        .output();

    match output {
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.stdout);
            let mut packages = Vec::new();

            // 优先:从 Remv 行提取(apt 内部格式,不受语言影响)
            // 格式固定: "Remv package-name [version]"
            for line in text.lines() {
                let trimmed = line.trim();
                if trimmed.starts_with("Remv") {
                    if let Some(name) = trimmed.split_whitespace().nth(1) {
                        let name = name.split('[').next().unwrap_or(name);
                        if !name.is_empty() {
                            packages.push(name.to_string());
                        }
                    }
                }
            }

            (packages, out.status.success())
        }
        Err(e) => {
            eprintln!("dry-run failed: {e}");
            (Vec::new(), false)
        }
    }
}

/// 异步执行 apt 变更操作,逐行回调输出,结束时回调结果。
/// root 直接执行 apt-get;非 root 通过 pkexec 提权(pkexec 弹系统认证框)。
pub fn run_apt_op(
    args: Vec<String>,
    on_line: impl Fn(String) + Send + 'static,
    on_done: impl FnOnce(bool) + Send + 'static,
) {
    thread::Builder::new()
        .name("apt-op".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .worker_threads(2)
                .build()
                .expect("tokio runtime");
            runtime.block_on(async move {
                let is_root = unsafe { libc::geteuid() == 0 };

                let mut cmd = if is_root {
                    tokio::process::Command::new("apt-get")
                } else {
                    // pkexec:PolicyKit 认证,弹系统级认证对话框
                    let mut c = tokio::process::Command::new("pkexec");
                    c.arg("apt-get");
                    c
                };
                cmd.args(&args);
                let mut child = match cmd
                    .stdout(std::process::Stdio::piped())
                    .stderr(std::process::Stdio::piped())
                    .spawn()
                {
                    Ok(c) => c,
                    Err(e) => {
                        on_line(format!("spawn failed: {e}"));
                        on_done(false);
                        return;
                    }
                };

                // 统一输出行通道(stdout/stderr 各自线程读)
                let (line_tx, line_rx) = tokio::sync::mpsc::channel::<String>(256);
                if let Some(stdout) = child.stdout.take() {
                    let tx = line_tx.clone();
                    tokio::spawn(async move {
                        read_lines(stdout, tx).await;
                    });
                }
                if let Some(stderr) = child.stderr.take() {
                    let tx = line_tx.clone();
                    tokio::spawn(async move {
                        read_lines(stderr, tx).await;
                    });
                }
                drop(line_tx);
                // 等待退出并转发输出。输出 EOF 后停止轮询 line 分支,
                // 否则输出结束但子进程未退出时 recv() 立即返回 None,select 无
                // await 点无限空转,占满一个 CPU 核(窗口关闭也无法终止它)。
                let status = await_child_output(&mut child, line_rx, &on_line).await;
                match status {
                    Ok(s) => on_done(s.success()),
                    Err(e) => {
                        on_line(format!("wait failed: {e}"));
                        on_done(false);
                    }
                }
            });
        })
        .expect("failed to spawn apt-op thread");
}

/// 等待子进程退出,同时把 stdout/stderr 行转发给 on_line。
/// 关键:输出流全部关闭后(EOF,line_rx 所有 sender drop)不再 poll line_rx,
/// 否则 recv() 每次立即返回 None,tokio::select! 会忙转占满一个核。
async fn await_child_output(
    child: &mut tokio::process::Child,
    mut line_rx: tokio::sync::mpsc::Receiver<String>,
    on_line: &(dyn Fn(String) + Send),
) -> std::io::Result<std::process::ExitStatus> {
    let mut output_closed = false;
    loop {
        tokio::select! {
            line = line_rx.recv(), if !output_closed => {
                match line {
                    Some(l) => on_line(l),
                    None => output_closed = true,
                }
            }
            status = child.wait() => return status,
        }
    }
}

async fn read_lines<R: tokio::io::AsyncRead + Unpin>(
    stream: R,
    tx: tokio::sync::mpsc::Sender<String>,
) {
    use tokio::io::AsyncBufReadExt;
    let mut lines = tokio::io::BufReader::new(stream).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        if tx.send(line).await.is_err() {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_desktop_prefers_applications_dir() {
        let list = vec![
            "/usr/share/doc".to_string(),
            "/usr/share/applications/example.desktop".to_string(),
        ];
        assert_eq!(
            find_desktop_file(&list).as_deref(),
            Some("/usr/share/applications/example.desktop")
        );
        assert_eq!(find_desktop_file(&[]), None);
    }

    #[test]
    fn desktop_parse_name_exec_icon() {
        let path = std::env::temp_dir().join("apt-manager-test.desktop");
        std::fs::write(
            &path,
            "[Desktop Entry]\nName=Example App\nName[zh_CN]=示例应用\nExec=example %F\nIcon=example\n\n[Desktop Action new]\nName=Should Be Ignored\n",
        )
        .expect("write temp desktop");
        let d = parse_desktop(path.to_str().unwrap()).expect("desktop file");
        assert_eq!(localize_name(&d, true), "示例应用");
        assert_eq!(localize_name(&d, false), "Example App");
        assert_eq!(d.exec, "example %F");
        assert_eq!(d.icon, "example");
        let _ = std::fs::remove_file(&path);
    }

    /// 版本比较:Danish/greedy 排序规则的关键用例
    #[test]
    fn version_compare_matches_dpkg() {
        let cases = [
            ("1.0", "1.0", Ordering::Equal),
            ("1.0-1", "1.0-2", Ordering::Less),
            ("1.0~rc1", "1.0", Ordering::Less),
            ("1.0", "1.0+b1", Ordering::Less),
            ("1:1.0", "2.0", Ordering::Greater),
            ("2.10", "2.9", Ordering::Greater),
            ("1.0.0", "1.0", Ordering::Greater),
            ("1.2.3-1~bpo12+1", "1.2.3-1", Ordering::Less),
        ];
        for (a, b, want) in cases {
            assert_eq!(apt_index::vercmp(a, b), want, "compare {a} vs {b}");
        }
    }

    #[test]
    fn mtime_is_local_datetime() {
        // 取任意一个一定存在的 dpkg info 文件
        let path = "/var/lib/dpkg/info/dpkg.list";
        let s = fmt_file_mtime(path).expect("mtime");
        assert_eq!(s.len(), 19);
        assert_eq!(&s[4..5], "-");
        assert_eq!(&s[13..14], ":");
    }

    /// 快照:必须包含已安装的 dpkg,且 installed/upgradable 互洽
    #[test]
    fn snapshot_contains_installed_packages() {
        let t = std::time::Instant::now();
        let snap = build_snapshot(&HashMap::new());
        eprintln!("build_snapshot: {} entries in {:?}", snap.len(), t.elapsed());
        assert!(snap.len() > 10);
        let dpkg = snap.iter().find(|p| p.name == "dpkg").expect("dpkg in snapshot");
        assert!(dpkg.installed);
        assert!(!dpkg.version.is_empty());
        assert!(snap.windows(2).all(|w| w[0].name <= w[1].name), "snapshot 必须按包名排序");
        // 可更新的一定是已安装的
        assert!(snap.iter().all(|p| !p.upgradable || p.installed));
    }

    /// 详情:dpkg 全字段(仓库字段 + 本地 desktop 无关)
    #[test]
    fn detail_all_fields() {
        let t = std::time::Instant::now();
        let d = build_detail("dpkg").expect("detail");
        eprintln!("build_detail(dpkg) = {:?}", t.elapsed());
        assert_eq!(d.name, "dpkg");
        assert!(d.installed);
        assert!(!d.installed_version.is_empty());
        assert!(!d.summary.is_empty());
        assert_eq!(d.architecture, apt_index::native_arch());
        assert!(d.installed_size > 0);
        if !d.candidate_version.is_empty() && d.candidate_version != d.installed_version {
            assert!(d.download_url.contains("pool/"), "url={}", d.download_url);
        }
    }
}
