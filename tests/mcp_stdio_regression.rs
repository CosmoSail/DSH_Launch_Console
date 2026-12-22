//! 0.5.1 回归：真实 MCP stdio（UTF-8）下，用「已存在的自定义 DSH_HOME（含非 ASCII 路径）」
//! 调用 `instance_create` 必须正常返回并落盘，不能挂起。
//!
//! 背景：QA probe 用 PowerShell 的 `Process.StandardInput` 默认编码（GB2312/936）写 JSON-RPC，
//! 含中文路径的请求行不是合法 UTF-8，按 MCP/JSON-RPC 规范被忽略，看起来像“挂起”。
//! 这里用正确 UTF-8 字节走真实二进制 stdio，防止产品侧以后真的挂起或退化。

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

struct KillOnDrop(Child);
impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn unique_root(tag: &str) -> PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    std::env::temp_dir().join(format!("dsh-lc-{tag}-{}-{nanos}", std::process::id()))
}

fn read_line_within(rx: &mpsc::Receiver<String>, ms: u64) -> Option<String> {
    rx.recv_timeout(Duration::from_millis(ms)).ok()
}

#[test]
fn mcp_stdio_create_with_existing_unicode_home_answers() {
    let exe = env!("CARGO_BIN_EXE_dsh-launch-console");
    let root = unique_root("mcp-utf8");
    let temp = root.join("temp");
    let data = root.join("data");
    let dsh_home = root.join("dsh-home");
    let custom_home = root.join("自定义-home");
    for d in [&temp, &data, &dsh_home, &custom_home] {
        std::fs::create_dir_all(d).expect("create sandbox dir");
    }
    let seed = json!({
        "url": "http://127.0.0.1:51997",
        "profile": "web",
        "close_action": "exit",
        "auto_open_browser": false,
        "theme": "light",
        "language": "zh",
        "instances": [
            {"id": "global", "name": "全局实例", "port": 51997, "profile": "web", "own_home": false, "mcp": "off"}
        ]
    });
    std::fs::write(
        temp.join("DSH-Launch-Console-settings.json"),
        seed.to_string().into_bytes(),
    )
    .expect("seed settings");

    let child = Command::new(exe)
        .arg("mcp")
        .arg("--allow-write")
        .env("TEMP", &temp)
        .env("TMP", &temp)
        .env("DSH_HOME", &dsh_home)
        .env("DSH_LAUNCH_CONSOLE_DATA", &data)
        .env("DSH_LAUNCH_CONSOLE_URL", "http://127.0.0.1:51997")
        .env(
            "DSH_LAUNCH_CONSOLE_MUTEX",
            format!("dsh-lc-mcp-utf8-{}", std::process::id()),
        )
        .env_remove("DSH_LAUNCH_CONSOLE_INSTANCE")
        .env_remove("DSH_LAUNCH_CONSOLE_MANAGED")
        .env_remove("DSH_LAUNCH_CONSOLE_CTL")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn mcp server");
    let mut child = KillOnDrop(child);
    let mut stdin = child.0.stdin.take().expect("stdin");
    let stdout = child.0.stdout.take().expect("stdout");

    let (tx, rx) = mpsc::channel::<String>();
    std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            match line {
                Ok(line) => {
                    if tx.send(line).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });
    // 以 UTF-8 字节发送（MCP stdio 规范要求）。
    let mut send = |value: &Value| {
        stdin
            .write_all(value.to_string().as_bytes())
            .expect("write request");
        stdin.write_all(b"\n").expect("write newline");
        stdin.flush().expect("flush request");
    };
    send(&json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": {"name": "mcp-stdio-regression", "version": "1.0"}
        }
    }));
    let init = read_line_within(&rx, 10_000).expect("initialize response within 10s");
    let init_json: Value = serde_json::from_str(&init).expect("initialize is JSON");
    assert_eq!(init_json["id"], 1, "{init}");

    send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    // 全局实例固定允许写入：MCP 的 instance_update 不能把旧 off / read_only 作为合法设置。
    for (id, mode) in [(2, "read_only"), (3, "off")] {
        send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {
                "name": "instance_update",
                "arguments": {"target": "global", "mcp": mode}
            }
        }));
        let response = read_line_within(&rx, 10_000)
            .expect("global instance_update rejection must answer within 10s");
        let msg: Value = serde_json::from_str(&response).expect("update response is JSON");
        assert_eq!(msg["id"], id, "{response}");
        let structured = &msg["result"]["structuredContent"];
        assert_eq!(structured["ok"], false, "{response}");
        assert_eq!(structured["error"]["code"], 4, "{response}");
    }
    send(&json!({
        "jsonrpc": "2.0",
        "id": 4,
        "method": "tools/call",
        "params": {
            "name": "instance_create",
            "arguments": {
                "name": "utf8-home",
                "home": custom_home.to_string_lossy(),
            }
        }
    }));
    let response = read_line_within(&rx, 10_000)
        .expect("instance_create with existing unicode home must answer (must not hang)");
    let msg: Value = serde_json::from_str(&response).expect("create response is JSON");
    assert_eq!(msg["id"], 4, "{response}");
    let structured = &msg["result"]["structuredContent"];
    assert_eq!(structured["ok"], true, "{response}");
    assert_eq!(structured["data"]["name"], "utf8-home", "{response}");
    assert_eq!(structured["data"]["profile"], "lc-inst2", "{response}");
    assert_eq!(structured["data"]["own_home"], false, "{response}");

    // 落盘验证：实例已保存，Profile 自动生成且 HOME 唯一。
    let saved: Value = serde_json::from_slice(
        &std::fs::read(temp.join("DSH-Launch-Console-settings.json")).expect("read settings"),
    )
    .expect("saved settings is JSON");
    let created = saved["instances"]
        .as_array()
        .expect("instances")
        .iter()
        .find(|i| i["name"] == "utf8-home")
        .expect("created instance persisted");
    let saved_global = saved["instances"]
        .as_array()
        .expect("instances")
        .iter()
        .find(|i| i["id"] == "global")
        .expect("global instance persisted");
    assert_eq!(
        saved_global["mcp"], "write",
        "旧 off 在加载/保存后必须归一化为 write: {saved}"
    );
    assert_eq!(created["profile"], "lc-inst2", "{saved}");
    assert_eq!(created["mcp"], "off");
    assert!(
        created["home"].as_str().unwrap_or("").to_lowercase().contains("自定义-home"),
        "{saved}"
    );

    drop(send);
    drop(stdin);
    drop(child);
    let _ = std::fs::remove_dir_all(&root);
}
