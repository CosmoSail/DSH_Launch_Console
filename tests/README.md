# 集成测试脚本

这些是从开发过程中沉淀下来的 **Windows 实机验证脚本**，用来证明启动器各项行为
真的成立（而不是"理论上应该成立"）。它们全部是 PowerShell，直接操作真实进程与
真实窗口，因此比单元测试更接近用户实际遇到的情况。

Rust 侧的逻辑测试（URL 白名单、token 解析、shim 解析、日志轮转、失败分类等）
在源码里，跑 `cargo test` 即可。

## 前置条件

1. **构建出被测程序**（脚本只测 `target\release\` 下的产物）：

   ```powershell
   cargo build --release
   ```

2. **部分脚本需要一份"旧版对照" exe**：`test-fastpath.ps1`、`test-launch-ab.ps1`、
   `test-window.ps1` 会拿仓库根目录的 `DSH_Launch_Console.exe` 当作对照基线。请先把
   编译产物复制过去：

   ```powershell
   copy target\release\dsh-launch-console.exe DSH_Launch_Console.exe
   ```

   （该文件已被 `.gitignore` 排除，不会进仓库。）

3. 需要 **Node.js**；涉及 DSH 启动的脚本还需要全局包 `@deepseek-ai/dsh`
   （`npm i -g @deepseek-ai/dsh`），或用 `-DshBin` 显式指定入口路径。

## 安全约定

脚本遵循一套共同的护栏，设计上**不会干扰你正在使用的 DSH 会话**：

- 一律使用 **改名副本**（`dsh-lab*.exe`）和**独立互斥体**（`DSH_LAUNCH_CONSOLE_MUTEX`），
  因此可以和正在运行的实例并存；
- **设置文件护栏**：0.2.x 的设置只有一个真实位置，就是
  `%TEMP%\DSH-Launch-Console-settings.json`（**没有** `DSH_LAUNCH_CONSOLE_STATEDIR`，
  也没有自管数据目录）。脚本跑之前会把用户那份备份挪走，结束时原样还原——
  所以测试用的端口 / profile 不会变成你下次启动时的默认值；
- 需要跑启动器的脚本，在**顶层**先检查「DSH Launch Console 是否正在运行」，
  在跑就立刻退出（护栏必须写在任何测试函数之前，贴在函数体里等于没护栏）；
- 只结束**本脚本自己记录的 PID**，绝不 `taskkill /IM node.exe` 这类按映像名批量杀；
- 使用 **3197 / 3198 / 3199** 等测试端口；启动耗时系列脚本默认用 **3180 / 3181**，
  并且显式拒绝 3080（真实 DSH 端口）。

`test-isolation-guard.ps1` 单独验证上面那条设置护栏本身（备份 / 还原 / 不残留），
它不启动启动器、不占端口，随时可以跑：

```powershell
pwsh -File .\tests\test-isolation-guard.ps1
```

运行其余脚本前请先关闭你自己的 DSH Launch Console，或确认脚本的安全护栏提示后继续。

## 脚本一览

> ⚠️ **0.2.0 起界面改成了原生 egui、不再内置 WebView，也不再有 npx 回退**
> （启动器直接 `node <入口> web …`）。下表「适用」一列标出每支脚本
> 是否还对当前版本有意义；标 ❌ 的是 0.1.0 WebView 时代的产物，
> 保留只为追溯当时的验证方式，跑它们会得到"功能不存在"的结论。

| 脚本 | 验证内容 | 适用 0.2.x |
| --- | --- | --- |
| `test-isolation-guard.ps1` | **设置文件护栏本身**：备份 / 还原 / 不残留（不启动启动器、不占端口） | ✅ |
| `test-launch.ps1` | 启动链重构：直连包入口、失败分类、npx 回退三条路径 | ❌ npx 回退已不存在 |
| `test-fastpath.ps1` | 启动速度对比：旧版+npx / 新版+直连 `dsh` / 新版+npx 回退 | ❌ 同上 |
| `test-launch-ab.ps1` | A/B 对比：新直连链路 vs 旧"隐藏脚本 + shim"链路 | ❌ 对照对象已删除 |
| `test-window.ps1` | 窗口可见时间（进程启动 → 出现第一个可见顶层窗口） | ❌ 对照的旧版 exe 已不可得 |
| `test-loading.ps1` | 「窗口先显示 + 启动中页带秒数」：mock DSH 10 秒后才给 token，第 5 秒截图 | ❌ 占位页随 WebView 一起删除 |
| `probe-icon.ps1` | 像素级校验占位页：找出墨水像素并打印 ASCII 图 | ❌ 同上 |
| `test-attach.ps1` | 附加模式：DSH 已在运行时只开窗口、退出不杀它 | ⚠️ 思路仍在，但 0.2.x 是"只开浏览器标签" |
| `test-permission.ps1` | WebView2 对通知权限的默认处理 | ❌ 无 WebView |
| `test-webview.ps1` | WebView 权限放行与同源弹窗 cookie 共享 | ❌ 无 WebView |
| `test-name2.ps1` | 名称显示：托盘提示文案与托盘右键菜单项 | ⚠️ 托盘菜单仍在，脚本里的旧进程名需更新 |
| `test-startup-timing.ps1` | **DSH 启动耗时对照**：node 直启 vs 经启动器，测到端口就绪的毫秒数 | ✅ 结论仍成立 |
| `test-startup-io-profile.ps1` | **启动画像**：采样 CPU 时间 / 读取字节 / 工作集 | ✅ |
| `test-startup-wait-diag.ps1` | **启动等待定位**：观测启动期间的 TCP 连接 | ✅ |

0.2.x 的端到端链路（启动 → 就绪 → token → 整树关闭）由程序自带的
`--selftest` 覆盖，不依赖这里的脚本：

```bat
set DSH_LAUNCH_CONSOLE_URL=http://127.0.0.1:3199
set DSH_HOME=%TEMP%\dsh-selftest-home
DSH_Launch_Console.exe --selftest
```

## 运行

```powershell
# 在仓库根目录执行
pwsh -File .\tests\test-isolation-guard.ps1     # 零副作用，先跑这个热身

