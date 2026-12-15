//! apt / dpkg 本地数据库的纯文件解析(不链接 libapt-pkg)。
//!
//! 背景:`rust-apt` 用 `cxx` 把 C++ 胶水跟 libapt-pkg 链接起来,产物里带
//! `NEEDED libapt-pkg.so.7.0` 这类 SONAME 依赖。apt 每换一次 ABI 大版本就换
//! SONAME(Debian 11/12 是 `.so.6.0`,13/14 是 `.so.7.0`……),再加上 `-z now`
//! 让所有符号在加载时必须解析,于是「在 A 发行版编出来的包只能跑在 A 那一代」,
//! 跨代直接起不来(符号找不到)。
//!
//! 这里改成直接读 apt 自己的数据文件,和 apt 的版本完全解耦:
//!   * `/var/lib/dpkg/status`                        —— 已安装包(版本/架构/描述)
//!   * `/var/lib/apt/lists/*_Packages[.lz4/.xz/.gz]` —— 仓库索引(候选版本)
//!   * `/var/lib/apt/lists/*_Release / InRelease`    —— NotAutomatic 仓库优先级
//!
//! 压缩索引交给 apt 自带的 `apt-helper cat-file` 解压(apt 本来就依赖这些解压库),
//! 这样不再引入任何新的链接依赖。

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::OnceLock;

const LISTS_DIR: &str = "/var/lib/apt/lists";
const STATUS_FILE: &str = "/var/lib/dpkg/status";
/// apt 自带的解压工具,能透明处理 .lz4/.xz/.gz/.bz2/.zst(apt 自己的索引就是这些格式)
const APT_HELPER: &str = "/usr/lib/apt/apt-helper";
const BUF_CAP: usize = 256 * 1024;

/// 本机架构(用于多架构同名包时优先本机架构的记录)
pub fn native_arch() -> &'static str {
    static ARCH: OnceLock<String> = OnceLock::new();
    ARCH.get_or_init(|| {
        Command::new("dpkg")
            .arg("--print-architecture")
            .output()
            .ok()
            .and_then(|o| String::from_utf8(o.stdout).ok())
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| std::env::consts::ARCH.to_string())
    })
}

// ---------------------------------------------------------------- deb822 解析

/// 一个 deb822 段落(包状态 / 仓库索引里的一条记录)
#[derive(Default)]
struct Stanza {
    package: String,
    version: String,
    architecture: String,
    /// Description 首行(短描述)
    summary: String,
    /// Description 余下行(长描述)
    description: String,
    section: String,
    /// Installed-Size(KB,apt 里的原始单位)
    installed_size_kb: u64,
    size: u64,
    maintainer: String,
    homepage: String,
    depends: String,
    filename: String,
    /// dpkg status 里的 Status 字段,如 "install ok installed"
    status: String,
}

#[derive(PartialEq)]
enum Field {
    Other,
    Description,
}

fn text(b: &[u8]) -> Cow<'_, str> {
    match std::str::from_utf8(b) {
        Ok(s) => Cow::Borrowed(s),
        Err(_) => Cow::Owned(String::from_utf8_lossy(b).into_owned()),
    }
}

fn parse_u64(b: &[u8]) -> u64 {
    text(b).trim().parse().unwrap_or(0)
}

