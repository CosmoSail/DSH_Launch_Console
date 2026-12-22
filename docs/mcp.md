# 通过 MCP 管理 DSH 实例

适用于 **0.5.1**。启动器内置本地 stdio 服务；可在每个实例自己的 DSH_HOME + Profile 中启用受管 MCP 注册，也可以按下文手动接入第三方宿主。Skill 是给 Agent 的操作说明，不能代替注册或验证连接。

## 受管注册（可选）

每个**非全局实例**有一个 **MCP 模式**：`off`（默认）、`read_only`、`write`。**全局实例固定为 `write`（允许写入）**，不能关闭或改为只读。

- 非全局子实例可在实例配置的「MCP 注册」面板或新建实例时选择模式；CLI / MCP 工具创建、更新非全局实例时可传 `--mcp off|read_only|write` / `mcp`。全局面板只显示「允许写入」一个模式，不提供关闭、只读或解除注册入口；CLI / MCP 对全局实例传 `off` 或 `read_only` 返回业务码 4。
- 非全局子实例选择 `read_only` 或 `write` 即表示授权自动注册（**不再有二次确认**）：启动器只向该实例自己的 Profile 安装一个受管配置型 Bundle，不改动其它插件或其它实例的配置。全局实例固定为 `write`，启动器启动以及启动该实例前会自动按 Write 尝试注册。
- 旧设置中的全局 `mcp`（缺失、`off` 或 `read_only`）在加载时归一化为 `write`，保存设置时写回；旧版本留下的全局只读受管记录会在自动路径中通过权限变更事务升级为 Write（升级失败时尽量恢复原只读注册并提示）。即使全局注册曾被解除或被外部移除，下次启动器启动或启动路径仍会自动恢复 Write；外部宿主正在运行或存在配置冲突时遵循保守保护，只检查提示，不覆盖。
- 注册记录与受管 Bundle 源跟随实例保存在启动器数据目录；Profile 只写入启动器自己的依赖条目、bundle 选择与受管行（通过 DSH 官方 `dsh plugin` 接口）。

### Profile 与 DSH_HOME 规则

- **子实例默认使用启动器分配的独立 DSH_HOME**（`<启动器数据目录>/instances/<id>/home`），不再落到全局 `~/.dsh`；可用 `--home` / `home` 指定自定义路径。
- **不同实例（含全局实例）解析后的规范化 DSH_HOME 必须互不相同**；`--home` 与已有实例冲突时返回业务码 4。
- **Profile 在同一 DSH_HOME 下必须唯一**：未指定时自动生成唯一名称；显式指定时校验合法性与唯一性，不能与同 HOME 的其它实例重复（含全局实例）。
- 自定义 DSH_HOME 必须已存在且已由 DSH 初始化（含 `profiles` 目录）才会写入；未初始化时安全拒绝，不写半成品。
- 修改实例的 Profile 或 DSH_HOME 前须先解除已有 MCP 注册；更新同样校验唯一性（冲突业务码 4）。
- 旧配置中与其它实例共用 HOME 或 Profile 的实例会被标记为**遗留共享环境**：可继续运行，但暂停自动注册、自动维护与修复，只提示改为独立 HOME/Profile，不会自动迁移或覆盖。
- **Profile 自动初始化**：新建实例、启动实例或首次 MCP 注册前，如果该实例的唯一 Profile 不存在，会通过官方 `dsh <profile> --from-default-profile web --dump-config` 从 web 模板初始化（入口优先用实例自管已装版本，其次全局安装）；自带模板 Profile 由 DSH 首次启动时自行初始化，不覆盖已有 Profile 目录，失败会清理本次新建目录并显示原因。暂无可用 DSH 或自定义 HOME 尚未初始化时，创建阶段先延后，安装版本/启动/注册前再重试。启动实例不再自动下载安装所配置的 DSH 版本，未安装时界面会提示先到「版本」页安装。

### 事务与冲突保护

