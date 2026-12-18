# DSH Launch Console 命令行控制

同一个 `DSH_Launch_Console.exe` 既是 GUI，也是一套供 agent 使用的控制命令。

```powershell
DSH_Launch_Console.exe <命令> [参数] [--json]
```

- 不带参数：正常打开 GUI。
- 本文的控制命令不打开窗口。0.5.0 另有 [MCP stdio 模式](mcp.md)，首参数为 `mcp`，不使用下文的 `cmd /c` 或 `--json`。
- Agent 仅在未注册 MCP 且用户允许时用 CLI 兜底。**MCP 拒绝操作后，不得改走 CLI 重试。**
- 默认输出**人类可读**；加 `--json` 输出单个 JSON 对象，供 agent 解析。
- `--selftest` / `--diagnose` 保持原有含义。

## PowerShell 调用注意（重要）

CLI 是 GUI 子系统程序：PowerShell 里直接 `& .\DSH_Launch_Console.exe ...` **不会等待**、
拿不到退出码，输出也可能丢。Windows 下统一用 `cmd /c` 包一层：

```powershell
$bin = "C:\path\to\DSH_Launch_Console.exe"
cmd /c "`"$bin`" status --json"
$LASTEXITCODE   # 0 / 2 / 3 / 4 / 5 / 6
```

替代写法：

```powershell
$p = Start-Process -FilePath $bin -ArgumentList 'status','--json' `
  -Wait -PassThru -NoNewWindow -RedirectStandardOutput "$env:TEMP\ctl-out.json"
Get-Content "$env:TEMP\ctl-out.json"
$p.ExitCode
```

Linux shell 下直接运行 `"$DSH_LAUNCH_CONSOLE_BIN" status --json`，用 `$?` 获取退出码。

## 两种运行模式

| 启动器状态 | 行为 |
| --- | --- |
| **运行中** | 命令经本机回环控制通道交给 GUI 执行：建/改实例会实时反映到界面与内存，`start/stop` 复用现有进程树管理。**不会**绕过 GUI 直接写 `settings.json`。 |
| **未运行** | `instance list/show/create/update/delete` 与 `settings get/set` 直接读写 `settings.json`；`instance start/stop/open/wait` 返回退出码 5（先启动启动器）。 |

控制通道：启动器启动时 `bind 127.0.0.1:0`（系统分配临时端口），每次运行生成随机 token，
写 `%TEMP%\DSH-Launch-Console-ctl.json`（`{port, token, pid}`），退出时删除。
只绑 loopback、命令白名单、不执行任意 shell。

## 输出格式

`--json` 时：

```json
{"ok":true,"data":{}}
```

```json
{"ok":false,"error":{"code":4,"message":"实例名已被占用"}}
```

退出码：

| 码 | 含义 |
| --- | --- |
| 0 | 成功 |
| 2 | 用法错误（参数缺失 / 未知命令 / 未知设置键） |
| 3 | 找不到实例 |
| 4 | 校验或冲突（重名、端口重复、配额、深度、运行中删除、权限不足） |
| 5 | 启动器未运行（运行类命令） |
| 6 | 等待超时 |

## 命令

下面示例假定已在 PowerShell 里设置 `$bin` 为启动器 exe 路径。

### status

