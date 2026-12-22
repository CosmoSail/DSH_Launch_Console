//! 路径与运行期配置。
//!
//! 小文件（设置、版本列表缓存、启动器日志）都放系统临时目录，不新建目录。
//!
//! **例外：0.3.1 起的「自管版本目录」**。多实例要能跑不同版本的 DSH，就得有地方
//! 放这些版本——放在临时目录里会被系统清理掉，于是重新用回
//! `%LOCALAPPDATA%\DSH-Launch-Console`（仅在真的安装第二个版本时才创建）。
//! 注意这**不是** 0.2.0 之前那个「自管版本目录」：那时它是启动 DSH 的唯一来源；
//! 现在它只服务于「另装一个版本」这件事，全局安装那一份照旧原样使用。

use std::path::PathBuf;

/// 单元测试专用隔离根：不读宿主真实 `%TEMP%`/`LOCALAPPDATA`/版本缓存，也不影响集成测试
/// （集成测试链接的是非 `cfg(test)` 的库，仍按显式环境变量隔离）。
#[cfg(test)]
fn unit_test_sandbox_root() -> &'static std::path::Path {
    static ROOT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    ROOT.get_or_init(|| {
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let root = manifest
            .parent()
            .unwrap_or(manifest.as_path())
            .join(".dev")
            .join("w56-work")
            .join("unit-sandbox")
            .join(format!("pid-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::create_dir_all(root.join("temp"));
        let _ = std::fs::create_dir_all(root.join("data"));
        root
    })
}

/// 仅用于显式 opt-in 的单元测试 e2e（需要按 harness 设置的 DSH_LAUNCH_CONSOLE_* / TEMP
/// 定位真实隔离夹具，如 M5 e2e）。普通单元测试不设置该标志，一律走工作区沙箱。
#[cfg(test)]
fn unit_test_uses_external_harness() -> bool {
    env_nonempty("DSH_LAUNCH_CONSOLE_M5_IT").is_some()
}

/// 数据目录：直接用系统临时目录，**不创建任何目录**。
/// 单元测试下重定向到进程专属的工作区沙箱，避免读写真实 `%TEMP%` 中的产品文件/缓存。
pub fn data_dir() -> PathBuf {
    #[cfg(test)]
    {
        if unit_test_uses_external_harness() {
            return std::env::temp_dir();
        }
        return unit_test_sandbox_root().join("temp");
    }
    #[cfg(not(test))]
    {
        std::env::temp_dir()
    }
}

/// 启动器自己的持久化根目录（**唯一会主动创建目录的地方**）。
///
/// 放 `%LOCALAPPDATA%\DSH-Launch-Console`（Unix：`$XDG_DATA_HOME` 或 `~/.local/share`），
/// 因为自管的 DSH 版本按设计要长期留着，不能放临时目录。
/// 可用 `DSH_LAUNCH_CONSOLE_DATA` 覆盖（测试用独立目录）。
pub fn app_data_dir() -> PathBuf {
    #[cfg(test)]
    {
        if unit_test_uses_external_harness() {
            return app_data_dir_from_override(
                env_nonempty("DSH_LAUNCH_CONSOLE_DATA").as_deref(),
            );
        }
        return unit_test_sandbox_root().join("data");
    }
    #[cfg(not(test))]
    {
        return app_data_dir_from_override(env_nonempty("DSH_LAUNCH_CONSOLE_DATA").as_deref());
    }
}

/// 把显式的 `DSH_LAUNCH_CONSOLE_DATA` 覆盖值解析为应用数据目录。
/// 单独抽出便于单元测试验证覆盖语义而不改进程全局环境变量。
fn app_data_dir_from_override(override_value: Option<&str>) -> PathBuf {
    if let Some(v) = override_value.filter(|v| !v.is_empty()) {
        return PathBuf::from(v);
    }
    #[cfg(windows)]
    {
        if let Some(l) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(l).join("DSH-Launch-Console");
        }
    }
    #[cfg(unix)]
    {
        if let Some(x) = std::env::var_os("XDG_DATA_HOME") {
            if !x.is_empty() {
                return PathBuf::from(x).join("DSH-Launch-Console");
            }
        }
        return home_dir().join(".local").join("share").join("DSH-Launch-Console");
    }
    #[allow(unreachable_code)]
    data_dir().join("DSH-Launch-Console")
}