- 写入前预检：DSH 版本合法、CLI 具备 `plugin` / `--profile` / `--dump-config` 能力、Profile 可读；Node `engines.node` 声明不匹配只记录警告，不硬阻断，始终用实际启动该 DSH 的 Node 运行官方 CLI 预检与事务流程，实际失败才阻断并展示真实错误。
- 先在临时副本（复制清单与配置、`node_modules` 只读链接）中演练并运行目标 DSH 的 `--dump-config`；真实 Profile 完全不动。
- 写入前快照配置/锁文件，检测检查后被其它程序改动；通过官方 `dsh plugin add` 写入后复核组合配置与清单，只允许启动器自己的受管条目变化。
- 失败/冲突/并发变化时只回滚启动器自己的修改（恢复快照、清理本次 Bundle），不留下半成品；同名外部条目、用户修改受管字段、手工禁用/删除 → 冲突/用户接管，不覆盖、不抢回。
- DSH 版本升级后，已有合法注册记录仍可维护；只校验记录里的版本字符串是否有效，不要求与当前版本相同。
- 解除注册只删除启动器自己的受管条目和文件；所有自动注册/解除/修复/回滚都写入实例运行日志（MCP 来源）。

### 连接状态与外部宿主

- 只有启动器注入的 host-run 标识匹配当前宿主且该宿主实际成功调用只读 `status`，才显示「已连接」。
- 外部启动的 DSH 没有该标识，最多显示「已注册 / 等待连接 / 等待重启」，永不显示「已连接」；检测到外部宿主正在运行时只做检查、不自动修改配置（修复/升级留到宿主停止或下次启动前）。
- 连接状态不改变权限：只读注册只能查询；写入注册的调用者可执行写工具，但仍须满足宿主写授权与下节的调用身份范围（全局实例可管理任意非全局实例，非全局实例仅可管理自己的后代）。

## 先以只读方式接入（手动）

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

连接后先查看工具列表（宿主可能给名称加前缀），再调用 `status`，参数为 `{}`。能列出 13 个工具不代表已有写权限，也不代表桌面启动器已运行。`status`、`instance_list`、`instance_show`、`instance_wait`、`settings_get` 是只读工具，始终可用且不受后代范围限制。MCP 服务不会代你打开 GUI；启动、停止、打开浏览器和等待状态都需要 GUI 在线，其余操作（包括创建、删除和向实例目录安装 DSH 版本）可在 GUI 关闭时执行。

## 谁可以写入与调用范围

`mcp` 服务自身默认只读。**宿主进程**只有在启动参数为 `["mcp", "--allow-write"]` 时才允许调用写工具；受管 `write` 模式的 Bundle 会自动带上该参数。手动接入的第三方宿主如需写入，须由用户显式加上 `--allow-write` 并重启该服务。授权对这个服务进程生效，包括创建、启动、停止、打开浏览器、安装版本、修改设置和删除数据等操作；撤销时恢复 `["mcp"]` 并重启服务。写工具即使由自动注册的 Write Bundle 提供，也不会跳过下方的调用身份范围校验；危险操作仍需单独确认。

调用身份（caller）只来自可信启动环境 `DSH_LAUNCH_CONSOLE_INSTANCE`，不能由工具参数、注册文件或凭据指定；未设置时视为身份未知。写工具在调用身份存在但已失效时直接以业务码 4 拒绝；只读工具不受此限制。不要假定所有第三方宿主都会继承启动器的环境变量。全局实例的 MCP 模式固定为 `write` 并自动注册，不能通过 `instance_update` 改成 `off` 或 `read_only`。

