# DSH Launch Console 命令行控制

同一个 `DSH_Launch_Console.exe` 既是 GUI，也是一套供 agent 使用的控制命令。

```powershell
DSH_Launch_Console.exe <命令> [参数] [--json]
```

- 不带参数：正常打开 GUI。
- 本文的控制命令不打开窗口。当前版本另有 [MCP stdio 模式](mcp.md)，首参数为 `mcp`，不使用下文的 `cmd /c` 或 `--json`。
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
| **运行中** | 命令经本机回环控制通道交给 GUI 执行：建/改实例会实时反映到界面与内存，`start/stop` 复用现有进程树管理。`instance install` 在调用进程内按实例锁下载安装，完成后经一条短控制请求让 GUI 同步内存并落盘，不阻塞界面。**不会**绕过 GUI 直接写 `settings.json`。 |
| **未运行** | `instance list/show/create/update/install/delete` 与 `settings get/set` 直接读写 `settings.json`；`instance start/stop/open` 先执行与在线相同的身份与权限校验（拒绝返回 4），通过后启动器未运行返回 5；`wait` 只读观察、不做后代授权，离线返回 5。`instance install` 不需要 GUI 在线。 |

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
| 4 | 校验或冲突（重名、端口重复、配额、深度、运行中删除、权限不足、调用者失效/越权、全局实例限制、安装目标不可用/失败、版本非具体版本） |
| 5 | 启动器未运行（`start`/`stop`/`open` 在身份权限校验通过后返回，`wait` 离线直接返回；`start` 的越权/未安装检查会先返回 4） |
| 6 | 等待超时（含 `instance install` 安装超时） |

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

实例对象字段：`id` `name` `port` `profile` `version` `dsh_install` `dsh_installed` `mcp`（`off|read_only|write`）`own_home` `home`
`parent_id` `parent_name` `ephemeral` `created_at` `ttl_secs`
`running` `state`(`running|starting|stopped|failed`) `url`。
`dsh_install` 是显式三态对象：`{"source":"none"}`（不安装）、`{"source":"global"}`（使用全局安装）或 `{"source":"managed","version":"<具体版本>"}`（实例自管版本）。对应地，`version` 分别为 `null`、空串 `""` 或具体版本号；`dsh_installed` 是当前是否实际可用的布尔值（`none` 恒为 `false`）。`mcp` 对子实例为 `off`/`read_only`/`write`；全局实例固定为 `write`（旧设置加载时归一化）。
`instance create` / `instance update` 的 `--json` 结果在触发自动注册/解除时还会带
`mcp_result`（`code` / `ok` / `changed` / `timed_out` / `profile` / `authorization_mode` / `message`；离线时同步执行，GUI 在线时后台执行不回传结果）。
`instance install` 的 `--json` 结果是更新后的实例对象，并附加
`install_result`（`ok` / `version` / `already_installed` / `changed` / `message`）。

**CLI 输出可能含凭据。** `list` 不返回认证字段；`show`、`create`、`update`、`install`、`start`、`stop` 和 `wait` 的实例详情可能含 `token`。只提取所需字段，不把原始结果写入日志或发给模型。MCP 工具结果另做脱敏。

### instance create