/// 某个实例自己的目录：`<app_data>/instances/<实例 id>`。
///
/// 自建实例的一切都放这里面——它的 DSH_HOME 与它自己的 DSH 版本。
/// **全部收在一个目录下**，是为了让"删掉这个实例"变成一次目录删除：
/// 不用担心漏掉什么残留在别处（以前 home 在 `homes/`、版本在共用的 `versions/`，
/// 删实例只删配置，磁盘上会越留越多）。
pub fn instance_dir(id: &str) -> PathBuf {
    app_data_dir().join("instances").join(safe_slug(id))
}

/// 某个实例的自管版本根目录：`<app_data>/instances/<id>/versions`。
///
/// 注意这里**按实例分开**：自建实例之间不共用版本文件。
/// 代价是同一个版本被两个实例用到时会各存一份；换来的是
/// "删掉某个实例 = 删掉它那一整个目录"，不必去猜哪个版本还有别人在用。
pub fn instance_versions_dir(id: &str) -> PathBuf {
    instance_dir(id).join("versions")
}

/// 某个实例里某个版本的安装目录：`<app_data>/instances/<id>/versions/<版本>`。
///
/// 版本号直接当目录名，所以它**必须**先过 [`is_safe_version`]——
/// 这是要拼进路径的，不能让 `..` 之类的东西进来。
pub fn instance_version_dir(id: &str, version: &str) -> PathBuf {
    instance_versions_dir(id).join(version)
}

/// 旧版（0.3.1 开发期）共用版本库的根目录：`<app_data>/versions`。
///
/// 只在**迁移**里用得到：把老的共用版本搬进各实例自己的目录。
/// 新代码不再往这里写任何东西。
pub fn legacy_versions_dir() -> PathBuf {
    app_data_dir().join("versions")
}

/// 旧版每个实例 DSH_HOME 的根目录：`<app_data>/homes/<id>`。
/// 同样只用于迁移到 [`instance_dir`]。
pub fn legacy_home_dir(id: &str) -> PathBuf {
    app_data_dir().join("homes").join(safe_slug(id))
}

/// 删掉某个实例的整个目录（它的 DSH_HOME + 它自己装的 DSH 版本）。
///
/// 这是「删实例 = 数据一起清掉」的落地：因为实例的一切都收在
/// [`instance_dir`] 下面，这里只需要删一个目录，不必逐个去猜哪些版本还有别人在用。
///
/// **不可逆**，调用方必须先确认。删不掉时返回错误（比如实例正跑着、
/// Windows 上文件被占用），而不是假装成功——否则界面上"已删除"但其实还占着几百 MB。
pub fn remove_instance_dir(id: &str) -> Result<(), String> {
    let dir = instance_dir(id);
    if !dir.exists() {
        return Ok(());
    }
    // 正常删除实例前，只解除这个实例自己的受管 MCP 注册；归属不明或解除失败时
    // 保留实例目录并返回错误（调用方提示待处理）。保留数据删除不走这里。
    crate::integration::unregister_managed_for_instance(id).map_err(|e| {
        format!(
            "删除实例目录前无法解除该实例的 MCP 注册（待处理）：{}",
            e
        )
    })?;
    std::fs::remove_dir_all(&dir).map_err(|e| {
        format!(
            "删不掉实例目录 {}：{}\n（若实例正在运行，请先关闭它再删）",
            dir.display(),
            e
        )
    })
}

/// 版本号能不能安全地当路径片段用。
///
/// 只接受数字、点、连字符、加号、字母（实际版本号就这些，如 `0.1.6`、`0.2.0-rc.1`），
/// 并且必须以字母或数字开头——挡掉 `..`、`/`、`\`、盘符与空串。
pub fn is_safe_version(v: &str) -> bool {
    let v = v.trim();
    if v.is_empty() || v.len() > 64 {
        return false;
    }
    let first = v.chars().next().unwrap();
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    v.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+' | '_'))
        // 单独一个点或纯点号组合（`.` / `..`）也不是版本号
        && v.chars().any(|c| c.is_ascii_alphanumeric())
}

/// 每个实例一份独立的 DSH 主目录：`<app_data>/instances/<实例 id>/home`。
///
/// 多个实例要真的互不干扰，profile 与数据目录就不能共用一份
/// （`<DSH_HOME>/profiles/<name>` 会被两边同时读写，互相打架）。
pub fn instance_home_dir(id: &str) -> PathBuf {
    instance_dir(id).join("home")
}

