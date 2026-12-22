//! CLI 终端层：参数入口、人类可读渲染、终端输出与退出码。
//!
//! 共享逻辑（解析、在线/离线路由、等待）在 library target 的 `control` 模块；
//! 这里只做 CLI 专属的终端交互：把结果渲染为文本/JSON、写到终端（GUI 子系统
//! 在 Windows 下附加父控制台或落盘兜底），然后按业务码退出进程。

use dsh_launch_console::config;
use dsh_launch_console::control::{self, Command};
use dsh_launch_console::{i18n, settings};
use serde_json::Value;

/// CLI 主流程：解析、执行（在线/离线）、按需等待、输出、退出。
pub fn run_cli(args: &[String]) -> ! {
    // 非 GUI 进程也要按设置里的界面语言本地化 tr!/trf! 消息（含 install_result.message）。
    i18n::set(settings::Settings::load_language());
    let caller = config::env_nonempty("DSH_LAUNCH_CONSOLE_INSTANCE");
    let outcome = control::call(args, caller.as_deref());
    let (text, code) = match &outcome.result {
        Ok(data) => {
            let body = if outcome.json {
                control::reply_success(data)
            } else {
                render_human(outcome.command.as_ref(), data)
            };
            (body, control::EXIT_OK)
        }
        Err(e) => {
            let body = if outcome.json {
                control::reply_error(e)
            } else {
                format!("错误（{}）：{}", e.code, e.message)
            };
            (body, e.code)
        }
    };
    print_out(&text);
    std::process::exit(code);
}

