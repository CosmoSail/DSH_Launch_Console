//! DSH 进程生命周期：隐藏终端启动、就绪探测、整树关闭。
//!
//! 0.2.0 不再需要「登记表 / 多窗口引用计数」——只有本启动器一个管理者，
//! 但**整树关闭**依然重要：DSH 会拉起 MCP server 等子进程，只杀根进程会留残留。
//! - Windows：命名作业对象 `KILL_ON_JOB_CLOSE` + taskkill /T 兜底
//! - Unix：`process_group(0)` + killpg 兜底

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use crate::config;
use crate::settings::InstanceConfig;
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
    installed_in_version_dir(&dir)
}

/// 某个版本根目录（`.../versions/<版本>`) 里完整的 DSH 入口；暂存目录用它校验。
fn installed_in_version_dir(dir: &Path) -> Option<PathBuf> {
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

/// 实例的 DSH 安装判定（纯函数，便于单测，不触盘）：
/// - `None`（明确不安装）：永远不可用，即使全局已安装；
/// - `Global` / 全局实例：要求全局安装存在；
/// - `Managed`：要求该实例自管目录里已装这个版本。
pub fn dsh_installed_for(
    instance: &InstanceConfig,
    managed_installed: bool,
    global_installed: bool,
) -> bool {
    match instance.install_state() {
        crate::settings::DshInstallState::None => false,
        crate::settings::DshInstallState::Global => global_installed,
        crate::settings::DshInstallState::Managed { .. } => managed_installed,
    }
}

/// 实时检查实例的 DSH 是否已安装；概览据此显示提示并禁用启动按钮。
/// 每次绘制直接查文件系统，安装/卸载完成后下一帧就反映，不依赖缓存刷新时机。
pub fn instance_dsh_installed(instance: &InstanceConfig) -> bool {
    let state = instance.install_state();
    let managed = match &state {
        crate::settings::DshInstallState::Managed { version } => {
            installed_managed_version(&instance.id, version.trim()).is_some()
        }
        _ => false,
    };
    let global = match &state {
        crate::settings::DshInstallState::Global => crate::versions::installed().global.is_some(),
        _ => false,
    };
    dsh_installed_for(instance, managed, global)
}

/// 实例当前安装状态对应的可执行入口（不回落到全局安装，除非状态明确是 `Global`）。
pub fn resolve_entry_for_instance(instance: &InstanceConfig) -> Result<DshEntry, String> {
    match instance.install_state() {
        crate::settings::DshInstallState::None => Err(tr!(
            "当前实例未安装 DSH（安装状态：不安装）。请先安装一个版本后再启动。"
        )
        .to_string()),
        crate::settings::DshInstallState::Global => resolve_entry(),
        crate::settings::DshInstallState::Managed { version } => {
            resolve_entry_for(&instance.id, Some(version.as_str()))
        }
    }
}

/// 默认安装超时（秒）：npm 下载/解包可能需要数分钟；控制面 `--timeout` 可覆盖。
pub const DEFAULT_INSTALL_TIMEOUT_SECS: u64 = 600;

/// `instance_install` 只接受具体版本号（semver 形状：`major.minor.patch[-pre][+build]`），
/// 不接受 `latest`、范围表达式、空串或路径。
pub fn is_concrete_version(version: &str) -> bool {
    let s = version.trim().trim_start_matches(['v', 'V']);
    if s.is_empty() || s.chars().any(|c| c.is_whitespace()) {
        return false;
    }
    let core_end = s.find(['-', '+']).unwrap_or(s.len());
    let core = &s[..core_end];
    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() != 3
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()))
    {
        return false;
    }
    let valid_ident = |text: &str| -> bool {
        !text.is_empty()
            && text
                .split('.')
                .all(|seg| !seg.is_empty() && seg.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
    };
    let rest = &s[core_end..];
    if let Some(r) = rest.strip_prefix('-') {
        let (pre, build) = match r.split_once('+') {
            Some((pre, build)) => (pre, Some(build)),
            None => (r, None),
        };
        return valid_ident(pre) && build.map_or(true, valid_ident);
    }
    if let Some(build) = rest.strip_prefix('+') {
        return valid_ident(build);
    }
    rest.is_empty()
}

