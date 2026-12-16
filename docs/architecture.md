# OmniSearch 代码架构讲解

本文对应重构后的工程实现。使用方法和安装要求见 [README](../README.md)，测试记录见 [验证文档](verification-2026-12-15.md)。

## 1. 从两条数据流理解工程

OmniSearch 是一个用 Rust + egui + SQLite 编写的 Windows 本地桌面搜索工具。主进程负责窗口展示、应用启动、本地文件索引与查询协调；计算量较大的图片识别（OCR 与 Chinese-CLIP）按需交由独立子进程执行。

读代码时，先分清两个时间点。

- **文件发生变化时**，后台扫描目录、更新内存文件名索引、提取正文，按配置识别图片文字或计算画面向量。
- **用户输入关键词时**，`SearchSession` 与 `Coordinator` 协调同步检索和异步画面查询，先即时展示应用结果，再依次合并文件名、正文/图片文字以及画面结果。

这解释了一个常见现象：一张新照片可能已经能按文件名搜到，但暂时还搜不到画面里的猫。文件名入库、OCR 完成和画面向量生成是三条独立推进的管线。

## 2. 后台如何建立索引

```mermaid
flowchart TD
    Disk[初次扫描与文件变更通知] --> Local[LocalIndexEngine]
    Local --> Store[内存中的目录与文件名 IndexStore]
    Local --> DB[(index.db)]
    Local --> FTS[FtsIndexEngine]
    FTS --> Scheduler[scheduler 任务调度与并发控制]
    Scheduler --> Docs[worker 正文提取线程]
    Scheduler --> OCR[worker OCR 识别进程]
    Docs --> Writer[writer 批量写入队列]
    OCR --> Writer
    Writer --> Bigram[bigram 中文双字符索引]
    Writer --> DB
    DB -->|只读获取图片路径和元数据| CLIP[Chinese-CLIP 插件进程]
    CLIP --> Vectors[(vectors.db)]
```

正文和 OCR 拥有各自的任务调度队列，共享 `writer` 批量写入线程与事务提交逻辑。画面索引只需要图片清单和原图，即使 OCR 没有提取到文字，也可以独立生成向量。

## 3. 源码地图

