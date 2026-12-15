//! 界面语言（中文 / English）。
//!
//! **以中文原文为 key**：代码里照旧写中文（`tr!("控制台")` / `trf!("已安装版本 {}（{}）", n, v)`），
//! 译文集中在下面这张表里。这样做的理由：
//! 1. 改动面小、好审——每个调用点只是把原来的字面量包一层，逻辑一行没动；
//! 2. 漏译是**可见**的：表里查不到就回落中文原文，界面不会出现空白或 key 名；
//! 3. 加一门语言只需再补一列，不必回头改所有调用点。
//!
//! 当前语言是全局状态（原子量），与主题一致：语言本来就是"整个界面"的属性。
//! 查表用 `OnceLock<HashMap>`（首次使用时建一次，之后 O(1)，不分配）。

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

/// 界面语言。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Lang {
    /// 中文（默认）
    #[default]
    Zh,
    /// English
    En,
}

impl Lang {
    /// 语言名用**它自己的语言**写：下拉框里一眼能认出。
    pub fn label(self) -> &'static str {
        match self {
            Self::Zh => "中文",
            Self::En => "English",
        }
    }

    /// 全新安装时按系统区域猜一个（之后一律以设置里的选择为准）。
    pub fn from_system() -> Self {
        for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
            if let Ok(v) = std::env::var(key) {
                let v = v.to_ascii_lowercase();
                if v.starts_with("zh") {
                    return Self::Zh;
                }
                if !v.is_empty() {
                    return Self::En;
                }
            }
        }
        Self::Zh
    }
}

static EN: AtomicBool = AtomicBool::new(false);

/// 设置当前语言（启动时、以及设置里改动时各调一次）。
pub fn set(lang: Lang) {
    EN.store(lang == Lang::En, Ordering::Relaxed);
}

pub fn is_en() -> bool {
    EN.load(Ordering::Relaxed)
}

pub fn is_zh() -> bool {
    !is_en()
}

/// 中文原文 → 译文。英文界面下查表；查不到（或本来就是中文界面）回落原文。
pub fn lookup(zh: &'static str) -> &'static str {
    if is_zh() {
        return zh;
    }
    let map = table();
    map.get(zh).copied().unwrap_or(zh)
}

/// 把译文里的 `{}` 按位置填上参数（启动器只用位置占位符，不涉及命名/序号参数）。
pub fn fill(template: &str, args: &[String]) -> String {
    let mut out = String::with_capacity(template.len() + 16);
    let mut rest = template;
    let mut i = 0;
    while let Some(pos) = rest.find("{}") {
        out.push_str(&rest[..pos]);
        if let Some(a) = args.get(i) {
            out.push_str(a);
        }
        rest = &rest[pos + 2..];
        i += 1;
    }
    out.push_str(rest);
    out
}

/// 给 `trf!` 用：任何可显示的值转成字符串。
pub fn arg<T: std::fmt::Display>(v: T) -> String {
    v.to_string()
}

/// 测试里会切换全局语言，多个测试并行跑会互相干扰——切语言/断言语言时先拿这把锁。
#[cfg(test)]
pub static TEST_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn table() -> &'static HashMap<&'static str, &'static str> {
    static MAP: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    MAP.get_or_init(|| ENTRIES.iter().copied().collect())
}

/// 静态文案：`tr!("控制台")`。
#[macro_export]
macro_rules! tr {
    ($zh:literal) => {
        $crate::i18n::lookup($zh)
    };
}

/// 带占位符的文案：`trf!("已安装版本 {}（{}）", n, v)`。
///
/// 参数按**引用**取（`&$arg`）：调用点常常是 `String` / `self.xxx` 这类不该被移动的值，
/// 借用一下即可，`Display` 对 `&T` 同样成立。
#[macro_export]
macro_rules! trf {
    ($zh:literal $(, $arg:expr)*) => {
        $crate::i18n::fill($crate::i18n::lookup($zh), &[$($crate::i18n::arg(&$arg)),*])
    };
}