```powershell
cmd /c "`"$bin`" instance create --name verify-1 --dsh-version none --ephemeral --json"
```

完整参数：

```
--name <名字>（必填）
[--port N] [--profile P] [--dsh-version V|none|global]
[--home 目录] [--mcp off|read_only|write] [--own-home]
[--parent <id|名字>] [--ephemeral] [--ttl 30m] [--json]
```

- `--name` 必填；trim 后 1~40 字符、不能有控制字符，**全局唯一（大小写不敏感）**。
- 缺省时自动选端口；`--dsh-version` 省略时保持旧 CLI 默认（套用推荐版本 `recommended_version`，推荐版本为空时用全局安装，保存版本不代表已安装）。id 自动分配 `instN`（避开磁盘上已有实例与数据目录）。
- **Profile**：省略时自动生成同一 DSH_HOME 下唯一的名称（如 `lc-instN`）；显式 `--profile P` 时校验合法性（字母、数字、连字符、下划线和点，不能以点开头或结尾，最长 48）与同 HOME 唯一性，不能与同 HOME 的其它实例（含全局实例）重复，冲突返回 4。
- **DSH_HOME**：子实例省略 `--home` 时使用启动器为该实例分配的独立路径（`<启动器数据目录>/instances/<id>/home`），**不再使用全局 `~/.dsh`**；可用 `--home` 指定自定义路径。不同实例（含全局实例）解析后的规范化 HOME 必须互不相同，冲突返回 4。自定义 DSH_HOME 必须已存在且已由 DSH 初始化（含 `profiles` 目录），否则自动注册会安全拒绝、不写配置。
- **MCP 模式**：新建实例均为非全局子实例，`--mcp off`（默认）|`read_only`|`write`。`read_only`/`write` 会在创建后自动注册（无需二次确认）；`write` 让该实例的 Agent 在调用身份允许范围内创建/启停/删除/打开实例并修改设置。离线（启动器未运行）时同步执行并把结果放在 `mcp_result`；GUI 在线时改为后台任务。注册只写该实例自己的 Profile。全局实例固定为 `write`，不能通过创建或更新改为关闭/只读。
- **全局实例固定 Write 与恢复**：全局实例的 MCP 模式固定为 `write`（允许写入），启动器启动及启动该实例前自动按 Write 注册，不能关闭或改为只读；`--mcp off`/`read_only` 对全局实例返回 4，全局面板只显示「允许写入」，不提供解除入口。旧设置里的全局 `mcp`（缺失/off/read_only）加载时归一化为 `write`，保存设置时写回；旧只读受管记录在自动路径中通过权限变更事务升级为 Write（升级失败会尽量恢复原记录并提示）。即使注册曾被解除或被外部移除，下次启动/启动路径仍会自动恢复 Write；外部宿主运行或冲突时按既有保守保护只检查提示，不覆盖。
- **DSH 安装三态（显式区分）**：
  - `--dsh-version none`：明确**不安装**。实例为 `version: null`、`dsh_install.source: "none"`、`dsh_installed: false`，不能启动，绝不回落到全局安装。想快速建一个不含 DSH 的验证实例就用它（不下载、不等待 npm）。
  - `--dsh-version global` 或 `--dsh-version ""`（空字符串）：**使用全局安装**那一份 DSH，`dsh_install.source: "global"`；DSH_HOME 仍是这个实例自己的。
  - `--dsh-version <具体版本>`（如 `0.3.0-rc.4`）：保存为该实例的**自管版本**（`dsh_install.source: "managed"`）。`create` 和 `update` **只保存配置，不下载也不安装**；只有实际启动时才检查该实例自有目录是否已安装，未安装返回 4。要实际安装请用 `instance install`（或界面「版本」页）。
- `create` 省略 `--dsh-version` 保持旧默认（推荐版本，可能未安装）；`update` 省略版本则保留原值，显式 `none` 改为未安装、`global`/空串改为全局、具体版本改为对应自管版本。
  子命令里 `--version` 是 `--dsh-version` 的别名；只有**第一个参数**是 `--version`
  时才是"打印程序版本"。
- `--parent` 不写时，取调用者实例 id（`DSH_LAUNCH_CONSOLE_INSTANCE`）；外部人工调用没有该变量，则记为无父实例。带调用身份时：全局调用者省略 `--parent` 默认挂在 `global` 下，显式可指定任意已有父实例（仍受深度限制）；非全局调用者只能在自己或自己的后代下创建（省略即自身），指定祖先、`global` 或无关父实例返回 4；失效 caller 创建返回 4。无 caller 的第三方或手工调用可指定任意已有父实例。
- `--ephemeral` 默认 TTL 30 分钟；父实例停止/删除时它的 ephemeral 后代一并清理；
  启动器启动时会清掉上次残留的 ephemeral 实例。
- 配额：自建实例最多 8 个，同时运行最多 4 个。**根节点深度为 0，全局实例作为父节点时也占一层**。无父的 A→B→C 可建，不能再建 D；global→A→B 可建，不能再建 C。
- TTL 仅对临时实例生效。时长可写 `30s`、`30m`、`1h` 或纯数字秒；不支持 `500ms`。

### instance update

```powershell
cmd /c "`"$bin`" instance update inst2 --name verify-2 --port 3092 --json"
cmd /c "`"$bin`" instance update verify-2 --own-home false --json"
cmd /c "`"$bin`" instance update inst2 --dsh-version 0.3.0-rc.4 --json"
cmd /c "`"$bin`" instance update inst2 --dsh-version none --json"
cmd /c "`"$bin`" instance update inst2 --mcp read_only --json"
```