| 入口 | 主要职责 | 适合从这里追踪的问题 |
|---|---|---|
| [main.rs](../src/main.rs) | 启动、单实例等待与错误提示、装配引擎和窗口 | 软件启动后创建了什么 |
| [lifecycle.rs](../src/lifecycle.rs) | 单实例锁 `SingleInstanceGuard`/`SingleInstanceSlot`、统一退出/迁移/更新生命周期门控 `AppLifecycle` | 退出去重、迁移与更新互斥、插件忙门控、锁交接 |
| [storage.rs](../src/storage.rs) | 数据目录解析与 SQLite Backup 迁移核心，配 `storage/paths.rs` 与 `storage/presenter.rs` | 数据目录切换、迁回默认目录、WAL 迁移与进度展示 |
| [update.rs](../src/update.rs) | 发布校验门面，配 `update/installer.rs`（替换与监护恢复）和 `update/strategy.rs`（显式更新状态机） | 自动更新策略、EXE 替换、崩溃/超时回滚与独立恢复 |
| [config.rs](../src/config.rs) | 用户配置、默认值、迁移与 `.bak` 容错 | 某个设置如何保存与兼容旧版 |
| [model.rs](../src/model.rs) | 查询意图、统一命中、索引状态与事件类型 | 模块之间传递什么数据 |
| [platform/renderer.rs](../src/platform/renderer.rs) | winit 事件循环、`FrameOutcome` 实际帧提交追踪、定时唤醒和 Windows 分层窗口合成 | 透明区域变黑、首帧确认、隐藏窗口后台唤醒 |
| [ui/app/mod.rs](../src/ui/app/mod.rs) | `OmniSearchApp` 主入口、`render` 与 `update` | 主帧循环如何衔接各 UI 子模块 |
| [ui/app/state.rs](../src/ui/app/state.rs) | 布局常量、延迟统计 `SearchLatency`、`WindowState`、模式状态 | UI 状态与模式切换 |
| [ui/app/search_bar.rs](../src/ui/app/search_bar.rs) | 搜索框、模式标签栏、目录限定胶囊、拖拽区 | 搜索输入与标签切换交互 |
| [ui/app/results.rs](../src/ui/app/results.rs) | 结果列表、选中/多选、预览面板、状态栏 | 结果展示、预览与悬停操作 |
| [ui/app/window.rs](../src/ui/app/window.rs) | 窗口显隐、置顶钉住、尺寸缩放、位置记忆与失焦隐藏 | 置顶、拖拽与多屏适配问题 |
| [ui/app/events.rs](../src/ui/app/events.rs) | 热键、托盘、搜索触发、打开/定位/复制路径动作 | 交互事件如何驱动引擎 |
| [ui/app/shortcuts.rs](../src/ui/app/shortcuts.rs) | 快捷键（Esc/Tab/Ctrl+K/方向键等）与快捷操作弹窗 | 快捷键冲突与历史查询 |
| [ui/app/settings.rs](../src/ui/app/settings.rs) | 设置页框架及 `settings/{appearance,plugins,storage,updates}.rs` | 设置页展示与操作转发（不含退出/安装策略） |
| [engine/coordinator.rs](../src/engine/coordinator.rs) | `request_id` 取消控制、文件名/正文后台线程与 `ProviderRegistry` 调度 | 异步调度与防抖 |
| [engine/search_session.rs](../src/engine/search_session.rs) | 搜索请求生命周期、事件回收、过期丢弃、CLIP 跟进与自动刷新 | 输入到结果的完整状态流转 |
| [engine/query_parser.rs](../src/engine/query_parser.rs) | 前缀解析（`/`、`f:`、`app:`、`img:`、`ext:`）与推荐判定 | 查询模式与扩展名过滤 |
| [engine/result_merger.rs](../src/engine/result_merger.rs) | `ResultListState` 多来源合并、快捷方式去重与选中项锚定 | 结果去重与选中稳定性 |
| [engine/ranking.rs](../src/engine/ranking.rs) | 使用频率重排、索引位置注入、视觉相似度门槛过滤 | 排序与阈值策略 |
| [engine/providers/](../src/engine/providers/mod.rs) | 同步与异步检索接口、阶段调度与五类搜索提供者 | 扩展新的搜索来源 |
| [engine/fts_index/](../src/engine/fts_index/mod.rs) | 拆分为 10 个职责清晰子模块的全文索引引擎 | SQLite Schema、写入、双字符检索与健康检查 |
| [engine/apps.rs](../src/engine/apps.rs) | Windows 应用目录、别名、拼音与纠错匹配 | 应用简称搜索 |
| [engine/local_index.rs](../src/engine/local_index.rs) | 目录扫描、`notify` 监听、`IndexStore` 内存文件名索引 | 新文件与目录变更同步 |
| [engine/usage.rs](../src/engine/usage.rs) | `usage.db` 频率衰减与关键词偏好学习 | 智能排序与常用推荐 |
| [plugins/](../src/plugins/mod.rs) | 统一插件生命周期、安装卸载、下载校验与 JSON-lines 子进程管理 | RapidOCR 与 Chinese-CLIP 管理 |
| [ocr.rs](../src/ocr.rs) 与 [clip.rs](../src/clip.rs) | WinRT 本机 OCR 适配与插件兼容门面 | OCR 后端分派与兼容接口 |
| [extract/](../src/extract/mod.rs) | 文本、Office、PDF 正文提取 | 文档解析 |
| [platform/](../src/platform/mod.rs) | Windows 键盘钩子、原生窗口、托盘、图标与文件动作 | 系统集成 |

## 4. 全文索引引擎模块结构（`src/engine/fts_index/`）