/// 输出到终端。GUI 子系统 exe 从 PowerShell 直接调用时没有控制台句柄，
/// Windows 下 attach 到父控制台并把输出写到 CONOUT$；都失败就落盘兜底。
fn print_out(text: &str) {
    let mut written = false;
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Console::{
            ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE,
        };
        let handle = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
        if !handle.is_null() && handle != (-1isize as *mut std::ffi::c_void) {
            use std::io::Write as _;
            let mut out = std::io::stdout();
            if writeln!(out, "{}", text).and_then(|_| out.flush()).is_ok() {
                written = true;
            }
        }
        if !written {
            unsafe {
                AttachConsole(ATTACH_PARENT_PROCESS);
            }
            if let Ok(mut f) = std::fs::OpenOptions::new().write(true).open("CONOUT$") {
                use std::io::Write as _;
                if writeln!(f, "{}", text).and_then(|_| f.flush()).is_ok() {
                    written = true;
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        use std::io::Write as _;
        let mut out = std::io::stdout();
        if writeln!(out, "{}", text).and_then(|_| out.flush()).is_ok() {
            written = true;
        }
    }
    if !written {
        let _ = std::fs::write(config::last_cli_file(), text);
        #[cfg(not(windows))]
        eprintln!("{}", text);
    }
}

fn render_human(cmd: Option<&Command>, data: &Value) -> String {
    let cmd = cmd.cloned().unwrap_or(Command::Help);
    match cmd {
        Command::Help => control::help_text(),
        Command::Version => format!(
            "DSH Launch Console {}",
            data.get("version").and_then(|x| x.as_str()).unwrap_or(env!("CARGO_PKG_VERSION"))
        ),
        Command::Status => format!(
            "启动器：{}\n实例：{} 个（运行中 {}）\nURL：{}\nprofile：{}",
            data.get("launcher").and_then(|x| x.as_str()).unwrap_or("?"),
            data.get("instances").and_then(|x| x.as_u64()).unwrap_or(0),
            data.get("running").and_then(|x| x.as_u64()).unwrap_or(0),
            data.get("url").and_then(|x| x.as_str()).unwrap_or(""),
            data.get("profile").and_then(|x| x.as_str()).unwrap_or(""),
        ),
        Command::List { .. } => {
            let empty = Vec::new();
            let items = data
                .get("instances")
                .and_then(|x| x.as_array())
                .unwrap_or(&empty);
            let mut out = String::from("ID        名字                 端口    PROFILE   VERSION      状态\n");
            fn walk(items: &[Value], indent: usize, out: &mut String) {
                for it in items {
                    let id = it.get("id").and_then(|x| x.as_str()).unwrap_or("");
                    let name = it.get("name").and_then(|x| x.as_str()).unwrap_or("");
                    let port = it.get("port").and_then(|x| x.as_u64()).unwrap_or(0);
                    let profile = it.get("profile").and_then(|x| x.as_str()).unwrap_or("");
                    let version = item_version_label(it);
                    let state = it.get("state").and_then(|x| x.as_str()).unwrap_or("");
                    out.push_str(&format!(
                        "{:10} {:>20}  {:5}  {:7} {:12} {}\n",
                        id,
                        format!("{}{}", "  ".repeat(indent), name),
                        port,
                        profile,
                        version,
                        state
                    ));
                    if let Some(children) = it.get("children").and_then(|x| x.as_array()) {
                        walk(children, indent + 1, out);
                    }
                }
            }
            walk(items, 0, &mut out);
            out.trim_end().to_string()
        }
        Command::Show { .. } | Command::Start { .. } => {
            let id = data.get("id").and_then(|x| x.as_str()).unwrap_or("");
            format!(
                "实例 {}（{}）\n  端口：{}   profile：{}   版本：{}\n  状态：{}   URL：{}\n  临时：{}   父实例：{}",
                id,
                data.get("name").and_then(|x| x.as_str()).unwrap_or(""),
                data.get("port").and_then(|x| x.as_u64()).unwrap_or(0),
                data.get("profile").and_then(|x| x.as_str()).unwrap_or(""),
                item_version_label(data),
                data.get("state").and_then(|x| x.as_str()).unwrap_or(""),
                data.get("url").and_then(|x| x.as_str()).unwrap_or(""),
                data.get("ephemeral").and_then(|x| x.as_bool()).unwrap_or(false),
                data.get("parent_name").and_then(|x| x.as_str()).unwrap_or("-"),
            )
        }
        Command::Create { .. } => format!(
            "已创建实例 {}（{}），端口 {}，DSH：{}",
            data.get("id").and_then(|x| x.as_str()).unwrap_or(""),
            data.get("name").and_then(|x| x.as_str()).unwrap_or(""),
            data.get("port").and_then(|x| x.as_u64()).unwrap_or(0),
            item_version_label(data),
        ),
        Command::Update { .. } => format!(
            "已更新实例 {}（{}），DSH：{}",
            data.get("id").and_then(|x| x.as_str()).unwrap_or(""),
            data.get("name").and_then(|x| x.as_str()).unwrap_or(""),
            item_version_label(data),
        ),
        Command::Install { .. } => {
            let version = data
                .pointer("/install_result/version")
                .and_then(|x| x.as_str())
                .unwrap_or("");
            let msg = data
                .pointer("/install_result/message")
                .and_then(|x| x.as_str())
                .unwrap_or("");
            format!(
                "已安装实例 {}（{}）的 DSH {}；当前版本：{}；状态：{}\n{}",
                data.get("id").and_then(|x| x.as_str()).unwrap_or(""),
                data.get("name").and_then(|x| x.as_str()).unwrap_or(""),
                version,
                item_version_label(data),
                data.get("state").and_then(|x| x.as_str()).unwrap_or(""),
                msg,
            )
        }
        Command::Delete { .. } => {
            let ids = data
                .get("deleted")
                .and_then(|x| x.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|x| x.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            format!(
                "已删除：{}\n自管目录：{}\n自定义 home：{}",
                ids,
                if data.get("managed_dir_removed").and_then(|x| x.as_bool()).unwrap_or(false) {
                    "已删除"
                } else if data.get("managed_dir_kept").and_then(|x| x.as_bool()).unwrap_or(false) {
                    "保留（--keep-data）"
                } else {
                    "不存在"
                },
                match data.get("custom_home").and_then(|x| x.as_str()) {
                    Some(p) => format!("保留（{}，不属于自管目录）", p),
                    None => "无".to_string(),
                },
            )
        }
        Command::Stop { .. } | Command::Wait { .. } => format!(
            "{}：{}",
            data.get("id").and_then(|x| x.as_str()).unwrap_or(""),
            data.get("state").and_then(|x| x.as_str()).unwrap_or("")
        ),
        Command::Open { .. } => format!(
            "已打开 {}",
            data.get("url").and_then(|x| x.as_str()).unwrap_or("")
        ),
        Command::SettingsGet => format!(
            "url: {}\nprofile: {}\nlanguage: {}\ntheme: {}\nclose_action: {}\nauto_open_browser: {}",
            data.get("url").and_then(|x| x.as_str()).unwrap_or(""),
            data.get("profile").and_then(|x| x.as_str()).unwrap_or(""),
            data.get("language").and_then(|x| x.as_str()).unwrap_or(""),
            data.get("theme").and_then(|x| x.as_str()).unwrap_or(""),
            data.get("close_action").and_then(|x| x.as_str()).unwrap_or(""),
            data.get("auto_open_browser").and_then(|x| x.as_bool()).unwrap_or(false),
        ),
        Command::SettingsSet { .. } => format!(
            "已设置 {} = {}",
            data.get("key").and_then(|x| x.as_str()).unwrap_or(""),
            data.get("value").and_then(|x| x.as_str()).unwrap_or("")
        ),
    }
}

/// CLI 人类可读的版本/安装状态标签（三态；兼容没有 dsh_install 的旧数据）。
fn item_version_label(data: &Value) -> String {
    if let Some(source) = data
        .get("dsh_install")
        .and_then(|x| x.get("source"))
        .and_then(|x| x.as_str())
    {
        return match source {
            "none" => "未安装".to_string(),
            "global" => "global".to_string(),
            "managed" => data
                .pointer("/dsh_install/version")
                .and_then(|x| x.as_str())
                .or_else(|| data.get("version").and_then(|x| x.as_str()))
                .unwrap_or("")
                .to_string(),
            _ => source.to_string(),
        };
    }
    match data.get("version").and_then(|x| x.as_str()) {
        Some(v) if !v.is_empty() => v.to_string(),
        _ => "global".to_string(),
    }
}
