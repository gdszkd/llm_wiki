# Changelog

本文档记录 `llm_wiki` 基于原版 `v0.6.13`（`e08cfce`）完成的 **Rust 核心引擎零减配重构** 及多轮实机验证与问题修复汇总。

---

## Rust Engine V2（`e08cfce..8f6339e`，2026-12）

> **设计原则**：100% 保留原版完整 UI 与全部功能，100% 向下兼容已有知识库目录且绝不修改用户原始源文档。

### 1. Rust 核心引擎与 10 万级文档扩展能力
- **Tantivy 持久化全文检索与混合搜索**（`src-tauri/src/commands/search_index.rs`、`src-tauri/src/commands/search.rs`、`src-tauri/src/api_server.rs`）：
  - 引入基于 Tantivy 的持久化倒排索引与中文/型号复合分词，显著提升大规模知识库检索速度。
  - 新增 `select_small_segments_to_merge` 碎片小段定点压缩与 `wait_merging_threads()`，在保持段数受控的同时避免 10 万文档库触发整库大段重写。
  - 修复知识库目录移动/重命名后 `meta_v1.json` 固化旧绝对路径导致检索返回空的问题，并加入路径安全边界校验与不可读文件 `(mtime, size)` 负缓存。
  - 新增 `canonicalize_best_effort`，解决符号链接目录下删除文件后索引与图谱缓存失效漏命中的问题；修复 `create_missing_wiki_page` 传相对路径导致失效为 No-op 的缺陷。
  - 跨库搜索 `llm_wiki_search_all` 改用按检索量纲（RRF / 词法）归一化的融合评分，避免无关库的弱 #1 反超精准库的强匹配结果。
- **SQLite 向量存储与统一单一账本**（`src-tauri/src/commands/vectorstore.rs`、`src-tauri/src/commands/ledger.rs`、`scripts/export_lancedb_vectors.py`）：
  - 向量检索采用有界 `BinaryHeap` Top-K 与 `spawn_blocking` 异步执行，拒绝 `NaN/Inf` 脏向量，并支持从旧 LanceDB 平滑迁移。
  - 引入 SQLite 单一事实账本（`ledger.db`）对账源文档与已摄取状态，加入 `legacy_json_imported` 标记防止旧 JSON 复活，并在 `content_sha256` 变更时清理过期二进制指纹，根治重复摄取。
  - 重型账本与文件同步命令全面异步化（`spawn_blocking`），超 5,000 条记录时对镜像 JSON 做 30s 节流。
- **图谱与知识树大规模优化**（`src-tauri/src/api_server.rs`、`src/components/layout/knowledge-tree.tsx`）：
  - 支持 10 万文档级图谱与目录树分页加载，避免首屏卡顿；内置单实例锁（`tauri-plugin-single-instance`）防多开争抢句柄。

### 2. 高精度文档解析与上游模型同步
- **MinerU 4.4.6 全接口适配**（`src-tauri/src/commands/mineru.rs`、`src/lib/mineru.ts`）：
  - 完整对接 MinerU 4.4.6 本地与云端 V1 接口，新增解析结果缓存（`mineru-cache`），哈希与缓存读写移入 `spawn_blocking`，临时文件采用 `Uuid::new_v4()` 且超长图片名保留扩展名并拼接短哈希防碰撞。
  - 修复 `localTier = "auto"` 时未向下映射 `localEffort`（`high` → `advanced`、`low` → `basic`）的问题，实现前后端一致。
- **上游 LLM 模型动态拉取与参数兼容**（`src-tauri/src/commands/llm_models.rs`、`src-tauri/src/agent/provider.rs`）：
  - 支持从上游 Provider 动态同步最新模型列表，解除写死限制；Google Provider 浅合并 `generationConfig` 保留 `maxOutputTokens`，不覆写用户自定义鉴权头。

