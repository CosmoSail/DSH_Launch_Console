# 通过 MCP 管理 DSH 实例

适用于 **0.5.0**。启动器内置本地 stdio 服务；可在受支持的独立实例配置中启用受管 MCP 注册，也可以按下文手动接入第三方宿主。默认只读，写入需由用户明确授权。Skill 是给 Agent 的操作说明，不能代替注册或验证连接。

## 受管注册（可选）

在实例配置的「MCP 注册」区域可以查看当前 Profile 的状态，并选择「注册（只读）」或经确认后授权写入。新建独立实例时也可勾选「为此实例自动注册只读 MCP」，该意向默认关闭，仅在安装完成或启动前尝试一次。

0.5.0 的自动注册与自动维护目前仅支持 Windows、`web` Profile 和 DSH `0.3.0-rc.2`；其他版本或全局实例、共享/自定义主目录不会自动写入，可继续使用手动方式或 CLI。注册记录和注册文件跟随实例与 Profile 保存；自动维护只修复可证明归属且不扩大权限的受支持变化，遇到冲突或用户改动会保留原配置并提示。Skill 不等于注册成功，只有目标宿主实际调用只读 `status` 成功才表示连接已验证。

## 先以只读方式接入

在支持 stdio 的第三方宿主中添加本地服务 `dsh-launcher`。以下是单个服务的配置片段，外层结构以宿主要求为准。将 `command` 换成实际可执行文件的绝对路径，`args` 中每项是一个独立参数。由宿主直接连接进程的标准输入和输出，不经 shell，不加 `cmd /c` 或 `--json`。

Windows：

```json
{
  "command": "C:\\Tools\\DSH Launch Console\\DSH_Launch_Console.exe",
  "args": ["mcp"]
}
```

Linux：

```json
{
  "command": "/usr/bin/dsh-launch-console",
  "args": ["mcp"]
}
```

**Claude Code 示例（Windows 和 Linux 均未实测）**：由用户在目标项目目录中按平台选一条，参考 [Claude Code MCP 文档](https://code.claude.com/docs/en/mcp)。这是手动注册命令，不是连接测试。

```powershell
claude mcp add --transport stdio --scope local dsh-launcher -- "C:\Tools\DSH Launch Console\DSH_Launch_Console.exe" mcp
```

```bash
claude mcp add --transport stdio --scope local dsh-launcher -- /usr/bin/dsh-launch-console mcp
```

连接后先查看工具列表（宿主可能给名称加前缀），再调用 `status`，参数为 `{}`。能列出 12 个工具不代表已有写权限，也不代表桌面启动器已运行。MCP 服务不会代你打开 GUI；启动、停止、打开浏览器和等待状态都需要 GUI 在线，其余操作可在 GUI 关闭时执行。

## 谁可以写入

默认 `mcp` 只读。**只有用户明确授权后**，才可由宿主将启动参数改为 `["mcp", "--allow-write"]` 并重启该服务。授权对这个服务进程生效，包括打开浏览器、停止实例、删除数据等操作。撤销时恢复 `["mcp"]` 并重启服务。危险操作仍需单独确认。

工具参数不能自行授权或指定调用者。第三方宿主没有绑定实例身份时，开启写入即允许用户级操作；不要把它当作仅能管理某个临时实例的权限。已有调用实例身份时，修改和删除仅限其后代，身份失效则拒绝写入。不要假定宿主会继承启动器的环境变量。

**被拒绝就停止并向用户说明原因，不得转用 CLI 重试，也不要自行改启动参数。** 只有未注册 MCP 且用户允许时才使用 [CLI](cli.md)。MCP 对工具结果做脱敏，CLI 原始输出可能含凭据；不要把凭据写进参数、配置或对话。

## 12 个工具

参数是扁平 JSON 对象；无参数传 `{}`。`*` 表示必填，其他字段可省略，不传 `null` 或未列出的字段。`target`、`parent` 用实例 ID 或名称，自动化优先用 ID。

| 工具 | 权限 | 参数与用途 |
| --- | --- | --- |
| `status` | 只读 | 查询启动器状态和实例计数 |
| `instance_list` | 只读 | `tree`：按父子关系列出实例 |
| `instance_show` | 只读 | `target*`：查看配置和状态 |
| `instance_wait` | 只读 | `target*`、`state`（默认 `running`，也可 `stopped`）、`timeout` |
| `settings_get` | 只读 | 读取启动器设置 |
| `instance_create` | 写 | `name*`、`port`、`profile`、`dsh_version`、`home`、`own_home`、`parent`、`ephemeral`、`ttl`；创建后记录 `data.id` |
| `instance_update` | 写 | `target*`，另至少一项：`name`、`port`、`profile`、`dsh_version`、`home`、`own_home` |
| `instance_start` | 写 | `target*`、`no_browser`、`no_wait`、`timeout` |
| `instance_stop` | 写 | `target*`、`no_wait` |
| `instance_open` | 写 | `target*`：在本机默认浏览器打开实例 |
| `instance_delete` | 写 | `target*`、`force`、`recursive`、`keep_data`；默认删除自管数据 |
| `settings_set` | 写 | `key*`、`value*` 均为字符串，允许的键和值见 [CLI 设置说明](cli.md#settings-get--set) |

`port` 是整数，开关用 JSON 布尔值。时长用字符串，如 `"30s"`、`"30m"` 或 `"1h"`。创建时省略 `dsh_version` 使用推荐版本，更新时省略则保留原值；空字符串表示使用全局安装。非空版本可以先保存，实际启动时才检查目标实例是否已安装。

## 一次临时验证

1. 确认用户已授权、GUI 在线且已安装全局 DSH。调用 `instance_create`，例如 `{"name":"verify-a","dsh_version":"","own_home":true,"ephemeral":true}`。仅在成功后记录返回的 ID；若重名，不要接管同名实例。
2. 用该 ID 调用 `instance_start`，设 `no_browser: true`。默认等待 60 秒。若宿主超时较短，设 `no_wait: true`，再分次调用 `instance_wait`（例如 `timeout: "20s"`），确认 `running` 后才开始验证。`no_wait` 只表示请求已受理。
3. 完成后对同一 ID 调用 `instance_stop`，确认 `stopped` 再调用 `instance_delete`。仅清理本次创建的实例。临时实例默认 TTL 为 30 分钟，不要依赖过期清理代替主动收尾。

删除大目录可能需要约 75 秒，建议宿主调用超时至少设为 90 秒。超时、取消或断线不代表操作已回滚，先用 `instance_show` 或 `instance_list` 核实结果，切勿自动重放写操作。运行中的目标或后代需要 `force`，有后代需要 `recursive`，均不要默认启用。`keep_data` 保留自管目录；自定义主目录始终保留。

成功时读取 `structuredContent` 的 `ok` 和 `data`；业务失败时 `isError=true`，读取 `error.code` 和 `error.message`。业务码：2 用法错误、3 实例不存在、4 冲突或拒绝、5 需要 GUI、6 等待超时。协议或参数结构错误与这些业务码不同。