局部更新，至少给一个字段。全局实例的名字 / 版本 / 主目录固定，改这些返回 4；端口和 profile 可改。全局实例的 `mcp` 固定为 `write`，`--mcp off`/`read_only` 返回 4；带调用身份时任何 caller（包括 `global` 自身）都不能对 `global` 执行 update（返回 4）；无 caller 的用户级调用仍受上述固定字段和保护约束。

- 修改 `--profile` 或 `--home` 时校验同 HOME Profile 唯一、不同实例 HOME 不重复（冲突返回 4）；已注册 MCP 的实例必须先解除注册再修改 Profile/HOME，否则返回 4（子实例可用 `--mcp off` 解除；全局实例固定 write，不能通过 `--mcp off` 解除）。
- `--home ""` 对子实例表示回到启动器分配的独立 DSH_HOME（不是 `~/.dsh`）。
- 对子实例，`--mcp off` 会解除该实例已有的受管注册（只移除启动器自己的条目）；`read_only` / `write` 自动注册或切换权限模式（切换失败会尽量恢复原注册并报告）。对全局实例，`--mcp write` 保持允许写入，`--mcp off`/`read_only` 返回 4。
- **调用权限**：带调用身份时，全局调用者可修改任意非全局实例；非全局调用者只能修改自己 `parent_id` 链上的后代，修改自身、祖先、无关实例、`global` 或使用失效 caller 均返回 4；全局调用者也不能修改 `global` 自身。无 caller 的第三方/人工调用可修改任意非全局实例的允许字段，仍受全局固定字段与 Profile/HOME 冲突保护。
- `--dsh-version none|global|""|<具体版本>` 修改安装状态但**不会下载安装**：`none` 明确不安装、不能启动；`global`/空串使用全局安装；具体版本只选定该实例自管版本，必须已装在它自己的目录才能启动（否则返回 4）。需要安装指定版本请用下方 `instance install`。

### instance install

