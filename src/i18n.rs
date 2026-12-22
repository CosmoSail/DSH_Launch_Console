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
/// 同一 package 的二进制测试（app.rs）也会用，所以不做 `cfg(test)` 门控。
pub static TEST_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// RAII 语言隔离：拿测试锁、切换到指定语言，Drop 时恢复原语言（panic 也恢复）。
#[cfg(test)]
pub(crate) struct TestLanguageGuard {
    _guard: std::sync::MutexGuard<'static, ()>,
    previous: Lang,
}

#[cfg(test)]
impl Drop for TestLanguageGuard {
    fn drop(&mut self) {
        set(self.previous);
    }
}

/// 需要断言本地化文案的单元测试入口：串行化全局语言并给出确定语言。
#[cfg(test)]
pub(crate) fn test_language(lang: Lang) -> TestLanguageGuard {
    let guard = TEST_GUARD.lock().unwrap_or_else(|e| e.into_inner());
    let previous = if is_en() { Lang::En } else { Lang::Zh };
    set(lang);
    TestLanguageGuard { _guard: guard, previous }
}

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
    ("未启用", "Disabled"),
    ("正在检测", "Checking"),
    ("等待连接", "Waiting for connection"),
    ("已连接", "Connected"),
    ("需要修复", "Repair needed"),
    ("自动维护", "Automatic maintenance"),
    ("检查连接", "Check connection"),
    ("修复注册…", "Repair registration…"),
    ("将登记的启动器路径切换为当前程序（{} → {}），保留现有权限。确认切换？", "Switch the registered launcher path to the current program ({} → {}) without changing permissions?"),
    ("确认使用当前程序", "Confirm switch to this program"),
    ("{} · {} 的 MCP 注册需要处理", "MCP registration needs attention: {} · {}"),
    ("查看配置", "View configuration"),
    ("全部", "All"),
    ("DSH 服务", "DSH service"),
    ("启动器", "Launcher"),
    ("MCP 集成", "MCP integration"),
    ("普通", "Info"),
    ("进行中", "In progress"),
    ("成功", "Success"),
    ("警告", "Warning"),
    ("失败", "Error"),
    ("已隐藏敏感日志行", "Sensitive log line hidden"),
    ("实例已停止", "Instance stopped"),
    ("实例已就绪", "Instance ready"),
    ("正在启动实例", "Starting instance"),
    (" · 下一步：{}", " · Next: {}"),
    ("UTC · 无时间戳的服务日志显示读取时间", "UTC · Service lines without timestamps use the time read"),
    ("人工检查 Bundle 与 Profile 中的受管条目", "Manually inspect the managed entry in the Bundle and profile"),
    ("人工检查 Bundle 与注册记录", "Manually inspect the Bundle and registration record"),
    ("仅看到 MCP 握手；等待宿主实际调用只读 status", "Only an MCP handshake was seen; waiting for the host to actually call read-only status"),
    ("仅看到直接探测 status；等待目标宿主实际调用", "Only a direct status probe was seen; waiting for the target host to call it"),
    ("保存检查结果失败：{}", "Failed to save the check result: {}"),
    ("保存自动维护开关失败：{}", "Failed to save the automatic maintenance switch: {}"),
    ("保留数据删除：注册档案已停用，不再自动维护", "Data kept on delete: the registration record is disabled and no longer maintained automatically"),
    ("保留现场；请查看实例 MCP 配置或运行日志后人工处理", "The current state was preserved; inspect the instance's MCP settings or run log and handle it manually"),
    ("修复后保存注册记录失败：{}；已尝试恢复原受管 Bundle，请人工复核", "Failed to save the registration record after repair: {}; attempted to restore the original managed Bundle, review manually"),
    ("修复后宿主实际配置与预期/原状都不一致（可能被第三方改动）；未回滚，保留现场，请人工检查", "After repair the host's actual configuration matches neither the expected nor the original state (it may have been changed by a third party); nothing was rolled back and the current state was preserved, check manually"),
    ("修复后无法读取宿主实际配置；未回滚，保留现场，请人工检查", "Could not read the host's actual configuration after repair; nothing was rolled back and the current state was preserved, check manually"),
    ("修复回滚后复核不一致；保留现场，请人工检查", "Verification failed after rollback; the current state was preserved, check manually"),
    ("修复未生效且恢复原受管字段失败（{}）；保留现场，请人工检查", "Repair did not take effect and restoring the original managed fields failed ({}); the current state was preserved, check manually"),
    ("修复未生效；已查询并恢复原受管字段，未改变注册记录", "Repair did not take effect; the actual state was checked and the original managed fields were restored. The registration record is unchanged"),
    ("修复超时，但复核配置已更新成功；请让旧进程重连或下次启动后再验证连接", "Repair timed out, but the updated configuration was verified; reconnect the old process or verify the connection after the next start"),
    ("修复超时；已查询实际状态并回滚本次受管字段修改，未改变注册记录", "Repair timed out; the actual state was checked and this managed-field change was rolled back. The registration record is unchanged"),
    ("写入修复后的 Bundle 失败（{}）；已尝试恢复原受管字段", "Failed to write the repaired Bundle ({}); attempted to restore the original managed fields"),
    ("发现没有归属记录的注册或 Bundle 残留；不推断所有权", "Found registration or Bundle remnants without an ownership record; ownership is not inferred"),
    ("受管字段摘要与归属记录不一致；不自动覆盖", "The managed-field digest differs from the ownership record; no automatic overwrite"),
    ("受管条目与受管服务名不匹配或存在同名异主；不自动处理", "The managed entry and managed server name do not match, or a same-name foreign entry exists; no automatic handling"),
    ("受管条目包含未知或额外的配置字段；不自动处理", "The managed entry contains unknown or extra configuration fields; no automatic handling"),
    ("受管条目已从组合配置消失；不自动恢复，请重新注册或解除注册", "The managed entry disappeared from the composed configuration; it will not be restored automatically. Register again or unregister"),
    ("受管条目已被禁用；不自动恢复，请重新启用或重新注册", "The managed entry has been disabled; it will not be restored automatically. Re-enable it or register again"),
    ("受管条目指向的客户端插件不是已验证版本；不自动处理", "The managed entry points to an unverified client plugin; no automatic handling"),
    ("受管条目缺少必要的传输或程序字段；不自动处理", "The managed entry is missing the required transport or program fields; no automatic handling"),
    ("只看到过期回执；等待本次宿主重新调用只读 status", "Only a stale receipt was seen; waiting for the current host to call read-only status again"),
    ("启动器已升级（{} → {}）；受管配置格式兼容，未重写，旧进程请重连或下次启动生效", "Launcher upgraded ({} → {}); the managed configuration format is compatible and was not rewritten. Reconnect the old process or restart to apply"),
    ("启动器路径已变化且旧程序已不存在；可在授权后修复注册", "The launcher path changed and the old program no longer exists; registration can be repaired after authorization"),
    ("启动器路径需要修复；当前模式未授权自动维护", "The launcher path needs repair; automatic maintenance is not authorized in the current mode"),
    ("在目标宿主中实际成功调用一次只读 status 完成连接验证", "Successfully call read-only status from the target host once to verify the connection"),
    ("宿主当前实际配置与上次成功维护不一致；保留用户配置，不自动覆盖", "The host's current actual configuration differs from the last successful maintenance; user configuration is preserved and not overwritten"),
    ("宿主未运行；等待连接", "The host is not running; waiting for a connection"),
    ("宿主运行中；等待宿主实际调用只读 status", "The host is running; waiting for the host to actually call read-only status"),
    ("宿主运行标识无效", "Invalid host run identifier"),
    ("尚未注册受管 MCP，无法设置自动维护", "Managed MCP is not registered; automatic maintenance cannot be set"),
    ("已修复启动器路径；权限模式未变，旧进程请重连或下次启动后验证连接", "The launcher path was repaired; the authorization mode is unchanged. Reconnect the old process or verify the connection after the next start"),
    ("已关闭自动维护；仍会检查并提示，不会自动写入", "Automatic maintenance turned off; checks and prompts still run, but nothing is written automatically"),
    ("已开启自动维护：仅在可证明归属且不扩大权限时修复受支持的路径变化", "Automatic maintenance turned on: supported path changes are repaired only when ownership is provable and permissions are not expanded"),
    ("序列化宿主运行状态失败：{}", "Failed to serialize the host run state: {}"),
    ("序列化维护事件失败：{}", "Failed to serialize maintenance events: {}"),
    ("当前程序/授权生成的受管配置与上次成功维护不一致；不自动覆盖", "The managed configuration generated from the current program/authorization differs from the last successful maintenance; no automatic overwrite"),
    ("无法启动 DSH 读取宿主实际配置：{}", "Could not start DSH to read the host's actual configuration: {}"),
    ("无法启动维护修复任务", "Could not start the maintenance repair task"),
    ("无法启动维护检查任务", "Could not start the maintenance check task"),
    ("旧启动器路径暂时无法访问；自动维护不会擅自切换，请确认后再修复", "The old launcher path is temporarily inaccessible; automatic maintenance will not switch it without confirmation. Confirm before repairing"),
    ("旧启动器路径暂时无法访问；请确认后再修复注册", "The old launcher path is temporarily inaccessible; confirm before repairing the registration"),
    ("未启用受管 MCP 注册", "Managed MCP registration is not enabled"),
    ("本次宿主已实际成功调用只读 status，连接已验证", "The current host actually called read-only status successfully; the connection is verified"),
    ("查看实例 MCP 配置或运行日志，确认差异后再处理", "Check the instance's MCP settings or run log, then handle the differences"),
    ("查看实例 MCP 配置，确认后手动重新注册", "Check the instance's MCP settings and manually register again after confirming"),
    ("检测到两份启动器程序并存；自动维护不会擅自切换，请确认后再修复", "Two launcher programs were found; automatic maintenance will not switch without confirmation. Confirm before repairing"),
    ("检测到两份启动器程序并存；请确认使用当前程序后再修复注册", "Two launcher programs were found; confirm using the current program before repairing the registration"),
    ("正在检测注册连接…", "Checking the registration connection…"),
    ("注册档案已停用（保留数据删除）", "The registration record is disabled (data kept on delete)"),
    ("注册档案已停用（保留数据删除）；请先解除注册后再重新授权", "The registration record is disabled (data kept on delete); unregister before authorizing again"),
    ("注册档案已停用，无法设置自动维护", "The registration record is disabled; automatic maintenance cannot be set"),
    ("确认目标 DSH 与 Profile 能正常读取组合配置后再试", "Confirm the target DSH and profile can read the composed configuration, then retry"),
    ("稍后重试检查；不要在超时后盲目重复写入", "Retry the check later; do not repeat writes blindly after a timeout"),
    ("稍后重试；不要重复提交写入", "Retry later; do not submit the write again"),
    ("组合配置中出现重复的受管条目或服务名；不自动处理", "Duplicate managed entries or server names appear in the composed configuration; no automatic handling"),
    ("自动维护已关闭（未改动）", "Automatic maintenance is already off (unchanged)"),
    ("自动维护已开启（未改动）", "Automatic maintenance is already on (unchanged)"),
    ("请人工核实并清理，或显式解除后重新注册", "Verify and clean up manually, or explicitly unregister and register again"),
    ("读取宿主实际配置失败（退出码 {}）", "Failed to read the host's actual configuration (exit code {})"),
    ("读取宿主实际配置失败（退出码 {}）：{}", "Failed to read the host's actual configuration (exit code {}): {}"),
    ("读取宿主实际配置超时", "Timed out reading the host's actual configuration"),
    ("读取宿主实际配置超时：{}", "Timed out reading the host's actual configuration: {}"),
    ("运行“修复注册”，必要时先确认使用当前启动器", "Run Repair registration, confirming use of the current launcher if needed"),
    ("配置一致，无需修复", "Configuration is consistent; no repair needed"),
    ("配置已变化，较早的检查结果已丢弃", "Configuration changed; the earlier check result was discarded"),
    ("修复后复核 Profile/Bundle 未通过（{}）；已尝试恢复原受管字段", "Post-repair verification of the profile/Bundle failed ({}); attempted to restore the original managed fields"),
    ("新建独立实例", "New independent instance"),
    ("使用全局安装", "Global installation"),
    ("创建实例", "Create instance"),
    ("实例未能保存，未启用自动注册。请检查数据目录。", "Could not save the instance. Auto-registration is off. Check the data directory."),
    ("自动注册未完成，不会自动重试：{}", "Auto-registration failed. No automatic retries: {}"),
    // Manual MCP registration and the integration backend's diagnostics.
    ("MCP 注册", "MCP registration"),
    ("正在完成原配置的操作…", "Finishing the operation for the previous configuration…"),
    ("正在解除注册…", "Unregistering…"),
    ("正在注册…", "Registering…"),
    ("请等待实例配置更新完成。", "Waiting for the instance configuration to update."),
    ("操作超时。请先核实当前配置，不要重复提交。", "Timed out. Verify the configuration before submitting again."),
    ("无法读取注册状态，请重新选择实例。", "Could not read registration status. Reselect this instance."),
    ("暂不可用", "Unavailable"),
    ("配置冲突", "Configuration conflict"),
    ("确认解除注册", "Confirm removal"),
    ("未注册", "Not registered"),
    ("只读", "Read-only"),
    ("允许写入", "Write access"),
    ("注册任务异常结束", "Registration task ended unexpectedly"),
    ("无法解析当前程序路径：{}", "Cannot resolve the launcher path: {}"),
    ("当前程序路径不是绝对路径", "The launcher path is not absolute"),
    ("生成 Bundle 清单失败：{}", "Could not generate the bundle manifest: {}"),
    ("受管配置包含控制字符或换行，无法安全写入", "Cannot save managed settings containing control characters or line breaks"),
    ("无法创建临时输出文件", "Cannot create a temporary output file"),
    ("版本探测超时", "Version check timed out"),
    ("版本探测失败（退出码 {}）", "Version check failed (exit code {})"),
    ("无法解析版本号", "Cannot parse the version number"),
    ("DSH 入口缺少父目录", "The DSH entry point has no parent directory"),
    ("未找到目标 DSH 的版本信息", "Version information for the target DSH installation was not found"),
    ("当前环境不满足注册条件", "This environment does not meet the registration requirements"),
    ("目标 DSH 版本无效或缺失（{}）；只提示、不写入", "The target DSH version is invalid or missing ({}). No changes made."),
    ("无法启动目标 DSH 命令行：{}", "Could not start the target DSH CLI: {}"),
    ("目标 DSH 命令行 --help 探测超时", "Timed out probing the target DSH CLI (--help)"),
    ("目标 DSH 命令行 --help 退出码异常（{}）", "The target DSH CLI exited with an unexpected code during --help ({})"),
    ("目标 DSH 命令行帮助中缺少 plugin / --profile / --dump-config", "The target DSH CLI help is missing plugin / --profile / --dump-config"),
    ("目标 DSH 命令行能力不满足 MCP 注册要求（{}）；只提示、不写入", "The target DSH CLI does not provide the capabilities required for MCP registration ({}). No changes made."),
    ("无法读取 Node 版本", "Cannot read the Node.js version"),
    ("未找到 Node.js；请先安装 Node.js", "Node.js not found. Install Node.js first."),
    ("未找到 pnpm；请安装 pnpm（≥10）并确保在 PATH 中", "pnpm not found. Install pnpm 10 or later and add it to PATH."),
    ("无法读取 pnpm 版本", "Cannot read the pnpm version"),
    ("pnpm 版本 {} 过低（需要 ≥10）；请升级 pnpm", "pnpm {} is too old. Upgrade to pnpm 10 or later."),
    ("目标路径没有父目录", "The target path has no parent directory"),
    ("创建目录失败：{}", "Could not create directory: {}"),
    ("写文件失败：{}", "Could not write file: {}"),
    ("注册记录无法读取：{}", "Cannot read registration record: {}"),
    ("注册记录不是合法 JSON；不覆盖", "The registration record is not valid JSON. It will not be overwritten."),
    ("不支持的注册记录格式版本：{}；不覆盖", "Unsupported registration format version: {}. The record will not be overwritten."),
    ("注册记录字段不完整或类型不对；不覆盖", "Missing or invalid registration fields. The record will not be overwritten."),
    ("注册记录格式版本不匹配；不覆盖", "Registration format mismatch. The record will not be overwritten."),
    ("注册记录条目的格式版本不匹配；不覆盖", "Registration entry format mismatch. The record will not be overwritten."),
    ("注册记录属于其它实例，归属不明；不覆盖", "The record refers to another instance. Ownership is unclear; no overwrite."),
    ("注册记录的 Profile 键不匹配；不覆盖", "Profile key mismatch. The record will not be overwritten."),
    ("删除注册记录失败：{}", "Could not delete the registration record: {}"),
    ("序列化注册记录失败：{}", "Could not serialize the registration record: {}"),
    ("Profile 配置无法读取：{}", "Cannot read profile configuration: {}"),
    ("Profile 配置不是合法 JSON；不覆盖", "Invalid profile JSON. It will not be overwritten."),
    ("读取 Profile 组合配置超时", "Reading the composed profile configuration timed out"),
    ("无法启动 DSH 读取 Profile 组合配置", "Cannot start DSH to read the composed profile configuration"),
    ("读取 Profile 组合配置失败（退出码 {}）", "Could not read the composed profile configuration (exit code {})"),
    ("组合配置中出现重复的受管条目或服务名；不覆盖", "Duplicate managed entry or service name in the composed configuration. No overwrite."),
    ("组合配置中未找到受管条目，复核未通过", "Verification failed: managed entry missing from the composed configuration"),
    ("Profile 中已有同名 MCP 服务或条目（旧条目/手改/重复）；不覆盖", "An MCP service or entry with this name already exists. It will not be overwritten."),
    ("注册记录格式版本不匹配", "Registration format version mismatch"),
    ("注册记录属于其它实例，归属不明", "The record refers to another instance. Ownership is unclear."),
    ("注册记录的 Profile 与当前不一致", "The registered profile differs from the current profile"),
    ("注册记录绑定的 DSH_HOME 与当前实例不一致", "The registered DSH_HOME does not match this instance"),
    ("注册记录的受管标识与当前实例不一致", "Managed registration identifiers do not match this instance"),
    ("注册记录字段不完整", "Incomplete registration record"),
    ("注册记录的传输类型不是 stdio", "The registration does not use stdio"),
    ("注册记录的 DSH 版本无效", "The registered DSH version is invalid"),
    ("注册记录中的程序路径不是绝对路径", "The registered program path is not absolute"),
    ("启动器路径已变化，现有注册指向旧程序；请先解除注册，再重新注册", "The registration points to a previous launcher path. Unregister before registering again."),
    ("注册的 Bundle 清单缺失或无法读取", "The registered bundle manifest is missing or unreadable"),
    ("注册的 Bundle 补丁缺失或无法读取", "The registered bundle patch is missing or unreadable"),
    ("受管 Bundle 源文件被改动或与记录不一致，不自动覆盖", "Managed bundle files have changed or differ from the record. No automatic overwrite."),
    ("受管字段摘要不匹配，不自动覆盖", "Managed field digest mismatch. No automatic overwrite."),
    ("Profile 尚未初始化或配置缺失", "The profile is not initialized or its configuration is missing"),
    ("Profile 中该注册的依赖路径已被修改", "The registered dependency path was changed in the profile"),
    ("Profile 中缺少该注册的依赖条目", "The registered dependency is missing from the profile"),
    ("Profile 的 bundle 选择中缺少该注册", "The registered bundle is not selected in the profile"),
    ("Profile 中找不到该注册的已安装 Bundle", "The installed bundle was not found in this profile"),
    ("已安装 Bundle 的清单无法解析", "Cannot parse the installed bundle manifest"),
    ("已安装 Bundle 的归属不一致", "Installed bundle ownership mismatch"),
    ("已安装 Bundle 未指向本实例的 Bundle 源目录", "The installed bundle does not reference this instance's source directory"),
    ("Profile 中的注册已解除，但注册记录保存失败：{}", "Unregistered from the profile, but could not save the record: {}"),
    ("本地 Bundle 缓存清理未完成：", "Local bundle cache cleanup is incomplete:"),
    ("找不到实例", "Instance not found"),
    ("环境可用：DSH {}，Node {}，pnpm {}", "Requirements met: DSH {}, Node.js {}, pnpm {}"),
    ("已登记且本地配置一致；M5.1 尚未验证宿主连接", "Registered. Local configuration matches; host connection not verified."),
    ("发现未登记的旧 Bundle 源目录，归属不明；不自动处理", "An untracked bundle source directory was found. Ownership is unclear; no automatic changes."),
    ("Profile 中已有同名条目但没有归属记录；不擅自处理", "An entry with the same name has no ownership record. No changes made."),
    ("已存在不同权限模式的注册；请先解除注册，再按所需权限重新注册", "The existing registration has different permissions. Unregister before choosing new permissions."),
    ("已注册（{}）；配置一致，未做改动（宿主连接验证尚未执行）", "Already registered ({}). No changes needed. Host connection not verified."),
    ("发现未登记的旧 Bundle 源目录；不覆盖，请先人工核实", "Untracked bundle source directory found. Review it manually; no overwrite."),
    ("Profile 中已存在同名包或旧注册，但没有归属记录；不覆盖", "An existing package or registration has no ownership record. No overwrite."),
    ("创建实例数据目录失败", "Could not create the instance data directory"),
    ("创建 Bundle 目录失败", "Could not create the bundle directory"),
    ("执行 dsh plugin add 超时", "dsh plugin add timed out"),
    ("无法启动 dsh plugin add", "Could not start dsh plugin add"),
    ("执行 dsh plugin add 失败（退出码 {}）", "dsh plugin add failed (exit code {})"),
    ("{}；Profile 未发现已写入条目，已清理本次新建的 Bundle，未写入注册记录", "{}. No profile entry found. The new bundle was removed; no record was saved."),
    ("{}；Profile 中可能已出现条目，已保留 Bundle 源文件以便检查，未写入注册记录", "{}. A profile entry may exist. Bundle files were retained for review; no record was saved."),
    ("已通过官方 dsh plugin 接口注册；尚未验证宿主连接", "Registered via dsh plugin. Host connection not verified."),
    ("dsh plugin add 返回成功但复核不一致：{}；未写入注册记录", "dsh plugin add succeeded but verification failed: {}. No record was saved."),
    ("dsh plugin add 返回成功但组合配置复核未通过：{}；未写入注册记录", "dsh plugin add succeeded but composed configuration verification failed: {}. No record was saved."),
    ("写注册记录失败（{}）；已通过官方接口撤回 Profile 中的注册", "Could not save the registration ({}). The profile change was rolled back."),
    ("写注册记录失败（{}）；自动回滚未确认成功，Profile 中可能保留了该注册，请人工检查", "Could not save the registration ({}). Rollback is unconfirmed. Check the profile manually."),
    ("已通过官方 dsh plugin 接口注册（{}）；尚未验证宿主连接", "Registered via dsh plugin ({}). Host connection not verified."),
    ("发现未登记的 Bundle 源目录；没有归属记录，不擅自删除", "Untracked bundle source directory found. No ownership record; nothing removed."),
    ("Profile 中存在同名包但没有归属记录；不擅自处理", "The profile contains a package with this name but no ownership record. No changes made."),
    ("该实例/Profile 尚未注册", "This instance and profile are not registered"),
    ("Profile 中已无该注册，已清理本地记录与 Bundle 源", "The profile entry was already absent. Local record and bundle sources removed."),
    ("执行 dsh plugin remove 超时", "dsh plugin remove timed out"),
    ("无法启动 dsh plugin remove", "Could not start dsh plugin remove"),
    ("执行 dsh plugin remove 失败（退出码 {}）", "dsh plugin remove failed (exit code {})"),
    ("{}；未改动本地注册记录与 Bundle 源，可稍后重试", "{}. Local registration and bundle sources are unchanged. Retry later."),
    ("移除后无法读取 Profile 配置", "Cannot read the profile after removal"),
    ("官方 plugin 移除命令返回成功，但 Profile 仍显示残留；未改动本地注册记录与 Bundle 源", "The removal command succeeded, but the profile still contains entries. Local registration and bundle sources are unchanged."),
    ("已通过官方 dsh plugin 接口解除注册", "Unregistered via dsh plugin"),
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
    // M5.2 automatic registration intent backend diagnostics.
    ("MCP 注册意向：保存结果失败：{}", "MCP registration intent: failed to save the result: {}"),
    ("MCP 注册意向：完成后的结果无法更新（意图文件不可读）", "MCP registration intent: finished result could not be recorded (intent file unreadable)"),
    ("{}；{}", "{}; {}"),
    ("不支持的注册意向格式版本：{}；拒绝复用", "Unsupported registration intent format version: {}; refusing to reuse"),
    ("全局 DSH 版本 {} 无效；不绑定自动注册意向", "Global DSH version {} is invalid; no automatic registration intent bound"),
    ("创建 Bundle 目录失败：{}", "Could not create the bundle directory: {}"),
    ("创建实例数据目录失败：{}", "Could not create the instance data directory: {}"),
    ("删除注册意向失败：{}", "Could not delete the registration intent: {}"),
    ("只读 MCP 自动注册任务进行中", "Read-only MCP auto-registration task in progress"),
    ("实例 DSH 版本选择已变化，注册意向已失效且不复用", "The instance's DSH version selection changed; the registration intent is void and will not be reused"),
    ("实例 DSH_HOME 或自管设置已变化，注册意向已失效且不复用", "The instance's DSH_HOME or self-managed setting changed; the registration intent is void and will not be reused"),
    ("实例 Profile 已变化，注册意向已失效且不复用", "The instance's profile changed; the registration intent is void and will not be reused"),
    ("实例配置已变化，注册意向已失效且不复用", "The instance configuration changed; the registration intent is void and will not be reused"),
    ("已存在不同绑定的注册意向；不覆盖", "A registration intent with a different binding already exists; not overwriting"),
    ("已撤销自动注册意向；后续不再复用", "Automatic registration intent revoked; it will not be reused"),
    ("序列化注册意向失败：{}", "Could not serialize the registration intent: {}"),
    ("无法创建临时输出文件：{}", "Could not create a temporary output file: {}"),
    ("无法启动 DSH 读取 Profile 组合配置：{}", "Could not start DSH to read the composed profile configuration: {}"),
    ("无法启动 dsh plugin add（{}）", "Could not start dsh plugin add ({})"),
    ("无法启动 dsh plugin remove（{}）", "Could not start dsh plugin remove ({})"),
    ("无法启动后台注册任务", "Could not start the background registration task"),
    ("无法读取 Node 版本：{}", "Could not read the Node version: {}"),
    ("无法读取 pnpm 版本：{}", "Could not read the pnpm version: {}"),
    ("未绑定自动注册意向", "No automatic registration intent is bound"),
    ("未绑定自动注册意向（默认关闭）", "No automatic registration intent is bound (off by default)"),
    ("未选择自动注册只读 MCP（默认关闭）", "Automatic read-only MCP registration was not selected (off by default)"),
    ("本地 Bundle 缓存清理未完成：{}", "Local bundle cache cleanup is incomplete: {}"),
    ("正在后台注册只读 MCP（仅尝试一次）", "Registering read-only MCP in the background (single attempt)"),
    ("注册意向不是只读，拒绝复用", "Registration intent is not read-only; refusing to reuse"),
    ("注册意向不是合法 JSON；拒绝复用", "Registration intent is not valid JSON; refusing to reuse"),
    ("注册意向字段不完整或类型不对；拒绝复用", "Registration intent has missing fields or wrong types; refusing to reuse"),
    ("注册意向属于其它实例，拒绝复用", "Registration intent belongs to another instance; refusing to reuse"),
    ("注册意向已撤销", "Registration intent has been revoked"),
    ("注册意向无法读取：{}", "Could not read the registration intent: {}"),
    ("注册意向权限不是只读，拒绝复用", "Registration intent grants non-read-only permission; refusing to reuse"),
    ("注册意向条目的格式版本不匹配；拒绝复用", "Registration intent entry format version mismatch; refusing to reuse"),
    ("注册意向格式版本不匹配，拒绝复用", "Registration intent format version mismatch; refusing to reuse"),
    ("注册意向格式版本不匹配；拒绝复用", "Registration intent format version mismatch; refusing to reuse"),
    ("注册意向的 Profile 键不匹配，拒绝复用", "Registration intent profile key mismatch; refusing to reuse"),
    ("目标 DSH 版本 {} 无效；不绑定自动注册意向", "Target DSH version {} is invalid; no automatic registration intent bound"),
    ("移除后无法读取 Profile 配置：{}", "Could not read the profile configuration after removal: {}"),
    ("等待安装/环境可用后自动注册只读 MCP（仅尝试一次）", "Waiting for installation/environment availability to auto-register read-only MCP (single attempt)"),
    ("自动注册已完成一次尝试（不再自动重试）", "Auto-registration has made one attempt (no automatic retry)"),
    ("读取 Profile 组合配置失败（退出码 {}）：{}", "Could not read the composed profile configuration (exit code {}): {}"),
    ("读取 Profile 组合配置超时：{}", "Timed out reading the composed profile configuration: {}"),
    // 0.5.1：MCP 模式 / 唯一 Profile / 默认或自定义 DSH_HOME / 事务保护 / 外部宿主。
    ("与其它实例共用 HOME 或 Profile，请改为独立环境后再注册。", "This instance shares its HOME or profile with another instance. Switch it to an independent environment before registering."),
    ("允许写入：Agent 可管理实例、打开浏览器并修改启动器设置。", "Write: agents can manage instances, open the browser, and modify launcher settings."),
    ("仅解除本实例的 MCP 注册，不删除实例。", "Remove only this instance's MCP registration; the instance is kept."),
    ("仅在旧程序不存在且归属明确时自动修复路径。", "Repair the path only when the old program is gone and ownership is clear."),
    ("在目标宿主调用只读 status 完成验证。", "Verify the connection by calling the read-only status tool from the target host."),
    ("MCP 模式", "MCP mode"),
    ("关闭", "Off"),
    ("默认", "Default"),
    ("自动生成，可修改", "Generated automatically; editable"),
    ("自定义 DSH_HOME 路径", "Custom DSH_HOME path"),
    ("请填写 DSH_HOME 路径", "Enter a DSH_HOME path."),
    ("不能使用全局实例的 Profile「{}」", "The global instance's profile “{}” cannot be used."),
    ("同一 DSH_HOME 下已有实例使用这个 Profile：{}", "Another instance in this DSH_HOME already uses this profile: {}"),
    ("查看运行日志 →", "View run log →"),
    ("请先改为独立环境", "Change to a unique DSH_HOME and profile first."),
    ("等待重启", "Waiting for restart"),
    ("遗留共享环境", "Legacy shared environment"),
    ("检测到外部启动的 DSH 正在运行；重启宿主后生效。运行期间只检查、不自动修改配置。", "An externally started DSH is running; changes take effect after the host restarts. While it runs, configuration is only checked, never modified automatically."),
    ("单独指定 DSH_HOME", "Use a custom DSH_HOME"),
    ("开：使用自定义 DSH_HOME；关：使用启动器为该实例分配的默认路径（instances/<id>/home）。同一 DSH_HOME 下每个实例的 Profile 必须唯一。", "On: use a custom DSH_HOME. Off: use the launcher-assigned default path for this instance (instances/<id>/home). Profiles must be unique within the same DSH_HOME."),
    ("当前默认路径", "Current default path"),
    ("Profile 不能为空", "Profile cannot be empty"),
    ("Profile 最长 48 个字符", "Profile can be at most 48 characters"),
    ("Profile 只能包含字母、数字、连字符、下划线和 ASCII 点号 .（点号不能在开头或结尾）", "Profile may contain only letters, digits, hyphens, underscores, and ASCII periods (.). A period cannot be first or last."),
    ("Profile 名与系统保留名冲突", "The profile name conflicts with a reserved system name"),
    ("不能使用全局实例的 Profile", "The global instance's profile cannot be used"),
    ("同一 DSH_HOME 下已有实例使用这个 Profile", "Another instance in this DSH_HOME already uses this profile"),
    ("该 DSH_HOME 已被其它实例使用", "This DSH_HOME is already used by another instance"),
    ("该实例已注册 MCP：请先解除注册，再修改 Profile 或 DSH_HOME", "This instance has a registered MCP entry. Unregister it before changing Profile or DSH_HOME."),
    ("当前平台不受支持；仅支持 Windows", "Unsupported platform. Only Windows is supported."),
    (
        "当前实例未安装 DSH，请先到「版本」安装。",
        "DSH is not installed for this instance. Install it on the Versions tab first.",
    ),
    ("Profile 名不合法；请使用字母、数字、连字符、下划线和 ASCII 点号 .（点号不能在开头或结尾）", "Invalid profile name; use only letters, digits, hyphens, underscores, and ASCII periods (.). A period cannot be first or last."),
    ("初始化实例 Profile 失败：{}", "Could not initialize the instance profile: {}"),
    ("Profile 目录已存在但缺少 package.json（{}）；不会覆盖，请手动检查或删除该目录后重试", "The profile directory exists but has no package.json ({}). It will not be overwritten; inspect it manually or remove that directory and retry."),
    ("未找到可用的 DSH，无法初始化 Profile；请先安装 DSH。", "No usable DSH installation was found to initialize the profile. Install DSH first."),
    ("无法启动 DSH 初始化 Profile：{}", "Could not start the DSH profile initializer: {}"),
    ("初始化 Profile 超时；未写入半成品", "Profile initialization timed out; nothing partial was kept."),
    ("初始化 Profile 失败（退出码 {}）：{}", "Profile initialization failed (exit code {}): {}"),
    ("DSH 初始化命令成功但未找到 Profile 清单", "The DSH initializer reported success but no profile manifest was found."),
    ("DSH_HOME 不是目录：{}", "DSH_HOME is not a directory: {}"),
    ("自定义 DSH_HOME 不存在或尚未由 DSH 初始化（缺少 profiles 目录）；请先在该目录启动一次 DSH，或改用默认路径", "The custom DSH_HOME does not exist or has not been initialized by DSH (profiles directory missing). Start DSH once in that directory or use the default path."),
    ("Profile 在检查后被其它程序修改；未写入，请重试", "The profile was modified by another program after the check; nothing was written; try again"),
    ("临时副本 --dump-config 演练超时；未写入真实 Profile", "Rehearsal --dump-config on the temporary copy timed out; the real profile was not modified"),
    ("临时副本 --dump-config 演练失败；未写入真实 Profile", "Rehearsal --dump-config on the temporary copy failed; the real profile was not modified"),
    ("临时副本 --dump-config 演练失败（{}）；未写入真实 Profile", "Rehearsal --dump-config on the temporary copy failed ({}); the real profile was not modified"),
    ("临时副本演练的受管字段与生成内容不一致；未写入真实 Profile", "The managed fields produced by the temporary-copy rehearsal differ from the generated content; the real profile was not modified"),
    ("临时副本演练中受管条目被禁用；未写入真实 Profile", "The managed entry is disabled in the temporary-copy rehearsal; the real profile was not modified"),
    ("临时副本演练中未找到受管条目；未写入真实 Profile", "The managed entry was not found in the temporary-copy rehearsal; the real profile was not modified"),
    ("Profile 清单格式不正确", "The profile manifest has an unsupported format"),
    ("生成演练 Profile 清单失败：{}", "Could not generate the rehearsal profile manifest: {}"),
    ("创建目录联接失败", "Could not create the directory junction"),
    ("删除 {} 失败：{}", "Could not delete {}: {}"),
    ("创建 DSH_HOME 目录失败：{}", "Could not create the DSH_HOME directory: {}"),
    ("dsh plugin add 返回成功但复核不一致（{}）；已回滚本次修改，未写入注册记录", "dsh plugin add reported success but verification failed ({}); rolled back this change; no registration record was written"),
    ("dsh plugin add 返回成功但复核不一致（{}）；回滚未确认成功，请人工检查", "dsh plugin add reported success but verification failed ({}); rollback could not be confirmed, check manually"),
    ("dsh plugin add 返回成功但组合配置复核未通过（{}）；已回滚本次修改，未写入注册记录", "dsh plugin add reported success but composed-config verification failed ({}); rolled back this change; no registration record was written"),
    ("dsh plugin add 返回成功但组合配置复核未通过（{}）；回滚未确认成功，请人工检查", "dsh plugin add reported success but composed-config verification failed ({}); rollback could not be confirmed, check manually"),
    ("dsh plugin add 后无法读取 Profile 清单；已回滚本次修改", "Could not read the profile manifest after dsh plugin add; rolled back this change"),
    ("dsh plugin add 后无法读取 Profile 清单；回滚未确认成功，请人工检查", "Could not read the profile manifest after dsh plugin add; rollback could not be confirmed, check manually"),
    ("Profile 配置中除启动器受管条目外还有其它变化；不覆盖，按失败回滚", "The profile configuration changed in ways other than the launcher's managed entry; not overwritten, rolled back as a failure"),
    ("写注册记录失败（{}）；已回滚 Profile 中的注册与配置", "Could not save the registration record ({}); rolled back the registration and configuration in the profile"),
    ("{}；已回滚本次受管条目并恢复 Profile 配置，未写入注册记录", "{}; rolled back this managed entry and restored the profile configuration; no registration record was written"),
    ("{}；Profile 中可能残留本次条目且回滚未确认成功，请人工检查", "{}; this entry may remain in the profile and rollback could not be confirmed; check manually"),
    ("{}（已回滚本次修改）", "{} (rolled back this change)"),
    ("{}（回滚未确认成功，请人工检查）", "{} (rollback could not be confirmed; check manually)"),
    ("{}；已恢复原注册（{}）", "{}; restored the previous registration ({})"),
    ("{}；恢复原注册也失败：{}", "{}; restoring the previous registration also failed: {}"),
    (
        "当前实例未安装 DSH（安装状态：不安装）。请先安装一个版本后再启动。",
        "DSH is not installed for this instance (installation is set to none). Install a version before starting.",
    ),
    ("创建实例版本目录失败：{}", "Could not create the instance versions directory: {}"),
    ("创建安装锁失败：{}", "Could not create the install lock: {}"),
    (
        "等待安装锁超时：该实例另有安装任务仍在进行，请稍后重试。",
        "Timed out waiting for the install lock: another install for this instance is still running; try again later.",
    ),
    ("DSH {} 已安装，跳过重复下载", "DSH {} is already installed; skipping the download"),
    (
        "等待安装 {} 超时，尚未开始下载。",
        "Timed out waiting to install {}; the download has not started.",
    ),
    ("创建暂存安装目录失败：{}", "Could not create the staging install directory: {}"),
    ("执行 npm 失败：{}", "Could not run npm: {}"),
    (
        "安装 {} 超时（{} 秒）；已终止安装进程并清理暂存目录，原版本和配置未改变，可重试。",
        "Timed out installing {} after {} seconds. The installer process was terminated and the staging directory was removed; the previous version and configuration are unchanged. You can retry.",
    ),
    (
        "等待 npm 安装进程失败：{}",
        "Failed while waiting for the npm installer process: {}",
    ),
    (
        "npm 报成功，但没找到 {} 的入口——安装可能不完整，已清理暂存目录。",
        "npm reported success, but the entry point for {} is missing. The installation may be incomplete; the staging directory was removed.",
    ),
    (
        "无法替换旧的无效版本目录：{}；安装已回滚",
        "Could not replace the old invalid version directory: {}; the installation was rolled back",
    ),
    (
        "安装完成但无法启用版本 {}：{}；原目录和配置未改变",
        "Installation finished but version {} could not be enabled: {}; the original directory and configuration are unchanged",
    ),
    ("DSH {} 安装完成", "DSH {} installed"),
    ("找不到实例：{}", "Instance not found: {}"),
    ("修改操作", "modifying an instance"),
    ("创建操作", "creating an instance"),
    ("启动操作", "starting an instance"),
    ("停止操作", "stopping an instance"),
    ("打开操作", "opening an instance"),
    ("修改设置操作", "changing settings"),
    ("删除操作", "deleting an instance"),
    ("安装版本操作", "installing a version"),
    (
        "全局实例不能对自己执行{}（请操作非全局实例）",
        "Cannot perform this action on the global instance itself: {}. Operate on a non-global instance instead.",
    ),
    (
        "非全局调用者只能在自身或自己的后代下创建实例（不能选择祖先、global 或无关父实例）",
        "A non-global caller may create instances only under itself or its own descendants (not under an ancestor, global, or an unrelated parent).",
    ),
    (
        "全局实例固定为允许写入 MCP，不能设为关闭或只读",
        "The global instance is fixed to write-access MCP; it cannot be set to off or read-only.",
    ),
    (
        "调用者实例不存在（{}）：不能执行{}",
        "Caller instance does not exist ({}). Cannot perform this action: {}.",
    ),
    (
        "不能对自己执行{}（只能操作自己创建的后代实例）",
        "Cannot perform this action on yourself: {}. You may only act on descendant instances you created.",
    ),
    (
        "只能对自己创建的后代实例执行{}（不能操作祖先或无关实例）",
        "Cannot perform this action on ancestors or unrelated instances: {}. You may only act on descendant instances you created.",
    ),
    ("版本号不合法：{}", "Invalid version: {}"),
    (
        "instance_install 需要具体非空版本号（不接受 none / global / 空串）",
        "instance_install requires a concrete, non-empty version (none, global, and empty strings are not accepted)",
    ),
    (
        "版本号必须为具体版本号（如 0.3.0-rc.4），不接受 latest 或范围表达式：{}",
        "Version must be a concrete version (for example, 0.3.0-rc.4); latest and range expressions are not accepted: {}",
    ),
    (
        "全局实例固定使用全局安装，不能为它安装自管版本",
        "The global instance is fixed to the global installation; a self-managed version cannot be installed for it",
    ),
    (
        "安装完成后目标实例已不存在：{}",
        "The target instance no longer exists after installation: {}",
    ),
    (
        "DSH {} 已安装并已选定，无需重复下载。",
        "DSH {} is already installed and selected; no download is needed.",
    ),
    (
        "DSH {} 已安装，已切换到该版本。",
        "DSH {} is already installed; switched to this version.",
    ),
    (
        "DSH {} 已安装到该实例并已选定。",
        "DSH {} was installed for this instance and selected.",
    ),
    (
        "DSH {} 已安装，但保存设置失败：{}",
        "DSH {} is installed, but saving the settings failed: {}",
    ),
    (
        "DSH {} 已安装但未能切换到该版本（{}）；已回滚新安装的版本目录，原配置未改变，可重试。",
        "DSH {} was installed but could not be switched to that version ({}). The newly installed version directory was rolled back; the original configuration is unchanged, and you can retry.",
    ),
    (
        "DSH {} 已安装但未能切换到该版本（{}）；原配置未改变，可重试。",
        "DSH {} was installed but could not be switched to that version ({}). The original configuration is unchanged, and you can retry.",
    ),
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
