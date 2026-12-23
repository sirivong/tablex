[English](README.md) | 简体中文

<img src=".github/logo.png" align="right" width="80" height="80" alt="tablex" />

# tablex

一款快速、原生、跨平台的数据库客户端，使用 Rust、[GPUI](https://www.gpui.rs/) 和 [GPUI Kit](https://gpui-kit.com/) 编写。

- 一个原生应用，覆盖 macOS、Linux 和 Windows。主要在 macOS 上开发，Linux 和 Windows 版本目前为预览版。
- 各数据库通过驱动插件支持：应用在运行时按需下载、校验并加载驱动。
- 查询结果以 Apache Arrow 格式从驱动直接传到支持虚拟滚动的数据表格。

![tablex 的深色和浅色主题](.github/screenshots/hero-zh-CN.png)

## 支持的数据库

<p>
<img src="https://img.shields.io/badge/PostgreSQL-4169E1?logo=postgresql&logoColor=white" alt="PostgreSQL" />
<img src="https://img.shields.io/badge/MySQL-4479A1?logo=mysql&logoColor=white" alt="MySQL" />
<img src="https://img.shields.io/badge/MariaDB-003545?logo=mariadb&logoColor=white" alt="MariaDB" />
<img src="https://img.shields.io/badge/SQL%20Server-CC2927?logo=microsoftsqlserver&logoColor=white" alt="SQL Server" />
<img src="https://img.shields.io/badge/Oracle-F80000?logo=oracle&logoColor=white" alt="Oracle" />
<img src="https://img.shields.io/badge/IBM%20Db2-054ADA?logo=ibm&logoColor=white" alt="IBM Db2" />
<img src="https://img.shields.io/badge/Firebird-F40F02?logo=firebird&logoColor=white" alt="Firebird" />
<img src="https://img.shields.io/badge/Trino-DD00A1?logo=trino&logoColor=white" alt="Trino" />
<img src="https://img.shields.io/badge/Cassandra-1287B1?logo=apachecassandra&logoColor=white" alt="Cassandra" />
<img src="https://img.shields.io/badge/ScyllaDB-6CD5E7?logo=scylladb&logoColor=black" alt="ScyllaDB" />
<img src="https://img.shields.io/badge/DynamoDB-5B6EE1" alt="Amazon DynamoDB" />
<img src="https://img.shields.io/badge/Elasticsearch-00A7A0?logo=elasticsearch&logoColor=white" alt="Elasticsearch" />
<img src="https://img.shields.io/badge/OpenSearch-2F81D8?logo=opensearch&logoColor=white" alt="OpenSearch" />
<img src="https://img.shields.io/badge/Kafka-231F20?logo=apachekafka&logoColor=white" alt="Apache Kafka" />
<img src="https://img.shields.io/badge/NATS-27AAE1?logo=natsdotio&logoColor=white" alt="NATS" />
<img src="https://img.shields.io/badge/SQLite-003B57?logo=sqlite&logoColor=white" alt="SQLite" />
<img src="https://img.shields.io/badge/DuckDB-FFF000?logo=duckdb&logoColor=black" alt="DuckDB" />
<img src="https://img.shields.io/badge/ClickHouse-FFCC01?logo=clickhouse&logoColor=black" alt="ClickHouse" />
<img src="https://img.shields.io/badge/MongoDB-47A248?logo=mongodb&logoColor=white" alt="MongoDB" />
<img src="https://img.shields.io/badge/Redis-DC382D?logo=redis&logoColor=white" alt="Redis" />
<img src="https://img.shields.io/badge/Valkey-6983FF" alt="Valkey" />
<img src="https://img.shields.io/badge/CockroachDB-6933FF?logo=cockroachlabs&logoColor=white" alt="CockroachDB" />
<img src="https://img.shields.io/badge/TiDB-DC150B?logo=tidb&logoColor=white" alt="TiDB" />
<img src="https://img.shields.io/badge/Supabase-3FCF8E?logo=supabase&logoColor=white" alt="Supabase" />
<img src="https://img.shields.io/badge/Amazon%20Redshift-8C4FFF?logo=amazonredshift&logoColor=white" alt="Amazon Redshift" />
<a href="https://tablex-org.github.io/docs/introduction.html#databases"><img src="https://img.shields.io/badge/and%20more-555555" alt="and more" /></a>
</p>

每种数据库都有各自的驱动，在应用内的**驱动管理器**（Driver Manager）中安装。[完整列表](https://tablex-org.github.io/docs/introduction.html#databases)还包括使用上述协议的各类服务器和云服务。

**国产及国内常用数据库**：tablex 为 TiDB、OceanBase、StarRocks、Apache Doris 和 Databend 提供了连接预设。它们沿用 MySQL 或 PostgreSQL 驱动：在“新建连接”（New Connection）对话框中点选对应的图标，端口和默认用户会自动填好；某个数据库缺少的功能（例如执行计划、进程列表、备份）会在应用中关闭，而不是弹出错误。

## 功能

- 连接树：支持文件夹、搜索、SSH 隧道，并可从其他客户端导入连接。
- 数据表格：支持行内编辑、暂存修改、筛选、单元格和行详情面板、复制与导出。
- SQL 和 MongoDB 查询编辑器：支持自动补全、查询历史和已保存的脚本。
- 标签页、可拖拽的分屏、命令面板，以及表和数据库的关系图。
- 用自己的查询搭建仪表盘；支持的数据库还有服务器仪表盘和进程列表。
- 结构与数据对比、数据迁移、导入（CSV、JSON）、导出（CSV、JSON、XML、Excel、Parquet）、备份与恢复、定时任务。
- 界面语言：英语、越南语和简体中文（beta）。欢迎改进任何翻译，详见 [`CONTRIBUTING-translations.md`](CONTRIBUTING-translations.md)。
- AI 助手（Anthropic、OpenAI、兼容 OpenAI 的服务器、Ollama）：能读取表结构，并按你为每个连接设定的权限执行查询；任何修改数据的语句都会先征求你的同意。
- `tablex-mcp`：基于你已保存连接的独立 MCP 服务器，在驱动管理器 → Tools 中安装。在 macOS 上，请先运行一次 `tablex-mcp --authorize-keychain`（或在那里使用 Allow Keychain access），这样它读取已保存的密码时就不会弹出提示；安装后运行一次即可，之后只有当 macOS 在更新后再次询问时才需要重新运行（发布版本使用固定的证书签名，因此“始终允许”通常能在更新后保留）。它支持 stdio，也可以加上 `--http` 使用 Streamable HTTP；详见 [`apps/tablex-mcp/README.md`](apps/tablex-mcp/README.md)。

## 安全说明

- 在 macOS 上，已保存的密码和主密钥存放在钥匙串（Keychain）中。在 Linux（Secret Service）和 Windows（凭据管理器）上，任何以你的用户身份运行的程序都可以不经提示读取已保存的主密钥。
- SSH 隧道打开期间会监听一个本地端口，同一台机器上的其他用户可以连接该端口，和 `ssh -L` 的情况相同。

## 截图

<table>
  <tr>
    <td><img src=".github/screenshots/dashboards.png" alt="由已保存查询组成的仪表盘，包含图表和数字" /></td>
    <td><img src=".github/screenshots/server-dashboard.png" alt="PostgreSQL 连接的服务器仪表盘" /></td>
  </tr>
  <tr>
    <td align="center">用自己的查询搭建仪表盘</td>
    <td align="center">服务器仪表盘：会话、吞吐量、锁、耗时最长的查询</td>
  </tr>
  <tr>
    <td><img src=".github/screenshots/assistant-approval.png" alt="AI 助手在执行危险语句前征求同意" /></td>
    <td><img src=".github/screenshots/mongodb.png" alt="数据表格中的一个 MongoDB 集合" /></td>
  </tr>
  <tr>
    <td align="center">AI 助手在任何修改之前都会先询问，并指出哪里有风险</td>
    <td align="center">MongoDB 文档使用同一个数据表格</td>
  </tr>
  <tr>
    <td><img src=".github/screenshots/diagram.png" alt="数据库关系图" /></td>
    <td><img src=".github/screenshots/data-files.png" alt="以视图形式打开的 CSV、JSON 和 Parquet 文件" /></td>
  </tr>
  <tr>
    <td align="center">数据库关系图</td>
    <td align="center">把 CSV、JSON 和 Parquet 文件当作表来查询</td>
  </tr>
  <tr>
    <td><img src=".github/screenshots/query-history.png" alt="选中一条失败记录的查询历史" /></td>
    <td><img src=".github/screenshots/driver-manager.png" alt="列出各数据库驱动的驱动管理器" /></td>
  </tr>
  <tr>
    <td align="center">跨所有连接的查询历史</td>
    <td align="center">在驱动管理器中安装和更新驱动</td>
  </tr>
</table>

截图使用的是应用内置的示例数据。

## 下载

**macOS：** macOS 12 或更高版本，从[最新发布版](https://github.com/tablex-org/tablex/releases/latest)下载适合你的 Mac（Apple 芯片或 Intel）的 `.dmg`，把 tablex 拖到“应用程序”中。应用尚未经过公证，首次启动时请右键点击并选择**打开**确认。数据库在应用内的**驱动管理器**中添加。

**Linux（预览版）：** 从[最新发布版](https://github.com/tablex-org/tablex/releases/latest)下载 `tablex-<version>-linux-x86_64` 或 `-linux-aarch64`，格式为 `.tar.gz` 或 `.AppImage`。需要 glibc 2.31 或更高版本（Debian 11、Ubuntu 20.04、RHEL 9 及更新的发行版）、Wayland 或 X11 会话，以及 Vulkan 或 OpenGL 驱动。AppImage 请先执行 `chmod +x` 再启动；tar 包在解压的目录中直接运行。

**Windows（预览版）：** 适用于 x86_64 的 Windows 10 或 11，以及 Arm 上的 Windows 11（`aarch64`），同样从该发布页下载。运行 `tablex-<version>-windows-x86_64-setup.exe`（Arm 上为 `-windows-aarch64-setup.exe`）：它只为当前用户安装 tablex（无需管理员权限，也无需安装其他组件），并添加到开始菜单和“设置 > 应用 > 已安装的应用”，更新的安装程序会原地升级；卸载时会保留你的连接和设置。也可以下载便携版 `tablex-<version>-windows-x86_64.zip`，解压后运行 `tablex.exe`。两者目前都没有代码签名，所以首次运行时 SmartScreen 会要求确认：点击**更多信息** > **仍要运行**。

Windows 安装程序版本可以在应用内自行更新（**Install & Restart**）。便携版 zip 和 Linux 版本不能自动更新：应用会提示有新版本，并打开它的发布页面。

## 从源码构建

要求：较新的稳定版 Rust 工具链；在 Linux 上还需要常见的 GPUI 系统依赖包（Wayland / X11、fontconfig、Vulkan）。

```bash
# the app
cargo run -p tablex-gpui

# the drivers, built and packaged for local use (the debug app reads dist/drivers/)
rust-engine/scripts/dev-drivers.sh
```

发布配置（dist）构建与 macOS 应用打包：

```bash
cargo build --profile dist -p tablex-gpui
scripts/bundle-macos.sh
```

## 测试

```bash
cargo test -p tablex-gpui -p tablex-mcp
cargo test --manifest-path rust-engine/Cargo.toml
python3 -m unittest discover scripts/tests
```

需要真实数据库的测试默认被忽略；它们读取 `TABLEX_TEST_*` 连接字符串。`rust-engine/scripts/README.md` 列出了一些脚本，用于启动部分测试所需的临时 SSH 和 TLS 服务器。

## 目录结构

| 路径 | 说明 |
| --- | --- |
| `apps/tablex-gpui` | 桌面应用 |
| `apps/tablex-mcp` | MCP 服务器 |
| `rust-engine/crates/dbengine-*` | 驱动插件 |
| `rust-engine/crates/engine-*` | 驱动宿主、驱动开发包、连接、AI 和 Agent 层 |
| `rust-engine/scripts`、`scripts` | 驱动打包、发布和开发工具 |

## 许可证

自 0.1.19 起采用 Apache-2.0；0.1.18 及更早的版本采用 AGPL-3.0。见 `LICENSE` 和 `NOTICE`。名称和标志不在许可证的授权范围内：见 [TRADEMARKS.md](TRADEMARKS.md)。tablex 所使用的各个库保留各自的许可证，见 `licenses/`。

## 反馈

请通过 GitHub issues 提交缺陷报告、功能请求，以及参与开发讨论。

## 支持

tablex 免费且开源。如果它为你节省了时间，欢迎通过 [GitHub Sponsors](https://github.com/sponsors/huydangg) 支持开发。每月赞助 100 美元的公司会在这里展示标志。