/// 流式遍历 deb822 段落。回调返回 false 时提前结束(用于只找一个包的场景)。
fn for_each_stanza<R: BufRead>(mut rd: R, mut f: impl FnMut(&Stanza) -> bool) {
    let mut st = Stanza::default();
    let mut have = false;
    let mut cur = Field::Other;
    let mut buf: Vec<u8> = Vec::with_capacity(1024);

    loop {
        buf.clear();
        match rd.read_until(b'\n', &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        // 去掉行尾 \n / \r
        let mut line: &[u8] = &buf;
        while let Some((last, rest)) = line.split_last() {
            if *last == b'\n' || *last == b'\r' {
                line = rest;
            } else {
                break;
            }
        }

        if line.is_empty() {
            // 空行 = 段落结束
            if have {
                let keep = f(&st);
                st = Stanza::default();
                have = false;
                cur = Field::Other;
                if !keep {
                    return;
                }
            }
            continue;
        }

        // 续行(以空格/制表符开头):只有 Description 需要拼起来
        if line[0] == b' ' || line[0] == b'\t' {
            if cur == Field::Description {
                if !st.description.is_empty() {
                    st.description.push('\n');
                }
                st.description.push_str(text(line).trim_start());
            }
            continue;
        }

        let Some(colon) = line.iter().position(|&c| c == b':') else { continue };
        let key = &line[..colon];
        let mut val = &line[colon + 1..];
        while val.first() == Some(&b' ') {
            val = &val[1..];
        }

        have = true;
        cur = match key {
            b"Package" => {
                st.package = text(val).into_owned();
                Field::Other
            }
            b"Version" => {
                st.version = text(val).into_owned();
                Field::Other
            }
            b"Architecture" => {
                st.architecture = text(val).into_owned();
                Field::Other
            }
            b"Description" => {
                // 首行是短描述,后续缩进行是长描述
                st.summary = text(val).into_owned();
                Field::Description
            }
            b"Section" => {
                st.section = text(val).into_owned();
                Field::Other
            }
            b"Installed-Size" => {
                st.installed_size_kb = parse_u64(val);
                Field::Other
            }
            b"Size" => {
                st.size = parse_u64(val);
                Field::Other
            }
            b"Maintainer" => {
                st.maintainer = text(val).into_owned();
                Field::Other
            }
            b"Homepage" => {
                st.homepage = text(val).into_owned();
                Field::Other
            }
            b"Depends" => {
                st.depends = text(val).into_owned();
                Field::Other
            }
            b"Filename" => {
                st.filename = text(val).into_owned();
                Field::Other
            }
            b"Status" => {
                st.status = text(val).into_owned();
                Field::Other
            }
            _ => Field::Other,
        };
    }

    if have {
        f(&st);
    }
}

// ------------------------------------------------------------------ 索引文件

/// 子进程管道读取器:读完(或提前放弃)时回收子进程,避免僵尸。
struct PipeReader {
    child: Option<Child>,
    inner: BufReader<ChildStdout>,
}

impl Read for PipeReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

impl BufRead for PipeReader {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        self.inner.fill_buf()
    }
    fn consume(&mut self, amt: usize) {
        self.inner.consume(amt);
    }
}

impl Drop for PipeReader {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // 提前命中目标包时管道里还有大量数据没人读,直接 kill:
            // 否则 wait() 会卡在写满的管道上
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// 启动一个解压子进程并返回它的输出流。
/// 先探读一小段:解压失败时子进程不会有任何输出,借此判定失败以便回退。
fn spawn_decoder(program: &str, args: &[&std::ffi::OsStr]) -> Option<Box<dyn BufRead>> {
    let mut child = Command::new(program)
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let mut pipe = PipeReader {
        child: Some(child),
        inner: BufReader::with_capacity(BUF_CAP, stdout),
    };
    let mut head = vec![0u8; 8192];
    let n = pipe.read(&mut head).unwrap_or(0);
    if n == 0 {
        // 失败:pipe 析构会 kill + wait 子进程
        return None;
    }
    head.truncate(n);
    Some(Box::new(BufReader::with_capacity(
        BUF_CAP,
        io::Cursor::new(head).chain(pipe),
    )))
}

/// 打开索引/状态文件;压缩文件交给 `apt-helper cat-file` 解压,
/// 解不开时退化到系统里对应的解压命令(apt 的索引默认是 .lz4)。
fn open_index(path: &Path) -> Option<Box<dyn BufRead>> {
    let name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
    let ext = [".lz4", ".xz", ".gz", ".bz2", ".zst"]
        .into_iter()
        .find(|ext| name.ends_with(ext));
    let Some(ext) = ext else {
        let f = fs::File::open(path).ok()?;
        return Some(Box::new(BufReader::with_capacity(BUF_CAP, f)));
    };

    // 首选 apt 自己的解压实现:格式支持最全(apt 就靠它读索引)
    if let Some(rd) = spawn_decoder(APT_HELPER, &["cat-file".as_ref(), path.as_os_str()]) {
        return Some(rd);
    }
    // 回退:系统里装了对应解压工具就直接用
    let (prog, flag) = match ext {
        ".lz4" => ("lz4", "-dc"),
        ".xz" => ("xz", "-dc"),
        ".gz" => ("gzip", "-dc"),
        ".bz2" => ("bzip2", "-dc"),
        _ => ("zstd", "-dc"),
    };
    if let Some(rd) = spawn_decoder(prog, &[flag.as_ref(), path.as_os_str()]) {
        return Some(rd);
    }
    eprintln!(
        "apt-index: 无法解压索引 {}(缺少 apt-helper 与 {}?)",
        path.display(),
        prog
    );
    None
}

/// `/var/lib/apt/lists` 下的二进制包索引(排除 diff 补丁和翻译文件)
fn index_files() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir(LISTS_DIR) else { return out };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.contains("_binary-") || !name.contains("_Packages") {
            continue;
        }
        if name.contains("_Index") || name.contains(".diff") {
            continue;
        }
        out.push(entry.path());
    }
    out.sort();
    out
}

