# OmniSearch 设计文档（纯 Rust 独立 MVP 原型）

> **定位**：用单个轻量、极速、**零第三方软件依赖**的 Rust 原生桌面工具，统一 **Listary（秒级文件名/目录检索）** 与 **gety / ripgrep（高性能文件内容检索）** 的核心工作流，彻底消除双软件切换的割裂感。

---

## 1. 设计原则与技术选型

结合本地环境（Windows + Rust 1.98 + 已安装的 `rg.exe`），采用 **“全 Rust 独立内核、不依赖 Everything、接口解耦可扩展”** 的设计：

| 模块 | MVP 选型 | 选择理由 |
| :--- | :--- | :--- |
| **编程语言** | Rust (`edition = 2021`) | 编译为单个原生可执行文件、极低内存占用、并发与流式处理安全高效 |
| **文件名索引引擎** | **纯 Rust 双通道索引**<br/>• 普通权限：`jwalk` / `ignore` 多线程扫描 + `notify` 实时监听<br/>• 管理员权限（可选）：`ntfs-reader` (`$MFT`) + `usn-journal-rs` | **彻底不依赖 Everything**；普通权限下 `cargo run` 开箱即用不卡 UAC，提权/服务化后可无缝升级为秒级全盘 `$MFT` 扫描；支持本地索引缓存加速二次启动 |
| **文件名匹配与排序** | **`nucleo-matcher`**（+ 可选 `pinyin` 拼音首字母） | Helix 编辑器同款 Rust 高性能模糊匹配器，支持子序列模糊匹配与相关度打分，复刻 Listary 搜索手感 |
| **内容检索引擎** | **本地 `rg.exe --json` 流式子进程**（通过 Trait 抽象） | 复用 ripgrep 原生 SIMD/多线程扫描与 `.gitignore` 过滤；结构化 JSON 输出行号与精准高亮偏移；输入变化时 `kill()` 即时取消；后续可无缝切换为内嵌 `grep-searcher` crate |
| **桌面 UI** | **`eframe` / `egui`（纯 Rust 原生 GUI）** | 零 Node/WebView2 依赖、冷启动极快、内存占用极低（~15–30MB）；启动时加载系统微软雅黑字体（`msyh.ttc`）保证中文清晰渲染 |
| **全局呼出** | Win32 `WH_KEYBOARD_LL` 低级键盘钩子（**双击 `Ctrl`**） | 复刻 Listary 最顺手的呼出习惯，配合防误触状态机避免 `Ctrl+C`/`Ctrl+V` 误触发 |

---

## 2. 总体架构

```mermaid
flowchart TD
    UI["统一启动器 UI (egui)<br/>单输入框 · 模式切换 · 结果列表 · 高亮预览"]
    HK["全局快捷键监听<br/>双击 Ctrl (WH_KEYBOARD_LL) 呼出/隐藏"]
    COORD["调度中心 Coordinator<br/>防抖 · RequestID 取消 · 查询解析 · 结果路由"]

    subgraph Engines ["双引擎抽象层 (可插拔 Trait)"]
        FN["FilenameEngine (纯 Rust 独立索引)<br/>内存索引 + nucleo-matcher 模糊打分<br/>普通权限: jwalk + notify | 管理员: MFT + USN"]
        CT["ContentEngine<br/>rg --json 流式子进程<br/>(支持目录 Scope 限定与即时终止)"]
    end

    ACT["动作执行层<br/>默认程序打开 · 资源管理器定位 · 复制路径 · 锁定目录搜内容"]

    HK --> UI
    UI -->|"QueryInput"| COORD
    COORD -->|"内存文件名查询 (<10ms)"| FN
    COORD -->|"流式内容查询 (可取消)"| CT
    FN -->|"Vec<FileHit>"| COORD
    CT -->|"mpsc 流式 ContentHit"| COORD
    COORD -->|"增量刷新 + ctx.request_repaint()"| UI
    UI --> ACT
```

### 核心亮点：双引擎联动（Scoped Content Search）
传统工具分开用的最大痛点在于：**`rg` 扫全盘太慢，而文件名工具搜不到内容**。OmniSearch 将两者打通：
1. 输入目录名关键词，内存文件名索引在 **< 10ms** 内定位目标项目/文档目录。
2. 选中该目录后按 **`Tab`**（或点击“在此目录搜内容”），直接将该目录锁定为当前 **Scope（搜索范围）**，随即输入内容关键词，由 `rg` 瞬间扫描该目录内的匹配行并在右侧高亮预览。
3. 从“找目录 → 搜内容 → 看上下文 → 打开文件”全程在同一个浮窗里零鼠标闭环完成。