全文索引引擎从单一巨型文件拆分为 10 个聚焦模块，对外保持 `FtsIndexEngine` 统一入口与数据库格式完全兼容：

| 模块 | 职责 |
|---|---|
| [mod.rs](../src/engine/fts_index/mod.rs) | `FtsIndexEngine` 结构体、`open()` 装配、`Drop` 优雅停止与公共重导出 |
| [schema.rs](../src/engine/fts_index/schema.rs) | 表结构初始化、旧版 `doc_bigrams -> gram_fts` 事务迁移、NUL 字符清洗 |
| [database.rs](../src/engine/fts_index/database.rs) | 读写/检索三连接管理（独立缓存与 mmap 预算）、统一锁错误转换、目录计数与空闲内存回收 |
| [scheduler.rs](../src/engine/fts_index/scheduler.rs) | 文档与 OCR 双优先队列、`Limits` 速度档位与键鼠空闲自适应并发控制、OCR 暂停/恢复 |
| [worker.rs](../src/engine/fts_index/worker.rs) | 文档正文提取工作线程与 OCR 多槽位识别线程 |
| [writer.rs](../src/engine/fts_index/writer.rs) | 单线程批量 SQLite 事务写入、文件元数据 upsert、版本校验防旧任务覆盖与删除同步 |
| [query.rs](../src/engine/fts_index/query.rs) | FTS5 三字符与双字符查询、分词、多词高亮摘要生成、正文与 OCR 行读取 |
| [bigram.rs](../src/engine/fts_index/bigram.rs) | 中文双字符切片编码（`gram_key`）与 `gram_fts` 无正文倒排表写入 |
| [health.rs](../src/engine/fts_index/health.rs) | `PRAGMA quick_check`、失败原因查询与失败文档批量重置 |
| [progress.rs](../src/engine/fts_index/progress.rs) | 队列处理速率统计（`Meter`）与进度快照（`Progress`） |

## 5. 搜索调度

[查询解析器](../src/engine/query_parser.rs) 识别 `/`、`f:`、`app:`、`img:` 和 `ext:`。图片模式会将用户指定的扩展名与支持的格式取交集。

[ProviderRegistry](../src/engine/providers/mod.rs) 借用各阶段的提供者列表，按阶段、查询意图和启用状态筛选。同步接口表示调用方直接获得结果。文件名和正文仍在各自的后台线程执行。

| 来源 | 接口与阶段 | 执行位置 |
|---|---|---|
| 应用 | `SearchProvider` · `Immediate` | `SearchSession` 读取内存中的应用目录和排序快照 |
| 文件名 | `SearchProvider` · `FilenameStage` | 文件名线程查询内存索引并补充索引目录命中 |
| 正文和图片文字 | `SearchProvider` · `ContentStage` | 正文线程防抖后查询 SQLite |
| 画面 | `AsyncSearchProvider` | 收到图片文字结果后通过 `submit` 提交，由 `poll` 取回带请求编号、命中和错误的回复 |

同步阶段会检查取消令牌，合并来源之间的重复路径并限制结果数。某个来源失败时仍会保留其他来源的结果。[SearchSession](../src/engine/search_session.rs) 根据请求编号忽略过期事件，[ResultListState](../src/engine/result_merger.rs) 负责跨阶段去重和保持选中项。画面查询提交成功只表示任务已入队。

```mermaid
sequenceDiagram
    participant UI as OmniSearchApp
    participant S as SearchSession
    participant AP as ApplicationProvider
    participant C as Coordinator / ProviderRegistry
    participant FP as FilenameProvider
    participant CP as Content / ImageText Provider
    participant VP as ImageVisualProvider
    UI->>S: submit(query_text, filter, scope)
    opt 应用/全部模式
        S->>AP: 同步检索应用
        AP-->>S: 立即写入 ResultListState
    end
    S->>C: search(UnifiedQuery) 分配请求编号
    opt 需要文件名
        C->>FP: FilenameStage (带 CancelToken)
        FP-->>C: FilenameResults
        C-->>S: 合并并抑制同名快捷方式
    end
    opt 需要正文或图片文字
        C->>CP: ContentStage (防抖 + CancelToken)
        CP-->>C: ContentResults
        C-->>S: 合并去重并保持选中项
    end
    opt 图片模式且启用智能搜图
        S->>VP: submit(request_id, query)
        VP-->>S: poll() -> 追加去重画面匹配
    end
```