- **无 caller（普通第三方宿主未绑定实例身份）**：在 `--allow-write` 下是**用户级操作**，不受后代范围限制，可管理任意存在的非全局实例，也可执行启动、停止、打开或设置修改等用户级动作；全局实例仍不可删除、不可改名称/版本/主目录、不可安装自管版本，其 MCP 模式仍只能为 `write`。不要把它当作仅能管理某个临时实例的权限；没有 `--allow-write` 时只有只读能力。
- **caller = `global`（全局实例作为母实例）**：全局实例是所有**存在且非全局**实例的母实例，不论对方的 `parent_id` 是否存在或指向谁。可创建非全局子实例；可对任意非全局实例执行安装、修改、启动、停止、打开、删除；可读取设置并修改允许的设置（修改设置仍需宿主写授权）。不能操作全局实例自身：不可修改、删除、启动、停止、打开或安装自管版本；`instance_update global` 的 `mcp` 只能为 `write`（传 `off` 或 `read_only` 返回 4），全局固定字段（名称、版本、主目录）继续受保护。
- **caller = 非全局实例**：只能创建并管理自己 `parent_id` 链上的后代，包括创建、安装、修改、启动、停止、打开、删除；目标是自身、祖先、无关实例、`global`，或 caller 已失效时，写操作一律返回业务码 4（目标不存在返回 3）。创建新实例时 `parent` 只能指向自身或自己的后代，省略时默认挂到自身；不能选择祖先、`global` 或无关父实例。`settings_set` 不按后代范围过滤，但 caller 必须仍存在并获得宿主写授权。
- **只读观察不受后代范围限制**：`status`、`instance_list`、`instance_show`、`instance_wait`、`settings_get` 始终可用，不按后代范围过滤，也不因 caller 失效而拒绝读取。`instance_wait` 是只读观察，但等待实际状态仍需要 GUI 在线（否则返回业务码 5）。`settings_set` 是写工具，只要求宿主写授权且已有 caller 仍有效，不按后代范围限制。

工具被拒绝（业务码 4）时不要改用 CLI 重试，更不要自行修改启动参数或伪造 caller。调用者校验是防误操作，不是跨用户安全边界。

**被拒绝就停止并向用户说明原因，不得转用 CLI 重试，也不要自行改启动参数。** 只有未注册 MCP 且用户允许时才使用 [CLI](cli.md)。MCP 对工具结果做脱敏，CLI 原始输出可能含凭据；不要把凭据写进参数、配置或对话。

## 13 个工具

参数是扁平 JSON 对象；无参数传 `{}`。`*` 表示必填，其他字段可省略，不传 `null` 或未列出的字段。`target`、`parent` 用实例 ID 或名称，自动化优先用 ID。