/// 从索引文件名反推它属于哪个 Release/InRelease,读 NotAutomatic 标记。
///
/// apt 的默认优先级:普通仓库 500;`NotAutomatic: yes`(backports/experimental
/// 这类)为 1,带 `ButAutomaticUpgrades: yes` 的为 100。候选版本要按
/// (优先级, 版本号) 取最大,否则会把 backports 里的新版本当成候选。
fn index_tier(index_name: &str) -> u16 {
    let Some(dists) = index_name.find("_dists_") else { return 500 };
    let after = &index_name[dists + "_dists_".len()..];
    let Some(us) = after.find('_') else { return 500 };
    let suite = &after[..us];
    let prefix = &index_name[..dists];

    for suffix in ["_InRelease", "_Release"] {
        let path = Path::new(LISTS_DIR).join(format!("{prefix}_dists_{suite}{suffix}"));
        let Ok(text) = fs::read_to_string(&path) else { continue };
        let (not_auto, but_auto) = release_flags(&text);
        if not_auto {
            return if but_auto { 100 } else { 1 };
        }
        return 500;
    }
    500
}

/// 解析 Release/InRelease 里的 NotAutomatic / ButAutomaticUpgrades。
/// InRelease 前面是 PGP 明文签名头,正文在第一个空行之后。
fn release_flags(text: &str) -> (bool, bool) {
    let mut body = text;
    if let Some(pos) = text.find("BEGIN PGP SIGNED MESSAGE") {
        if let Some(nl) = text[pos..].find("\n\n") {
            body = &text[pos + nl + 2..];
        }
    }
    let (mut not_auto, mut but_auto) = (false, false);
    for line in body.lines() {
        if line.trim().is_empty() {
            break;
        }
        if let Some(v) = line.strip_prefix("NotAutomatic:") {
            not_auto = v.trim().eq_ignore_ascii_case("yes");
        } else if let Some(v) = line.strip_prefix("ButAutomaticUpgrades:") {
            but_auto = v.trim().eq_ignore_ascii_case("yes");
        }
    }
    (not_auto, but_auto)
}

// ------------------------------------------------------------------ 源地址

fn source_files() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let main = PathBuf::from("/etc/apt/sources.list");
    if main.exists() {
        out.push(main);
    }
    let Ok(rd) = fs::read_dir("/etc/apt/sources.list.d") else { return out };
    for entry in rd.flatten() {
        let path = entry.path();
        match path.extension().and_then(|e| e.to_str()) {
            Some("list") | Some("sources") => out.push(path),
            _ => {}
        }
    }
    out.sort();
    out
}

fn push_uri(uri: &str, out: &mut Vec<String>) {
    let uri = uri.trim().trim_end_matches('/');
    if uri.is_empty() || out.iter().any(|u| u == uri) {
        return;
    }
    out.push(uri.to_string());
}

/// 收集所有 deb 源地址(单行 sources.list 与 deb822 的 .sources 都支持)
fn archive_uris() -> Vec<String> {
    let mut out = Vec::new();
    for path in source_files() {
        let Ok(content) = fs::read_to_string(&path) else { continue };
        if path.extension().and_then(|e| e.to_str()) == Some("sources") {
            deb822_uris(&content, &mut out);
        } else {
            one_line_uris(&content, &mut out);
        }
    }
    out
}