扩展现有同步阶段时，在 `ProviderSource` 增加来源、实现 `SearchProvider`，并将实例加入对应阶段的提供者列表。新增异步来源还需在协调器和会话中接入提交、轮询与完成状态。若引入新的结果类型，还应补充合并与展示规则。

## 6. 统一插件架构（`src/plugins/`）

RapidOCR 与 Chinese-CLIP 共享安装、校验和子进程通信代码。设置页通过 [PluginManager](../src/plugins/manager.rs) 汇总操作结果和运行状态。下面展示主要状态转换。

```mermaid
stateDiagram-v2
    [*] --> NotInstalled
    NotInstalled --> Downloading: StartDownload
    Downloading --> Installing: DownloadVerified
    Downloading --> InstallFailed: InstallFailed
    Installing --> Installed: InstallSucceeded
    Installing --> InstallFailed: InstallFailed
    InstallFailed --> Downloading: Retry
    Installed --> Enabled: Enable
    Enabled --> Running: ProcessStarted
    Running --> IdleReleased: IdleTimeout
    IdleReleased --> Running: ProcessStarted
    Running --> RuntimeError: RuntimeFailed
    RuntimeError --> Enabled: Retry
    Enabled --> Disabled: Disable
    Running --> Disabled: Disable
    Disabled --> Enabled: Enable
    Disabled --> NotInstalled: Uninstalled
```

- [安装器](../src/plugins/installer.rs) 调用内嵌 Python 脚本，完成校验和试运行后写入 `ready`。设置页目前仅为 RapidOCR 提供移至回收站的卸载操作。
- [工作进程](../src/plugins/process.rs) 使用 JSON 行协议。进程对象释放时终止并回收子进程。
- 设置页首次读取安装标记，随后按需每两秒复查。安装或卸载结束后立即复查。卸载失败的错误独立保留到下次操作，避免安装标记仍存在时覆盖错误。
- [RapidOCR 并发管理](../src/engine/fts_index/worker.rs) 统计实际持有的识别进程。暂停或空闲释放时，最后一个进程退出后才从运行状态切换到已释放。
- [Chinese-CLIP](../src/plugins/chinese_clip/mod.rs) 每次重新配置都会创建独立的运行状态。旧线程结束时只更新自己的状态。画面查询的错误随对应结果返回，避免读取另一轮查询的状态。

## 7. UI 模块边界（`src/ui/app/`）

主界面拆分为高内聚子模块，不再在 `app.rs` 中混杂搜索业务与大段窗口/设置代码：

- `mod.rs`：`OmniSearchApp` 组装、主渲染骨架 `render()` 与 `update()`。
- `state.rs`：尺寸常量、`SearchLatency`、`WindowState` 以及模式/推荐等轻量状态方法。
- `search_bar.rs`：顶栏 Logo、拖拽热区、模式标签滑动动画、目录限定胶囊与输入框。
- `results.rs`：结果列表虚拟化渲染、拼音/摘要高亮、右侧预览区与底部状态栏。
- `window.rs`：原生 HWND、置顶钉住、动态窗口尺寸、多屏边界钳位、位置防抖持久化与失焦隐藏保护。
- `events.rs`：搜索刷新、事件排空、系统热键/托盘指令、打开/定位/复制路径与后台刷新。
- `shortcuts.rs`：全局键盘导航、历史查询、多选标记、快捷操作弹窗与健康检查轮询。
- `settings.rs` + `settings/appearance.rs` + `settings/plugins.rs` + `settings/storage.rs` + `settings/updates.rs`：8 个设置分页及外观主题色、图片插件、数据目录与更新设置子视图。数据目录与更新设置只展示状态与转发用户操作，不直接退出进程或维护安装倒计时。