```powershell
cmd /c "`"$bin`" status --json"
```

返回启动器是否在跑、实例总数、运行中数量、URL 与 profile。

### instance list / show

```powershell
cmd /c "`"$bin`" instance list --json"
cmd /c "`"$bin`" instance list --tree --json"     # 按 parent_id 画树
cmd /c "`"$bin`" instance show inst2 --json"
cmd /c "`"$bin`" instance show verify-1 --json"   # 名字也可以（大小写不敏感）
```

实例对象字段：`id` `name` `port` `profile` `version` `own_home` `home`
`parent_id` `parent_name` `ephemeral` `created_at` `ttl_secs`
`running` `state`(`running|starting|stopped|failed`) `url`。

**CLI 输出可能含凭据。** `list` 不返回认证字段；`show`、`create`、`update`、`start`、`stop` 和 `wait` 的实例详情可能含 `token`。只提取所需字段，不把原始结果写入日志或发给模型。MCP 工具结果另做脱敏。

### instance create

```powershell
cmd /c "`"$bin`" instance create --name verify-1 --dsh-version `"`" --ephemeral --json"
```

完整参数：

```
--name <名字>（必填）
[--port N] [--profile P] [--dsh-version V]
[--home 目录] [--own-home]
[--parent <id|名字>] [--ephemeral] [--ttl 30m] [--json]
```

- `--name` 必填；trim 后 1~40 字符、不能有控制字符，**全局唯一（大小写不敏感）**。
- 缺省时自动选端口，profile 用设置里的 profile，
  版本用 `recommended_version`，id 自动分配 `instN`（避开磁盘上已有实例与数据目录）。
- `--dsh-version ""`（空字符串）= **用全局安装那一份 DSH**，但 DSH_HOME 仍是这个
  实例自己的。验证实例推荐这样建：不用先装几百 MB 的自管版本。
  `create` 和 `update` 可以保存尚未安装的非空版本；只有实际启动该实例时才检查对应版本是否已安装。更新时省略版本则保留原值。
  子命令里 `--version` 是 `--dsh-version` 的别名；只有**第一个参数**是 `--version`
  时才是"打印程序版本"。
- `--parent` 不写时，取调用者实例 id（`DSH_LAUNCH_CONSOLE_INSTANCE`）；
  外部人工调用没有该变量，则记为无父实例。
- `--ephemeral` 默认 TTL 30 分钟；父实例停止/删除时它的 ephemeral 后代一并清理；
  启动器启动时会清掉上次残留的 ephemeral 实例。
- 配额：自建实例最多 8 个，同时运行最多 4 个。**根节点深度为 0，全局实例作为父节点时也占一层**。无父的 A→B→C 可建，不能再建 D；global→A→B 可建，不能再建 C。
- TTL 仅对临时实例生效。时长可写 `30s`、`30m`、`1h` 或纯数字秒；不支持 `500ms`。

### instance update

```powershell
cmd /c "`"$bin`" instance update inst2 --name verify-2 --port 3092 --json"
cmd /c "`"$bin`" instance update verify-2 --own-home false --json"
cmd /c "`"$bin`" instance update inst2 --dsh-version 0.2.3 --json"
```

局部更新，至少给一个字段。全局实例的名字 / 版本 / 主目录固定，改这些返回 4；
端口与 profile 可以改。

### instance delete

```powershell
cmd /c "`"$bin`" instance delete verify-1 --json"
cmd /c "`"$bin`" instance delete verify-1 --force --json"
cmd /c "`"$bin`" instance delete parent --recursive --force --json"
cmd /c "`"$bin`" instance delete verify-1 --keep-data --json"
```

- 全局实例永远不可删。
- 运行中的实例必须加 `--force`（先停再删），否则返回 4。
- 有子实例必须加 `--recursive`（先删后代再删自己），否则返回 4。
- `--keep-data`：只删配置、保留数据目录。
- 删除返回 JSON 会如实分字段：`managed_dir_removed`（自管目录 `%LOCALAPPDATA%\DSH-Launch-Console\instances\<id>` 是否删掉）、
  `custom_home` / `custom_home_kept`（自定义 `home`）。**只删自管目录**，自定义 home 永远保留。
- 大目录删除可能较久，CLI 对 delete 的等待放宽到约 75s（GUI 侧同样放宽）。
- **caller 权限是防误操作，不是安全边界**：带 `DSH_LAUNCH_CONSOLE_INSTANCE` 的调用
  只能改/删自己创建的后代；不能改/删自己、祖先或无关实例；caller 解析不到会直接拒绝。
  同一用户可以改环境变量、读 `%TEMP%` 描述文件，所以别把它当跨用户隔离。
  GUI 里人工删除不受此限（保留确认条）。

### instance start / stop / open / wait