fn one_line_uris(content: &str, out: &mut Vec<String>) {
    for line in content.lines() {
        let line = line.trim();
        // 只处理 deb(跳过 deb-src)
        let Some(rest) = line.strip_prefix("deb") else { continue };
        if !rest.starts_with(char::is_whitespace) {
            continue;
        }
        let mut rest = rest.trim_start();
        // 跳过 [arch=...] 之类的选项
        if rest.starts_with('[') {
            match rest.find(']') {
                Some(i) => rest = rest[i + 1..].trim_start(),
                None => continue,
            }
        }
        if let Some(uri) = rest.split_whitespace().next() {
            push_uri(uri, out);
        }
    }
}

fn deb822_uris(content: &str, out: &mut Vec<String>) {
    let mut types = String::new();
    let mut uris = String::new();
    let flush = |types: &mut String, uris: &mut String, out: &mut Vec<String>| {
        if types.split_whitespace().any(|t| t == "deb") {
            for uri in uris.split_whitespace() {
                push_uri(uri, out);
            }
        }
        types.clear();
        uris.clear();
    };
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            flush(&mut types, &mut uris, out);
            continue;
        }
        if let Some(v) = line.strip_prefix("Types:") {
            types.push_str(v.trim());
        } else if let Some(v) = line.strip_prefix("URIs:") {
            uris.push(' ');
            uris.push_str(v.trim());
        }
    }
    flush(&mut types, &mut uris, out);
}

/// apt 把索引文件命名成「URI 去掉协议、'/' 换成 '_'」,据此把索引文件对回仓库地址。
fn index_archive_uri(index_name: &str, uris: &[String]) -> String {
    for uri in uris {
        let host_part = uri.split_once("://").map(|(_, r)| r).unwrap_or(uri.as_str());
        let key = host_part.trim_end_matches('/').replace('/', "_");
        if index_name.starts_with(&key) {
            return uri.trim_end_matches('/').to_string();
        }
    }
    uris.first().cloned().unwrap_or_default()
}

// -------------------------------------------------------------- dpkg 版本比较

/// dpkg 版本比较(Debian Policy 5.6.12:epoch:upstream-revision)。
pub fn vercmp(a: &str, b: &str) -> Ordering {
    if a == b {
        return Ordering::Equal;
    }
    let (ea, ua, ra) = split_version(a);
    let (eb, ub, rb) = split_version(b);
    ea.cmp(&eb)
        .then_with(|| verrevcmp(ua.as_bytes(), ub.as_bytes()))
        .then_with(|| verrevcmp(ra.as_bytes(), rb.as_bytes()))
}

fn split_version(v: &str) -> (u64, &str, &str) {
    let (epoch, rest) = match v.split_once(':') {
        Some((e, rest)) if !e.is_empty() && e.bytes().all(|c| c.is_ascii_digit()) => {
            (e.parse().unwrap_or(0), rest)
        }
        _ => (0, v),
    };
    match rest.rsplit_once('-') {
        Some((up, rev)) => (epoch, up, rev),
        None => (epoch, rest, ""),
    }
}

/// 版本片段比较:非数字段按「~ < 结尾 < 字母 < 其他符号」排序,数字段按数值比较。
fn verrevcmp(a: &[u8], b: &[u8]) -> Ordering {
    let (mut a, mut b) = (a, b);
    loop {
        while (!a.is_empty() && !a[0].is_ascii_digit()) || (!b.is_empty() && !b[0].is_ascii_digit()) {
            let ac = char_order(a.first().copied());
            let bc = char_order(b.first().copied());
            if ac != bc {
                return ac.cmp(&bc);
            }
            a = if a.is_empty() { a } else { &a[1..] };
            b = if b.is_empty() { b } else { &b[1..] };
        }
        // 跳过前导 0
        while a.first() == Some(&b'0') {
            a = &a[1..];
        }
        while b.first() == Some(&b'0') {
            b = &b[1..];
        }
        let mut diff = 0i32;
        while a.first().is_some_and(u8::is_ascii_digit) && b.first().is_some_and(u8::is_ascii_digit) {
            if diff == 0 {
                diff = i32::from(a[0]) - i32::from(b[0]);
            }
            a = &a[1..];
            b = &b[1..];
        }
        if a.first().is_some_and(u8::is_ascii_digit) {
            return Ordering::Greater;
        }
        if b.first().is_some_and(u8::is_ascii_digit) {
            return Ordering::Less;
        }
        if diff != 0 {
            return diff.cmp(&0);
        }
        if a.is_empty() && b.is_empty() {
            return Ordering::Equal;
        }
    }
}