/// 把实例 id 收敛成安全的目录名。
pub fn safe_slug(s: &str) -> String {
    let out: String = s
        .trim()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '-' })
        .collect();
    if out.is_empty() {
        "default".to_string()
    } else {
        out
    }
}

/// 磁盘上已经存在的实例 id 集合。
///
/// 新建实例时要拿它来避开「id 已被磁盘上一份数据占着」：`inst2` 这个名字一旦
/// 对应着某个 `<app_data>/instances/inst2/home`，新实例再复用这个 id 就会
/// 默默接管上一个实例的 profile、数据与登录凭据。
///
/// 扫**两处**，少扫一处就漏：
/// - `instances/<id>/`——0.3.1 起实例数据（DSH_HOME 与自装版本）的实际位置；
/// - `homes/<id>/`——0.3.1 之前的旧布局。迁移会把它搬进 `instances/<id>/`，
///   但迁移没成功（自定义 home、目录被占用、手工动过）时它仍然留在磁盘上，
///   所以这里继续算数。
///
/// 注意「删实例」删的是 `instances/<id>` **整个目录**，正常删除不会留下残骸；
/// 这里是给「删了一半」的情况兜底（删除失败、手工删了设置、从备份还原等）。
///
/// 读取失败（目录不存在 / 没权限）时返回空集合——那就不避开任何 id，
/// 退化成"只看当前实例列表"的老行为，不会比原来更差。
pub fn existing_instance_ids() -> std::collections::HashSet<String> {
    existing_instance_ids_in(&app_data_dir())
}

/// [`existing_instance_ids`] 的实际实现：从指定根目录扫。
///
/// 把根目录作为参数，是为了能拿真实临时目录做回归测试——
/// 环境变量是全局状态，测试里能不动就不动。
fn existing_instance_ids_in(app_data: &std::path::Path) -> std::collections::HashSet<String> {
    let mut out = std::collections::HashSet::new();
    for sub in ["instances", "homes"] {
        if let Ok(rd) = std::fs::read_dir(app_data.join(sub)) {
            for e in rd.flatten() {
                if e.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                    if let Some(n) = e.file_name().to_str() {
                        out.insert(n.to_string());
                    }
                }
            }
        }
    }
    out
}

/// 某个实例的服务日志（token 也从这里解析）。
///
/// 多实例必须各写一份：`latest_token` 是"从某个偏移之后找 token"，
/// 几个实例往同一个文件里写就会互相抓到对方的 token。
pub fn instance_server_log(id: &str) -> PathBuf {
    data_dir().join(format!("DSH-Launch-Console-server-{}.log", safe_slug(id)))
}

/// 启动器日志。
pub fn launcher_log() -> PathBuf {
    data_dir().join("DSH-Launch-Console.log")
}

/// DSH 服务输出日志（第一个实例用的历史路径；其余实例见 [`instance_server_log`]）。
pub fn server_log() -> PathBuf {
    data_dir().join("DSH-Launch-Console-server.log")
}

/// 设置文件（JSON）。放临时目录，不新建目录。
pub fn settings_file() -> PathBuf {
    data_dir().join("DSH-Launch-Console-settings.json")
}

/// 控制通道描述文件：GUI 启动时写入 `{port, token, pid}`，退出时删除。
pub fn ctl_file() -> PathBuf {
    data_dir().join("DSH-Launch-Console-ctl.json")
}

/// CLI 输出兜底文件：拿不到控制台时，把结果 JSON 写到这里。
pub fn last_cli_file() -> PathBuf {
    data_dir().join("DSH-Launch-Console-last-cli.json")
}

/// 单实例互斥体的名字（可用环境变量覆盖，便于并存测试实例）。
pub fn mutex_name() -> String {
    env_nonempty("DSH_LAUNCH_CONSOLE_MUTEX")
        .unwrap_or_else(|| "DSH_Launch_Console_SingleInstance_Mutex".to_string())
}

/// 当前启动器 exe 的完整路径（注入给 DSH 的 `DSH_LAUNCH_CONSOLE_BIN`）。
pub fn launcher_bin() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from("DSH_Launch_Console.exe"))
}

