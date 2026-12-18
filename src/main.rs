// dsh-launch-console — DSH Launch Console
//
// 纯启动器：用原生 GUI（egui，不依赖 WebView）管理 DeepSeek Harness 的
// 启动 / 关闭 / 版本，DSH 的 Web UI 交给系统默认浏览器承载。
//
// 平台差异（同一套源码）：
//  - Windows: CREATE_NO_WINDOW 隐藏终端 + 命名作业对象整树清理 + 系统托盘
//  - Linux/macOS: 自成进程组 + killpg 整树清理（无托盘，关闭即退出）
#![cfg_attr(all(not(test), windows), windows_subsystem = "windows")]

// 控制核心在同一个 Cargo 包的 library target（dsh_launch_console）里；
// 二进制只保留 GUI（app/icon/tray）、终端层（cli）与自检（selftest）。
// 下面这些 re-export 保持 GUI 子模块里既有的 `crate::config` / `crate::tr!` 写法不变。
pub use dsh_launch_console::{
    config, control, dsh, i18n, instances, integration, procs, settings, versions, webui,
};
pub use dsh_launch_console::{tr, trf};
#[cfg(windows)]
pub use dsh_launch_console::winproc;

mod app;
mod cli;
mod icon;
mod mcp;
mod selftest;
mod tray;

fn main() {
    // panic 兜底：GUI 进程没有控制台，默认的 panic 输出谁也看不见——
    // 用户只会看到"窗口突然没了"，而日志里一片干净，根本无从查起。
    // 装个 hook 把 panic 与位置写进启动器日志（顺带记下调用栈）。
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let loc = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_else(|| "?".to_string());
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "(非字符串 payload)".to_string());
        config::log(&format!("PANIC at {}: {}", loc, msg));
        config::log(&format!(
            "PANIC backtrace:\n{}",
            std::backtrace::Backtrace::force_capture()
        ));
        default_hook(info);
    }));

    let args: Vec<String> = std::env::args().skip(1).collect();

    // MCP stdio 适配器：先于 GUI 互斥体、托盘、窗口、CLI 打印和退出分支分流。
    // 只认第一个参数 mcp；不初始化 GUI、不打开窗口。
    if args.first().map(|a| a == "mcp").unwrap_or(false) {
        std::process::exit(mcp::run(&args[1..]));
    }

    // 诊断模式：不建窗口，只验证「启动 → 就绪 → 拿 token → 整树关闭」这条链路。
    // 用独立端口/独立 DSH_HOME，绝不碰正在使用的会话。
    if args.iter().any(|a| a == "--selftest" || a == "--diagnose") {
        selftest::run();
        return;
    }

    // 有子命令 → 进入 CLI 控制模式；不初始化 GUI。
    if !args.is_empty() {
        cli::run_cli(&args);
    }

    // 语言要在任何界面文案出现之前定下来（设置里选过就用设置，没选过跟系统区域）
    let settings = settings::Settings::load();
    i18n::set(settings.language);

    // 单实例：已有实例在运行则直接退出（避免两个启动器抢同一棵 DSH 进程树）
    if !single_instance::acquire() {
        config::log("another instance is running; exiting");
        return;
    }

    #[cfg(windows)]
    {
        // 未打包应用缺少显式 AUMID 时，任务栏图标可能显示为空白
        unsafe {
            use windows_sys::Win32::UI::Shell::SetCurrentProcessExplicitAppUserModelID;
            let id: Vec<u16> = "DSH.LaunchConsole"
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let _ = SetCurrentProcessExplicitAppUserModelID(id.as_ptr());
        }
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("DSH Launch Console")
            .with_inner_size([1000.0, 730.0])
            .with_min_inner_size([880.0, 620.0])
            .with_icon(icon::window_icon()),
        ..Default::default()
    };

    if let Err(e) = eframe::run_native(
        "DSH Launch Console",
        options,
        Box::new(|cc| {
            // 外观（浅色主题 + 控件配色 + 字号）统一在 app 里设置
            Ok(Box::new(app::App::new(cc)))
        }),
    ) {
        config::log(&format!("eframe exited with error: {}", e));
        eprintln!("{}", crate::trf!("DSH Launch Console 启动失败: {}", e));
    }

    config::log("process exiting");
}

/// 单实例闸门。
mod single_instance {
    /// 尝试成为唯一实例；返回 false 表示已有实例在运行。
    #[cfg(windows)]
    pub fn acquire() -> bool {
        use windows_sys::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError};
        use windows_sys::Win32::System::Threading::CreateMutexW;
        // 可用 DSH_LAUNCH_CONSOLE_MUTEX 覆盖，便于并存测试实例
        let name = crate::config::env_nonempty("DSH_LAUNCH_CONSOLE_MUTEX")
            .unwrap_or_else(|| "DSH_Launch_Console_SingleInstance_Mutex".to_string());
        let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let handle = CreateMutexW(std::ptr::null(), 1, wide.as_ptr());
            if handle.is_null() {
                return true; // 创建失败也继续，不阻塞使用
            }
            if GetLastError() == ERROR_ALREADY_EXISTS {
                CloseHandle(handle);
                return false;
            }
            // 句柄故意不关闭：持有到进程结束，由系统回收
            true
        }
    }

    /// Unix：对临时目录里的 <名字>.lock 加 flock（不新建目录）。
    #[cfg(unix)]
    pub fn acquire() -> bool {
        use std::os::unix::io::AsRawFd;
        let name = crate::config::env_nonempty("DSH_LAUNCH_CONSOLE_MUTEX")
            .unwrap_or_else(|| "DSH_Launch_Console_SingleInstance".to_string());
        let path = crate::config::data_dir().join(format!("{}.lock", name));
        let Ok(file) = std::fs::OpenOptions::new().create(true).write(true).open(&path) else {
            return true;
        };
        let ok = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
        if ok {
            // 故意泄漏：锁由进程生命周期持有
            std::mem::forget(file);
        }
        ok
    }
}