```powershell
cmd /c "`"$bin`" instance install verify-1 --dsh-version 0.3.0-rc.4 --timeout 10m --json"
```

完整参数：

```
instance install <id|名字> --dsh-version <具体版本号> [--timeout <时长>] [--json]
```

- **实际安装并选定**：把 `@deepseek-ai/dsh@<具体版本>` 装到目标实例自己的自管目录（`<数据目录>/instances/<id>/versions/<版本>`，不动全局安装和其它实例），成功后把该实例切换到该 `managed` 版本。`--timeout` 省略时默认等待 **600 秒**，可写 `10m`、`600s` 等；`--version` 也可作为 `--dsh-version` 的别名。
- **版本要求**：只接受具体非空版本号（如 `0.3.0-rc.4`）；`none`、`global`、空串属于用法错误返回 2，`latest` 或范围表达式等非具体版本返回 4。全局实例不能安装自管版本（返回 4）。
- **权限**：与其他写操作相同。若调用环境带有 `DSH_LAUNCH_CONSOLE_INSTANCE`：全局调用者可安装任意非全局实例；非全局调用者只能安装自己 `parent_id` 链上的后代，操作自身、祖先、无关实例、`global` 或使用失效 caller 均返回 4。全局实例自身不能安装自管版本（无 caller 也返回 4）。外部手工调用没有该变量时为用户级操作，可操作任意存在的非全局实例。这只是防误操作，不构成跨用户隔离。
- **在线/离线**：GUI 未运行时也可执行：直接安装并读写 `settings.json`，不返回退出码 5。GUI 运行时由调用进程使用同一安装核心与实例锁执行，完成后发送短更新请求让 GUI 同步配置并保持界面响应；安装期间其它设置改动会被保留。安装完成不代表服务已启动；`instance start` 仍需 GUI 在线。
- **幂等**：目标实例目录中已有有效的同版本时不重复下载；若实例当前未选定它（例如处于 `none`/`global`/其它版本），会切换到该版本并返回成功；如果已经选定则不改动配置。JSON 的 `install_result.already_installed` 与 `install_result.changed` 分别说明是否无需下载、是否切换了配置。
- **失败与超时**：下载/安装失败、缺少 Node/npm 或目标为全局实例返回 4；安装完成后目标实例已被删除返回 3，其它更新提交错误按其业务码返回。失败时原配置与旧版本保持不变。实际安装超时终止 npm 进程树、清理暂存目录并返回 **6**，可稍后重试。超时或中断后先核对调用结果与实例状态，不要盲目重复其它写操作。在线路径若文件安装成功但未能提交新配置，会回滚本次新建的版本目录（已有版本不会删除）。
- **JSON 输出**：`data` 为更新后的实例对象（下例仅节选关键字段），附带 `install_result`：

```json
{"ok":true,"data":{"id":"inst2","name":"verify-1","version":"0.3.0-rc.4","dsh_install":{"source":"managed","version":"0.3.0-rc.4"},"dsh_installed":true,"install_result":{"ok":true,"version":"0.3.0-rc.4","already_installed":false,"changed":true,"message":"..."}}}
```

人类可读输出摘要包含实例 ID、名字、已安装的 DSH 版本、当前版本、状态和结果说明；失败遵循通用错误 JSON 与退出码。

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
- **caller 权限是防误操作，不是安全边界**：带 `DSH_LAUNCH_CONSOLE_INSTANCE` 时，全局调用者可删除任意非全局实例，非全局调用者只能删除自己 `parent_id` 链上的后代；删除自身、祖先、无关实例或 `global`，以及使用失效 caller 都返回 4。`global` 实例自身永远不可删；全局调用者删除带子实例的目标同样需要 `--recursive`，运行中目标/后代同样需要 `--force`。无 caller 的第三方/人工调用可删除任意非全局实例。同一用户可改环境变量、读 `%TEMP%` 描述文件，所以别把它当跨用户隔离；GUI 人工删除保留确认条。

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
`start` 不会自动下载或安装 DSH。安装状态为 `none` 的实例始终返回 4（不回落全局）；`managed` 指定的版本必须已装到它自己的自管目录，否则返回 4；`global` 必须存在全局安装，否则返回 4。即使启动器未运行，未安装实例的 `start` 也先返回 4；请先执行 `instance install` 或在界面「版本」页安装。

**调用权限**：`start`、`stop`、`open` 都是写操作，带 `DSH_LAUNCH_CONSOLE_INSTANCE` 时按同一后代范围校验：全局调用者可操作任意非全局实例；非全局调用者只能操作自己 `parent_id` 链上的后代，操作自身、祖先、无关实例、`global` 或使用失效 caller 均返回 4；无 caller 的用户级调用不受后代限制。带 caller 的任何身份都不能启停/打开 `global` 实例自身（返回 4）。离线时先做与在线相同的权限校验（拒绝返回 4）；`start` 随后做安装检查（未安装返回 4），其余授权通过但启动器未运行的情况返回 5。`wait` 是只读观察，不做后代权限限制，可等待任意存在实例；它离线或需要服务时返回 5，这不是权限拒绝。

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
`settings get` 是只读观察，不受后代范围限制。`settings set` 是写操作：MCP 调用需要宿主 `--allow-write`；带 `DSH_LAUNCH_CONSOLE_INSTANCE` 时只校验该 caller 仍存在（失效返回 4），不按后代范围过滤，有效身份（包括非全局实例）可以修改允许的设置；无 caller 的用户级调用同样可改。同步全局端口/profile 时仍保持全局 `mcp` 为 `write`。

### help / --version

```powershell
cmd /c "`"$bin`" help"
cmd /c "`"$bin`" --version"
```

## Agent 使用示例

仅在未注册 MCP 且用户允许时使用。下面以 Linux Bash 和 `jq` 为例，假定 GUI 已运行；创建与安装不需要全局 DSH 已安装。创建失败立即停止，避免误操作已有的同名实例：

若调用环境带 `DSH_LAUNCH_CONSOLE_INSTANCE`：来自 `global` 的调用者可创建并管理任意非全局实例；来自非全局实例的调用者只能创建并管理自己 `parent_id` 链上的后代（示例默认将 `verify-a` 建在调用者自身下，因此它属于后代，可继续安装、启停和清理）。无 caller 的第三方/人工调用在用户授权下为用户级操作。只读 `wait`/`show`/`list`/`status`/`settings get` 不受后代范围限制；被拒（业务码 4）后不要换通道重试。

```bash
set -eo pipefail
bin=${DSH_LAUNCH_CONSOLE_BIN:?}
id=$("$bin" instance create --name verify-a --dsh-version none --ephemeral --json |
  jq -er 'select(.ok) | .data.id | strings | select(length > 0)')
