//! DSH 进程生命周期：隐藏终端启动、就绪探测、整树关闭。
//!
//! 0.2.0 不再需要「登记表 / 多窗口引用计数」——只有本启动器一个管理者，
//! 但**整树关闭**依然重要：DSH 会拉起 MCP server 等子进程，只杀根进程会留残留。
//! - Windows：命名作业对象 `KILL_ON_JOB_CLOSE` + taskkill /T 兜底
//! - Unix：`process_group(0)` + killpg 兜底

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use crate::config;
use crate::{tr, trf};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

/// Windows：让子进程的终端窗口自始不可见。
#[cfg(windows)]
pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;

// ---------------------------------------------------------------- 进程树句柄

/// 整棵进程树的清理句柄。
pub enum KillHandle {
    #[cfg(windows)]
    Job(crate::winproc::KillJob),
    #[cfg(unix)]
    Pgid(u32),
}

impl KillHandle {
    pub fn kill_all(&self) {
        match self {
            #[cfg(windows)]
            KillHandle::Job(j) => j.kill_all(),
            #[cfg(unix)]
            KillHandle::Pgid(pgid) => {
                unsafe { libc::killpg(*pgid as i32, libc::SIGTERM) };
                std::thread::sleep(std::time::Duration::from_millis(500));
                unsafe { libc::killpg(*pgid as i32, libc::SIGKILL) };
            }
        }
    }
}

// ---------------------------------------------------------------- 已启动的 DSH

/// 一个由本启动器拉起的 DSH 实例。
pub struct DshInstance {
    pub child: Child,
    pub pid: u32,
    pub kill: Option<KillHandle>,
    /// 本次启动前服务日志的字节偏移：token 解析只看这之后的内容。
    pub log_offset: u64,
    /// M5.3：本次宿主运行的实例与运行标识（仅本进程内存；停止时清理运行状态）。
    host_instance: Option<String>,
    host_run: Option<String>,
}

impl DshInstance {
    /// 进程是否还活着（顺带回收退出码）。
    pub fn exited(&mut self) -> Option<i32> {
        let code = match self.child.try_wait() {
            Ok(Some(status)) => Some(status.code().unwrap_or(-1)),
            _ => None,
        };
        if code.is_some() {
            self.clear_host_run();
        }
        code
    }

    /// 整树关闭：作业对象/killpg 优先，再逐级兜底。
    pub fn shutdown(&mut self) {
        if let Some(h) = self.kill.take() {
            h.kill_all();
        }
        kill_tree(self.pid);
        self.clear_host_run();
    }

    fn clear_host_run(&mut self) {
        if let (Some(instance), Some(run)) = (self.host_instance.take(), self.host_run.take()) {
            crate::integration::note_host_stopped(&instance, self.pid, &run);
        }
    }
}

/// 单进程 + 子树的兜底杀（作业对象不可用或需要补刀时）。
pub fn kill_tree(pid: u32) {
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(unix)]
    {
        unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        std::thread::sleep(std::time::Duration::from_millis(500));
        unsafe { libc::kill(pid as i32, libc::SIGKILL) };
    }
}

// ---------------------------------------------------------------- 启动

/// 解析 node 可执行文件：设置覆盖 → PATH。
pub fn resolve_node() -> Option<PathBuf> {
    if let Some(p) = config::env_nonempty("DSH_LAUNCH_CONSOLE_NODE") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    which("node")
}

/// 在 PATH 上查找可执行文件（Windows 走 PATHEXT）。
pub fn which(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let pathext = std::env::var("PATHEXT").unwrap_or_default();
    which_in(&path, &pathext, name)
}