### 3. 多知识库前后台无卡顿同步
- **独立多库文件监听与公平调度**（`src/lib/project-file-sync.ts`、`src/lib/ingest-queue.ts`、`src/lib/scheduled-import.ts`、`src/App.tsx`）：
  - 后台非当前激活的知识库保持独立文件监听与后台公平轮询摄取，彻底解决多库切换时的排队卡死与漏监听问题。
  - 引入 `activeWatchedProject` 与 `allProjectsRunId` 异步竞态保护，防止同库保存设置或快速切库时误杀前台 watcher 或错误关闭多库后台开关；按 `projectId` 隔离已处理任务去重集，关闭监听自动摘除。
  - 后台队列全面串行化：`syncAndKickBackgroundProject` 与 `enqueueInactiveProjectBatch` 统一走 `inactiveQueueWrite`，命中 live `bgBucket` 时直接经 `saveBackgroundBucket` 落盘且保护 `processing` 状态；晋升回前台前排空 `promoted.writeChain`。
  - 后台桶新增供应商限流自动冷却恢复（`usageLimitTimer`），触发限流时同步中止同桶并发兄弟 worker，并支持 `nonRetryable` 错误直接失败跳过无谓重试。
  - 定时导入移除来源按 `fileAlreadyDeleted` 分组批量清理，批量失败自动降级逐文件清理。

### 4. WebKit / WKWebView 内存占用深度治理
- **关窗隐藏至托盘瘦身**（`src-tauri/src/lib.rs`、`src-tauri/src/tray.rs`、`src/App.tsx`、`src/stores/wiki-store.ts`、`src/lib/project-file-tree-refresh.ts`、`src/components/layout/preview-panel.tsx`、`src/lib/wiki-graph.ts`）：
  - 窗口隐藏至系统托盘时自动卸载重 UI 树（`<AppLayout>`），原子清空 `fileTree`、`projectPathIndex`、`fileContent`、`previewContentPath` 及双图谱缓存（加 `cacheEpoch` 防在途构建回写），并跳过隐藏期间的全盘文件树 IPC 扫描。
  - 卸载前强刷未落盘的编辑器防抖内容，并与重挂载读盘串行化，确保隐藏再恢复不丢字、不空白。
- **根治 WebKit HTTP 闭包与定时器泄漏**（`src/lib/tauri-fetch.ts`、`src/lib/llm-client.ts`）：
  - 自研无泄漏 Tauri HTTP 传输层替代 `@tauri-apps/plugin-http@2.5.9` 原生 JS shim：隔离大请求体序列化帧防止被下游流闭包钉在 `WebKit Malloc`，确定性清理 `AbortSignal` 监听器，打破 `Response.clone` 循环引用，及时释放 `204/304` 空体与取消请求的 Rust `responseRid` 句柄。
  - 为 `streamChat` 的 30 分钟超时定时器与父级 abort 监听器补齐 `try/finally` 全路径清理，并显式取消异常退出的响应流。
- **高频数据结构与缓存降耗**（`src-tauri/src/commands/caption_cache.rs`、`src/lib/image-caption-pipeline.ts`、`src/stores/activity-store.ts`、`src/lib/knowledge-source-filter.ts`）：
  - 将图片配文缓存迁移至 Rust SQLite（`.llm-wiki/caption-cache.db`，WAL 模式 + 400 条分片 + 旧 JSON 自动一次性迁移），消除 WebView 整包解析大 JSON 的内存尖峰。
  - 活动日志限制上限（100 条 & 8,000 字符尾截断），避免长跑后内存无限增长；排序改用 `naturalCompare` 单例 `Intl.Collator`。

### 5. 摄取稳定性与 MCP / API 健壮性
- **忽略未闭合的确定性文件块**（`src/lib/ingest.ts`）：
  - 模型在输出末尾截断未闭合 `wiki/log.md`（不区分大小写）、`wiki/index.md`、`wiki/overview.md` 时，不再触发昂贵的 LLM 修复轮或误判整篇摄取失败，交由确定性逻辑兜底写入。
  - 统一前后台 Step 1 分析流错误兜底抛出，防止清空活动面板时漏报错误。
- **MCP HTTP 鉴权与 JSON-RPC 规范化**（`src-tauri/src/api_server.rs`、`src-tauri/src/mcp_http.rs`）：
  - MCP 端点读取请求体前先完成开关检查与鉴权；对非对象、批数组及缺失 `method` 的请求规范返回 `-32600`。

---

## 验证基线（`8f6339e`）
- 前端构建（`npm run build`）：通过
- 前端全量单测（`npm run test:mocks`）：通过
- Rust 后端单测（`cargo test --lib`）：466 passed, 0 failed