pwsh -File .\tests\test-launch.ps1

# 启动耗时对照（默认各 2 轮；-Runs 3 提高置信度）
pwsh -File .\tests\test-startup-timing.ps1 -Runs 3

# 全局 dsh 入口不在默认位置时显式指定
pwsh -File .\tests\test-startup-timing.ps1 -DshBin 'D:\somewhere\@deepseek-ai\dsh\lib\bin.js'
```

## 关于「DSH 启动耗时」这组脚本的结论

`test-startup-*.ps1` 三个脚本是为排查"启动慢"而写的，实测结论记录在这里，
免得后来者重复劳动：

- **启动器几乎不增加开销**：直启 node 与经启动器启动到端口就绪，中位数相差
  约 70 ms（在噪声范围内，方向还是启动器略快）。原因是启动器走 `node <入口>`
  直连、没有 shell 中间层。（该数据测于 0.1.0，当时窗口与 WebView2 是在 node
  启动之后并行创建的；0.2.x 换成原生 egui 且窗口先于 DSH 出现，结论只会更有利，
  但**尚未重测**，引用时请注明出处。）
- **耗时几乎全在 DSH 自身**：node 启动约 36 ms，参数解析 + profile 组合约 61 ms，
  剩下的约 6.3 秒是 ESM 模块加载与 cordis 插件树挂载。
- **瓶颈是 CPU 而不是磁盘或网络**：启动期间 CPU 时间 ≈ 墙钟时间（单核打满），
  读操作仅约 5,500 次 / 26 MB（NVMe 上可忽略），且**没有任何非监听 TCP 连接**。
  因此系统繁忙时会被线性拉长（实测波动区间 2.3 s ~ 28.4 s）。

## 踩坑记录

排查过程中踩到的两个坑，写下来避免重复：

1. **PowerShell 参数名不匹配不会报错**：函数写成 `param([int]$P)` 却用
   `Test-Port -Port 3180` 调用时，PowerShell 不会抛异常，而是把 `$P` 静默绑成
   **0**，于是端口探测恒为假，DSH 明明 6 秒就绪却被误判成"卡住 120 秒"。
2. **`$P` 与 `$p` 是同一个变量**：PowerShell 变量名不区分大小写，用 `$P` 存目录、
   再在循环里用 `$p` 存文件路径，会把外层变量覆盖掉。

## CLI 黑盒回归（0.5.0 / M1 基线）

`test-cli-regression.ps1` 是 CLI 的黑盒回归：只接收 exe 路径，不编译、不改源码；
在 `<workspace>\.dev\m1-test\run-<时间>-<pid>` 下隔离 TEMP/TMP、DSH_HOME、数据目录、
设置文件、控制通道文件、互斥体与 URL 端口；不启动 DSH、不打开浏览器、不触碰真实会话，
输出里的 token 一律脱敏。测试前先用 `--version` 核对版本（默认 `0.4.3`），不符直接中止。

覆盖：

- 离线：version / help / 解析错误，status、list（含 `--tree`）、show、create、update、
  delete、settings get/set；
- 在线（脚本隔离启动一个启动器进程）：status、list/tree、show、open（未运行→4）、
  wait（stopped→0、running 超时→6）、stop、start（未装版本→4）、global 更新规则、
  settings 即时生效、GUI 启动清理残留 ephemeral；
- 0.5.0 三项定稿语义：create/update 可记录未安装版本、start 才校验；list 不带 token；
  深度从 0 起（无父 A→B→C、global→A→B）；
- 负例：配额 8/9、大小写重名、保留名（global/instN）、空名/超长名/控制字符、端口冲突与
  非法端口、TTL ms、未知设置键/非法枚举、缺失参数/未知参数、不存在实例、离线运行类→5。

运行（工作区根目录）：

```powershell
pwsh -File DSH_Launch_Console\tests\test-cli-regression.ps1 -Exe DSH_Launch_Console\DSH_Launch_Console.exe
```

可选参数：`-ExpectVersion 0.4.3`（默认）、`-SkipOnline`（只跑离线）、`-KeepTemp`（保留本次
运行目录）、`-WorkRoot <dir>`（默认 `<workspace>\.dev\m1-test`）。

0.4.3 便携 exe（9,000,960 B，SHA256 `22F68FC3…`）基线结果：**256 passed, 0 failed**。

未覆盖：真正启动 DSH 的成功 `start`、运行中的 `open` / `stop` 与 token 返回路径（需要拉起
真实 DSH，且 `open` 会打开浏览器），以及 GUI 视觉；这些留待重构后验收或另测。

## CLI/MCP 差分回归（0.5.0 / M4 预备）

`test-cli-mcp-diff.ps1` 用同一 exe 的 `mcp` stdio 模式与 CLI 做差分：只接收 exe 路径，不编译、
不改源码；每个沙箱是 CLI 种子状态的独立副本，拥有独立 TEMP/TMP、DSH_HOME、数据目录、设置、
控制文件、互斥体、URL 端口与 npm 缓存。不启动 DSH、不打开浏览器、不触碰真实会话；token 与
认证 URL 在报告中脱敏。测试前先用 `--version` 核对版本（默认 `0.5.0`），不符直接中止。

覆盖：

- **24 格差分**：12 个 MCP 工具（status、instance_list、instance_show、instance_create、
  instance_update、instance_delete、instance_start、instance_stop、instance_open、
  instance_wait、settings_get、settings_set）× GUI 离线/在线（脚本隔离启动启动器进程）。
  每格分别在两个同源沙箱跑等价 CLI 命令与 MCP `tools/call`，比较：期望业务码、CLI/MCP
  业务码一致、成功数据或错误消息一致、副作用一致（列表/设置/落盘 settings.json/实例目录）、
  MCP 合约（content 文本 == structuredContent、无敏感字段、EOF 退出 0）。
- **授权负例**：`mcp` 默认只读——7 个写/副作用工具返回业务码 4 且状态不变；只读工具仍可用；
  在线态写工具仍被拒；`--allow-write` 才放行（24 格写工具使用）。
- **协议负例**：tools/list 恰为 12 个；未知工具 → JSON-RPC error；未知字段/显式 null/类型错误/
  夹带 caller 参数 → SDK 参数错误（isError、无 structuredContent，区别于业务码）；`mcp --bogus`
  → 2；握手+列工具+EOF 不修改设置或实例目录。
- **业务负例差分**：不存在实例（3）、空更新（2）、重名/保留名（4）、TTL ms（2）、未知设置键（2）、
  非法枚举（4）、等待超时（6）。
- **深度/配额**：无父 A→B→C 可、D 拒；global→A→B 可、G3 拒；8 用户实例后第 9 个拒（4）。
- **身份**：合法 caller 删自己后代可；改/删祖先、改自己、删无关实例拒（4）；失效 caller 的
  create 为已定稿差异（MCP 分派前拒 4；CLI 旧行为成功）；失效 caller 的 update 双方拒 4。
- **脱敏**：含 `token=` 的认证 URL 由 MCP 替换为 `[redacted-url]`，CLI 保留原值；MCP 响应无
  token/secret。MCP 进程不占 GUI 互斥体（先起 MCP、再起 GUI，MCP 能看到 running）。

运行（工作区根目录）：

```powershell
pwsh -File DSH_Launch_Console\tests\test-cli-mcp-diff.ps1 -Exe .dev\m4-test\bin\dsh-launch-console.exe -ExpectVersion 0.5.0
```

可选参数：`-WorkRoot <dir>`（默认 `<workspace>\.dev\m4-test\mcp-diff`）、`-SkipOnline`（跳过
在线半边与在线负例）、`-KeepTemp`、`-OnlineWaitSeconds 30`。

M2 初版 exe（10,946,048 B，SHA256 `ECB0C4B1…`）初验：CLI 回归 256 passed/0 failed；差分
**247 passed / 0 failed**（24/24 格全过）。真实 DSH 启动的成功 `start`、运行中 `open`/`stop`
与凭据返回路径、Linux/宿主互通、GUI 视觉与 M5 自动注册不在本脚本范围。

### M3 投影适配

M3 起 MCP 输出改为逐工具白名单投影（`src/mcp.rs` 的 `project_result` / `INSTANCE_FIELDS`，
不返回 `home`、`custom_home`、`token` 等）。差分脚本在比对时**只按该合同把 CLI 数据投影**
（不归一化 MCP 侧，MCP 多返回字段即失败），并在每一格对 MCP 的 structuredContent 与 content
文本断言不含 `token`/`home`/`custom_home`/auth/secret 字段及带认证参数的 URL。

## 生命周期与 MCP 协议测试（0.5.0 / M4）

`test-lifecycle-protocol.ps1` 在独立沙箱里通过隔离 GUI 真实启动一个 DSH（全局安装、空版本
实例、`--no-browser`、随机空闲端口、独立 DSH_HOME/数据/TEMP/互斥体），覆盖：

- CLI：create → start（约 5.6s 就绪）→ wait running → status → stop（端口释放）→ wait stopped
  → delete；运行中 start 结果含 token 字段（仅断言存在，不打印）。
- MCP：create → start → show/wait running → stop/wait stopped → delete；断言投影不含
  token/home/custom_home 等敏感字段，同时对照 CLI show 运行中仍带 token。
- 并发：CLI 后台 wait 期间 status <3s；MCP wait 挂起期间 status <3s 且 `settings_set`（写）
  不被等待阻塞 <3s；挂起 wait 最终以业务码 6 返回。
- 取消：`notifications/cancelled` 后挂起 wait 1.2s 内无响应（取消生效），服务器继续响应
  status 与后续 wait（码 6）。
- EOF/断管：wait（timeout 20s）挂起时关闭 stdin，或同时关闭 stdin+stdout，约 5.1s 内退出
  code 0（有界退出，不等 20s）；随后新起 MCP 重连正常。
- CLI 中断：杀掉挂起中的 CLI wait 进程后 GUI 仍响应、实例状态不变（无重放）。

运行（工作区根目录）：

```powershell
pwsh -File DSH_Launch_Console\tests\test-lifecycle-protocol.ps1 -Exe .dev\m4-test\bin\dsh-launch-console.exe -ExpectVersion 0.5.0
```

可选：`-WorkRoot <dir>`（默认 `<workspace>\.dev\m4-test\lifecycle`）、`-KeepTemp`、
`-OnlineWaitSeconds 30`、`-StartTimeoutSecs 60`。需要 Node.js 与全局 `@deepseek-ai/dsh`。

M3 exe（10,954,752 B，SHA256 `33EA36D4…`）Windows 验收：CLI 回归 256/0、差分 247/0
（24/24 格）、生命周期与协议 55/0，连续两遍一致。未验项见 `.dev\m4-test\acceptance-report-0.5.0-windows.md`。