| 工具 | 权限 | 参数与用途 |
| --- | --- | --- |
| `status` | 只读（不受后代限制） | 查询启动器状态和实例计数 |
| `instance_list` | 只读（不受后代限制） | `tree`：按父子关系列出实例 |
| `instance_show` | 只读（不受后代限制） | `target*`：查看配置和状态（含 `mcp` 模式） |
| `instance_wait` | 只读（不受后代限制；需 GUI 在线） | `target*`、`state`（默认 `running`，也可 `stopped`）、`timeout` |
| `settings_get` | 只读（不受后代限制） | 读取启动器设置 |
| `instance_create` | 写 | `name*`、`port`、`profile`、`home`、`mcp`（`off`/`read_only`/`write`，子实例默认 `off`）、`own_home`、`parent`、`ephemeral`、`ttl`；创建后记录 `data.id`。不接收 `dsh_version`，新实例固定为非全局且未安装；`parent` 范围见下 |
| `instance_install` | 写 | `target*`、`dsh_version*`（具体版本号，如 `0.3.0-rc.4`）、`timeout`（时长，默认 `600s`）；同步安装到目标实例自有目录并选定为实例自管版本。全局调用者可操作任意非全局实例，非全局调用者仅后代 |
| `instance_update` | 写 | `target*`，另至少一项：`name`、`port`、`profile`、`dsh_version`、`home`、`own_home`、`mcp`；全局实例 `mcp` 只能为 `write`，固定字段不可改 |
| `instance_start` | 写 | `target*`、`no_browser`、`no_wait`、`timeout`；需写授权与调用范围校验（全局调用者可启动任意非全局实例，非全局调用者仅可启动后代） |
| `instance_stop` | 写 | `target*`、`no_wait`；权限范围同 `instance_start` |
| `instance_open` | 写 | `target*`：在本机默认浏览器打开实例；权限范围同 `instance_start` |
| `instance_delete` | 写 | `target*`、`force`、`recursive`、`keep_data`；默认删除自管数据；权限范围同 `instance_start`，全局实例自身不可删除 |
| `settings_set` | 写 | `key*`、`value*` 均为字符串，允许的键和值见 [CLI 设置说明](cli.md#settings-get--set)；需写授权，已有 caller 必须仍有效，不按后代范围过滤 |

`port` 是整数，开关用 JSON 布尔值。时长用字符串，如 `"30s"`、`"30m"` 或 `"1h"`，兼容纯数字秒；时长不接受毫秒。`instance_create` 不接受 `dsh_version`、`null` 或未列出的字段（旧参数 `dsh_version` 会被协议层按无效参数拒绝）。`mcp` 对新建的非全局子实例默认 `off`；全局实例始终存在，固定为 `write`，不能通过创建或更新改成 `off`/`read_only`。

**创建与安装分离。** `instance_create` 总是快速创建一个**未安装 DSH 的非全局子实例**；返回的实例为 `version: null`、`dsh_install.source: "none"`、`dsh_installed: false`，不下载、不套推荐版本，也绝不回落到全局安装。未安装时调用 `instance_start` 返回业务码 4；继续调用 `instance_install` 才会下载写入。创建时省略 `home` 使用启动器分配的独立 DSH_HOME；省略 `profile` 自动生成同一 DSH_HOME 下唯一名称。带调用身份时：全局调用者省略 `parent` 默认挂在 `global` 下，显式可指定任意已有父实例（仍受深度限制）；非全局调用者只能把新实例建在自己或自己的后代下（省略即自身），选择祖先、`global` 或无关父实例返回 4。无 caller 的第三方或人工调用可指定任意已有父实例。`instance_create` / `instance_update` 的结果可能带有 `mcp_result`（自动注册/解除的结果码、是否改动与脱敏消息）。

**`instance_install` 的语义。** `dsh_version` 必填，只接受具体版本号（如 `0.3.0-rc.4`），不接受 `none`、`global`、空串、`latest` 或范围表达式（具体版本也会校验格式）；`timeout` 省略时默认 `600s`。工具同步等待安装完成，把版本实际装到 `target` 实例自己的自管目录（`instances/<id>/versions/<version>`），不改全局安装，成功后把该实例切换为 `managed` 并选定该版本，之后 `instance_start` 才能启动。成功结果的 `data` 含更新后的实例对象（`dsh_install.source: "managed"`、`dsh_installed: true`）以及 `install_result`（`ok`、`version`、`already_installed`、`changed`、`message`）。同版本已装好时幂等：不重复下载；若实例当前未选定它则切换（`changed: true`），已经选定则不改动（`already_installed: true`、`changed: false`）。目标为全局实例、调用者无权或身份失效、`dsh_version` 为 `latest`/范围等非具体版本、缺少 Node/npm、下载或安装失败返回业务码 4；`dsh_version` 为 `none`、`global` 或空串等用法错误返回 2；目标不存在返回 3；实际安装超时返回 6，会终止安装进程树、清理暂存目录，保留原配置与旧版本，可重试。安装是写工具，必须由用户明确授权宿主以 `["mcp", "--allow-write"]` 启动；带调用身份时，全局调用者可安装任意非全局实例，非全局调用者仅可安装自己 `parent_id` 链上的后代（自身、祖先、无关实例、`global` 目标或失效 caller 返回 4），全局实例自身不能安装自管版本；无 caller 的第三方宿主在 `--allow-write` 下为用户级操作。

**`instance_update` 的字段与范围。** 更新时省略 `dsh_version` 保留原安装状态；`none` 明确改为不安装（不能启动，不回落全局）；`global`（或兼容的空字符串）改为使用全局安装；具体版本号只保存为选定的自管版本，**不会下载安装**，实际启动时若该实例目录尚未安装仍返回 4。要真正安装，请调用 `instance_install`。`mcp` 对非全局子实例可为 `off`/`read_only`/`write`，按选择自动解除或注册；全局实例的 `mcp` 固定为 `write`，传 `off`/`read_only` 返回 4，更新名称、版本、主目录等固定字段返回 4。带调用身份时，全局调用者可更新任意非全局实例；非全局调用者只能更新自己 `parent_id` 链上的后代，更新自身、祖先、无关实例、`global` 或使用失效 caller 返回 4；全局调用者也不能更新 `global` 自身。无 caller 的第三方写授权为用户级操作，仍受全局固定字段、全局 MCP 固定 write 及 Profile/HOME 冲突校验约束。更新 Profile、HOME、版本或 MCP 模式等字段的其它规则见上文受管注册说明。

## 一次临时验证

以下流程假定调用者已获宿主 `--allow-write` 且能管理目标非全局实例：无 caller 的第三方宿主为用户级操作；来自全局实例的调用者为 `global`，可管理任意非全局实例；来自非全局实例的调用者只能创建并管理自己 `parent_id` 链上的后代（新建的 `verify-a` 默认挂在自身下，属于自己的后代，可安装、启停和清理）。被拒（业务码 4）时停止并向用户说明，不得转用 CLI 重试。

1. 确认用户已授权宿主写入（`mcp --allow-write`）且 GUI 在线。调用 `instance_create`，例如 `{"name":"verify-a","mcp":"off","ephemeral":true}`，记录返回的 `data.id`。`mcp` 仅对非全局子实例选择（`off` 默认；`read_only` 或 `write` 会自动注册，无需二次确认）。默认使用该实例独立的 DSH_HOME 与自动生成的唯一 Profile。创建成功时实例是非全局且未安装状态（`version: null`、`dsh_install.source: "none"`、`dsh_installed: false`）；若重名，不要接管同名实例。
2. **仅在用户明确要求安装 DSH 且指定具体版本时**，用该 ID 调用 `instance_install`，例如 `{"target":"verify-a","dsh_version":"0.3.0-rc.4","timeout":"10m"}`，确认成功且 `data.dsh_installed` 为 `true`、`data.dsh_install.source` 为 `managed`。用户未指定版本时先询问，不要自行套用推荐版本或全局版本；没有安装要求就不要调用安装，保留 `none` 状态。若返回超时（业务码 6），先核实状态，不要连续自动重放；安装失败不会改动原配置和旧版本，可稍后重试。
3. 安装成功后（或实例本已安装）用该 ID 调用 `instance_start`，设 `no_browser: true`；未安装实例的 `instance_start` 会返回业务码 4，不要改用全局 DSH 强行启动。启动默认等待 60 秒。若宿主超时较短，设 `no_wait: true`，再分次调用 `instance_wait`（例如 `timeout: "20s"`），确认 `running` 后才开始验证。`no_wait` 只表示请求已受理。
4. 完成后对同一 ID 调用 `instance_stop`，确认 `stopped` 再调用 `instance_delete`。仅清理本次创建的实例。临时实例默认 TTL 为 30 分钟，不要依赖过期清理代替主动收尾。

`instance_install` 默认等待 600 秒，宿主自身的调用超时应留足时间（可按需传 `timeout`）；删除大目录可能需要约 75 秒，建议宿主调用超时至少设为 90 秒。工具返回超时、被取消或连接断开，不保证服务端的安装或其它写操作已经停止或回滚。先确认调用结果和实例状态（`instance_show`、`instance_list`、`status`），切勿自动重放写操作。运行中的目标或后代需要 `force`，有后代需要 `recursive`，均不要默认启用。`keep_data` 保留自管目录；自定义主目录始终保留。

成功时读取 `structuredContent` 的 `ok` 和 `data`；业务失败时 `isError=true`，读取 `error.code` 和 `error.message`。业务码：2 用法错误（含 `instance_install` 的空串/`none`/`global` 版本等用法错误）、3 实例不存在、4 冲突或拒绝（含未授权写入、失效 caller、非全局实例越权操作自身/祖先/无关实例/global、全局实例自身被带身份的写操作修改/启停/打开/安装/删除、全局实例 `mcp` 设为 `off`/`read_only`、Profile/HOME 冲突、非具体版本、安装失败）、5 需要 GUI（启动/停止/打开/等待；`instance_wait` 只读不受后代限制，但离线等待仍需 GUI 才会返回状态）、6 等待或安装超时。协议或参数结构错误（例如向 `instance_create` 传入旧 `dsh_version`、缺少必填字段或出现 `null`/未知字段）由协议层拒绝，与这些业务码不同。安装可在 GUI 关闭时执行并完成后保存配置，但随后 `instance_start` 仍需要 GUI 在线。