---

## 3. 查询语法与交互设计

### 3.1 统一输入框与智能路由

| 输入示例 | 触发模式 | 实际行为 |
| :--- | :--- | :--- |
| `项目周报` 或 `xmzb` | **文件名模式（默认）** | 走内存索引 + `nucleo-matcher`（及拼音首字母），毫秒级返回匹配文件与目录 |
| `/tokio` 或 `c:tokio` | **内容模式** | 走 `rg --json`，在当前锁定目录（或默认工作目录）中流式搜索内容 |
| `/ext:rs,toml tokio` | **带后缀过滤的内容模式** | 转换为 `rg -g "*.rs" -g "*.toml" --json tokio` |
| 顶部切换「混合模式」 | **双引擎并行** | 上方即时展示文件名命中，下方异步流式追加内容命中 |

> [!TIP]
> 在内容模式下，界面顶部以胶囊标签显示当前**搜索作用域**（例如 `Scope: D:\Projects`），支持一键清除或切换目录，避免无意间对整个 `C:\` 发起全盘内容扫描。

### 3.2 界面布局与全键盘操作

```text
+-----------------------------------------------------------------------------+
| [ 全部 | 文件名 | 内容 ]   Scope: D:\Projects [×]       ⚡ 已索引 184,210 项 |
| > /tokio_                                                       [42 条结果] |
+------------------------------------+----------------------------------------+
| [目录] D:\Projects\omnisearch      | 预览: src/engine/ripgrep.rs (L28)      |
| [文件] Cargo.toml                  | -------------------------------------- |
| [内容] src/engine/ripgrep.rs :28   |  26 | use std::process::Command;       |
|        ... use tokio::sync ...     |  27 |                                  |
| [内容] src/main.rs :12             | >28 | use tokio::sync::mpsc;  <-- 高亮 |
|        ... #[tokio::main] ...      |  29 |                                  |
+------------------------------------+----------------------------------------+
| Enter 打开 | Tab 锁定目录搜内容 | Ctrl+O 定位目录 | Ctrl+C 复制路径 | Esc 隐藏 |
+-----------------------------------------------------------------------------+
```

* **`↑` / `↓`**：上下移动选中项，右侧预览窗实时同步更新。
* **`Enter`**：打开选中文件（或用资源管理器打开目录）。
* **`Tab`**：
  * 选中项是**目录**时：将该目录锁定为 Scope 并自动切到内容搜索模式。
  * 否则：在「文件名 / 内容 / 混合」模式间循环切换。
* **`Ctrl + O`**：在资源管理器中定位并选中该文件（`explorer /select,<path>`）。
* **`Ctrl + C`**：复制完整文件路径。
* **`Esc`**：第一次清空输入，第二次隐藏窗口（或直接隐藏）。

---

## 4. 关键技术细节与契约定义

### 4.1 纯 Rust 文件名索引引擎（零外部依赖）
* **索引范围与冷启动（MVP 普通权限通道）**：
  * 启动时后台线程并行扫描配置的索引根目录（默认优先索引用户常用目录，如 `%USERPROFILE%\Desktop`、`Documents`、`Downloads` 及用户指定的开发目录，支持在 UI/配置中增减目录，自动排除 `.git`、`node_modules`、`target`、`$RECYCLE.BIN`、`Windows` 等高频噪声目录）。
  * 使用 `notify`（`RecommendedWatcher`）监听索引根目录的文件创建/删除/重命名事件，实时增量更新内存索引。
  * 状态栏实时显示索引进度（例如 `索引中... 52,000` → `⚡ 已索引 184,210 项`），**索引过程中即可边扫边搜**，不阻塞 UI。
* **管理员极速通道（Phase 2 / 可选特性开关 `ntfs`）**：
  * 当检测到管理员权限或以 Windows Service 运行时，通过 `ntfs-reader` 1–3 秒扫完整个 NTFS 分区 `$MFT`，再挂载 `usn-journal-rs` 监听 `USN Change Journal` 实现全盘零延迟增量更新。
* **模糊匹配与打分**：
  * 使用 `nucleo-matcher` 对 `FileEntry.name`（及可选相对路径）进行模糊匹配和分数排序，优先返回文件名精确/前缀匹配、短路径、目录/常用文件。

### 4.2 `rg --json` 流式解析与防卡顿
* 每次输入经过 **120ms 防抖** 后启动新任务，并递增全局 `request_id: u64`。
* 启动新任务前，立即终止（`kill()`）上一次未完成的 `rg` 子进程，防止磁盘 I/O 堆积；Windows 下设置 `CREATE_NO_WINDOW`（`0x08000000`）防止闪烁命令行黑框。
* 启动参数示例：
  ```text
  rg --json --line-number --smart-case --max-filesize 5M [--glob *.rs ...] <keyword> <scope_dir>
  ```
* 逐行解析 `type == "match"` 的 NDJSON 记录：
  ```json
  {
    "type": "match",
    "data": {
      "path": { "text": "D:\\Projects\\src\\main.rs" },
      "lines": { "text": "use tokio::sync::mpsc;\n" },
      "line_number": 12,
      "submatches": [
        { "match": { "text": "tokio" }, "start": 4, "end": 9 }
      ]
    }
  }
  ```
* 结果上限保护（MVP 默认单次最多流式收集 200 条命中即停止 `rg`），确保大仓库搜索依然顺滑。

### 4.3 预览窗安全策略
* 仅读取目标文件前后一定范围的文本（如命中行上下各 30 行，或前 64KB），遇到二进制文件（包含 `\0` 字节）直接显示文件元信息（大小、路径、修改时间）而非乱码。

### 4.4 全局快捷键：双击 `Ctrl` 防误触设计（`WH_KEYBOARD_LL`）
Windows 的 `RegisterHotKey` 不支持修饰键双击，因此需在独立后台线程运行 `SetWindowsHookExW(WH_KEYBOARD_LL, ...)` + `GetMessageW` 消息循环，并严格做好防误触状态机：
* **监听按键**：`VK_LCONTROL` / `VK_RCONTROL` 的 `WM_KEYDOWN` 与 `WM_KEYUP`（忽略长按产生的重复 `WM_KEYDOWN`）。
* **组合键中断保护**：若 `Ctrl` 按下期间或两次敲击间隔内按下了任意其他键（例如连续按两次 `Ctrl+C`、`Ctrl+V`），立即标记中断并重置计数，绝不误唤出。
* **时间窗口**：两次“纯净的 `Ctrl` 按下并松开”间隔 `<= 350ms` 时，通过 channel 通知主线程切换窗口显示/隐藏并聚焦输入框。
* **回调轻量**：钩子回调函数内只做纯内存状态判断并通过非阻塞 channel 发信号，立即调用 `CallNextHookEx`，防止阻塞导致被系统自动摘钩。

### 4.5 核心数据结构与 Trait 契约

```rust
use std::path::PathBuf;
use std::sync::mpsc::Sender;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchMode {
    Filename,
    Content,
    Hybrid,
}