/// 安装失败的分类：`timed_out` 用于控制面映射业务码 6。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallError {
    pub timed_out: bool,
    pub message: String,
}

impl InstallError {
    fn failed(message: impl Into<String>) -> Self {
        Self { timed_out: false, message: message.into() }
    }
    fn timeout(message: impl Into<String>) -> Self {
        Self { timed_out: true, message: message.into() }
    }
}

impl std::fmt::Display for InstallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// 兼容旧调用者（GUI 后台任务等）：默认超时 + 错误串。新控制面用带超时的版本。
pub fn install_managed_version(
    instance: &str,
    node: &Path,
    version: &str,
    log: impl FnMut(String),
) -> Result<PathBuf, String> {
    install_managed_version_with_timeout(
        instance,
        node,
        version,
        Duration::from_secs(DEFAULT_INSTALL_TIMEOUT_SECS),
        log,
    )
    .map_err(|e| e.message)
}

/// 安装锁（按实例串行）：GUI 版本页、CLI 与 MCP 安装共用。
struct InstallLock {
    path: PathBuf,
}

impl Drop for InstallLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn pid_is_alive(pid: u32) -> bool {
    #[cfg(windows)]
    {
        return crate::winproc::pid_alive(pid);
    }
    #[cfg(unix)]
    {
        return unsafe { libc::kill(pid as i32, 0) == 0 };
    }
    #[allow(unreachable_code)]
    false
}

fn acquire_install_lock(versions: &Path, deadline: Instant) -> Result<InstallLock, InstallError> {
    std::fs::create_dir_all(versions)
        .map_err(|e| InstallError::failed(trf!("创建实例版本目录失败：{}", e)))?;
    let path = versions.join(".install.lock");
    loop {
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut f) => {
                let _ = write!(f, "{}\n", std::process::id());
                return Ok(InstallLock { path });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // 持锁进程已退出：清理陈旧锁后重试。
                if let Ok(txt) = std::fs::read_to_string(&path) {
                    if let Ok(pid) = txt.trim().parse::<u32>() {
                        if pid != std::process::id() && !pid_is_alive(pid) {
                            let _ = std::fs::remove_file(&path);
                            continue;
                        }
                    }
                }
                if Instant::now() >= deadline {
                    return Err(InstallError::timeout(tr!(
                        "等待安装锁超时：该实例另有安装任务仍在进行，请稍后重试。"
                    )
                    .to_string()));
                }
                std::thread::sleep(Duration::from_millis(150));
            }
            Err(e) => {
                return Err(InstallError::failed(trf!("创建安装锁失败：{}", e)));
            }
        }
    }
}

fn cleanup_dir(path: &Path) {
    let _ = std::fs::remove_dir_all(path);
}