fn char_order(c: Option<u8>) -> i32 {
    match c {
        None => 0,
        Some(b'~') => -1,
        Some(c) if c.is_ascii_alphabetic() => i32::from(c),
        Some(c) => i32::from(c) + 256,
    }
}

/// 查询某个包当前已安装的版本(只读 dpkg status,不扫描仓库索引)。
/// 多架构同名包时按目标架构精确匹配;target_arch 为 "all" 时匹配本机架构或 "all"。
/// 用于 .deb 安装对话框判断「待装版本 vs 已装版本」的关系。
pub fn installed_version_of(name: &str, target_arch: &str) -> Option<String> {
    let f = fs::File::open(STATUS_FILE).ok()?;
    let native = native_arch();
    let mut found: Option<String> = None;
    for_each_stanza(BufReader::with_capacity(BUF_CAP, f), |st| {
        if st.package != name || !is_installed_status(&st.status) {
            return true;
        }
        let arch_match = if target_arch == "all" {
            st.architecture == native || st.architecture == "all"
        } else {
            st.architecture == target_arch
        };
        if arch_match {
            found = Some(st.version.clone());
            return false; // 命中即停
        }
        true
    });
    found
}

// -------------------------------------------------------------- 快照数据

#[derive(Clone)]
pub struct InstalledInfo {
    pub version: String,
    pub arch: String,
    pub summary: String,
}

#[derive(Clone)]
pub struct CandInfo {
    pub version: String,
    pub summary: String,
}

/// 列表页需要的数据:已安装集合 + 每个包的候选版本
#[derive(Default)]
pub struct Facts {
    pub installed: HashMap<String, InstalledInfo>,
    pub candidate: HashMap<String, CandInfo>,
}

/// 候选版本优劣:(优先级, 是否本机架构, 版本号)
fn is_better(t2: u16, native2: bool, v2: &str, t1: u16, native1: bool, v1: &str) -> bool {
    t2 > t1 || (t2 == t1 && ((native2 && !native1) || (native2 == native1 && vercmp(v2, v1).is_gt())))
}

fn is_installed_status(status: &str) -> bool {
    status.split_whitespace().nth(2) == Some("installed")
}

/// 读 /var/lib/dpkg/status:包名 -> 已安装版本(多架构时优先本机架构)
fn read_status() -> HashMap<String, InstalledInfo> {
    let mut map: HashMap<String, InstalledInfo> = HashMap::new();
    let Ok(f) = fs::File::open(STATUS_FILE) else { return map };
    let native = native_arch();
    for_each_stanza(BufReader::with_capacity(BUF_CAP, f), |st| {
        if st.package.is_empty() || !is_installed_status(&st.status) {
            return true;
        }
        let native_hit = st.architecture == native;
        let replace = match map.get(&st.package) {
            None => true,
            Some(old) => native_hit && old.arch != native,
        };
        if replace {
            map.insert(
                st.package.clone(),
                InstalledInfo {
                    version: st.version.clone(),
                    arch: st.architecture.clone(),
                    summary: st.summary.clone(),
                },
            );
        }
        true
    });
    map
}

/// 全量加载:已安装集合 + 仓库候选版本。约 60MB 索引,保持在后台线程跑。
pub fn load() -> Facts {
    let installed = read_status();
    let native = native_arch();
    let mut best: HashMap<String, (u16, bool, CandInfo)> = HashMap::new();

    for path in index_files() {
        let name = path.file_name().unwrap_or_default().to_string_lossy().to_string();
        let tier = index_tier(&name);
        let Some(rd) = open_index(&path) else {
            eprintln!("apt-index: 无法读取索引 {}", path.display());
            continue;
        };
        for_each_stanza(rd, |st| {
            if st.package.is_empty() || st.version.is_empty() {
                return true;
            }
            let native_hit = st.architecture == native || st.architecture == "all";
            let better = match best.get(&st.package) {
                None => true,
                Some((t, n, cur)) => is_better(tier, native_hit, &st.version, *t, *n, &cur.version),
            };
            if better {
                best.insert(
                    st.package.clone(),
                    (
                        tier,
                        native_hit,
                        CandInfo {
                            version: st.version.clone(),
                            summary: st.summary.clone(),
                        },
                    ),
                );
            }
            true
        });
    }

    Facts {
        installed,
        candidate: best.into_iter().map(|(k, (_, _, c))| (k, c)).collect(),
    }
}