#[derive(Debug, Clone)]
pub struct FileEntry {
    pub name: String,
    pub path: PathBuf,
    pub is_dir: bool,
    /// 可选：预计算拼音首字母，加速中文首字母匹配
    pub pinyin_initials: Option<String>,
}

#[derive(Debug, Clone)]
pub enum SearchHit {
    File {
        name: String,
        path: PathBuf,
        is_dir: bool,
        score: u32,
    },
    Content {
        path: PathBuf,
        line_number: u64,
        line_text: String,
        /// 高亮字节区间 (start, end)
        submatches: Vec<(usize, usize)>,
    },
}

#[derive(Debug, Clone)]
pub struct ParsedQuery {
    pub mode: SearchMode,
    pub keyword: String,
    pub extensions: Vec<String>,   // 例如 ext:rs,md
    pub scope: Option<PathBuf>,    // 锁定的目录范围
}

#[derive(Debug, Clone)]
pub struct IndexStatus {
    pub indexed_count: usize,
    pub is_scanning: bool,
    pub backend_name: &'static str, // "LocalWalker" | "NtfsMft"
}

pub trait FilenameEngine: Send + Sync {
    fn status(&self) -> IndexStatus;
    fn search(&self, query: &str, scope: Option<&PathBuf>, max_results: usize) -> Vec<SearchHit>;
}

pub trait ContentEngine: Send + Sync {
    fn search_streaming(
        &self,
        request_id: u64,
        query: &ParsedQuery,
        max_results: usize,
        tx: Sender<(u64, SearchHit)>,
    ) -> anyhow::Result<()>;
}
```

---

## 5. 项目目录结构与推荐依赖（MVP）

项目目录结构（`omnisearch/`）：

```text
omnisearch/
├── Cargo.toml
└── src/
    ├── main.rs                 # 入口、中文字体加载、窗口配置
    ├── model.rs                # 统一数据结构 (SearchMode, FileEntry, SearchHit, ParsedQuery)
    ├── config.rs               # 索引根目录、排除规则、默认 Scope 持久化 (JSON/TOML)
    ├── engine/
    │   ├── mod.rs              # FilenameEngine / ContentEngine Trait 定义
    │   ├── local_index.rs      # 纯 Rust 多线程扫描 + notify 实时增量索引 + nucleo 模糊搜索
    │   ├── ripgrep.rs          # rg --json 流式检索与子进程取消管理
    │   └── coordinator.rs      # 查询解析、防抖、双引擎调度与通道分发
    ├── platform/
    │   ├── mod.rs
    │   ├── hotkey.rs           # 全局快捷键：双击 Ctrl (WH_KEYBOARD_LL + 防误触状态机)
    │   └── actions.rs          # 打开文件、资源管理器定位、剪贴板
    └── ui/
        ├── mod.rs
        ├── app.rs              # egui 主界面、键盘导航、搜索栏、Scope 胶囊、索引目录设置
        └── preview.rs          # 右侧带行号与关键词高亮的文本预览
