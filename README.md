# DSH Launch Console

DSH Launch Console 是 DeepSeek Harness（DSH）的桌面启动器。你可以在图形界面管理多个 DSH 实例，也可以让 **AI Agent 通过启动器内置的命令行接口（CLI）直接操作启动器**，无需模拟鼠标点击。

**[下载最新版本](https://github.com/CosmoSail/DSH_Launch_Console/releases/latest)** · [命令行与自动化](docs/cli.md) · [深色界面预览](docs/06-console-dark.png)

## 让 Agent 管理 DSH 实例

例如，验证一项新配置时，Agent 可以通过命令行让正在运行的启动器创建一个临时实例，为它分配独立端口和数据目录，启动服务并等待就绪。验证结束后，Agent 可以停止并清理这个临时实例，原来的工作实例继续运行。

Agent 可以读取启动器返回的 JSON 结果，判断服务是否就绪、配置是否冲突，再决定下一步。你也可以在桌面界面实时查看这些实例的状态。

## 安装与启动

| 系统 | 安装方式 |
| --- | --- |
| Windows | 下载 `DSH_Launch_Console-Setup-0.4.2.exe`，双击安装，无需管理员权限。 |
| Debian / Ubuntu（x86-64） | 下载 `.deb` 后，在下载目录运行 `sudo apt install ./dsh-launch-console_0.4.2_amd64.deb`。 |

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