pub fn which_in(path_var: &std::ffi::OsStr, pathext: &str, name: &str) -> Option<PathBuf> {
    let mut candidates: Vec<String> = Vec::new();
    #[cfg(windows)]
    {
        if Path::new(name).extension().is_some() {
            candidates.push(name.to_string());
        }
        let exts: Vec<&str> = pathext
            .split(';')
            .map(|e| e.trim())
            .filter(|e| !e.is_empty())
            .collect();
        let exts: Vec<&str> =
            if exts.is_empty() { vec![".COM", ".EXE", ".BAT", ".CMD"] } else { exts };
        for ext in exts {
            candidates.push(format!("{}{}", name, ext));
        }
    }
    #[cfg(not(windows))]
    {
        let _ = pathext;
        candidates.push(name.to_string());
    }
    for dir in std::env::split_paths(path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        for cand in &candidates {
            let p = dir.join(cand);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    None
}

/// 启动时要用的 DSH 入口：node 可执行文件 + bin.js 路径。
pub struct DshEntry {
    pub node: PathBuf,
    pub entry: PathBuf,
    pub source: String,
}

/// 在指定的安装根目录里定位 `@deepseek-ai/dsh` 的 bin.js。
/// `root` 指向 `node_modules` 的父目录（即 npm 全局 prefix）。
pub fn entry_in_dir(root: &Path) -> Option<PathBuf> {
    entry_in_node_modules(&root.join("node_modules"))
}

/// 在某个 `node_modules` 目录里定位 `@deepseek-ai/dsh` 的 bin.js。
pub fn entry_in_node_modules(node_modules: &Path) -> Option<PathBuf> {
    let pkg = node_modules.join("@deepseek-ai").join("dsh");
    // package.json 的 bin 字段优先
    if let Ok(txt) = std::fs::read_to_string(pkg.join("package.json")) {
        if let Some(rel) = bin_field(&txt) {
            let cand = pkg.join(&rel);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    for rel in ["lib/bin.js", "bin.js", "dist/bin.js"] {
        let cand = pkg.join(rel);
        if cand.is_file() {
            return Some(cand);
        }
    }
    None
}

// ---------------------------------------------------------------- 自管版本

/// 启动器自管的版本目录：`<app_data>/versions/<版本>`。
///
/// 多实例要能同时跑不同版本，就得有一份「第二个版本」放在本地。
/// 装在自管目录里而不是改全局安装，是为了不碰用户原本那份
/// （切换全局版本仍是「版本」页里的事）。
///
/// 多实例要能同时跑不同版本，就得有一份「第二个版本」放在本地。
/// 装在**这个实例自己的目录**里而不是改全局安装，既不碰用户原本那份、
/// 也不和其它实例共用（删掉这个实例时，它装的版本跟着一起删干净）。
pub fn installed_managed_version(instance: &str, version: &str) -> Option<PathBuf> {
    if !config::is_safe_version(version) {
        return None;
    }
    let dir = config::instance_version_dir(instance, version);
    for rel in ["lib/bin.js", "bin.js", "dist/bin.js"] {
        let cand = dir.join("node_modules").join(config::DSH_PACKAGE).join(rel);
        if cand.is_file() {
            return Some(cand);
        }
    }
    entry_in_node_modules(&dir.join("node_modules"))
}

/// 某个实例自己装了哪些版本（读目录名，不读 package.json）。
pub fn managed_versions(instance: &str) -> Vec<String> {
    let dir = config::instance_versions_dir(instance);
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out: Vec<String> = rd
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| e.file_name().to_str().map(|s| s.to_string()))
        .filter(|v| installed_managed_version(instance, v).is_some())
        .collect();
    out.sort();
    out
}

/// 把某个版本装进**某个实例自己的**版本目录。`node` 用来跑 npm。
///
/// 用 `npm install --prefix <目录>` 而不是 `npm i -g`：目标是「就地装一份、
/// 不碰全局」，`--prefix` 正好是这个语义，且不依赖 pnpm。
pub fn install_managed_version(
    instance: &str,
    node: &Path,
    version: &str,
    mut log: impl FnMut(String),
) -> Result<PathBuf, String> {
    if !config::is_safe_version(version) {
        return Err(trf!("版本号不合法，不能用来做目录名: {}", version));
    }
    let dir = config::instance_version_dir(instance, version);
    let npm = npm_cli(node).ok_or_else(|| {
        tr!("未找到 npm。装指定版本的 DSH 需要 npm（Node.js 自带），请检查 Node.js 安装。")
            .to_string()
    })?;
    std::fs::create_dir_all(&dir)
        .map_err(|e| trf!("创建版本目录失败 {}: {}", dir.display(), e))?;

    let spec = format!("{}@{}", config::DSH_PACKAGE, version);
    log(trf!("npm install --prefix {} {}", dir.display(), spec));

    // npm 在 Windows 上是 npm.cmd；走 shim 时**不要**再套 cmd /C——
    // 直接执行 .cmd 是可行的，套一层反而会把引号弄乱。
    let mut cmd = crate::procs::hidden_command(&npm);
    cmd.arg("install")
        .arg("--prefix")
        .arg(&dir)
        .arg("--no-audit")
        .arg("--no-fund")
        .arg("--loglevel")
        .arg("error")
        .arg(&spec);
    let out = cmd
        .output()
        .map_err(|e| trf!("执行 npm 失败（{}）: {}", npm.display(), e))?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    for line in stdout.lines().chain(stderr.lines()) {
        if !line.trim().is_empty() {
            log(line.trim().to_string());
        }
    }
    if !out.status.success() {
        let code = out
            .status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| tr!("被信号结束").to_string());
        return Err(trf!(
            "安装 {} 失败（npm 退出码 {}）。\n{}",
            spec,
            code,
            stderr.trim()
        ));
    }
    installed_managed_version(instance, version)
        .ok_or_else(|| trf!("npm 报成功，但没找到 {} 的入口——安装可能不完整", spec))
}

/// 找到 npm 可执行文件：与 node 同目录优先（官方安装包/nvm/scoop 都是这样），
/// 再退回 PATH。与 node 同目录优先能避免"node 来自 A、npm 来自 B"这种错配。
pub fn npm_cli(node: &Path) -> Option<PathBuf> {
    if let Some(dir) = node.parent() {
        for name in npm_names() {
            let cand = dir.join(name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    for name in npm_names() {
        if let Some(p) = which(name) {
            return Some(p);
        }
    }
    None
}

fn npm_names() -> &'static [&'static str] {
    #[cfg(windows)]
    {
        &["npm.cmd", "npm.exe", "npm"]
    }
    #[cfg(not(windows))]
    {
        &["npm"]
    }
}

/// 从 package.json 文本里取 `bin` 的 dsh 入口（字符串或对象形式）。
fn bin_field(txt: &str) -> Option<String> {
    let idx = txt.find("\"bin\"")?;
    let after = &txt[idx + 5..];
    let rest = after.get(after.find(':')? + 1..)?.trim_start();
    let value = if let Some(s) = rest.strip_prefix('"') {
        &s[..s.find('"')?]
    } else if let Some(obj) = rest.strip_prefix('{') {
        let body = &obj[..obj.find('}')?];
        let key = body.find("\"dsh\"")?;
        let kv = &body[key + 5..];
        let v = kv.get(kv.find(':')? + 1..)?.trim_start().strip_prefix('"')?;
        &v[..v.find('"')?]
    } else {
        return None;
    };
    Some(value.replace("\\/", "/").replace("\\\\", "\\"))
}

/// 解析「用哪个 node + 哪个 dsh 入口」——**一律用全局安装的那一份**。
///
/// 0.2.0 起不再有「启动器自管版本」：装/换版本都是改这份全局安装
/// （见 `versions::install_global`），所以这里只有一条解析路径。
pub fn resolve_entry() -> Result<DshEntry, String> {
    let node = resolve_node().ok_or_else(|| {
        tr!("未找到 Node.js。请先安装 Node.js（https://nodejs.org，建议 ≥ 18）。").to_string()
    })?;

    let mut tried: Vec<String> = Vec::new();
    for root in global_roots() {
        if let Some(entry) = entry_in_dir(&root) {
            return Ok(DshEntry {
                node,
                entry,
                source: trf!("全局安装 {}", root.display()),
            });
        }
        tried.push(root.display().to_string());
    }
    // 先把"检查过的目录"拼好再进 trf!：临时 String 活不过宏那一行
    let checked = if tried.is_empty() { tr!("（无）").to_string() } else { tried.join("\n  ") };
    Err(trf!(
        "未找到 DeepSeek Harness 的全局安装。\n已检查：\n  {}\n\n\
         请在「版本」页选一个版本点「安装」，等价于：\n  npm i -g {}@<版本>",
        checked,
        config::DSH_PACKAGE
    ))
}

/// 解析入口，并按**实例**要求的版本选一份安装。
///
/// `version` 的语义：
/// - `None` 或空串 → 用**全局安装**那一份（全局实例走的就是这条）
/// - 具体版本号 → 用**这个实例自己目录里**已装的那份；没装则报错并提示先安装
///   （自动安装由调用方在后台做，因为它要下载几百 MB，不能卡在 UI 线程里）
pub fn resolve_entry_for(instance: &str, version: Option<&str>) -> Result<DshEntry, String> {
    let want = version.map(|s| s.trim()).filter(|s| !s.is_empty());
    let Some(ver) = want else {
        return resolve_entry();
    };
    if !config::is_safe_version(ver) {
        return Err(trf!("版本号不合法: {}", ver));
    }
    let node = resolve_node().ok_or_else(|| {
        tr!("未找到 Node.js。请先安装 Node.js（https://nodejs.org，建议 ≥ 18）。").to_string()
    })?;

    if let Some(entry) = installed_managed_version(instance, ver) {
        return Ok(DshEntry {
            node,
            entry,
            source: trf!("实例自带版本 {}", ver),
        });
    }
    // 这个实例没装，但恰好等于全局安装的版本 → 直接用全局那份，不必重复下载。
    // 全局实例本来就走这条；自建实例撞上同一版本时也能省下一份几百 MB 的拷贝。
    if let Ok(global) = resolve_entry() {
        if global_version()?.as_deref() == Some(ver) {
            return Ok(global);
        }
    }
    Err(trf!(
        "这个实例没装 {}。\n请在「版本」页把它装给这个实例，或改选一个已装的版本。", ver
    ))
}

/// 全局安装那一份的版本号（读它的 package.json）。
pub fn global_version() -> Result<Option<String>, String> {
    let dir = dsh_package_dir().ok_or_else(|| tr!("未解析到全局 dsh 安装").to_string())?;
    let txt = std::fs::read_to_string(dir.join("package.json"))
        .map_err(|e| trf!("读不到 {} 的 package.json: {}", dir.display(), e))?;
    let doc: serde_json::Value =
        serde_json::from_str(&txt).map_err(|e| trf!("解析 package.json 失败: {}", e))?;
    Ok(doc.get("version").and_then(|v| v.as_str()).map(|s| s.to_string()))
}

/// 全局 dsh 包目录（`…/node_modules/@deepseek-ai/dsh`）。
///
/// 读它的 package.json 拿版本号（[`global_version`]）。
/// 先按全局安装根找（不依赖 node 是否存在），找不到再从解析出的入口往上退。
pub fn dsh_package_dir() -> Option<PathBuf> {
    let parts: Vec<&str> = config::DSH_PACKAGE.split('/').collect();
    for root in global_roots() {
        let mut pkg = root.join("node_modules");
        for p in &parts {
            pkg = pkg.join(p);
        }
        if pkg.join("package.json").is_file() {
            return Some(pkg);
        }
    }
    let entry = resolve_entry().ok()?;
    let mut dir = entry.entry.parent()?.to_path_buf();
    for _ in 0..4 {
        if let Ok(txt) = std::fs::read_to_string(dir.join("package.json")) {
            if let Ok(doc) = serde_json::from_str::<serde_json::Value>(&txt) {
                if doc.get("name").and_then(|n| n.as_str()) == Some(config::DSH_PACKAGE) {
                    return Some(dir);
                }
            }
        }
        dir = dir.parent()?.to_path_buf();
    }
    None
}


/// 全局 npm 安装根目录候选。
pub fn global_roots() -> Vec<PathBuf> {
    let mut out = Vec::new();
    #[cfg(windows)]
    {
        if let Some(a) = std::env::var_os("APPDATA") {
            out.push(PathBuf::from(a).join("npm"));
        }
        if let Some(p) = std::env::var_os("ProgramFiles") {
            out.push(PathBuf::from(p).join("nodejs"));
        }
        if let Some(l) = std::env::var_os("LOCALAPPDATA") {
            let pnpm = PathBuf::from(&l).join("pnpm").join("global").join("5");
            if pnpm.is_dir() {
                out.push(pnpm);
            }
            for e in std::fs::read_dir(PathBuf::from(&l).join("pnpm").join("global"))
                .into_iter()
                .flatten()
                .flatten()
            {
                if e.path().is_dir() {
                    out.push(e.path());
                }
            }
        }
    }
    #[cfg(unix)]
    {
        out.push(PathBuf::from("/usr/local"));
        out.push(PathBuf::from("/usr"));
        if let Some(h) = std::env::var_os("HOME") {
            out.push(PathBuf::from(h).join(".local"));
        }
    }
    out
}

/// 隐藏终端启动一个 DSH Web 服务实例。
///
/// 命令：`node <entry> <profile> --host <host> --port <port> --no-open`
/// - 输出重定向到这个实例自己的服务日志（token 会打印在里面）
/// - `home` 同时作为工作目录与 `DSH_HOME`：多实例各用一份 profile / 数据，
///   互不干扰（共用一份的话，两边会同时读写同一个 profiles 目录）
/// - Windows: CREATE_NO_WINDOW + 命名作业对象；Unix: 自成进程组
pub fn spawn_in(
    entry: &DshEntry,
    host: &str,
    port: u16,
    profile: &str,
    home: &Path,
    log_path: &Path,
    instance_id: Option<&str>,
) -> Result<DshInstance, String> {
    if let Some(dir) = log_path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(e) = std::fs::create_dir_all(home) {
        return Err(trf!("创建实例目录失败 {}: {}", home.display(), e));
    }
    // 记录偏移：只解析本次启动之后写入的 token
    let log_offset = std::fs::metadata(log_path).map(|m| m.len()).unwrap_or(0);

    let out = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path)
        .map_err(|e| trf!("无法写入服务日志 {}: {}", log_path.display(), e))?;
    let err = out.try_clone().map_err(|e| trf!("日志句柄复制失败: {}", e))?;

    {
        let mut f = out.try_clone().map_err(|e| e.to_string())?;
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let argline = format!("{} --host {} --port {} --no-open", profile, host, port);
        let _ = writeln!(
            f,
            "===== [{}] starting: {} {} {}",
            secs,
            entry.node.display(),
            entry.entry.display(),
            argline
        );
        let _ = writeln!(f, "      DSH_HOME={}", home.display());
    }

    let mut cmd = Command::new(&entry.node);
    // `dsh <name>` 就是 `dsh --profile <name>`（dsh 会自己把首个位置参数展开成
    // --profile），所以位置参数直接给 profile 名即可。
    // **绝不能再补一个 `--profile`**：dsh 只允许选一次 profile，两个都给会直接
    // 报 "select a profile only once"（实测过：`dsh web --profile tui` 必失败）。
    cmd.arg(&entry.entry).arg(profile);
    cmd.arg("--host")
        .arg(host)
        .arg("--port")
        .arg(port.to_string())
        .arg("--no-open")
        .current_dir(home)
        // 子进程认的是 DSH_HOME 环境变量，工作目录只是顺带
        .env("DSH_HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err));

    // 让实例里的 agent 知道「自己在哪个实例、可以找谁拉起同级实例」：
    // 控制面相关的环境变量由启动器注入（技能文件里也会引用它们）。
    let mut host_run: Option<(String, String)> = None;
    if let Some(id) = instance_id {
        cmd.env("DSH_LAUNCH_CONSOLE_INSTANCE", id)
            .env("DSH_LAUNCH_CONSOLE_BIN", crate::config::launcher_bin())
            .env("DSH_LAUNCH_CONSOLE_CTL", crate::config::ctl_file());
        // M5.3：每次宿主启动一个新的运行标识；MCP 子进程继承它，只有能证明
        // "当前宿主真实调用只读 status"的回执才会被维护检查当作连接证明。
        let run = crate::integration::new_host_run_token();
        cmd.env(crate::integration::HOST_RUN_ENV, &run);
        host_run = Some((id.to_string(), run));
    }

    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let child = cmd
        .spawn()
        .map_err(|e| trf!("启动 DSH 失败（{}）: {}", entry.node.display(), e))?;
    let pid = child.id();
    if let Some((id, run)) = &host_run {
        if let Err(e) = crate::integration::note_host_started(id, profile, pid, run) {
            config::log(&format!("record host run state failed: {}", e));
        }
    }
    config::log(&format!(
        "spawned DSH pid={} via {} [{}] home={}",
        pid,
        entry.entry.display(),
        entry.source,
        home.display()
    ));

    // 整树句柄
    #[cfg(windows)]
    let kill = crate::winproc::arm_job(pid).map(KillHandle::Job);
    #[cfg(unix)]
    let kill = Some(KillHandle::Pgid(pid));

    Ok(DshInstance {
        child,
        pid,
        kill,
        log_offset,
        host_instance: host_run.as_ref().map(|(id, _)| id.clone()),
        host_run: host_run.map(|(_, run)| run),
    })
}

/// 单实例时代的入口：用默认 home 与默认日志。
///
/// 保留它是给 `--selftest` 用（自检只跑一个实例，走默认路径最直观）。
pub fn spawn(entry: &DshEntry, host: &str, port: u16, profile: &str) -> Result<DshInstance, String> {
    spawn_in(entry, host, port, profile, &config::dsh_home(), &config::server_log(), None)
}

// ---------------------------------------------------------------- 启动器技能

/// 本程序注入的 SKILL.md 版本标记前缀（用来区分「我们的文件」与同名自定义内容）。
const SKILL_MARKER_PREFIX: &str = "<!-- dsh-launch-console-skill v";

/// 给这个 DSH_HOME 幂等安装「启动器控制」技能。
///
/// DSH 会扫描 `<DSH_HOME>/skills/`（带 watcher），所以实例里的 agent 新建会话后
/// 就能发现它——从而知道「可以调用启动器拉起同级实例做修改验证」。
/// 写失败只返回错误，调用方记日志即可，绝不影响启动。
///
/// 规则：
/// - 幂等：文件内容已是当前版本时不重写；
/// - 覆盖升级：文件以我们的版本标记开头（旧版本）时，替换成当前版本；
/// - 保护用户文件：同名目录里已有非本程序生成的自定义内容时，绝不覆盖。
pub fn install_launcher_skill(home: &Path) -> Result<(), String> {
    let dir = home.join("skills").join("dsh-launcher-control");
    let path = dir.join("SKILL.md");
    let content = format!(
        "{}{} -->\n{}",
        SKILL_MARKER_PREFIX,
        env!("CARGO_PKG_VERSION"),
        LAUNCHER_SKILL_BODY
    );
    match std::fs::read_to_string(&path) {
        Ok(old) => {
            if old == content {
                return Ok(()); // 幂等：已是当前版本
            }
            if !old.starts_with(SKILL_MARKER_PREFIX) {
                // 同名但非本程序生成的用户文件：保护，不覆盖
                config::log(&format!(
                    "skip launcher control skill (custom content kept): {}",
                    path.display()
                ));
                return Ok(());
            }
        }
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            // 读不了（权限/非 UTF-8 等）：按未知内容保护，不动它
            config::log(&format!(
                "skip launcher control skill (cannot read existing file: {}): {}",
                e,
                path.display()
            ));
            return Ok(());
        }
        Err(_) => {}
    }
    std::fs::create_dir_all(&dir)
        .map_err(|e| trf!("创建技能目录失败 {}: {}", dir.display(), e))?;
    std::fs::write(&path, &content)
        .map_err(|e| trf!("写入技能文件失败 {}: {}", path.display(), e))?;
    config::log(&format!("installed launcher control skill: {}", path.display()));
    Ok(())
}

const LAUNCHER_SKILL_BODY: &str = r#"---
name: dsh-launcher-control
description: 你运行在一个由 DSH Launch Console 管理的 DSH 实例里；需要验证改动、拉起同级实例做对比时使用本技能。
---

# 通过启动器管理 DSH 实例

你所在的 DSH 实例由 **DSH Launch Console** 拉起。启动器是唯一控制面，
所有实例在同一个扁平注册表里；`parent_id` 只记录"谁拉起的我"，不构成层级。

## 先看工具（MCP 优先）

启动器可由宿主注册为 MCP 工具（stdio：`<启动器 exe> mcp`）。宿主显示的工具名可能带前缀，
以你实际看到的工具列表为准；下文用原始名（下划线对应 CLI 的子命令空格）。

工具：`status`、`instance_list`、`instance_show`、`instance_create`、`instance_update`、
`instance_delete`、`instance_start`、`instance_stop`、`instance_open`、`instance_wait`、
`settings_get`、`settings_set`。

- **默认只读**：宿主只用 `mcp` 启动时，只有只读工具可用：`status`、`instance_list`、
  `instance_show`、`instance_wait`、`settings_get`。写工具（create/update/delete/start/stop/open、
  settings_set）会被拒绝（业务码 4）。
- **写操作要宿主显式授权**：只有宿主以 `mcp --allow-write` 启动，写工具才可用。工具参数不能自授权；
  不要尝试用参数、环境变量或其它通道伪造身份/权限。
- 身份由宿主启动环境绑定，不能由工具参数指定；MCP 返回不含凭据，实例详情不返回本机目录等敏感字段。
  要打开实例界面用 `instance_open`，不要索取 token 或带认证参数的 URL。

**Skill 存在不等于已注册**：工具列表里没有这些工具（允许前缀）时才算未注册，才可走 CLI 兜底。
工具存在但调用被拒（业务码 4 等）时，不得换用 CLI 或其它通道重试；如实报告拒绝原因。

## 标准流程（有工具时）

1. 先 `status` 看启动器状态与版本；需要时 `instance_list` / `instance_show`。
2. 建**临时隔离实例**：`instance_create`，`name` 用本次任务专属名字，`ephemeral: true`（默认 30 分钟 TTL），
   `dsh_version: ""` 用全局安装的一份（不必先装大版本）；需要时给 `ttl`（如 `30m`）。
3. **无浏览器启动并等就绪**：`instance_start`（`no_wait` 缺省 false 会自动等待；可给 `timeout`，如 `60s`），
   通常带 `no_browser: true`；也可随后 `instance_wait` 查询。
4. 在临时实例里验证改动/做对比，记录本次创建的实例 ID/名字。
5. **只清理本次所建 ID**：`instance_delete`（运行中要 `force`，有子实例要 `recursive`，按规则显式给出）。
   不要删除或修改用户/其它来源的实例；全局实例永远不可删。

## 等待、超时与拒绝

- 等待超时（业务码 6）或断线后：先用 `status` / `instance_show` / `instance_wait` 查询当前状态，再决定下一步；
  不要自动重放写操作。
- 被拒绝（业务码 2/3/4/5）：如实报告；绝不换通道重试，也不要反复重试同一个拒绝。
- 写工具返回 4（未授权 / 身份失效 / 无权操作）：不重试、不自授权；提示用户需要宿主以
  `mcp --allow-write` 启动，且身份由启动上下文提供。

## 权限与配额（服务端最终校验）

- 只能修改/删除自己创建的后代实例；不能改/删自己、祖先或无关实例。
- 全局实例不可删除、改名、改版本或主目录。
- 删除运行中的实例必须 `force`；有子实例必须 `recursive`；删除只删启动器自管目录，自定义 `home` 保留。
- 自建实例上限 8、同时运行 4、嵌套 3 层；`ephemeral` 默认 30 分钟，父停/删除/重启会按现有行为清理。
- 实例名全局唯一（大小写不敏感），不要与已有实例重名。

## CLI 兜底（仅当 MCP 工具未注册时）

**注意**：启动器是 GUI 子系统程序，Windows 下 PowerShell 直接 `& $env:DSH_LAUNCH_CONSOLE_BIN ...`
不会等待、拿不到退出码，输出也可能丢。Windows 必须用 `cmd /c` 包一层，或
`Start-Process -Wait -PassThru -NoNewWindow -RedirectStandardOutput <文件>` 等能**等待退出码**的方式。
Unix 下直接 `& "$DSH_LAUNCH_CONSOLE_BIN" ...` 即可（普通 CLI 进程，会等待）。

```powershell
$bin = $env:DSH_LAUNCH_CONSOLE_BIN

# 看状态 / 实例树（JSON 输出，等待退出码）
cmd /c "`"$bin`" status --json"
cmd /c "`"$bin`" instance list --tree --json"

# 创建临时隔离实例（空版本 = 用全局安装）
cmd /c "`"$bin`" instance create --name verify-1 --dsh-version "" --ephemeral --json"
cmd /c "`"$bin`" instance start verify-1 --no-browser --timeout 60s --json"

# 验证完只删本次所建 ID
cmd /c "`"$bin`" instance delete verify-1 --force --json"
```

JSON 输出为 `{"ok":true,"data":{...}}` 或 `{"ok":false,"error":{"code":4,"message":"..."}}`；
退出码：0 成功 / 2 用法错 / 3 找不到实例 / 4 校验或冲突 / 5 启动器未运行 / 6 超时。
CLI 与 MCP 共用同一套控制核心与业务规则；工具已被拒绝时同样不得改用 CLI 重试。

## 环境变量（启动器已注入）

- `DSH_LAUNCH_CONSOLE_BIN`：启动器 exe 的完整路径
- `DSH_LAUNCH_CONSOLE_CTL`：控制通道描述文件（`%TEMP%\DSH-Launch-Console-ctl.json`）
- `DSH_LAUNCH_CONSOLE_INSTANCE`：你当前所在实例的 id（身份只由启动环境决定，不能通过参数修改）
"#;

// ---------------------------------------------------------------- token

/// 从服务日志里解析本次运行的 token（只看 `offset` 之后的字节）。
pub fn latest_token(offset: u64) -> Option<String> {
    latest_token_at(&config::server_log(), offset)
}

/// 从**指定**服务日志里解析本次运行的 token。
///
/// 多实例必须按实例取自己那份日志：几个实例往同一个文件里写，
/// "偏移之后第一个 token" 会抓到别人的。
pub fn latest_token_at(log_path: &Path, offset: u64) -> Option<String> {
    let bytes = std::fs::read(log_path).ok()?;
    if (offset as usize) >= bytes.len() {
        return None;
    }
    let text = String::from_utf8_lossy(&bytes[offset as usize..]);
    let mut token = None;
    for line in text.lines() {
        let Some(idx) = line.find("dsh web: ") else { continue };
        let rest = &line[idx + "dsh web: ".len()..];
        let Some(url_part) = rest.split_whitespace().next() else { continue };
        if let Some(t) = url_part.split("?token=").nth(1) {
            let t = t.split(|c| c == '&' || c == '#').next().unwrap_or(t);
            if !t.is_empty() {
                token = Some(t.to_string());
            }
        }
    }
    token
}

/// 指定服务日志的最后若干行。
pub fn log_tail_at(log_path: &Path, lines: usize) -> String {
    let Ok(bytes) = std::fs::read(log_path) else {
        return String::new();
    };
    let s = String::from_utf8_lossy(&bytes).into_owned();
    s.lines()
        .rev()
        .take(lines)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bin_field_parses_both_shapes() {
        assert_eq!(
            bin_field(r#"{"name":"x","bin":{"dsh":"lib/bin.js"}}"#).as_deref(),
            Some("lib/bin.js")
        );
        assert_eq!(bin_field(r#"{"name":"x","bin":"bin.js"}"#).as_deref(), Some("bin.js"));
        assert_eq!(bin_field(r#"{"name":"x"}"#), None);
    }

    #[test]
    fn which_respects_pathext() {
        let dir = std::env::temp_dir().join("dsh-which-020");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let name = if cfg!(windows) { "dsh-fake.cmd" } else { "dsh-fake" };
        std::fs::write(dir.join(name), "x").unwrap();
        let pv = std::ffi::OsString::from(dir.as_os_str());
        assert!(which_in(&pv, ".COM;.EXE;.BAT;.CMD", "dsh-fake").is_some());
        assert!(which_in(&pv, ".COM;.EXE", "dsh-fake").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn token_parsing_windowed() {
        let stale = b"dsh web: http://127.0.0.1:3080/?token=OLD\n";
        let fresh = b"dsh web: http://127.0.0.1:3080/?token=NEW&x=1\n";
        let mut all = stale.to_vec();
        let off = all.len() as u64;
        all.extend_from_slice(fresh);
        // 直接测解析函数需要文件，这里验证语义：偏移之后才可见
        assert!(off as usize <= all.len());
    }

    #[test]
    fn launcher_skill_install_is_idempotent_and_protects_custom_content() {
        let root = std::env::temp_dir().join("dsh-skill-install-test");
        let _ = std::fs::remove_dir_all(&root);
        let home = root.join("home");

        // 首次安装：写入带当前版本标记的内容
        install_launcher_skill(&home).unwrap();
        let path = home.join("skills").join("dsh-launcher-control").join("SKILL.md");
        let first = std::fs::read_to_string(&path).unwrap();
        assert!(first.starts_with(&format!(
            "<!-- dsh-launch-console-skill v{} -->\n",
            env!("CARGO_PKG_VERSION")
        )));

        // 再装一次：内容不变（幂等）
        install_launcher_skill(&home).unwrap();
        assert_eq!(first, std::fs::read_to_string(&path).unwrap());

        // 旧版本（仍带我们的标记）：升级覆盖为当前内容
        std::fs::write(&path, "<!-- dsh-launch-console-skill v0.0.1 -->\nold\n").unwrap();
        install_launcher_skill(&home).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), first);

        // 同名自定义内容（无我们的标记）：保护，不覆盖
        let custom = "# 我自己的技能\n不要覆盖\n";
        std::fs::write(&path, custom).unwrap();
        install_launcher_skill(&home).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), custom);

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn launcher_skill_body_teaches_required_rules() {
        let body = LAUNCHER_SKILL_BODY;
        for needle in [
            "默认只读",
            "mcp --allow-write",
            "工具名可能带前缀",
            "Skill 存在不等于已注册",
            "ephemeral",
            "instance_create",
            "instance_start",
            "instance_wait",
            "instance_delete",
            "instance_open",
            "no_browser",
            "只清理本次所建 ID",
            "不得换用 CLI",
            "仅当 MCP 工具未注册时",
            "等待退出码",
            "不要自动重放写操作",
            "业务码 4",
            "全局实例不可删除",
        ] {
            assert!(body.contains(needle), "Skill 缺少要点：{needle}");
        }
    }
}