```powershell
cmd /c "`"$bin`" instance start inst2 --no-browser --json"   # 等到 running，默认 60s
cmd /c "`"$bin`" instance start inst2 --no-wait --json"
cmd /c "`"$bin`" instance stop inst2 --json"
cmd /c "`"$bin`" instance open inst2 --json"
cmd /c "`"$bin`" instance wait inst2 --state running --timeout 30s --json"
```

`start`、`stop` 默认等待目标状态，`--no-wait` 只表示请求已受理，不代表就绪或已停止。`wait` 默认等待 `running`，也可指定 `stopped`。默认等待 60 秒，超时返回 6；先查询状态，不要盲目重复写操作。
`--no-browser`：这一次启动不自动打开浏览器（agent 验证时用；默认仍按设置）。
空版本的实例用全局安装启动；非空版本必须已装到它自己的自管目录，否则返回 4。

### settings get / set

```powershell
cmd /c "`"$bin`" settings get --json"
cmd /c "`"$bin`" settings set theme dark --json"
```

支持的 key：`url` / `profile` / `language`(`zh|en`) / `theme`(`light|dark`) /
`close_action`(`tray|exit`) / `auto_open_browser`(`true|false`)。
启动器运行时设置会立即应用到界面（语言/主题/关闭行为），并写回 `settings.json`。
设 `url` 会同步全局实例的端口、设 `profile` 会同步全局实例的 profile，
避免 GUI 启动时用第一个实例把这两个字段覆盖回去。

### help / --version

```powershell
cmd /c "`"$bin`" help"
cmd /c "`"$bin`" --version"
```

## Agent 使用示例

仅在未注册 MCP 且用户允许时使用。下面以 Linux Bash 和 `jq` 为例，假定 GUI 已运行、全局 DSH 已安装。创建失败立即停止，避免误操作已有的同名实例：

```bash
set -eo pipefail
bin=${DSH_LAUNCH_CONSOLE_BIN:?}
id=$("$bin" instance create --name verify-a --dsh-version '' --ephemeral --json |
  jq -er 'select(.ok) | .data.id | strings | select(length > 0)')
"$bin" instance start "$id" --no-browser --json | jq -e '.ok and .data.state == "running"'
# 在此验证；完成后只清理本次创建的 ID。
"$bin" instance stop "$id" --json | jq -e '.ok and .data.state == "stopped"'
"$bin" instance delete "$id" --json | jq -e '.ok'
```

中途失败时先查状态，核对本次创建的 ID 后再清理。无父的 A 创建 B、B 创建 C 时，A 可修改或删除后代 B 和 C，B 只能修改或删除 C；删除有后代的实例仍须 `--recursive`。

## 环境变量与技能

启动器拉起 DSH 时注入：

| 变量 | 用途 |
| --- | --- |
| `DSH_LAUNCH_CONSOLE_BIN` | 启动器 exe 路径 |
| `DSH_LAUNCH_CONSOLE_CTL` | 控制通道描述文件路径 |
| `DSH_LAUNCH_CONSOLE_INSTANCE` | 当前实例 id（CLI 自动作为 caller / 默认 parent） |

启动器提供 `<DSH_HOME>/skills/dsh-launcher-control/SKILL.md`，用于指导 Agent 操作。**安装 Skill 不等于注册 MCP**，请以宿主实际列出的工具为准。
CLI 会**优先读取 `DSH_LAUNCH_CONSOLE_CTL`** 指向的描述文件；没有这个变量时才用默认的
`%TEMP%\DSH-Launch-Console-ctl.json`（agent 的 TEMP 与启动器不同时尤其重要）。

## 安全边界

- 控制通道只绑 `127.0.0.1`，每次运行随机 token；CLI 发现"互斥体说启动器在跑但没有描述文件"
  会报错让人重启启动器，**绝不盲写** `settings.json`。
- 不执行任意 shell；只接受本文列出的命令与参数。
- 验证实例优先用 `--ephemeral`，结束后主动删除；`--force` / `--recursive` / `--keep-data`
  只在明确需要时使用。