```

### 5.1 推荐 `Cargo.toml` 依赖清单

```toml
[dependencies]
eframe = "0.29"           # 纯 Rust 原生 GUI（无 WebView 依赖）
egui = "0.29"
nucleo-matcher = "0.3"    # 高性能模糊匹配与打分（Helix 同款）
jwalk = "0.8"             # 多线程并行目录扫描
notify = "6"              # 实时文件系统变更监听（增量更新索引）
serde = { version = "1", features = ["derive"] }
serde_json = "1"
anyhow = "1"
arboard = "3"             # 剪贴板复制路径
dirs = "5"                # 获取默认用户目录与配置目录
windows-sys = { version = "0.59", features = [
    "Win32_Foundation",
    "Win32_UI_WindowsAndMessaging",
    "Win32_UI_Input_KeyboardAndMouse",
] }
```

> [!NOTE]
> `rg.exe` 优先从系统 `PATH` 自动发现，找不到时在 UI 状态栏给出明确提示。

---

## 6. 分阶段实施计划

1. **Phase 1 — 纯 Rust MVP 原型（下一会话直接实现）**
   * 实现纯 Rust `local_index`（并行扫描 + `notify` 实时增量更新 + `nucleo-matcher` 模糊检索），零第三方依赖、普通权限开箱即用。
   * 搭通 `rg --json` 流式内容检索与即时取消。
   * 完成双栏原生 UI（加载 `C:\Windows\Fonts\msyh.ttc` 支持中文渲染、关键词高亮、文本预览、全键盘操作、索引目录配置）。
   * 实现“选中目录按 `Tab` 锁定范围搜内容”的双引擎联动与全局快捷键呼出。
2. **Phase 2 — 全盘极速化与体验打磨（后续迭代）**
   * 新增 `ntfs_index.rs` 实现 `FilenameEngine`（`ntfs-reader` + `usn-journal-rs` + Windows Service），支持全盘百万级文件秒级索引。
   * 增加索引磁盘快照缓存、中文拼音首字母（`pinyin` crate）、Frecency 使用频率排序、系统托盘常驻、编辑器跳转行号（如 `code -g file:line`）。
3. **Phase 3 — 进阶扩展（按需演进）**
   * 将 `rg --json` 替换为内嵌 `grep-searcher` crate，实现完全零外部 exe 依赖。
   * 如需搜索 PDF / Word / Excel：接入 `rga` 或 `Tantivy` 倒排索引模块。

---

## 7. MVP 验收标准（供实现会话自检）

- [ ] **独立编译运行**：`cargo build --release` 零错误，生成单个独立 `.exe`，**不依赖 Everything**，普通用户权限直接启动可用。
- [ ] **中文显示正常**：中文文件名、中文路径、中文文件内容预览无方框乱码。
- [ ] **纯 Rust 文件名快搜**：后台边扫边搜不卡顿，支持模糊匹配打分排序；新建/重命名/删除文件后能通过 `notify` 自动同步索引。
- [ ] **内容流式搜**：输入 `/关键词` 或切换到内容模式能实时流式返回 `rg` 匹配行，连续快速打字时旧 `rg` 进程被及时终止且无黑框闪烁。
- [ ] **双引擎联动**：文件名搜索命中目录后按 `Tab`，自动锁定该目录为 Scope 并切入内容搜索。
- [ ] **预览与动作闭环**：选中内容命中项时右侧高亮显示对应行上下文；`Enter` 正常打开文件、`Ctrl+O` 能在资源管理器中定位文件、`Ctrl+C` 能复制路径。
- [ ] **全局呼出**：窗口失焦或隐藏后**双击 `Ctrl`**（间隔 ≤ 350ms）能唤起并自动聚焦输入框；连续按 `Ctrl+C` / `Ctrl+V` 等组合键不会误触发。