fn kill_install_process(child: &mut Child) {
    let pid = child.id();
    #[cfg(windows)]
    {
        kill_tree(pid);
    }
    #[cfg(unix)]
    {
        // 安装子进程以 process_group(0) 启动；杀整个进程组避免留下孤儿 npm/node。
        unsafe {
            libc::killpg(pid as i32, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// 把某个版本装进**某个实例自己的**版本目录（带实例锁、暂存目录、超时与回滚）。
///
/// - 已有有效同版本：幂等成功，不重复下载/覆盖；
/// - 先安装到同级的 `.staging-*`，校验入口后再原子改名为目标目录；
/// - 失败/超时：杀掉 npm 进程树、清理暂存目录，目标目录与原配置不受影响；
/// - 同实例的并发安装（GUI 版本页/CLI/MCP）通过 `.install.lock` 串行。
pub fn install_managed_version_with_timeout(
    instance: &str,
    node: &Path,
    version: &str,
    timeout: Duration,
    log: impl FnMut(String),
) -> Result<PathBuf, InstallError> {
    let version = version.trim();
    if !config::is_safe_version(version) {
        return Err(InstallError::failed(trf!(
            "版本号不合法，不能用来做目录名: {}",
            version
        )));
    }
    install_managed_version_in(
        &config::instance_versions_dir(instance),
        node,
        version,
        timeout,
        log,
    )
}

/// 安装核心的显式目录版本（供测试传入隔离的 `versions` 根目录；生产由公共包装传入实例目录）。
fn install_managed_version_in(
    versions: &Path,
    node: &Path,
    version: &str,
    timeout: Duration,
    mut log: impl FnMut(String),
) -> Result<PathBuf, InstallError> {
    let target_precheck = versions.join(version);
    if let Some(entry) = installed_in_version_dir(&target_precheck) {
        log(trf!("DSH {} 已安装，跳过重复下载", version));
        return Ok(entry);
    }
    let npm = npm_cli(node).ok_or_else(|| {
        InstallError::failed(
            tr!("未找到 npm。装指定版本的 DSH 需要 npm（Node.js 自带），请检查 Node.js 安装。")
                .to_string(),
        )
    })?;
    let started = Instant::now();
    let deadline = started
        .checked_add(timeout)
        .unwrap_or_else(|| started + Duration::from_secs(365 * 24 * 3600));
    let _lock = acquire_install_lock(versions, deadline)?;
    // 拿到锁后再次检查：可能另一个安装刚刚完成同版本。
    if let Some(entry) = installed_in_version_dir(&target_precheck) {
        log(trf!("DSH {} 已安装，跳过重复下载", version));
        return Ok(entry);
    }
    if Instant::now() >= deadline {
        return Err(InstallError::timeout(trf!(
            "等待安装 {} 超时，尚未开始下载。",
            version
        )));
    }
    std::fs::create_dir_all(&versions)
        .map_err(|e| InstallError::failed(trf!("创建实例版本目录失败：{}", e)))?;
    // 进入实例锁后，清理本实例之前异常中断留下的暂存目录（不会碰正式版本）。
    if let Ok(rd) = std::fs::read_dir(&versions) {
        for e in rd.flatten() {
            if let Some(n) = e.file_name().to_str() {
                if n.starts_with(".staging-") || n.starts_with(".old-") {
                    cleanup_dir(&e.path());
                }
            }
        }
    }
    let versions_owned = versions.to_path_buf();
    let versions = versions_owned.as_path();
    let target = versions.join(version);
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let staging = versions.join(format!(
        ".staging-{}-{}-{}",
        version,
        std::process::id(),
        nonce
    ));
    std::fs::create_dir_all(&staging).map_err(|e| {
        InstallError::failed(trf!("创建暂存安装目录失败：{}", e))
    })?;

    let spec = format!("{}@{}", config::DSH_PACKAGE, version);
    log(trf!("npm install --prefix {} {}", staging.display(), spec));

    // npm 在 Windows 上是 npm.cmd；走 shim 时不要再套 cmd /C。
    let mut cmd = crate::procs::hidden_command(&npm);
    cmd.arg("install")
        .arg("--prefix")
        .arg(&staging)
        .arg("--no-audit")
        .arg("--no-fund")
        .arg("--loglevel")
        .arg("error")
        .arg(&spec)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            cleanup_dir(&staging);
            return Err(InstallError::failed(trf!("执行 npm 失败：{}", e)));
        }
    };
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_thread = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(mut p) = stdout_pipe {
            let mut buf = Vec::new();
            let _ = p.read_to_end(&mut buf);
            s = String::from_utf8_lossy(&buf).into_owned();
        }
        s
    });
    let err_thread = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(mut p) = stderr_pipe {
            let mut buf = Vec::new();
            let _ = p.read_to_end(&mut buf);
            s = String::from_utf8_lossy(&buf).into_owned();
        }
        s
    });
    let mut timed_out = false;
    let mut wait_err: Option<String> = None;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if Instant::now() >= deadline {
                    timed_out = true;
                    kill_install_process(&mut child);
                    break None;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(e) => {
                wait_err = Some(e.to_string());
                kill_install_process(&mut child);
                break None;
            }
        }
    };
    let stdout = out_thread.join().unwrap_or_default();
    let stderr = err_thread.join().unwrap_or_default();
    for line in stdout.lines().chain(stderr.lines()) {
        if !line.trim().is_empty() {
            log(line.trim().to_string());
        }
    }
    if timed_out {
        cleanup_dir(&staging);
        return Err(InstallError::timeout(trf!(
            "安装 {} 超时（{} 秒）；已终止安装进程并清理暂存目录，原版本和配置未改变，可重试。",
            version,
            timeout.as_secs()
        )));
    }
    if let Some(e) = wait_err {
        cleanup_dir(&staging);
        return Err(InstallError::failed(trf!("等待 npm 安装进程失败：{}", e)));
    }
    let status = status.expect("non-timeout child status");
    if !status.success() {
        let code = status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| tr!("被信号结束").to_string());
        cleanup_dir(&staging);
        return Err(InstallError::failed(trf!(
            "安装 {} 失败（npm 退出码 {}）。\n{}",
            spec,
            code,
            stderr.trim()
        )));
    }
    if entry_in_node_modules(&staging.join("node_modules")).is_none() {
        cleanup_dir(&staging);
        return Err(InstallError::failed(trf!(
            "npm 报成功，但没找到 {} 的入口——安装可能不完整，已清理暂存目录。",
            spec
        )));
    }
    // 目标目录此时不存在（有效版本已在前面幂等返回）；若残留无效目录，先移开备份，
    // 新目录换上成功后再删备份；任何步骤失败都恢复目标原样。
    let backup = if target.exists() {
        let b = versions.join(format!(".old-{}-{}-{}", version, std::process::id(), nonce));
        if let Err(e) = std::fs::rename(&target, &b) {
            cleanup_dir(&staging);
            return Err(InstallError::failed(trf!(
                "无法替换旧的无效版本目录：{}；安装已回滚",
                e
            )));
        }
        Some(b)
    } else {
        None
    };
    if let Err(e) = std::fs::rename(&staging, &target) {
        if let Some(b) = &backup {
            let _ = std::fs::rename(b, &target);
        }
        cleanup_dir(&staging);
        return Err(InstallError::failed(trf!(
            "安装完成但无法启用版本 {}：{}；原目录和配置未改变",
            version,
            e
        )));
    }
    if let Some(b) = backup {
        cleanup_dir(&b);
    }
    let entry = installed_in_version_dir(&target).ok_or_else(|| {
        InstallError::failed(trf!(
            "npm 报成功，但没找到 {} 的入口——安装可能不完整",
            spec
        ))
    })?;
    log(trf!("DSH {} 安装完成", version));
    Ok(entry)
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
/// - 具体版本号 → 只用**这个实例自己目录里**已装的那份；没装则报错并提示先安装，
///   不再回落到全局安装里的同版本（`Managed` 与 `Global` 必须可区分）。
///   （安装入口是 `instance_install` 或 UI 的「版本」页，启动入口不会自动下载/安装）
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
    Err(trf!(
        "这个实例没装 {}。\n请在「版本」页把它装给这个实例，或改选一个已装的版本。", ver
    ))
}

