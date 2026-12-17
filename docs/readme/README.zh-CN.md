<p align="center"><img src="../assets/logo.svg" alt="AmpUp Memory 标志" width="96" height="96"></p>

# AmpUp Memory

[![CI](https://github.com/A79-ai/ampup-memory/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/A79-ai/ampup-memory/actions/workflows/ci.yml?query=branch%3Amain)
[![License: Apache-2.0](https://img.shields.io/github/license/A79-ai/ampup-memory)](../../LICENSE)
[![Release](https://img.shields.io/github/v/release/A79-ai/ampup-memory?filter=v0.2.*&label=release&color=brightgreen)](https://github.com/A79-ai/ampup-memory/releases)
[![PyPI](https://img.shields.io/pypi/v/ampup-memory?label=PyPI%20ampup-memory&color=brightgreen)](https://pypi.org/project/ampup-memory/)
[![npm](https://img.shields.io/npm/v/ampup-memory?label=npm%20ampup-memory&color=brightgreen)](https://www.npmjs.com/package/ampup-memory)

[English](../../README.md) · 简体中文 · [日本語](README.ja.md) · [한국어](README.ko.md)

> 本文译自英文 README（[6061e1a](https://github.com/A79-ai/ampup-memory/blob/6061e1a/README.md)），只翻译了开头和快速上手部分。如有出入，以[英文版](../../README.md)为准。

你的编程 Agent 每个会话都在重读同样的文件、重犯同样的错误。AmpUp Memory 会从过去的运行中学习哪些做法有效，并把这些建议交给下一次运行。它在你的电脑上本地运行，用 Rust 编写；配合 Claude Code 使用时，无需设置 API key。

```bash
curl -fsSL https://raw.githubusercontent.com/A79-ai/ampup-memory/main/install.sh | sh
```

然后用[三条命令](#index-sessions)看看最近 30 天的 Claude Code 会话里，哪些内容被重复读取了。

<p align="center"><img src="../assets/readme/learn-loop.gif" alt="过去的三个会话在得出正确答案前，都走了同样的两段弯路。AmpUp Memory 从中学到一条建议笔记：何时使用、成功的运行做对了什么、要避开哪段弯路。下一个会话带着这条笔记开始，没走弯路就得出了正确答案。" width="820"><br><sub>工作原理：它从你过去的会话中学到一条笔记，再交给下一个会话</sub></p>

**[文档](https://docs.ampup.ai/ampup-memory/overview)** · **[官网](https://www.ampup.ai/ampup-memory)** ·
[快速上手](https://docs.ampup.ai/ampup-memory/quickstart) · [基准测试](../../benchmarks/README.md)（均为英文）

如果它对你有用，点个 Star 能帮更多人发现它。

## 公开基准测试结果

<p align="center">
  <img alt="六个公开基准测试上，不使用与使用 AmpUp Memory 的准确率。ORCA-bench 6.3% 到 35.2% (+28.9)。DolphinBench 46.5% 到 71.9% (+25.4，留出测试集)。CRMArena-Pro 57.6% 到 76.7% (+19.1)。ALFWorld 79.1% 到 97.8% (+18.7)。SWE-ContextBench 27.6% 到 30.6% (+3.0)。τ²-bench banking 27.8% 到 30.9% (+3.1，在噪声范围内)。" src="../../benchmarks/results.svg" width="860">
</p>

- **ORCA-bench**：根因定位准确率 6.3% → 35.2%（**+28.9** 个百分点，95% CI [+20.4, +37.5]），每个任务的成本降低
  26.3%（Claude Haiku 5.5，建议从 454 次运行中学得）。
- **CRMArena-Pro**：CRM 问题答对率 57.6% → 76.7%（**+19.1** 个百分点，95% CI [+14.5, +23.9]），每个问题的成本降低
  49.6%（Claude Haiku 5.5 搭配 SQL，建议从 660 次运行中学得）。
- **DolphinBench**：助手请求完成率 46.5% → 71.9%（**+25.4** 个百分点，95% CI [+19.7, +31.1]），在留出的测试请求上测得；
  每个任务的成本更高，为 $0.0096，对照组为 $0.00722（Claude Haiku 5.5，建议从 180 次运行中学得）。
- **不是召回引擎**：它的目标是在多次运行中不断变好，而不是从一段对话里找回某个事实；在 LoCoMo 和 LongMemEval 上，Mem0
  的得分更高（[原因](../../README.md#how-it-compares)）。

每项结果的方法、置信区间、逐任务得分和评测框架，都在 [benchmarks](../../benchmarks/README.md)（英文）中。

## 快速上手

### 1. 安装

```bash
curl -fsSL https://raw.githubusercontent.com/A79-ai/ampup-memory/main/install.sh | sh
```

这会把 `ampup-memory`（服务端和 CLI）和 `ampup-memory-client`（Agent 端）安装到 `~/.local/bin`。支持 macOS 13.4
及以上版本（Apple Silicon 或 Intel），以及 glibc 2.39 及以上的 Linux（Ubuntu 24.04、Debian 13 或更新版本）。包括
Windows 在内的其他安装方式，见[英文 README](../../README.md#other-ways-to-install)。

<a id="index-sessions"></a>

### 2. 索引你的 Claude Code 会话并打开界面

如果你在用 Claude Code，最近 30 天的会话已经保存在你的电脑上了。三条命令就能把它们变成一个可以在浏览器里打开的记忆：

```bash
# 在本机启动记忆服务。AMPUP_MEMORY_LLM=claude 会通过你已登录的 Claude Code 调用模型，
# 所以无需设置 API key。
AMPUP_MEMORY_LLM=claude ampup-memory serve --local --background   # 数据保存在 ~/.ampup-memory

# 索引你的 Claude Code 会话（~/.claude/projects，最近 30 天）
ampup-memory-client index --estimate   # 预估要处理多少会话和 token，不做任何改动
ampup-memory-client index --open       # 发送会话，并在浏览器中打开 Memory Replay

# 打开界面
ampup-memory studio                    # 打开 http://127.0.0.1:8080/studio/
```

**界面就是 Studio，地址是 <http://127.0.0.1:8080/studio/>。** 它由本地服务直接提供，无需另外安装或登录。

`index --open` 会打开 **Memory Replay**：你的会话重复查找了哪些内容、因此浪费了多少 token，以及从你的纠正中总结出的建议。

在 Studio 中：

- **Facts**：记忆从你的会话中学到的事实，按主题分组。
- **Search → Look up**：就你的代码或决策提问，得到与 Agent 拿到的相同的事实，每条都链接到对应的会话。
- **Traces**：每个会话，以及它收到的建议。

<p align="center"><img src="../assets/readme/studio-facts.png" alt="Studio 的 Facts 页面：billing deploy 实体下的两条事实，每条都引用了它所来自的笔记" width="760"><br><sub>Studio 的 Facts 页面（示例数据）</sub></p>

会话导入后即可搜索。事实在后台提取：几分钟内就会出现第一批，一整个月的会话则需要更久。**建议（Advice）** 最后出现，因为记忆要从过往的结果中学习。

记忆保存在你本机的 `~/.ampup-memory` 中。会话发送前，看起来像密钥的字符串会被脱敏；模型调用也都经由你自己的 Claude Code。

### 3. 让它持续学习

安装 Claude Code 插件后，每个新会话开始时都会请求建议，结束时会把经验写入记忆：

```text
/plugin marketplace add A79-ai/ampup-memory
/plugin install ampup-memory@ampup-memory
```

在 Claude 桌面应用中，`/plugin` 会打开插件设置：依次点击 **Add** → **Add marketplace**，粘贴
`https://github.com/A79-ai/ampup-memory`，然后安装 **AmpUp Memory**。装好插件后，`/ampup-memory:index` 会替你完成索引这一步。如果
8080 端口上没有服务在运行，插件会自动启动本地服务（设置 `AMPUP_MEMORY_AUTOSTART=0` 可关闭）。其他 Agent 的用法见
[coding agents](https://docs.ampup.ai/ampup-memory/coding-agents)（英文）。

Cursor 或 VS Code：一键添加正在运行的服务的 MCP 工具（[托管服务和 hooks 的配置方法](https://docs.ampup.ai/ampup-memory/coding-agents#cursor-and-vs-code-in-one-click)）。

[![Add to Cursor](https://cursor.com/deeplink/mcp-install-dark.svg)](https://cursor.com/en/install-mcp?name=ampup-memory&config=eyJ1cmwiOiJodHRwOi8vMTI3LjAuMC4xOjgwODAvbWNwIn0%3D)
[![Add to VS Code](https://img.shields.io/badge/VS_Code-Add_AmpUp_Memory-0098FF?logo=visualstudiocode&logoColor=white)](https://vscode.dev/redirect/mcp/install?name=ampup-memory&config=%7B%22type%22%3A%22http%22%2C%22url%22%3A%22http%3A%2F%2F127.0.0.1%3A8080%2Fmcp%22%7D)

如果想在不开终端的情况下让服务一直运行，可以把它安装为后台服务（macOS 上是 LaunchAgent，Linux 上是 systemd 用户单元）：

```bash
AMPUP_MEMORY_LLM=claude ampup-memory service install   # 立即启动，登录时启动，停止后自动重启
ampup-memory service status                            # 另有 logs、restart、uninstall（数据会保留）
```

不想自己运行任何东西？[托管版 AmpUp Memory](https://memory.ampup.ai/?utm_source=github&utm_medium=readme&utm_content=zh-CN)
只需要插件，Starter 套餐前 30 天免费（[托管版快速上手](https://docs.ampup.ai/ampup-memory/quickstart#hosted)）。

## 更多内容（英文）

- [工作原理](../../README.md#how-it-works)：学习闭环的流程图
- [界面截图](../../README.md#see-it)：Studio 的 Advice、Traces 和 Skills 页面
- [为什么选择 AmpUp Memory](../../README.md#why-ampup-memory)：与 `CLAUDE.md`、RAG 和事实记忆（Mem0、Zep）的对比
- [在代码中使用](../../README.md#use-it-from-code)：HTTP API、Python 客户端和离线模式
- [连接你的工作数据](../../README.md#connect-your-work)：git、GitHub、Linear、Sentry、Slack
- [横向对比](../../README.md#how-it-compares)：与 Mem0 和 OpenViking 在同一基准上的对比
- [文档](https://docs.ampup.ai/ampup-memory/overview) · [贡献指南](../../.github/CONTRIBUTING.md)

翻译有误或读起来不自然？欢迎提 issue 或 PR。

## 许可证

Apache-2.0，见 [LICENSE](../../LICENSE)。