// -------------------------------------------------------------- 详情数据

/// 一条完整的包记录(仓库索引或 dpkg status 里的段落)
#[derive(Debug, Default, Clone)]
pub struct Record {
    pub name: String,
    pub version: String,
    pub arch: String,
    pub summary: String,
    pub description: String,
    pub section: String,
    /// Installed-Size(KB,与 apt 内部一致)
    pub installed_size_kb: u64,
    pub size: u64,
    pub maintainer: String,
    pub homepage: String,
    pub depends: String,
    pub filename: String,
    /// 该记录所属仓库的根地址(如 https://mirrors.huaweicloud.com/debian)
    pub archive_uri: String,
}

#[derive(Debug, Default)]
pub struct DetailFacts {
    pub installed_version: String,
    pub installed_arch: String,
    pub installed_record: Option<Record>,
    pub candidate: Option<Record>,
}

fn record_from(st: &Stanza, archive_uri: &str) -> Record {
    Record {
        name: st.package.clone(),
        version: st.version.clone(),
        arch: st.architecture.clone(),
        summary: st.summary.clone(),
        description: st.description.clone(),
        section: st.section.clone(),
        installed_size_kb: st.installed_size_kb,
        size: st.size,
        maintainer: st.maintainer.clone(),
        homepage: st.homepage.clone(),
        depends: st.depends.clone(),
        filename: st.filename.clone(),
        archive_uri: archive_uri.to_string(),
    }
}