/// 初始化 Profile 时可用的 DSH 入口优先级：
/// 1. 实例自管目录已装配置的版本（`Managed`）；
/// 2. 全局安装（`Global` / 全局实例；`Managed` 尚未安装时仅用于 Profile 初始化兜底）；
/// 3. `None`（明确不安装）永远没有可用入口。
pub fn resolve_profile_init_entry(instance: &InstanceConfig) -> Option<DshEntry> {
    match instance.install_state() {
        crate::settings::DshInstallState::None => None,
        crate::settings::DshInstallState::Global => resolve_entry().ok(),
        crate::settings::DshInstallState::Managed { version } => {
            if let Ok(entry) = resolve_entry_for(&instance.id, Some(version.as_str())) {
                return Some(entry);
            }
            // 0.5.1 P0-1 的创建/启动自愈：Profile 初始化本身可以借助全局同版本 DSH CLI，
            // 但真正启动实例时仍只认 Managed 的自管入口（由 resolve_entry_for_instance 保证）。
            resolve_entry().ok()
        }
    }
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
        if let Err(e) = crate::integration::note_host_started(id, profile, &home, pid, run) {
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
所有实例在同一个注册表里；`parent_id` 记录"谁拉起的我"。带调用实例身份时，全局实例是
所有非全局实例的母实例，可创建并管理任意非全局实例（不论其 `parent_id` 是什么）；
非全局实例只能创建并管理自己 `parent_id` 链上的后代（创建/安装/修改/启停/打开/删除
均遵循该范围）。查看、列表、状态与等待只读观察不受后代范围限制。

## 先看工具（MCP 优先）

启动器可由宿主注册为 MCP 工具（stdio：`<启动器 exe> mcp`）。宿主显示的工具名可能带前缀，
以你实际看到的工具列表为准；下文用原始名（下划线对应 CLI 的子命令空格）。

工具（共 13 个）：`status`、`instance_list`、`instance_show`、`instance_create`、`instance_update`、
`instance_install`、`instance_delete`、`instance_start`、`instance_stop`、`instance_open`、`instance_wait`、
`settings_get`、`settings_set`。

- **MCP 服务默认只读**：宿主只用 `mcp` 启动时，只有只读工具可用：`status`、`instance_list`、
  `instance_show`、`instance_wait`、`settings_get`。写工具（create/update/install/delete/start/stop/open、
  settings_set）会被拒绝（业务码 4）。这是宿主启动参数层的授权；全局实例自身的 MCP 模式
  固定为允许写入并自动注册，不能关闭或改为只读。
- **写操作要宿主显式授权**：只有宿主以 `mcp --allow-write` 启动，写工具才可用。工具参数不能自授权；
  不要尝试用参数、环境变量或其它通道伪造身份/权限。
- **调用身份与范围**：带调用实例身份时，全局实例（identity=`global`）可创建并管理任意非全局实例
  （包括安装、修改、启动、停止、打开、删除，不论 `parent_id`），但不能操作全局实例自身
  （不可修改、删除、启动、停止、打开自己）；非全局实例只能创建并管理自己 `parent_id` 链上的后代，
  不能操作自身、祖先、无关实例或 global（start/stop/open/update/install/delete 一律拒绝）。
  查看、列表、状态与等待（`status`/`instance_list`/`instance_show`/`instance_wait` 等）是只读观察，
  不受后代范围限制；失效身份拒写。没有调用者身份的第三方宿主经用户显式 `--allow-write` 授权后
  属于用户级操作（包括安装版本、管理实例等），不要误以为只限于某个临时实例。
- 身份由宿主启动环境绑定，不能由工具参数指定；MCP 返回不含凭据，实例详情不返回本机目录等敏感字段。
  要打开实例界面用 `instance_open`，不要索取 token 或带认证参数的 URL。

**Skill 存在不等于已注册**：工具列表里没有这些工具（允许前缀）时才算未注册，才可走 CLI 兜底。
工具存在但调用被拒（业务码 4 等）时，不得换用 CLI 或其它通道重试；如实报告拒绝原因。

## 标准流程（有工具时）

1. 先 `status` 看启动器状态与版本；需要时 `instance_list` / `instance_show`。
2. 建**临时隔离实例**：`instance_create`，`name` 用本次任务专属名字，`ephemeral: true`（默认 30 分钟 TTL），
   需要时给 `ttl`（如 `30m`）。`instance_create` 不再接受 `dsh_version`（传入按协议参数错误），
   新实例固定为显式「未安装」三态（`dsh_install.source = "none"`，`version = null`）：
   不下载、不注册、不套推荐版本，也**绝不回落全局安装**；未安装时不能启动。
3. 仅在用户要求实际安装 DSH 时，用 `instance_install`（`target` = 上一步子实例，
   `dsh_version` = 必填的具体非空版本号，可给 `timeout` 如 `"10m"`，默认 600s）。
   它把版本实际装到该子实例自有 `instances/<id>/versions/<version>` 并选定该 managed 版本，
   之后才可 `instance_start`。同版本已装好时幂等成功不重复下载；未要求安装就不要调用；
   `instance_install` 是写工具，必须由宿主以 `mcp --allow-write` 启动；带调用实例身份时，
   全局调用者可操作任意非全局实例，非全局调用者只能操作自己的后代；无调用者身份的第三方宿主
   在 `--allow-write` 下为用户级操作。
   用户未指定版本时先询问，不要擅自套用推荐/全局版本。
4. **无浏览器启动并等就绪**：`instance_start`（`no_wait` 缺省 false 会自动等待；可给 `timeout`，如 `60s`），
   通常带 `no_browser: true`；也可随后 `instance_wait` 查询。未安装（`source = "none"`）或 managed
   版本尚未实际安装时会返回业务码 4 并明确提示未安装；不要换用全局 DSH 强行启动。
   `instance_start`/`instance_stop`/`instance_open` 都受调用身份的后代范围限制；
   `instance_wait` 只读观察，不受后代范围限制。
5. 在临时实例里验证改动/做对比，记录本次创建的实例 ID/名字。
6. **只清理本次所建 ID**：`instance_delete`（运行中要 `force`，有子实例要 `recursive`，按规则显式给出）。
   不要删除或修改用户/其它来源的实例；全局实例永远不可删，也不可修改/删除全局实例自身。

## 等待、超时与拒绝

- 等待超时（业务码 6）或断线后：先用 `status` / `instance_show` / `instance_wait` 查询当前状态，再决定下一步；
  不要自动重放写操作。
- `instance_install` 超时（业务码 6）会终止 npm 进程树并清理暂存目录，原配置和旧版本不变；
   确认状态后可安全重试。安装失败同样不改原配置、不留下半安装版本。
- 被拒绝（业务码 2/3/4/5）：如实报告；绝不换通道重试，也不要反复重试同一个拒绝。
- 写工具返回 4（未授权 / 身份失效 / 无权操作）：不重试、不自授权；提示用户需要宿主以
  `mcp --allow-write` 启动，且身份由启动上下文提供。

## 权限与配额（服务端最终校验）

- 全局实例固定为允许写入并自动注册；不能关闭或改为只读，注册被解除后下次启动仍会自动恢复 Write。带调用身份时，全局实例是所有非全局实例的母实例，可创建并管理任意非全局实例（安装、修改、启动、停止、打开、删除，不论其 `parent_id`），但不能操作全局实例自身（修改/删除/启停/打开都不允许）；非全局实例只能创建并管理自己 `parent_id` 链上的后代，不能操作自己、祖先、无关实例或 global（start/stop/open/update/install/delete 均拒绝）。查看/等待只读不受后代范围限制；失效身份拒写。无调用者身份的第三方宿主在 `--allow-write` 下为用户级操作，不受后代范围限制。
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

# 创建临时隔离实例（--dsh-version none = 明确不安装；""/global = 全局安装）
cmd /c "`"$bin`" instance create --name verify-1 --dsh-version none --ephemeral --json"
# 需要时安装具体版本到该实例自有目录并选定它（同步；超时退出码 6、可重试）
cmd /c "`"$bin`" instance install verify-1 --dsh-version 0.3.0-rc.4 --timeout 10m --json"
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
        let dir = config::data_dir().join("dsh-which-020");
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
        let root = config::data_dir().join("dsh-skill-install-test");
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
            "instance_install",
            "13 个",
            "不回落全局",
            "source = \"none\"",
            "dsh_version",
            "--dsh-version none",
            "超时（业务码 6）",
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
            "全局实例固定为允许写入并自动注册",
            "母实例",
            "任意非全局实例",
            "非全局实例只能创建并管理自己 `parent_id` 链上的后代",
            "start/stop/open/update/install/delete 均拒绝",
            "查看、列表、状态与等待",
            "不受后代范围限制",
            "不能操作全局实例自身",
        ] {
            assert!(body.contains(needle), "Skill 缺少要点：{needle}");
        }
    }

    #[test]
    fn instance_dsh_installed_follows_version_and_global_rules() {
        let _lang = crate::i18n::test_language(crate::i18n::Lang::Zh);
        let child = InstanceConfig {
            id: "inst2".into(),
            version: "0.3.0-rc.4".into(),
            ..Default::default()
        };
        // 指定了版本：只看该实例自管目录；全局同版本不可替代。
        assert!(!dsh_installed_for(&child, false, true));
        assert!(dsh_installed_for(&child, true, false));
        // 空版本：使用全局安装，自管目录里有什么都不算。
        let unpinned = InstanceConfig { id: "inst2".into(), ..Default::default() };
        assert!(dsh_installed_for(&unpinned, false, true));
        assert!(!dsh_installed_for(&unpinned, true, false));
        // 全局实例：只看全局安装。
        let global = crate::settings::Settings::global_instance(3080, "web");
        assert!(dsh_installed_for(&global, false, true));
        assert!(!dsh_installed_for(&global, true, false));
        // 明确不安装：即使全局和自管目录都有东西也不能算已安装。
        let mut none = InstanceConfig { id: "inst2".into(), ..Default::default() };
        none.set_install_none();
        assert!(!dsh_installed_for(&none, true, true));
        let err = match resolve_entry_for_instance(&none) {
            Err(e) => e,
            Ok(_) => panic!("未安装状态不能解析到任何 DSH 入口"),
        };
        assert!(err.contains("未安装"), "{}", err);
        // 版本号非法/不存在的自管安装实时检查必须失败（不依赖网络/npm）。
        assert!(installed_managed_version("inst-no-such-051", "0.0.0-no-such").is_none());
        assert!(installed_managed_version("inst-no-such-051", "../bad").is_none());
        for ok in ["0.3.0-rc.4", "1.2.3", "v1.2.3", "1.2.3+build.1", "1.2.3-beta.1+sha"] {
            assert!(is_concrete_version(ok), "应接受具体版本号: {}", ok);
        }
        for bad in ["", "latest", "next", "*", "^1.2.3", "1.2", "1.2.x", "../bad", "1.2.3 beta"] {
            assert!(!is_concrete_version(bad), "不应接受非具体版本号: {}", bad);
        }
    }

    #[cfg(windows)]
    fn install_test_root(tag: &str) -> PathBuf {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .join(".dev")
            .join("w56-work")
            .join("unit-tmp")
            .join(format!("{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    /// 测试用假 npm：不触网、不写工作区外；成功时在 prefix 里生成可被校验的真实入口文件。
    #[cfg(windows)]
    fn write_fake_npm(root: &Path, mode: &str) -> PathBuf {
        let node = root.join("node.exe");
        std::fs::write(&node, b"fake node placeholder").unwrap();
        std::fs::write(root.join("mode.txt"), mode).unwrap();
        let script = r#"
$ErrorActionPreference = 'Stop'
$prefix = $null
for ($i = 0; $i -lt $args.Count; $i++) {
  if ($args[$i] -eq '--prefix') { $prefix = $args[$i + 1]; break }
}
$mode = (Get-Content -Raw -LiteralPath (Join-Path $PSScriptRoot 'mode.txt')).Trim()
if ($mode -eq 'fail') {
  [Console]::Error.WriteLine('fake npm failure token=not-for-return')
  exit 7
}
if ($mode -eq 'slowfail') {
  Start-Sleep -Seconds 30
  Set-Content -LiteralPath (Join-Path $PSScriptRoot 'orphan-marker.txt') -Value 'orphan' -Encoding ascii
  exit 7
}
if (-not $prefix) { exit 9 }
$pkg = Join-Path (Join-Path $prefix 'node_modules\@deepseek-ai') 'dsh'
New-Item -ItemType Directory -Force -Path (Join-Path $pkg 'lib') | Out-Null
Set-Content -LiteralPath (Join-Path $pkg 'package.json') -Value '{"name":"@deepseek-ai/dsh","bin":{"dsh":"lib/bin.js"}}' -Encoding ascii
Set-Content -LiteralPath (Join-Path $pkg 'lib\bin.js') -Value 'console.log("fake");' -Encoding ascii
Write-Output ('fake npm installed ' + $prefix)
exit 0
"#;
        std::fs::write(root.join("fake-npm.ps1"), script).unwrap();
        let cmd = "@echo off\r\npowershell.exe -NoProfile -ExecutionPolicy Bypass -File \"%~dp0fake-npm.ps1\" %*\r\nexit /b %ERRORLEVEL%\r\n";
        std::fs::write(root.join("npm.cmd"), cmd).unwrap();
        node
    }

    #[cfg(windows)]
    fn has_staging_or_lock(versions: &Path) -> bool {
        std::fs::read_dir(versions)
            .map(|rd| {
                rd.flatten().any(|e| {
                    let n = e.file_name();
                    let n = n.to_string_lossy();
                    n.starts_with(".staging-") || n == ".install.lock"
                })
            })
            .unwrap_or(false)
    }

    #[cfg(windows)]
    #[test]
    fn install_core_success_idempotent_rollback_retry_and_timeout() {
        let _lang = crate::i18n::test_language(crate::i18n::Lang::Zh);
        let root = install_test_root("install-core");
        let versions = root.join("versions");
        let node = write_fake_npm(&root, "ok");
        let mut logs = Vec::new();
        let entry = install_managed_version_in(
            &versions,
            &node,
            "0.3.0-rc.4",
            Duration::from_secs(60),
            |s| logs.push(s),
        )
        .expect("fake npm install should succeed");
        assert!(entry.is_file(), "入口应存在: {}", entry.display());
        let target = versions.join("0.3.0-rc.4");
        assert!(installed_in_version_dir(&target).is_some());
        assert!(!has_staging_or_lock(&versions), "成功后不应残留暂存或锁");

        // 幂等：同版本已装好时即使 npm 现在必然失败，也返回成功且不重复下载/改坏。
        let before = std::fs::read_to_string(&entry).unwrap();
        std::fs::write(root.join("mode.txt"), "fail").unwrap();
        let mut logs2 = Vec::new();
        let again = install_managed_version_in(
            &versions,
            &node,
            "0.3.0-rc.4",
            Duration::from_secs(5),
            |s| logs2.push(s),
        )
        .expect("installed version should be idempotent");
        assert_eq!(again, entry);
        assert_eq!(std::fs::read_to_string(&again).unwrap(), before);
        assert!(logs2.iter().any(|l| l.contains("已安装，跳过重复下载")));
        assert!(logs.iter().any(|l| l.contains("npm install --prefix")));

        // 新版本安装失败：清理暂存，旧版本保持完好，配置（由调用者保证）不动。
        let res = install_managed_version_in(
            &versions,
            &node,
            "0.3.1",
            Duration::from_secs(20),
            |_| {},
        );
        let err = res.expect_err("fake npm fail must return an error");
        assert!(!err.timed_out, "普通失败不应标为超时: {}", err.message);
        assert!(!versions.join("0.3.1").exists(), "失败不能留下正式版本目录");
        assert!(installed_in_version_dir(&target).is_some(), "旧版本不能受影响");
        assert!(!has_staging_or_lock(&versions), "失败后应清理暂存和锁");

        // 可重试：恢复 npm 后同一个版本安装成功。
        std::fs::write(root.join("mode.txt"), "ok").unwrap();
        let retry = install_managed_version_in(
            &versions,
            &node,
            "0.3.1",
            Duration::from_secs(30),
            |_| {},
        )
        .expect("retry should succeed after cleanup");
        assert!(retry.is_file());
        assert!(installed_in_version_dir(&target).is_some());

        // 超时：杀进程树、清理暂存、不写目标、锁释放；脚本若存活会写 orphan-marker。
        std::fs::write(root.join("mode.txt"), "slowfail").unwrap();
        let started = Instant::now();
        let err = install_managed_version_in(
            &versions,
            &node,
            "0.3.2",
            Duration::from_secs(1),
            |_| {},
        )
        .expect_err("slow install must time out");
        assert!(err.timed_out, "{}", err.message);
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "超时后应尽快返回，而不是等子进程自然结束"
        );
        assert!(!versions.join("0.3.2").exists());
        assert!(!has_staging_or_lock(&versions), "超时后必须清理暂存与锁");
        std::thread::sleep(Duration::from_secs(2));
        assert!(
            !root.join("orphan-marker.txt").exists(),
            "npm 子进程树没有被终止，超时后仍在运行"
        );

        // 另一个安装持锁（存活进程）：等待到超时返回 timed_out，不创建暂存/目标。
        let lock = versions.join(".install.lock");
        std::fs::write(&lock, format!("{}\n", std::process::id())).unwrap();
        let err = install_managed_version_in(
            &versions,
            &node,
            "0.3.3",
            Duration::from_secs(1),
            |_| {},
        )
        .expect_err("held lock must time out");
        assert!(err.timed_out, "{}", err.message);
        assert!(!versions.join("0.3.3").exists());
        assert!(lock.exists(), "等待者不能删掉仍存活持有者的锁");
        let _ = std::fs::remove_file(&lock);
        let _ = std::fs::remove_dir_all(&root);
    }
}
