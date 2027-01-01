# Node.js 移植核对记录

对照 [SammySnake-d/fast-context-mcp @ 39d2560](https://github.com/SammySnake-d/fast-context-mcp/tree/39d2560/src) 与 Rust 基线 0a2aaef。这里记录源码核对和样本覆盖范围，不代表任意输入均可互换。

## 本次修复

| 原版入口 | Rust 实现 | 已验证的行为 |
|---|---|---|
| response-repair.mjs、core.mjs 的 _parseToolCall | src/agent/repair.rs | 修复无引号键、残缺的键引号和尾逗号。外层对象截断时恢复完整子命令及残缺 readfile。只有 restricted_exec 可以触发恢复执行 |
| salvageSearchEvidence | src/agent/evidence.rs | 从回答恢复文件、读行范围和正则。经 Tools::answer_path 校验真实文件与排除规则，合并同路径结果 |
| core.mjs 的轮次耗尽分支 | src/agent.rs、src/tools/mod.rs | 跨轮保留本地执行证据，即使历史消息被裁剪也可使用。空返回、无法解析或最后一轮仍请求工具时尝试恢复 |
| core.mjs 的 _parseResponse | src/rpc.rs | 处理替换字符、被未知字段遮住的工具标记，同时保留分片拼接和帧错误检查 |
| searchWithContent | src/agent.rs | 过滤短于 3 个 UTF-16 单元的搜索词，补充 exclude_paths、常见错误分类及建议，区分限流与空命中 |

正常且路径有效的 XML 回答优先。其次使用本次回答中明确的文件引用。两者都没有时，优先列出实际成功读取过的文件，其次考虑至少被两个不同正则命中的文件。恢复结果标注 `salvaged_response=true`，不进缓存。读过不代表相关，命中行只表示本地证据，不等于模型确认了业务逻辑。

## 核对后保留的差异

| 范围 | 差异及影响 |
|---|---|
| 原版历史恢复 | 原版扫描历史文本中的虚拟路径，可能包含无关文件。Rust 不从系统提示、目录树、源码正文提取历史路径，也不会只根据一次宽泛 grep 或 glob 列表推荐文件。显式空回答在有本地证据时可能得到候选 |
| 流与错误 | Node 优先取首个含标记的帧。Rust 拼接片段，限制解压大小，检查结束帧。HTTP 重试节奏、错误字符串、诊断字段不完全相同，Rust 不直接回显整段原始响应 |
| 目录树与过滤 | 原版 250 KiB 逐级降深度，Rust 64 KiB 分配预算并折叠连续目录。Rust 有默认生成目录过滤和全局 exclude_paths，Node 的 exclude_paths 主要用于目录树与指纹。目录可见性会影响模型选择 |
| 本地工具 | Node 调用外部 rg，有 30 秒子进程超时和 10 MiB 输出缓冲限制。Rust 为进程内搜索，有结果行数限制和整体时间预算。遍历顺序、glob、忽略文件、特殊字符截断、错误文案未穷举验证。整体超时不能中断已经阻塞的系统读取 |
| 缓存 | Node 对最多 5000 个文件计算散列，Rust 达到该上限就跳过缓存。Rust 键包含请求与模型等参数，未像原版一样归一化排除列表顺序。Node JWT 按 key 缓存，Rust 缓存当前凭证并处理 401/403 重读 |
| 凭证和 TLS | 按本机需求 MCP 仅返回凭证长度及来源。未移植关闭证书校验的 FC_ALLOW_INSECURE_TLS 开关 |
| 超时与轮次 | Rust 增加总时间预算、临近超时提前收敛、受轮数限制的空答案重试。原版单轮超时和无效命令最多补偿两轮的机制仍保留 |

## 检查方法

在相邻目录放置已安装依赖的原版仓库和 Rust 仓库，从 Rust 根目录运行以下命令。

```sh
node tests/node-repair.mjs | cmp tests/fixtures/repair.json -
node --test ../fast-context-mcp/test/response-repair.test.mjs ../fast-context-mcp/test/core-internals.test.mjs ../fast-context-mcp/test/parse-answer.test.mjs
cargo test --locked
cargo clippy --locked --all-targets -- -D warnings
python3 scripts/parity_diff.py --suite all
```

固定样本包括五个命令和三个非结构化结果。dispatch_replay 用模拟远端回复驱动真实 Rust 工具循环，测试数据为最小 Python 文件。它没有重放 MIA 当时未保存的原始响应。另已比对默认系统提示、强制回答文本与单命令工具定义。tests/compat.rs 与 tests/tools.rs 分别验证 Node 编码样本和本地工具样本。

美家团线上复测使用 MIA 的第四条完整查询，关闭结果缓存。服务端返回 resource_exhausted，本次没有可用于判断线上召回率的结果。

## 本地 HTTP 回环对照

examples/http_probe.rs 和 Node 测试副本都把同一份固定 Connect gzip 请求发送到 127.0.0.1。模拟服务器只记录请求，不连接外网。两次请求的解压后消息都是 614 字节，SHA-256 都是 f13d9b090e9a565fd46177dd01603771fb84f8d11dfecdaae302903a52e725be。

可观察的 HTTP 差异来自客户端运行时：

* Node Fetch 自动添加 accept-language、sec-fetch-mode、connection
* reqwest 添加 accept: */*
* Content-Type、Connect 版本、gzip 头、User-Agent、Sentry 头、路径及请求正文一致

这些差异不是 Connect 或 Protobuf 字段。Rust 没有为了规避服务端策略伪造 TLS 或浏览器指纹。

错误和重试已经对齐到 Node 的边界。GetUserJwt、限流 unary 和流式 RPC 都最多三次尝试，网络错误、429 和 5xx 使用 1 秒、2 秒退避，401/403 只触发一次凭证重读。最终错误保留 HTTP 状态、服务端 code/message 和 Retry-After，并脱敏 API key、JWT、长 token。429 或 resource_exhausted 会设置进程内冷却，避免多个本地调用继续轰击已耗尽的额度。FC_TEST_BASE_URL 只用于本地模拟，默认不会改变真实地址。