/// 启动器是否正在运行（复用单实例互斥体）。
///
/// 只探测、不持有：Windows 上 CreateMutexW 后立即 CloseHandle；
/// Unix 上 flock 成功后立刻释放。
pub fn launcher_running() -> bool {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError};
        use windows_sys::Win32::System::Threading::CreateMutexW;
        let wide: Vec<u16> =
            mutex_name().encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let h = CreateMutexW(std::ptr::null(), 1, wide.as_ptr());
            if h.is_null() {
                return false;
            }
            let exists = GetLastError() == ERROR_ALREADY_EXISTS;
            CloseHandle(h);
            exists
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let path = data_dir().join(format!("{}.lock", mutex_name()));
        let Ok(file) = std::fs::OpenOptions::new().create(true).write(true).open(&path) else {
            return false;
        };
        let ok = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
        if ok {
            unsafe {
                libc::flock(file.as_raw_fd(), libc::LOCK_UN);
            }
            return false;
        }
        true
    }
}

/// DSH 用户主目录（profile 与数据都在这里）。
pub fn dsh_home() -> PathBuf {
    if let Some(v) = env_nonempty("DSH_HOME") {
        return PathBuf::from(v);
    }
    let home = home_dir();
    home.join(".dsh")
}

/// 当前用户主目录。
pub fn home_dir() -> PathBuf {
    #[cfg(windows)]
    {
        std::env::var_os("USERPROFILE").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
    }
    #[cfg(unix)]
    {
        std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
    }
}

/// 把用户填写的 DSH_HOME 变成绝对路径（展开 `~`，折叠 `.` / `..`）。
/// 不创建目录、不要求路径存在。
pub fn absolute_home_path(path: &std::path::Path) -> PathBuf {
    use std::path::Component;
    let raw = path.to_string_lossy();
    let expanded = if raw == "~" {
        home_dir()
    } else if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\")) {
        home_dir().join(rest)
    } else if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut out = PathBuf::new();
    for comp in expanded.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// 规范化后的实际 DSH_HOME 路径（用于存储/显示）：存在时取 canonicalize，
/// 否则退回归一化后的绝对路径。
pub fn normalized_home_path(path: &std::path::Path) -> PathBuf {
    let abs = absolute_home_path(path);
    let canon = std::fs::canonicalize(&abs).unwrap_or(abs);
    let raw = canon.to_string_lossy().to_string();
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{}", rest));
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    canon
}

/// 归属比较用的 DSH_HOME 键：规范化、去掉 Windows `\\?\` 前缀、去掉末尾分隔符，
/// Windows 下忽略大小写。`实例 ID + 实际 DSH_HOME + Profile` 的 DSH_HOME 部分用它比较。
pub fn normalized_home_key(path: &std::path::Path) -> String {
    let p = normalized_home_path(path);
    let raw = p.to_string_lossy().to_string();
    let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{}", rest)
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        raw
    };
    let trimmed = stripped.trim_end_matches(['\\', '/']).to_string();
    #[cfg(windows)]
    {
        trimmed.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        trimmed
    }
}

pub fn env_nonempty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

/// DSH Web UI 地址（可在设置里改端口）。
pub const DEFAULT_URL: &str = "http://127.0.0.1:3080";

/// npm 包名（版本检索与安装都用它；与下面的源码仓库是同一来源）。
pub const DSH_PACKAGE: &str = "@deepseek-ai/dsh";

/// DeepSeek Harness 的源码仓库（界面上「源码仓库」按钮用）。
pub const DSH_REPO: &str = "https://github.com/deepseek-ai/deepseek-harness";

/// DSH 的 profile 名（DSH 的数据按它分目录）。
pub const DEFAULT_PROFILE: &str = "web";

/// 从 DSH 地址解出 host / port。
pub fn url_host_port(url: &str) -> (String, u16) {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    match authority.rsplit_once(':') {
        Some((h, p)) => (h.trim().to_string(), p.trim().parse::<u16>().unwrap_or(3080)),
        None => (authority.trim().to_string(), 3080),
    }
}

/// 统一的 HTTP 客户端：**必须带超时**。
///
/// 后台请求（查 npm 最新版本等）一旦网络卡住，没有超时的请求会让后台线程
/// 永远挂着——界面上就是一直转圈、既不报错也不能重试。
pub fn http_agent() -> ureq::Agent {
    ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .user_agent("DSH-Launch-Console")
            // 连不上就别耗着
            .timeout_connect(Some(std::time::Duration::from_secs(10)))
            // 含读取响应体的总时限：npm registry 的响应可能较大，留足余量
            .timeout_global(Some(std::time::Duration::from_secs(60)))
            .build(),
    )
}