# 未安装 DSH 时 start 返回业务码 4，且不会回落全局。
# 若用户没有要求安装 DSH：保持 none 状态并结束，不调用 start 或安装。
```

若没有安装要求，保持 `none` 状态并用 `instance delete "$id" --json` 清理本次所建实例即可（仅限本次创建的 ID）。仅在用户明确要求安装 DSH 且指定具体版本时，沿用上一步的 `bin` 与 `id` 继续执行（按实际确认的版本替换 `0.3.0-rc.4`）：

```bash
"$bin" instance install "$id" --dsh-version 0.3.0-rc.4 --timeout 10m --json |
  jq -e '.ok and .data.dsh_installed == true and .data.dsh_install.source == "managed"'
# 安装成功后再启动并在此验证；完成后只清理本次创建的 ID。
"$bin" instance start "$id" --no-browser --json | jq -e '.ok and .data.state == "running"'
"$bin" instance stop "$id" --json | jq -e '.ok and .data.state == "stopped"'
"$bin" instance delete "$id" --json | jq -e '.ok'
```

中途失败时先查状态，核对本次创建的 ID 后再清理。无父的 A 创建 B、B 创建 C 时，A 可修改或删除后代 B 和 C，B 只能修改或删除 C；删除有后代的实例仍须 `--recursive`。带调用身份时，全局实例是所有非全局实例的母实例，可管理任意非全局实例（不论 `parent_id`），但不能操作 `global` 自身；非全局调用者仍只能管理自己 `parent_id` 链上的后代。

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
- 调用身份只来自启动环境 `DSH_LAUNCH_CONSOLE_INSTANCE`，不能通过参数指定。带 caller 时：全局实例是所有非全局实例的母实例，可创建、安装、修改、启动、停止、打开、删除任意非全局实例并读取/修改设置，不能操作 `global` 自身；非全局实例只能创建并管理自己 `parent_id` 链上的后代（`create --parent` 只能选自身或后代，`start/stop/open/update/install/delete` 对自身、祖先、无关实例、`global` 或失效 caller 均拒绝，业务码 4）。无 caller 的第三方/人工调用在用户授权（MCP 需 `--allow-write`）下为用户级操作，不受后代范围限制。caller 是防误操作，不是跨用户隔离。
- 只读观察（`status`/`list`/`show`/`wait`/`settings get`）不受后代范围限制；`instance wait` 属于只读观察。`settings set` 属于写操作，带 caller 时只要求身份仍存在，不按后代范围过滤。
- 全局实例的 MCP 固定为 `write` 并自动注册，不能设为 `off`/`read_only`（返回 4）；旧设置与旧只读记录会归一化/升级为 `write`，全局面板仅显示「允许写入」且无解除入口；即使注册被外部移除或解除，下次启动/启动路径仍自动恢复 Write。全局实例不可删除、不可改名称/版本/主目录、不可安装自管版本；无 caller 的用户级调用仍可启停/打开全局实例或修改设置，但上述固定限制与冲突校验始终适用。
- 不执行任意 shell；只接受本文列出的命令与参数。
- 验证实例优先用 `--ephemeral`，结束后主动删除；`--force` / `--recursive` / `--keep-data`
  只在明确需要时使用。