/// 取单个包的详情:已安装记录 + 候选记录(候选按优先级/版本胜出)
pub fn detail(name: &str) -> DetailFacts {
    let mut facts = DetailFacts::default();
    let native = native_arch();

    // 1) dpkg status:已安装版本
    if let Ok(f) = fs::File::open(STATUS_FILE) {
        for_each_stanza(BufReader::with_capacity(BUF_CAP, f), |st| {
            if st.package != name || !is_installed_status(&st.status) {
                return true;
            }
            let native_hit = st.architecture == native;
            if facts.installed_record.is_none() || native_hit {
                facts.installed_version = st.version.clone();
                facts.installed_arch = st.architecture.clone();
                facts.installed_record = Some(record_from(st, ""));
            }
            true
        });
    }

    // 2) 仓库索引:候选版本。命中后立刻收工(一个索引文件里同名包只出现一次)
    let uris = archive_uris();
    let mut best: Option<(u16, bool, Record)> = None;
    for path in index_files() {
        let index_name = path.file_name().unwrap_or_default().to_string_lossy().to_string();
        let tier = index_tier(&index_name);
        let uri = index_archive_uri(&index_name, &uris);
        let Some(rd) = open_index(&path) else { continue };
        let mut hit: Option<(bool, Record)> = None;
        for_each_stanza(rd, |st| {
            if st.package != name {
                return true;
            }
            hit = Some((st.architecture == native || st.architecture == "all", record_from(st, &uri)));
            false
        });
        let Some((native_hit, rec)) = hit else { continue };
        let take = match &best {
            None => true,
            Some((t, n, cur)) => is_better(tier, native_hit, &rec.version, *t, *n, &cur.version),
        };
        if take {
            best = Some((tier, native_hit, rec));
        }
    }
    facts.candidate = best.map(|(_, _, rec)| rec);
    facts
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    /// 查询已安装版本:dpkg 必然已安装,按架构精确匹配;不存在的包返回 None
    #[test]
    fn installed_version_of_query() {
        let arch = native_arch();
        let v = installed_version_of("dpkg", &arch).expect("dpkg 应已安装");
        assert!(!v.is_empty());
        assert!(
            installed_version_of("apt-manager-no-such-package-test", &arch).is_none(),
            "不存在的包应返回 None"
        );
    }

    /// 与 apt 自身的视图对照:`apt-cache dumpavail` 每个包名输出一条记录,
    /// 版本应与我们选出的候选版本一致,否则说明候选版本/优先级算法有偏差。
    #[test]
    fn candidates_match_apt_cache_dumpavail() {
        let mut child = match Command::new("apt-cache")
            .arg("dumpavail")
            .env("LC_ALL", "C")
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                eprintln!("跳过:apt-cache 不可用 ({e})");
                return;
            }
        };
        let mut truth: HashMap<String, String> = HashMap::new();
        let stdout = child.stdout.take().expect("stdout");
        for_each_stanza(BufReader::with_capacity(BUF_CAP, stdout), |st| {
            if !st.package.is_empty() {
                truth.entry(st.package.clone()).or_insert_with(|| st.version.clone());
            }
            true
        });
        let _ = child.wait();

        let facts = load();
        let mut diff = Vec::new();
        for (name, cand) in &facts.candidate {
            if let Some(v) = truth.get(name) {
                if *v != cand.version {
                    diff.push(format!("{name}: ours={} apt={}", cand.version, v));
                }
            }
        }
        let mut out = std::io::stderr();
        let _ = writeln!(out, "候选版本对比:{} 条,不一致 {} 条", truth.len(), diff.len());
        for line in diff.iter().take(10) {
            let _ = writeln!(out, "  {line}");
        }
        assert!(diff.is_empty(), "候选版本与 apt 不一致 {} 条", diff.len());
    }

    /// 压缩索引的解压链路:apt-helper 或回退命令任一可用即可
    #[test]
    fn decompress_compressed_index() {
        let dir = std::env::temp_dir();
        let plain = dir.join("apt-manager-idx-Packages");
        let packed = dir.join("apt-manager-idx-Packages.xz");
        std::fs::write(&plain, "Package: demo\nVersion: 1.0\n\n").expect("write");
        let ok = Command::new("xz")
            .arg("-qkf")
            .arg(&plain)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            eprintln!("跳过:没有 xz 命令");
            return;
        }
        let mut content = String::new();
        open_index(&packed)
            .expect("能打开压缩索引")
            .read_to_string(&mut content)
            .expect("读取");
        assert!(content.contains("Package: demo"));
        let _ = std::fs::remove_file(&plain);
        let _ = std::fs::remove_file(&packed);
    }

    /// 索引优先级:普通仓库 500,NotAutomatic 仓库为 1/100
    #[test]
    fn release_flags_parse_inrelease() {
        let text = "-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA256\n\nOrigin: Debian\nSuite: stable-backports\nNotAutomatic: yes\nButAutomaticUpgrades: yes\n\n-----BEGIN PGP SIGNATURE-----\nxx\n";
        assert_eq!(release_flags(text), (true, true));

        let plain = "Origin: Debian\nSuite: stable\n";
        assert_eq!(release_flags(plain), (false, false));
    }

    /// 源地址解析:单行 + deb822,且跳过 deb-src
    #[test]
    fn archive_uri_parsing() {
        let mut out = Vec::new();
        one_line_uris(
            "deb http://deb.debian.org/debian bookworm main\ndeb-src http://deb.debian.org/debian bookworm main\ndeb [arch=amd64] https://mirror.example/debian/ stable main\n",
            &mut out,
        );
        assert_eq!(out, vec!["http://deb.debian.org/debian", "https://mirror.example/debian"]);

        let mut out = Vec::new();
        deb822_uris(
            "Types: deb\nURIs: http://a.example/debian\nSuites: trixie\nComponents: main\n\nTypes: deb-src\nURIs: http://b.example/debian\nSuites: trixie\n",
            &mut out,
        );
        assert_eq!(out, vec!["http://a.example/debian"]);

        // 索引文件名 -> 仓库地址
        let uris = vec!["https://mirrors.aliyun.com/debian".to_string()];
        assert_eq!(
            index_archive_uri("mirrors.aliyun.com_debian_dists_bookworm_main_binary-amd64_Packages", &uris),
            "https://mirrors.aliyun.com/debian"
        );
    }
}