### 依赖方向与核心边界

- **单向路径依赖**：`storage/paths.rs` 集中定义默认数据目录、自定义目录与旧版 Chinese-CLIP 向量库相对路径；`plugins/chinese_clip` 单向依赖 `storage::vectors_for_db()` 与 `storage::CLIP_PLUGIN_RELATIVE_DIR`，消除存储层与插件层互相调用。
- **迁移业务与展示分离**：`storage.rs` 仅产出结构化 `MigrationEvent`（准备、按页复制、校验、切换、清理、完成），由 `storage/presenter.rs` 翻译为中文文案并驱动 Windows 原生 `IProgressDialog`；窗口初始化失败时自动降级记录备用提示并完成迁移。
- **渲染层与更新层解耦**：`platform/renderer.rs` 仅报告 `FrameOutcome`（`Presented` / `SkippedResize` / `SkippedZeroSize`）并在隐藏状态下执行定时后台唤醒，不再直接清理更新备份。仅当 `StartupReadinessTracker` 观察到首次 `FrameOutcome::Presented` 后，才回调应用层完成更新确认。

### 统一退出、重启交接与更新恢复流程

设置页退出、托盘菜单退出、数据目录迁移重启和自动/手动更新安装全部汇入 `OmniSearchApp::request_shutdown()` 与 `AppLifecycle`，不再在任何路径调用 `std::process::exit`：

1. **前置门控**：对重复请求去重，互斥迁移与更新；停止服务前检查 RapidOCR / Chinese-CLIP 安装或卸载状态（自动更新等待完成后重新核对条件，手动更新/迁移/退出给出明确提示）；一旦进入关停状态，设置页（含插件页）立即禁止发起新的安装、卸载或重扫操作。关闭窗口（`CloseRequested`）仍保持收起到托盘。
2. **后台有序停止与统一截止时间**：生命周期编排与恢复决策由 `lifecycle.rs` 统一管理并在后台线程执行，全部阶段共享同一个 6 秒硬性截止时间（含数据库锁等待 `try_lock_until` 与可选 WAL 截断超时控制，不强杀持锁线程；所有线程 `join()` 均核验是否异常 panic）：取消搜索并回收搜索线程 → 停止 `LocalIndexEngine` 扫描与文件监听 → 停止 `FtsIndexEngine` 接新任务并经 Windows Job Object 立即终止回收在途 OCR/CLIP 子进程树 → 等待提取工作线程退出并关闭写入通道 → 等待批量写入线程刷盘提交 → 在剩余预算内执行可选的 `PRAGMA wal_checkpoint(TRUNCATE)`（若受外部读事务阻塞或剩余时间不足则跳过截断而保留已提交 WAL 数据）并显式释放 `index.db` 与 `usage.db` 连接 → 停止热键钩子与托盘线程。
3. **安全准入、单实例锁交接与原地恢复**：
   - **单实例锁严格校验**：`CreateMutexW` 返回空句柄等系统错误与“已有实例运行”分开处理；系统错误立即失败并提示，绝不包装成持锁成功，启动、重获与回滚失败时均禁止打开数据库。
   - **安全准入**：`ShutdownReport::is_engine_clean()`（覆盖搜索/扫描/提取线程、写入刷盘与写线程零 panic、零写入错误、主索引库与使用记录库关闭、CLIP 停止）作为启动数据目录迁移或更新替换的硬性准入条件；任何一项未满足时中止迁移/更新且不释放单实例锁。
   - **持锁与引擎恢复校验**：无论迁移启动失败、更新替换失败还是崩溃/超时回滚，只有确认单实例锁仍在当前进程手中且重建引擎成功，才允许回到运行态；若锁已被其他实例占用或引擎重建失败，则直接提示并退出，杜绝并发双写。
   - **三类更新交接与恢复路径**：
     - **新协议监护更新**（`--restart-update <dir> --ready-signal <path> --ready-token <token>`）：`update/installer.rs` 写入 `new.exe`、`recover.cmd` 与 `state.json` 后连续执行 `rename(target → previous)` 与 `rename(new → target)`。新进程在首帧实际提交（`FrameOutcome::Presented`，后台模式离屏提交且不弹出搜索框）后，必须先完整核验暂存目录身份、未损坏的 `state.json` 归属、目标程序路径、令牌及固定信号路径 `<staging_dir>/ready.signal`，全部通过后才写入信号、更新 `Confirmed` 并在旧进程退出释放 `previous.exe` 映射后按白名单清理；任一校验或信号写入失败均保留备份与记录。若新进程启动失败、立即崩溃或确认超时，旧进程自动回滚并核验重新持锁。
     - **旧协议兼容交接**（v0.3.1 仅传 `--restart-update <dir>` 且无 `state.json`）：核验暂存目录身份后直接按白名单清理 `previous.exe` 与空目录；若目录中存在 `state.json`，仍强制校验记录归属与目标路径。
     - **独立恢复入口**：程序化入口 `--recover-update <staging_dir>` 严格核验暂存目录身份与未损坏的 `state.json` 归属，拒绝触碰无关目录、损坏记录或路径不匹配的目录；随本轮生成的纯 ASCII Base64 批处理脚本 `recover.cmd` 面向用户手动应急恢复，在 CP 936 中文与空格路径下无损还原且不依赖 `state.json`（重复执行幂等）。

