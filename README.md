# fast-context-rs

用自然语言定位代码。向 MCP 客户端提问「结账时在哪里计算折扣？」，服务会返回相关文件、行号范围和可继续搜索的关键词。

本项目是 [SammySnake-d/fast-context-mcp](https://github.com/SammySnake-d/fast-context-mcp) 的非官方 Rust 移植版，基于上游 [v1.3.2 对应的源码快照 39d2560](https://github.com/SammySnake-d/fast-context-mcp/tree/39d2560d241a1aac167f6bbbc4660edcf231dc59)。协议、提示词、工具定义和兼容性测试的参考实现均来自该项目。感谢原作者和贡献者。保留上游 [MIT 许可证](LICENSE)。

## 运行方式

- **单文件部署**。编译后只需 `fast-context-mcp-rs`，运行时无需 Node.js、外部 `rg` 或单独安装 SQLite。
- **按需初始化**。先通过 stdio 完成 MCP 握手，首次检索时再读取登录状态、建立 HTTP 客户端并获取 JWT。
- **进程内搜索**。使用 Rust 原生库执行 `rg`、`readfile`、`tree`、`ls` 和 `glob`，文件操作交给 Tokio 阻塞线程池。工具仅在本次请求指定的项目根目录内读取。

> **数据边界**：默认使用 Windsurf 云端服务，也支持切换至自定义的 OpenAI / Anthropic 兼容后端或本地模型服务（如 Ollama、llama.cpp）。查询、目录树及工具读取的代码片段会发送至当前配置的模型后端。请指定最小必要的项目根目录。`exclude_paths` 用于过滤搜索上下文，不能用作访问控制。

## 多模型后端配置

未配置任何新选项时，默认使用 `windsurf`（与原版行为 100% 兼容）。支持通过**配置文件**和**环境变量**切换至任意兼容 OpenAI 协议或 Anthropic 协议的模型服务，优先级从高到低为：

`环境变量 > 激活的 profile > 配置文件顶层字段 > 默认值（windsurf）`

### 配置文件路径

1. 环境变量 `FC_CONFIG` 指定的路径（显式指定但文件不存在或格式错误时直接报错，不静默回退）
2. 默认路径：
   - macOS / Linux：`$XDG_CONFIG_HOME/fast-context/config.json`（未设置 `XDG_CONFIG_HOME` 时为 `~/.config/fast-context/config.json`）
   - Windows：`%APPDATA%\fast-context\config.json`

### 配置文件示例（含 `profiles` 切换）

```json
{
  "provider": "windsurf",
  "profile": "",
  "openai": {
    "base_url": "https://api.openai.com/v1",
    "api_key": "",
    "model": "gpt-4.1-mini",
    "max_tokens": 4096,
    "temperature": 0.0,
    "extra_headers": {}
  },
  "anthropic": {
    "base_url": "https://api.anthropic.com",
    "api_key": "",
    "model": "claude-haiku-4-5-20251001",
    "max_tokens": 4096,
    "temperature": 0.0,
    "anthropic_version": "2023-06-01",
    "extra_headers": {}
  },
  "profiles": {
    "deepseek": {
      "provider": "openai",
      "base_url": "https://api.deepseek.com/v1",
      "model": "deepseek-chat"
    },
    "ollama-qwen": {
      "provider": "openai",
      "base_url": "http://127.0.0.1:11434/v1",
      "model": "qwen2.5-coder:14b"
    },
    "claude-haiku": {
      "provider": "anthropic",
      "base_url": "https://api.anthropic.com",
      "model": "claude-haiku-4-5-20251001",
      "anthropic_version": "2023-06-01"
    }
  }
}
```

- 配置文件中 `api_key` 可留空，会自动回退读取对应环境变量（`FC_OPENAI_API_KEY` / `OPENAI_API_KEY` 或 `FC_ANTHROPIC_API_KEY` / `ANTHROPIC_API_KEY`）。
- 使用本地模型服务（如 Ollama、llama.cpp）时，若 `api_key` 为空则不发送 `Authorization` 请求头，且访问 `127.0.0.1` / `localhost` / `[::1]` 时自动绕过系统代理。
- 可通过 `FC_PROFILE=ollama-qwen`（或在 JSON 顶层设置 `"profile": "ollama-qwen"`）快速切换预设配置。

### 纯环境变量接入示例（无需配置文件）

```sh
# 1. OpenAI 或兼容接口（DeepSeek / Qwen / 内部网关等）
FC_PROVIDER=openai \
FC_OPENAI_BASE_URL="https://api.openai.com/v1" \
FC_OPENAI_API_KEY="sk-..." \
FC_OPENAI_MODEL="gpt-4.1-mini" \
target/release/fast-context-mcp-rs

# 2. 本地 Ollama / llama.cpp（无需 API Key）
FC_PROVIDER=openai \
FC_OPENAI_BASE_URL="http://127.0.0.1:11434/v1" \
FC_OPENAI_MODEL="qwen2.5-coder:14b" \
target/release/fast-context-mcp-rs

# 3. Anthropic 协议
FC_PROVIDER=anthropic \
FC_ANTHROPIC_BASE_URL="https://api.anthropic.com" \
FC_ANTHROPIC_API_KEY="sk-ant-..." \
FC_ANTHROPIC_MODEL="claude-haiku-4-5-20251001" \
target/release/fast-context-mcp-rs
```

### 后端相关环境变量

| 环境变量 | 默认值 | 作用 |
| --- | --- | --- |
| FC_PROVIDER | windsurf | 后端协议：`windsurf` \| `openai` \| `anthropic` |
| FC_CONFIG | 默认用户路径 | 显式指定 JSON 配置文件路径 |
| FC_PROFILE | 空 | 激活配置文件中 `profiles` 下的命名配置 |
| FC_OPENAI_BASE_URL | https://api.openai.com/v1 | OpenAI 兼容端点（自动补全 `/chat/completions`，不重复拼接） |
| FC_OPENAI_API_KEY | 回退 OPENAI_API_KEY | OpenAI 鉴权密钥（本地服务可留空） |
| FC_OPENAI_MODEL | gpt-4.1-mini | OpenAI 协议使用的模型名 |
| FC_ANTHROPIC_BASE_URL | https://api.anthropic.com | Anthropic 兼容端点（自动补全 `/v1/messages`，不重复拼接） |
| FC_ANTHROPIC_API_KEY | 回退 ANTHROPIC_API_KEY | Anthropic 鉴权密钥 |
| FC_ANTHROPIC_MODEL | claude-haiku-4-5-20251001 | Anthropic 协议使用的模型名 |
| FC_ANTHROPIC_VERSION | 2023-06-01 | `anthropic-version` 请求头 |
| FC_MAX_TOKENS / FC_TEMPERATURE | 4096 / 0.0 | OpenAI / Anthropic 通用采样与输出长度覆盖 |

## 快速开始

使用支持 Rust 2024 edition 的近期稳定版 Rust 和系统编译工具链。当前已在 macOS Apple Silicon 上验证。

```sh
git clone "https://github.com/Akarin-Akari/fast-context-rs.git"
cd "fast-context-rs"
cargo build --release --locked
```

可执行文件位于 `target/release/fast-context-mcp-rs`。直接运行时，它会等待客户端从标准输入发送 JSON-RPC 请求。可用 Python 3 做一次无需登录的握手检查。

```sh
python3 "scripts/e2e.py" "target/release/fast-context-mcp-rs" 0
```

实际检索优先读取进程环境变量 `WINDSURF_API_KEY`。未设置时尝试读取本机 Devin 或 Windsurf 登录状态。若希望跟随本地客户端切换账号，请移除启动环境中遗留的旧密钥。请勿将密钥提交到仓库。

## 配置 MCP 客户端

把下面的路径换成可执行文件的绝对路径。已有其他服务时只合并 `fast-context` 条目。配置生效后重新连接 MCP。

**Claude Code、Antigravity 和使用 mcpServers 的客户端**

```json
{
  "mcpServers": {
    "fast-context": {
      "command": "/absolute/path/to/fast-context-mcp-rs",
      "args": []
    }
  }
}
```

**Codex · config.toml**

```toml
[mcp_servers.fast-context]
command = "/absolute/path/to/fast-context-mcp-rs"
args = []
```

## 搜索示例

在仓库内使用 [示例项目](tests/demo) 调用 `fast_context_search`。将 `project_path` 换成本机示例目录的绝对路径。

```json
{
  "query": "Where is the checkout price discount calculated?",
  "project_path": "/absolute/path/to/fast-context-rs/tests/demo",
  "tree_depth": 3,
  "max_turns": 2,
  "max_results": 5,
  "exclude_paths": ["target", "node_modules"]
}
```

一次实际返回的节选，路径已简化。云端结果可能随查询和模型变化。

```text
Found 2 relevant files.

  [1/2] …/src/lib.rs (L1-4)
  [2/2] …/src/billing.rs (L1-3)

grep keywords: checkout, discount, checkout.*discount, discount.*checkout
```

| 参数 | 默认值 | 用途 |
| --- | --- | --- |
| query | 必填 | 描述要定位的行为或问题 |
| project_path | 进程工作目录 | 推荐明确指定项目绝对路径 |
| tree_depth | 3 | 1–6，大型仓库可先尝试 1–2 |
| max_turns | 3 | 1–5，多轮搜索会增加耗时和服务用量 |
| max_results | 10 | 1–30，限制返回文件数量 |
| exclude_paths | [] | 从初始目录树排除名称或 glob 模式 |

兼容工具 `extract_windsurf_key` 默认可见（`FC_HIDE_EXTRACT_WINDSURF_KEY_TOOL=0`），成功时只返回本地凭证的 `Length` 和 `Source`。它不会验证密钥有效性或修改配置。搜索仍优先使用进程环境中的 `WINDSURF_API_KEY`。

若需要在本地终端手动提取明文密钥，可使用独立的特权 CLI 子命令（不会通过 MCP 暴露给大模型）：

```sh
# Windows（以管理员身份运行终端）
fast-context-mcp-rs.exe extract-key

# macOS / Linux
sudo fast-context-mcp-rs extract-key
```

## 调优和排查

| 环境变量 | 默认值 | 作用 |
| --- | --- | --- |
| FC_MAX_TURNS / FC_MAX_COMMANDS | 3 / 8 | 默认搜索轮数和每轮声明的命令数 |
| FC_TOTAL_TIMEOUT_MS | 90000 | 整次检索的等待上限（1000–600000 ms）。时间不足时提前请求最终答案。客户端可设置更短的独立超时 |
| FC_INCLUDE_GENERATED | 0 | 设为 1 恢复依赖、构建目录和 Git 内部目录的遍历。显式 exclude_paths 仍生效 |
| FC_PERF | 0 | 设为 1 将目录树、指纹、登录、RPC、工具批次和总耗时写入 stderr |
| FC_TIMEOUT_MS | 30000 | 单轮流式 RPC 超时参数，重试可能增加总耗时 |
| FC_RESULT_MAX_LINES / FC_LINE_MAX_CHARS | 50 / 250 | 常规工具输出的行数和每行长度限制 |
| FC_CACHE_TTL_MS / FC_CACHE_MAX_ENTRIES | 300000 / 200 | 进程内查询缓存有效期和条目上限 |
| FC_CACHE_DISABLED | 0 | 设为 1 跳过查询缓存，保留 JWT 缓存 |
| FC_TRACE | 0 | 设为 1 将调用阶段和命令数输出到 stderr |
| FC_HIDE_EXTRACT_WINDSURF_KEY_TOOL | 0 | 设为 1 隐藏凭证状态工具 |

查询缓存只采样前 5,000 个普通文件的路径、修改时间和大小。大型仓库疑似返回旧结果时可关闭缓存。递归搜索与 glob 跳过符号链接，多文件匹配顺序可能与上游并行 ripgrep 不同。后端协议可能变动，版本相关覆盖项见 [RPC 实现](src/rpc.rs)。

## 测试与性能

```sh
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
cargo fmt --check
python3 "scripts/bench.py" "target/release/fast-context-mcp-rs" 60
```

基准脚本分别启动 1、4、8 个并发客户端，每个样本新建服务进程。输出依次为并发数、计时起点、样本数、P50、P95、P99、最大耗时（毫秒）及达到或超过 5 ms 的次数。计时起点 `launch` 表示开始创建进程，`write` 表示开始写入握手请求。

在一台 Apple Silicon Mac 上，8 并发的 480 次握手从写入请求到完整响应的 P50 为 2.244 ms，P95 为 2.995 ms。单进程组首次运行曾耗时约 281 ms。系统缓存和调度会影响结果，5 ms 是优化目标。

下面的可选测试会向真实服务发送示例代码或发起认证，可能消耗服务配额。

```sh
FC_TRACE=1 FC_CACHE_DISABLED=1 python3 "scripts/e2e.py" "target/release/fast-context-mcp-rs" 2
FC_LIVE_JWT_TEST=1 cargo test --bin fast-context-mcp-rs live_refresh -- --ignored
```

### 复现上游兼容性测试

默认测试读取仓库自带的固定样本，使用模拟凭证。重新生成样本需要 Node.js、位于同级目录的原版 `fast-context-mcp` 及其 npm 依赖。先确认上游源码可信，生成脚本会执行其中的函数。仅原版采样需要调用其附带的 ripgrep。

```sh
node "tests/node-reference.mjs"
TZ=UTC node "tests/node-tools.mjs"
TZ=UTC FC_RESULT_MAX_LINES=3 FC_LINE_MAX_CHARS=21 node "tests/node-tools.mjs" "tests/fixtures/short.json"
cargo test --locked --test compat -- --include-ignored
node "tests/node-reference.mjs" "target/rust-frame.bin"
cargo test --locked --test tools
```

Protobuf 与未压缩帧逐字节对照。gzip 帧由两端交叉解码，比较解压后的内容。


### 大仓库检索

初始目录树按兄弟节点分配 64 KiB 预算。连续单子目录最多压缩 12 层，`tree_depth` 按展示层数计算。预算只限制目录提示，搜索仍可深入子目录。

默认跳过 `node_modules`、`target`、`dist`、`.venv`、`.venv-*`、`venv`、`__pycache__`、`.next`、`.gradle`，并停止向 `.git` 目录内递归。需要搜索这些目录时设置 `FC_INCLUDE_GENERATED=1`。`exclude_paths` 按文件名或仓库相对路径匹配，应用于目录树、缓存指纹、本地工具及返回路径。过滤用于控制搜索范围，不是访问控制机制。指纹扫描达到 5000 个文件时跳过结果缓存，以免漏掉后续文件变化。

离线性能测试可运行 `cargo run --release --example local_bench -- "/path/to/repo"`。它连续三次测量目录树、指纹及全仓库查找 CaptchaController.java 的耗时，不调用远端服务。