/// 译文表：（中文原文, English）。顺序不重要，重复的 key 由测试兜住。
pub const ENTRIES: &[(&str, &str)] = &[
    ("创建版本目录失败 {}: {}", "Could not create version directory {}: {}"),
    ("执行 npm 失败（{}）: {}", "Could not run npm ({}): {}"),
    ("安装 {} 失败（npm 退出码 {}）。\n{}", "Could not install {} (npm exit code {}).\n{}"),
    ("npm 报成功，但没找到 {} 的入口——安装可能不完整", "npm reported success, but the entry point for {} is missing. The installation may be incomplete."),
    ("版本号不合法: {}", "Invalid version: {}"),
    ("这个实例没装 {}。\n请在「版本」页把它装给这个实例，或改选一个已装的版本。", "This instance does not have {} installed.\nInstall it on the Versions tab or select an installed version."),
    ("未解析到全局 dsh 安装", "Global dsh installation not found"),
    ("读不到 {} 的 package.json: {}", "Cannot read package.json for {}: {}"),
    ("解析 package.json 失败: {}", "Cannot parse package.json: {}"),
    ("创建实例目录失败 {}: {}", "Could not create instance directory {}: {}"),
    ("创建技能目录失败 {}: {}", "Could not create skill directory {}: {}"),
    ("写入技能文件失败 {}: {}", "Could not write skill file {}: {}"),
    // —— 多实例（0.3.1）——
    ("实例 {}", "Instance {}"),
    ("默认实例", "Default instance"),
    // —— 固定的全局实例 ——
    ("全局实例", "Global instance"),
    ("全局实例不能删除", "The global instance cannot be deleted"),
    ("（固定）", "(fixed)"),
    ("其它实例（{}）", "Other instances ({})"),
    ("{}（全局）", "{} (global)"),
    ("全局实例固定用全局安装的 DSH。要跑别的版本，新建一个实例。", "The global instance is pinned to the globally installed DSH. To run another version, create a new instance."),
    ("将删除此实例及所有下级实例的托管目录和已装版本，无法撤销。", "Deletes the managed directories and installed versions for this instance and all descendants. This cannot be undone."),
    ("＋  新建实例", "+  New instance"),
    ("启动实例", "Start instance"),
    ("停止实例", "Stop instance"),
    ("打开 Web UI", "Open Web UI"),
    ("复制地址", "Copy URL"),
    ("已复制服务地址", "Service URL copied"),
    ("   [最新]", "   [Latest]"),
    ("{}\n\n入口：{}", "{}\n\nEntry: {}"),
    ("{} 已启动", "{} started"),
    ("{} 启动失败（退出码 {}）", "{} failed to start (exit code {})"),
    ("DSH 在 {} 秒内未就绪", "DSH was not ready within {} seconds"),
    ("{} 启动超时", "{} timed out during startup"),
    ("{} 已退出（退出码 {}）", "{} exited (exit code {})"),
    ("开：这个实例有自己的 profile 与数据目录，多实例互不干扰。关：与其它实例共用 ~/.dsh", "On: use a separate profile and data directory. Off: share ~/.dsh with other instances."),
    ("{}/{} 个实例运行中", "{}/{} instances running"),
    ("每个实例有自己的端口、profile 与 DSH 主目录，可以同时运行、互不干扰；界面在系统默认浏览器中打开", "Each instance has its own port, profile and DSH home, so they run side by side without interfering; the UI opens in your default browser"),
    ("已新建实例（端口 {}）", "Created instance (port {})"),
    ("已删除实例 {}", "Deleted instance {}"),
    ("运行中 {}/{}", "Running {}/{}"),
    ("删除这个实例（会先关掉它，只结束本启动器拉起的那棵树）", "Delete this instance (stops it first; only the tree this launcher started)"),
    ("改名字、端口、profile、版本与 DSH 主目录", "Edit name, port, profile, version and DSH home"),
    ("详情", "Details"),
    ("收起", "Collapse"),
    ("编辑", "Edit"),
    ("删除", "Delete"),
    ("{}:{}   profile {}   版本 {}", "{}:{}   profile {}   version {}"),
    ("▶  启动", "▶  Start"),
    ("▶  打开 Web UI", "▶  Open Web UI"),
    ("■  关闭", "■  Stop"),
    ("🌐  浏览器", "🌐  Browser"),
    ("隐藏终端启动这个实例", "Start this instance with a hidden terminal"),
    ("已在运行：再点只会在浏览器新开一个 Web UI，不会重复起服务", "Already running: clicking again just opens another Web UI tab; it will not start a second server"),
    ("这个 DSH 不是本启动器启动的，为避免误杀，启动器不会结束它", "This DSH was not started by this launcher; to avoid killing the wrong process the launcher will not stop it"),
    ("正在安装 {}…", "Installing {}…"),
    ("⬇  安装 {}", "⬇  Install {}"),
    ("把这个版本装到启动器自管目录（不碰全局安装）", "Install this version into the launcher's own store (leaves the global install alone)"),
    ("DSH 主目录：{}", "DSH home: {}"),
    ("服务日志：{}", "Server log: {}"),
    ("dsh 入口：{}", "dsh entry: {}"),
    ("Web UI：{}", "Web UI: {}"),
    ("全局安装那一份", "the global install"),
    ("（还没装——点上面的安装按钮）", "(not installed yet - use the install button above)"),
    ("名字", "Name"),
    ("端口", "Port"),
    ("DSH 版本", "DSH version"),
    ("留空 = 用全局安装那一份", "leave empty = use the global install"),
    ("改回全局", "Use global"),
    ("未安装", "not installed"),
    ("已安装", "installed"),
    ("自定义主目录", "Custom home"),
    ("给这个实例单独一份 DSH_HOME", "Give this instance its own DSH_HOME"),
    ("{} 的运行日志", "{} - run log"),
    ("暂无输出", "No output yet"),
    ("{} 正在启动…", "Starting {}…"),
    ("已关闭 {}", "Stopped {}"),
    ("{} 已在运行，已在浏览器新开一个 Web UI", "{} is already running; opened another Web UI tab"),
    ("{} 还没运行（{} 无法连接）。请先点「启动」。", "{} is not running (cannot connect to {}). Press Start first."),
    ("正在为 {} 安装 DSH {}…", "Installing DSH {} for {}…"),
    ("正在安装这个版本，装好会自动启动", "Installing this version; it will start automatically when done"),
    ("DSH {} 已装好，正在启动…", "DSH {} installed; starting…"),
    ("DSH {} 已装到自管目录，可以启动了", "DSH {} is installed in the launcher's store; you can start it now"),
    ("安装 DSH {} 失败", "Failed to install DSH {}"),
    ("已改回使用全局安装那一份", "Switched back to the global install"),
    ("未找到 Node.js。装指定版本的 DSH 需要 Node.js（自带 npm）。", "Node.js not found. Installing a specific DSH version needs Node.js (which ships npm)."),
    ("运行中（外部启动）", "Running (started externally)"),
    ("未找到 npm。装指定版本的 DSH 需要 npm（Node.js 自带），请检查 Node.js 安装。", "npm not found. Installing a specific DSH version needs npm (bundled with Node.js); check your Node.js install."),
    ("版本号不合法，不能用来做目录名: {}", "Invalid version, cannot be used as a directory name: {}"),
    ("自管版本 {}", "Managed version {}"),
    ("找不到该版本的 dsh 入口。请先在「版本」页把 {} 装给这个实例。", "No dsh entry for that version. Install {} for this instance from the Versions page first."),
    ("被信号结束", "terminated by a signal"),
    // —— 0.3.1 界面重构：侧栏 = 实例列表 + 底部设置；右侧 = 该实例的控制台 ——
    ("设置", "Settings"),
    ("另起一个独立的 DSH", "Spin up another independent DSH"),
    ("实例（{}）", "Instances ({})"),
    ("概览", "Overview"),
    ("实例配置", "Instance settings"),
    ("{}   profile {}   版本 {}", "{}   profile {}   version {}"),
    ("服务地址 {}", "URL {}"),
    ("DSH 主目录", "DSH home"),
    ("删除这个实例", "Delete this instance"),
    ("会先关掉它，只结束本启动器拉起的那棵树", "Stops it first; only the tree this launcher started"),
    ("还没有实例。用左侧栏的「＋ 新建实例」加一个。", "No instances yet. Add one with “＋ New instance” in the sidebar."),
    // —— 版本只在「版本」分段里选 ——
    ("「{}」用哪一份", "Which build does “{}” use"),
    // —— 自建实例只用自管版本 ——
    ("该实例在用", "in use by this instance"),
    ("全局安装在用", "used by the global install"),
    ("重新装", "Reinstall"),
    ("正在装 {} 到自管目录…", "Installing {} into the launcher's store…"),
    ("正在装 {} …", "Installing {}…"),
    ("「{}」还没选版本：请在「版本」里装一个给它用", "“{}” has no version yet — install one for it in the Versions tab"),
    ("让「{}」改用 {}", "Make “{}” use {}"),
    ("把 {} 装到自管目录并让「{}」用它（不碰全局安装）", "Install {} into the launcher's store and make “{}” use it (leaves the global install alone)"),
    // —— 全局实例与自建实例的版本页分开 ——
    ("全局版本", "Global version"),
    ("全局安装现在用的是", "The global install currently uses"),
    ("已装到自管目录", "In the launcher's store"),
    ("还没有可用版本", "No usable version yet"),
    ("安装新版本", "Install a new version"),
    ("切换到哪个全局版本", "Which global version to switch to"),
    ("把全局安装换成 {}（{} 会跟着变）", "Replace the global install with {} ({} follows)"),
    ("选择要安装的全局版本", "Choose a version to install globally"),
    ("全局安装 DSH {}", "Install DSH {} globally"),
    ("注意：有 DSH 正在运行（由本启动器启动）。切换版本会覆盖全局安装里的文件，Windows 上可能因文件占用失败——建议先关掉它。", "Note: a DSH is running (started by this launcher). Switching versions overwrites files in the global install and may fail on Windows because they are in use — stop it first."),
    ("使用", "Use"),
    ("已改用自管版本 {}", "Now using managed version {}"),
    // —— 删实例 = 连它的数据与自装版本一起删 ——
    ("删除实例「{}」？会一并删掉 {}（它的 DSH 主目录与它自己装的 DSH 版本），不可撤销。{}", "Delete instance “{}”? This also deletes {} (its DSH home and the DSH versions it installed itself). This cannot be undone.{}"),
    (" 它还有 {} 个子实例，会一并删除。", " It also has {} child instance(s); they will be deleted too."),
    ("父实例", "Parent instance"),
    ("临时", "temporary"),
    ("实例名不能为空、最长 40 个字符、不能含控制字符", "Instance name must be 1-40 characters and contain no control characters"),
    ("实例名「{}」已被占用", "Instance name “{}” is already taken"),
    ("端口 {} 已被其它实例占用", "Port {} is already used by another instance"),
    ("端口必须是 1024~65535 的整数", "Port must be an integer between 1024 and 65535"),
    ("实例总数已达上限 {}：先删掉不再用的实例", "Instance limit reached ({}); delete unused instances first"),
    ("这个实例还没选版本：先装/选一个版本再启动", "This instance has no version yet: install/pick one before starting"),
    ("版本 {} 还没装到这个实例的自管目录", "Version {} is not installed in this instance's own store"),
    ("实例没在运行：先 start", "The instance is not running: start it first"),
    ("实例名不能为空", "Instance name cannot be empty"),
    ("实例名最长 40 个字符", "Instance name is limited to 40 characters"),
    ("实例名不能包含控制字符或换行", "Instance name cannot contain control characters or newlines"),
    ("实例名已被占用", "Instance name is already taken"),
    ("实例名不能使用 global 或 instN 形式（会与实例 id 混淆）", "Instance name cannot be “global” or “instN” (it would be confused with an instance id)"),
    ("设置保存失败：{}", "Failed to save settings: {}"),
    ("端口必须 >= 1024", "Port must be >= 1024"),
    ("端口已被占用", "Port is already in use"),
    ("已删除实例 {}（含它的 DSH 主目录与已装版本）", "Deleted instance {} (including its DSH home and installed versions)"),
    ("没能删掉 {} 的目录，实例保留：{}", "Could not delete {}'s directory; the instance was kept: {}"),
    ("实例自带版本 {}", "Instance-local version {}"),
    // —— 卸载版本 ——
    ("正在卸载全局安装…", "Uninstalling the global install…"),
    ("卸载全局安装失败", "Failed to uninstall the global install"),
    ("卸载全局安装：卸载后全局实例、命令行 dsh 与自检都没得跑，直到重新装一个", "Uninstall the global install: afterwards the global instance, the dsh CLI and self-test have nothing to run until you install one again"),
    ("卸载全局安装（当前 {}）？卸载后全局实例、命令行 dsh 与自检都没得跑，直到重新装一个；自建实例各自的版本不受影响。", "Uninstall the global install (currently {})? Afterwards the global instance, the dsh CLI and self-test have nothing to run until you install one again; self-created instances keep their own versions."),
    ("已卸载全局安装（原版本 {}）", "Uninstalled the global install (was {})"),
    ("已卸载全局安装", "Uninstalled the global install"),
    ("正在卸载全局安装 {} …", "Uninstalling the global install {} …"),
    ("卸载失败（npm 退出码 {}）。\n可尝试在终端手动执行：\n  npm uninstall -g {}", "Uninstall failed (npm exit code {}).\nYou can run it manually:\n  npm uninstall -g {}"),
    ("卸载命令成功了，但启动器仍能解析到 dsh 入口——你的 PATH 上可能还有另一份安装，请手动确认。", "The uninstall command succeeded, but the launcher still resolves a dsh entry — there may be another install on your PATH; please check manually."),
    ("把这个版本从「{}」删掉（约几百 MB），不碰它的 DSH 主目录、也不碰别的实例", "Delete this version from “{}” (a few hundred MB); its DSH home and the other instances are untouched"),
    ("把 {} 从「{}」卸载？只删这一份（约几百 MB），不碰它的 DSH 主目录、也不影响别的实例。", "Uninstall {} from “{}”? Only this copy is deleted (a few hundred MB); its DSH home and the other instances are unaffected."),
    ("已把 {} 从「{}」卸载", "Uninstalled {} from “{}”"),
    ("卸载 {} 失败：{}", "Failed to uninstall {}: {}"),
    ("删不掉 {}：{}\n（若这个版本正在运行，请先关闭该实例）", "Could not delete {}: {}\n(if this version is running, stop that instance first)"),
    // —— 通用 ——
    ("中文字体: {}", "CJK font: {}"),
    ("未找到系统中文字体，中文可能显示为方块", "No system CJK font found; Chinese text may render as boxes"),
    ("未知", "unknown"),
    ("已更新：\n  {}\n", "Updated:\n  {}\n"),
    ("失败：\n  {}\n", "Failed:\n  {}\n"),
    ("自动更新：{} 个成功、{} 个失败", "Auto-update: {} succeeded, {} failed"),
    ("正在把 {} 更新到最新版…", "Updating {} to the latest version…"),
    ("（实际装到 {}，npm 的 latest 是 {}）", " (installed {}, npm latest is {})"),
    ("（目标 {}）", " (target {})"),
    ("{} 已更新到最新版{}", "{} updated to the latest version{}"),
    ("更新 {} 失败", "Failed to update {}"),
    ("取消", "Cancel"),
    ("已在系统浏览器中新开一个 Web UI", "Opened a new Web UI tab in your browser"),
    ("正在启动 DeepSeek Harness…", "Starting DeepSeek Harness…"),
    ("已关闭 DeepSeek Harness", "DeepSeek Harness stopped"),
    ("已在系统浏览器中打开 Web UI", "Opened the Web UI in your browser"),
    ("全局安装已是 {}", "Global install is now {}"),
    ("{}\n\n已执行: npm i -g {}", "{}\n\nRan: npm i -g {}"),
    ("切换 {} 失败", "Failed to switch to {}"),
    ("已安装 {}", "Installed {}"),
    ("安装 {} 失败", "Failed to install {}"),
    ("正在卸载 {} …", "Uninstalling {} …"),
    ("已卸载 {}", "Uninstalled {}"),
    ("卸载 {} 失败", "Failed to uninstall {}"),
    ("{} 已{}", "{} {}"),
    ("已启用", "enabled"),
    ("已禁用", "disabled"),
    ("启用", "Enable"),
    ("禁用", "Disable"),
    ("版本列表获取失败：{}", "Failed to fetch the version list: {}"),
    ("DSH 已退出（退出码 {}）", "DSH exited (code {})"),
    ("DeepSeek Harness 已启动", "DeepSeek Harness is running"),
    ("DSH 启动失败（退出码 {}）。\n最近输出：\n{}", "DSH failed to start (exit code {}).\nRecent output:\n{}"),
    ("（无）", "(none)"),
    ("DSH 启动失败", "DSH failed to start"),
    ("DSH 在 180 秒内未就绪", "DSH was not ready within 180 seconds"),
    ("DSH 启动超时", "DSH startup timed out"),
    ("DeepSeek Harness 启动器", "DeepSeek Harness launcher"),
    ("运行中", "Running"),
    ("启动中…", "Starting…"),
    ("未启动", "Stopped"),
    ("启动失败", "Start failed"),
    ("控制台", "Console"),
    ("版本", "Versions"),
    ("启动或关闭 DeepSeek Harness，界面在系统默认浏览器中打开", "Start or stop DeepSeek Harness; its UI opens in your default browser"),
    ("DeepSeek Harness 正在运行", "DeepSeek Harness is running"),
    ("DeepSeek Harness 未启动", "DeepSeek Harness is not running"),
    ("已运行 {}", "Up {}"),
    ("地址  {}      端口 {}      profile {}", "Host  {}      Port {}      profile {}"),
    ("▶  启动 DeepSeek Harness", "▶  Start DeepSeek Harness"),
    ("■  关闭 DeepSeek Harness", "■  Stop DeepSeek Harness"),
    ("🌐  在浏览器中打开 Web UI", "🌐  Open Web UI in browser"),
    ("注意：当前 DSH 不是本启动器启动的，为避免误杀，启动器不会结束它（也不会随启动器退出而被关闭）。", "Note: this DSH was not started by this launcher; to avoid killing the wrong process the launcher will not stop it (nor is it stopped when the launcher exits)."),
    ("运行日志", "Runtime log"),
    ("最近操作输出", "Last operation output"),
    ("版本管理", "Version management"),
    ("刷新", "Refresh"),
    ("刷新中…", "Refreshing…"),
    ("正在刷新版本列表…", "Refreshing the version list…"),
    ("版本列表已更新（共 {} 个版本）", "Version list updated ({} versions)"),
    ("刷新完成，版本列表无变化（共 {} 个版本）", "Refresh complete; version list unchanged ({} versions)"),
    ("版本列表刷新失败，点「刷新」重试", "Version list refresh failed — click Refresh to retry"),
    ("点上方「刷新」重试", "Click “Refresh” above to retry"),
    ("npm registry 没有返回任何版本", "The npm registry returned no versions"),
    ("源码仓库", "Source repo"),
    ("DSH Launch Console 启动失败: {}", "DSH Launch Console failed to start: {}"),
    ("依赖", "dep"),
    ("bundle 层", "bundle"),
    ("pnpm 存储", "pnpm store"),
    ("兜底目录", "fallback dir"),
    ("共享目录", "shared dir"),
    ("dsh 自带", "dsh built-in"),
    ("在 profile 的 dsh.profile.bundles 里，会被加载进 boot graph", "Listed in the profile's dsh.profile.bundles; loaded into the boot graph"),
    ("文件实际存在于 profile 的 node_modules（可能没写进 package.json）", "Files exist in the profile's node_modules (may not be listed in package.json)"),
    ("位于 pnpm 虚拟存储 .pnpm 里", "Lives in the pnpm virtual store (.pnpm)"),
    ("DSH 的模块兜底目录 .dsh-module-fallback/node_modules", "DSH's module fallback dir .dsh-module-fallback/node_modules"),
    ("<DSH_HOME>/profiles/node_modules 共享目录（多个 profile 共用）", "<DSH_HOME>/profiles/node_modules, shared by every profile"),
    ("磁盘上没找到这个包（可能已被删除，或没装到这个 profile）", "Package not found on disk (removed, or not installed into this profile)"),
    ("平台层：随 profile 的 bundles 加载，不在这里单独启停", "Platform layer: loads with the profile bundles; not toggled here"),
    // —— 未登记残留 / 清理 ——
    ("未登记（DSH 不会加载）", "Unregistered (DSH will not load it)"),
    ("未登记：只在磁盘上，DSH 不会加载它（可以清理残留）", "Not registered: only on disk; DSH will not load it (residue can be cleaned up)"),
    ("只在磁盘上扫到，profile 的 package.json / dsh.profile.bundles 里没有登记；DSH 不会加载它，可以清理残留", "Only found on disk; not declared in the profile package.json / dsh.profile.bundles, so DSH will not load it. The residue can be cleaned up."),
    ("清理残留", "Clean up residue"),
    ("删掉它在 profile 里的链接/目录（符号链接只删链接本身）并清理 cordis.patch.yml 里的悬空条目", "Remove its link/directory inside the profile (a symlink is removed without touching its target) and clean up dangling cordis.patch.yml entries"),
    ("profile 里的残留目录", "the residue inside the profile"),
    ("清理", "Clean up"),
    ("正在清理 {} 的残留…", "Cleaning up residue of {}…"),
    ("已清理 {} 的残留", "Cleaned up residue of {}"),
    ("清理 {} 的残留失败", "Failed to clean up residue of {}"),
    ("没有找到 {} 在 profile 里的残留（可能已经被删掉了）", "No residue of {} found in the profile (it may already be gone)"),
    ("包名不合法，拒绝清理：{}", "Invalid package name; refusing to clean up: {}"),
    ("拒绝删除 profile 之外的路径：{}", "Refusing to delete a path outside the profile: {}"),
    ("读取 {} 失败：{}", "Failed to read {}: {}"),
    ("删除链接 {} 失败：{}", "Failed to remove link {}: {}"),
    ("删除目录 {} 失败：{}", "Failed to remove directory {}: {}"),
    ("删除文件 {} 失败：{}", "Failed to remove file {}: {}"),
    ("清理后的 cordis.patch.yml 顶层不是数组，已放弃写入", "The cleaned cordis.patch.yml is not a top-level array; nothing was written"),
    ("清理后的 cordis.patch.yml 结构异常（行「{}」既不是顶层条目也不是缩进字段），已放弃写入", "The cleaned cordis.patch.yml has an unexpected structure (line “{}” is neither a top-level item nor an indented field); nothing was written"),
    ("已清理 {} 的 {} 处残留：\n", "Cleaned up {}: {} residue item(s)\n"),
    ("  · {}（符号链接/目录联接，只删链接本身，没动它指向的目标）\n", "  · {} (symlink/directory junction: only the link was removed, its target was untouched)\n"),
    ("  · {}\n", "  · {}\n"),
    ("  · cordis.patch.yml 里 {} 条指向它的条目已删除（原文件备份为 .bak）\n", "  · {} cordis.patch.yml entr(ies) pointing at it removed (original backed up as .bak)\n"),
    ("profile 目录不存在：{}", "Profile directory does not exist: {}"),
    ("读不到或解析不了 {}", "Cannot read or parse {}"),
    ("未解析到全局 dsh 安装，无法区分平台自带层", "Global dsh install not resolved; cannot tell platform layers apart"),
    ("该文件用的是流式数组写法（如 [{...}]），启动器不会自动改写以免破坏配置；请先把它改成块序列（每行 `- id: ...`）再试。", "This file uses flow-style arrays (e.g. [{...}]); the launcher will not rewrite it, to avoid corrupting your config.\nConvert it to a block sequence (one `- id: ...` per line) and try again."),
    ("{}：registry 里没有 latest 标签", "{}: no latest tag in the registry"),
    ("{}：查不到最新版本（{}）", "{}: cannot look up the latest version ({})"),
    ("卸载失败：\n{}", "Uninstall failed:\n{}"),
    ("{} 还是空的，没有可清除的条目", "{} is empty; nothing to remove"),
    ("写入 {} 失败: {}", "Failed to write {}: {}"),
    ("创建目录失败: {}", "Failed to create directory: {}"),
    ("无法访问 npm registry: {}", "Cannot reach the npm registry: {}"),
    ("npm registry 返回内容无法解析: {}", "Cannot parse the npm registry response: {}"),
    ("未找到 npm。DSH 是 Node 应用，请先安装 Node.js（自带 npm）。", "npm not found. DSH is a Node application; install Node.js first (npm comes with it)."),
    ("执行 npm 失败: {}", "Failed to run npm: {}"),
    ("安装失败（npm 退出码 {}）。\n可尝试在终端手动执行：\n  npm i -g {}", "Install failed (npm exit code {}).\nTry running it manually:\n  npm i -g {}"),
    ("全局安装现在是 {}（{}）", "The global install is now {} ({})"),
    ("提示：npm 报告的版本是 {}，与请求的 {} 不一致，请确认全局前缀与 registry", "Note: npm reports version {}, which differs from the requested {}; check the global prefix and the registry"),
    ("安装完成，但启动器仍解析不到全局入口，请检查 npm 全局前缀：\n{}", "Install finished, but the launcher still cannot resolve the global entry; check the npm global prefix:\n{}"),
    ("未找到 Node.js。请先安装 Node.js（https://nodejs.org，建议 ≥ 18）。", "Node.js not found. Install it first (https://nodejs.org, ≥ 18 recommended)."),
    ("全局安装 {}", "Global install {}"),
    ("未找到 DeepSeek Harness 的全局安装。\n已检查：\n  {}\n\n请在「版本」页选一个版本点「安装」，等价于：\n  npm i -g {}@<版本>", "No global DeepSeek Harness install found.\nChecked:\n  {}\n\nPick a version on the Versions page and click Install, which runs:\n  npm i -g {}@<version>"),
    ("未找到 dsh。请在「版本」页安装一个 DSH 版本（全局安装 @deepseek-ai/dsh）。", "dsh not found. Install a DSH version from the Versions page (a global install of @deepseek-ai/dsh)."),
    ("无法写入服务日志 {}: {}", "Cannot write the service log {}: {}"),
    ("日志句柄复制失败: {}", "Failed to duplicate the log handle: {}"),
    ("启动 DSH 失败（{}）: {}", "Failed to start DSH ({}): {}"),
    ("打开浏览器失败: {}", "Failed to open the browser: {}"),
    ("DSH 尚未运行（{}:{} 无法连接）。请先点击「启动 DeepSeek Harness」。", "DSH is not running (cannot connect to {}:{}). Click \"Start DeepSeek Harness\" first."),
    ("执行 {} 失败: {}", "Failed to run {}: {}"),
    ("隐藏主窗口", "Hide window"),
    ("显示主窗口", "Show window"),
    ("启动 DeepSeek Harness", "Start DeepSeek Harness"),
    ("关闭 DeepSeek Harness", "Stop DeepSeek Harness"),
    ("在浏览器打开 Web UI", "Open Web UI in browser"),
    ("退出（同时关闭 DSH）", "Quit (also stops DSH)"),
    ("直接关闭启动器", "Close the launcher"),
    ("全局安装", "Global install"),
    ("（未检测到）", "(not detected)"),
    ("还没检测到全局安装。可以在下面选一个版本点「安装」，或手动执行 npm i -g @deepseek-ai/dsh。", "No global install detected yet. Pick a version below and click Install, or run npm i -g @deepseek-ai/dsh."),
    ("注意：DSH 正在运行（由本启动器启动）。切换版本会覆盖全局安装里的文件，Windows 上可能因文件占用失败——建议先在「控制台」关闭它。", "Note: DSH is running (started by this launcher). Switching versions overwrites files in the global install and may fail on Windows because they are in use — stop it from the Console page first."),
    ("可选版本", "Available versions"),
    ("正在把全局安装切换为 {} …", "Switching the global install to {} …"),
    ("正在获取版本列表…", "Fetching the version list…"),
    ("使用中", "In use"),
    ("切换", "Switch"),
    ("安装", "Install"),
    ("刚刚", "just now"),
    ("{} 秒前", "{}s ago"),
    ("尚未扫描", "not scanned yet"),
    ("（没有可查的目录）", "(no directories to search)"),
    ("在浏览器打开 {} 的项目仓库：\n{}", "Open the project repository for {} in your browser:\n{}"),
    ("扫描提示（{}）", "Scan notes ({})"),
    ("还没有其它实例", "No other instances yet"),
    ("风格", "Theme"),
    ("浅色", "Light"),
    ("深色", "Dark"),
    ("服务地址", "Service URL"),
    ("应用", "Apply"),
    ("DSH Web UI 的地址，host/port 同时用于启动参数与端口探测。", "DSH Web UI address; host/port are also used as launch args and for port probing."),
    ("profile 名", "profile name"),
    ("自定义", "Custom"),
    ("profile 不能为空，将按 web 处理。", "profile cannot be empty; it will be treated as web."),
    ("关闭按钮行为", "Close button behavior"),
    ("最小化到系统托盘（后台继续运行）", "Minimize to the system tray (keep running)"),
    ("直接关闭（点 × 即刻退出）", "Close directly (× exits immediately)"),
    ("当前平台不支持系统托盘，关闭按钮将直接退出。", "This platform has no system tray, so the close button exits directly."),
    ("启动 DSH 后自动在浏览器打开 Web UI", "Open the Web UI in the browser after starting DSH"),
    ("自动更新：检查到新版本就直接更新到最新版", "Auto-update: install the latest version as soon as one is found"),
    ("设置已保存", "Settings saved"),
    ("把 {} 更新到最新版 {}？", "Update {} to the latest version, {}?"),
    ("把 {} 更新到最新版？", "Update {} to the latest version?"),
    ("确认更新", "Confirm update"),
    ("已装版本 → npm 上的最新版本", "installed version → latest on npm"),
    ("把这个条目从 profile 的 cordis.patch.yml 里删掉", "Remove this entry from the profile's cordis.patch.yml"),
    ("卸载", "Uninstall"),
    ("更新到 {}", "Update to {}"),
    ("读不到已装版本，无法判断是否有新版", "Installed version unreadable; cannot tell whether a newer release exists"),
    ("已是最新，或这个包不是从 npm 装的（GitHub / 本地路径）——查不到新版", "Already latest, or this package is not from npm (GitHub / local path) — no newer version found"),
    ("更新 {}", "Update {}"),
    ("更新", "Update"),
    ("仓库", "Repo"),
    ("{} 小时 {} 分", "{}h {}m"),
    ("{} 分 {} 秒", "{}m {}s"),
    ("{} 秒", "{}s"),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switching_language_flips_back_and_forth() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        set(Lang::Zh);
        assert!(is_zh());
        assert_eq!(lookup("控制台"), "控制台");
        set(Lang::En);
        assert!(is_en());
        assert_eq!(lookup("控制台"), "Console");
        // 表里没有的 key 回落原文，界面不会出现空白
        assert_eq!(lookup("这句没翻译"), "这句没翻译");
        set(Lang::Zh);
        assert!(is_zh());
    }

    #[test]
    fn fill_replaces_placeholders_in_order() {
        let args = vec!["1.2.3".to_string(), "dshmarket".to_string()];
        assert_eq!(fill("{} -> {}", &args), "1.2.3 -> dshmarket");
        // 参数多于占位符时多余的丢掉，少了就留空
        assert_eq!(fill("{} done", &args), "1.2.3 done");
        assert_eq!(fill("{} and {}", &["a".to_string()]), "a and ");
    }

    #[test]
    fn entries_have_no_duplicates_or_empty_values() {
        let mut seen = std::collections::HashSet::new();
        for (zh, en) in ENTRIES {
            assert!(!zh.is_empty() && !en.is_empty(), "空条目: {:?}", zh);
            assert!(seen.insert(*zh), "重复的中文 key: {:?}", zh);
            // 占位符个数必须一致，否则英文界面会少填/多填参数
            assert_eq!(
                zh.matches("{}").count(),
                en.matches("{}").count(),
                "占位符数量不一致: {:?} / {:?}",
                zh,
                en
            );
        }
    }

    #[test]
    fn multiline_messages_use_real_newlines() {
        for (zh, en) in ENTRIES {
            assert!(!zh.contains(r"\n") && !en.contains(r"\n"), "{zh:?}");
        }
        let key = "DSH 启动失败（退出码 {}）。\n最近输出：\n{}";
        assert_eq!(fill(table()[key], &["1".into(), "log".into()]), "DSH failed to start (exit code 1).\nRecent output:\nlog");
    }

    #[test]
    fn labels_are_self_named() {
        assert_eq!(Lang::Zh.label(), "中文");
        assert_eq!(Lang::En.label(), "English");
    }

    #[test]
    fn version_refresh_messages_have_english_translations() {
        let _g = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
        let previous = if is_en() { Lang::En } else { Lang::Zh };
        set(Lang::En);
        for key in [
            "刷新中…",
            "正在刷新版本列表…",
            "版本列表已更新（共 {} 个版本）",
            "刷新完成，版本列表无变化（共 {} 个版本）",
            "版本列表刷新失败，点「刷新」重试",
            "点上方「刷新」重试",
            "npm registry 没有返回任何版本",
        ] {
            assert_ne!(lookup(key), key, "缺少英文译文: {key}");
        }
        set(previous);
    }
}