### Windows 窗口透明度

`egui_glow` 将界面绘制到 OpenGL 后缓冲区。`LayeredSurface` 复用一张 32 位位图，通过 `UpdateLayeredWindow(ULW_ALPHA)` 一次提交整帧，保留圆角和光晕的逐像素透明度。此后调用 `swap_buffers` 会在部分 Windows 环境中用不透明画面覆盖该帧，导致搜索框四周显示黑色矩形。

验证时将搜索框置顶并完整显示在桌面上，运行 `cargo test --release --locked --test window_alpha -- --ignored`。测试在窗口后方依次放置深色和浅色背景，读取桌面最终像素，检查四角是否随背景变化、搜索框是否保持不透明。

## 8. 并发策略与本地数据目录

正文提取与 OCR 的并发档位保持不变：

| 档位 | 正文提取线程上限 | OCR 进程上限 |
|---|---:|---:|
| 节能 | 1 | 1 |
| 均衡 | 4 | 2 |
| 高速 | 6 | 4 |
| 极速 | 8 | 6 |

下表列出默认位置。[storage.rs](../src/storage.rs) 在取得单实例锁后、启动索引线程前解析数据目录。迁移前先校验目标磁盘可用空间与同名冲突，通过 SQLite 备份接口读取已提交的 WAL 数据，校验新库后原子替换默认目录下的 `data-dir.json`（迁回默认目录时删除该定位文件以恢复首次安装建库行为，并兼容历史自指定位文件）。配置、主索引、使用记录和图片向量库跟随新位置，插件运行环境和模型保留原位。

| 本地路径 | 内容 |
|---|---|
| `%APPDATA%\OmniSearch\config.json` | 索引目录、排除项、主题、插件和其他用户设置（保留 `.json.bak` 备份） |
| `%APPDATA%\OmniSearch\index.db` | 文件名缓存、文件元数据、正文 FTS5、双字符倒排表和 OCR 行数据 |
| `%APPDATA%\OmniSearch\usage.db` | 使用频率、最近打开时间、关键词与应用的关联 |
| `%LOCALAPPDATA%\OmniSearch\ocr\rapid-v1` | RapidOCR 独立运行环境 |
| `%LOCALAPPDATA%\OmniSearch\clip\b16-v1` | Chinese-CLIP 运行环境、模型、词表和 `vectors.db` |

## 9. 验证与构建命令

```powershell
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --release
cargo build --release
```
