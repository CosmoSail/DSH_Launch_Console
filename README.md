# DSH Launch Console

DSH Launch Console 是 DeepSeek Harness（DSH）的桌面启动器。你可以在图形界面管理多个 DSH 实例，也可以让 **AI Agent 直接管理实例**，无需模拟鼠标点击。

**[下载最新版本](https://github.com/CosmoSail/DSH_Launch_Console/releases/latest)** · [命令行与自动化](docs/cli.md) · [深色界面预览](docs/06-console-dark.png)

## 让 Agent 管理 DSH 实例

想试一项新配置，又不想打断当前工作？经你授权，Agent 可以创建一个使用独立端口和数据目录的临时实例，等服务就绪后验证配置，再停止并清理本次创建的实例。你能在桌面界面看到整个过程。

脚本可用 [CLI](docs/cli.md) 读取 JSON 结果。**0.5.0** 还提供 [MCP 工具](docs/mcp.md)：可在受支持的独立实例配置中启用注册，让 Agent 在实例内直接操作启动器，默认只读；写入操作须由你明确授权。也可以按文档手动接入第三方宿主。

## 安装与启动

| 系统 | 安装方式 |
| --- | --- |
| Windows | 下载 `DSH_Launch_Console-Setup-0.5.0.exe`，双击安装，无需管理员权限。 |
| Debian / Ubuntu（x86-64） | 下载 `.deb` 后，在下载目录运行 `sudo apt install ./dsh-launch-console_0.5.0_amd64.deb`。 |

启动器不包含 DSH。请先准备 **Node.js 18 或更高版本和 npm**。

1. 打开启动器，选择左侧的「全局实例」。
2. 如果还没安装 DSH，在「版本」页选择一个版本安装。已有全局安装可跳过此步。
3. 回到「概览」，点击「启动实例」。服务就绪后，点击「打开 Web UI」即可进入浏览器。

## 管理实例

![DSH Launch Console 控制台](docs/01-console-overview.png)

- **多实例**：点击「新建实例」，为不同项目配置端口、Profile 和独立数据目录。
- **版本管理**：全局实例使用系统安装的 DSH；自建实例可以单独安装其他版本。
- **界面设置**：可切换中文或英文、浅色或深色主题。Windows 支持最小化到系统托盘。

> **删除前请备份。** 在界面删除实例时，会一并删除其所有下级实例及对应托管目录中的数据和自装版本。

## 从源码构建

安装 Rust 工具链后，在仓库根目录运行 `cargo build --release --locked`。Debian / Ubuntu 可用 `sh build-linux.sh` 安装构建依赖并生成 `.deb`。

[测试说明](tests/README.md) · [版本记录](https://github.com/CosmoSail/DSH_Launch_Console/releases) · [MIT 许可证](LICENSE)