/// 追加一行到启动器日志（失败静默——日志永远不该拖垮 UI）。
pub fn log(msg: &str) {
    use std::io::Write;
    let path = launcher_log();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let _ = writeln!(f, "[{}] {}", secs, msg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_version_accepts_real_versions_and_rejects_traversal() {
        for ok in ["0.1.6", "0.2.0", "0.2.0-rc.1", "1.0.0+build.5", "0.1.7-rc.1"] {
            assert!(is_safe_version(ok), "{} 应当被接受", ok);
        }
        // 这些都是要拼进路径的，必须挡掉
        for bad in ["", "   ", "..", ".", "../x", "a/b", "a\\b", "C:", "-1.0", ".hidden", "/"] {
            assert!(!is_safe_version(bad), "{:?} 应当被拒绝", bad);
        }
        // 超长的也拒掉，避免撑出非法路径
        assert!(!is_safe_version(&"1".repeat(65)));
    }

    #[test]
    fn safe_slug_flattens_unsafe_ids() {
        assert_eq!(safe_slug("default"), "default");
        assert_eq!(safe_slug("web-2"), "web-2");
        assert_eq!(safe_slug("a b/c"), "a-b-c");
        assert_eq!(safe_slug("../../etc"), "------etc");
        assert_eq!(safe_slug(""), "default");
        assert_eq!(safe_slug("  "), "default");
    }

    #[test]
    fn instance_version_dir_stays_under_that_instance() {
        // 版本目录必须落在**这个实例自己的**目录下——换个实例就换个根，
        // 这是"删实例能把它装的版本一起删干净"的前提。
        let a = instance_version_dir("jia", "0.1.6");
        let b = instance_version_dir("yi", "0.1.6");
        assert!(a.starts_with(instance_dir("jia")));
        assert!(b.starts_with(instance_dir("yi")));
        assert_ne!(a, b, "两个实例的同名版本不能是同一个目录");
        assert!(a.starts_with(instance_versions_dir("jia")));

        // 即使用户输入了带斜杠的东西，收敛后也还在这个实例的目录下面
        let evil = instance_versions_dir("jia").join(safe_slug("../evil"));
        assert!(evil.starts_with(instance_dir("jia")));
    }

    #[test]
    fn homes_are_per_instance_and_inside_their_own_dir() {
        assert!(instance_home_dir("jia").starts_with(instance_dir("jia")));
        assert_ne!(instance_home_dir("jia"), instance_home_dir("yi"));
    }

    /// 回归：`existing_instance_ids` 必须扫 0.3.1 的实际布局 `instances/<id>`。
    ///
    /// 只扫旧的 `homes/` 会漏掉这些 id，于是新建实例会复用它们、
    /// **静默接管**上一份 `home`（profile、数据、登录凭据）和自装版本。
    #[test]
    fn existing_instance_ids_scans_the_instances_layout() {
        let root = super::data_dir().join(format!("dsh-instance-ids-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in [
            root.join("instances").join("inst2"),
            root.join("instances").join("inst3"),
            root.join("homes").join("inst7"),
        ] {
            std::fs::create_dir_all(&d).unwrap();
        }
        // 文件不是实例目录，别把它当 id 认下来
        std::fs::write(root.join("instances").join("NOTES.txt"), b"x").unwrap();

        let ids = super::existing_instance_ids_in(&root);
        assert!(
            ids.contains("inst2") && ids.contains("inst3"),
            "instances/ 下的遗留目录必须算数（否则新实例会复用 id、接管其数据）: {:?}",
            ids
        );
        assert!(
            ids.contains("inst7"),
            "旧布局 homes/ 仍要算数（迁移没成功时它就留在那儿）: {:?}",
            ids
        );
        assert!(!ids.contains("NOTES.txt"), "文件不是实例目录: {:?}", ids);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 同一个回归，但走 `DSH_LAUNCH_CONSOLE_DATA` 覆盖值 → 应用数据目录的真实解析路径。
    /// 直接注入覆盖值，不改进程全局环境变量，避免并行测试互相干扰。
    #[test]
    fn existing_instance_ids_honors_the_data_dir_override() {
        let root = super::data_dir().join(format!("dsh-appdata-ids-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("instances").join("inst5")).unwrap();
        let resolved = super::app_data_dir_from_override(Some(&root.to_string_lossy()));
        assert_eq!(resolved, root, "显式覆盖值应直接作为应用数据目录");
        let ids = super::existing_instance_ids_in(&resolved);
        assert!(
            ids.contains("inst5"),
            "覆盖数据目录后仍要扫到 instances/ 下的 id: {:?}",
            ids
        );
        let _ = std::fs::remove_dir_all(&root);
    }
}
