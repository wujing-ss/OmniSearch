# OmniSearch V2 设计文档：Listary × Gety 融合架构（V2.1 开工定稿版）

> **V2 核心产品目标**：双击 `Ctrl`，输入「预算」，无论这两个字出现在文件名还是表格/文档正文里，用户都能从结果中认出文件，按 `Enter` 打开。
> **交付形式**：单个 `omnisearch.exe`，用户无需另装搜索工具或 Office 即可索引并检索支持的格式。

---

## 1. V1 痛点反思与 V2.1 首版范围收敛

| 维度 | V1 现状 | V2.1 首版目标（优先级：结果可信 > 默认融合 > 扩展体验） |
| :--- | :--- | :--- |
| **默认搜索** | 强制「全部 / 文件名 / 内容」三态切换，心智负担重 | **默认融合搜索提前至 V2.1**：文件名命中立即显示，正文命中随后补入；**同一文件仅显示一行**（附带一句高亮摘要），且**选中项路径稳定** |
| **文档格式覆盖** | 依赖外部 `rg.exe`，不支持 Office / PDF，且易受旧 `PATH` 影响 | 内嵌纯 Rust 正文提取器，零外部工具依赖。**正文支持**：`.docx` / `.xlsx` / `.pptx`、有文本层的 `.pdf`、常用文本编码（UTF-8 / BOM UTF-16 LE&BE / GB18030）；**明确边界**：旧版二进制 `.doc` / `.xls` / `.ppt` 与纯扫描图片 PDF **仅支持文件名检索，不支持正文提取** |
| **筛选与操作** | 语法散落、缺乏统一可视化筛选 | 提供**一个可见筛选入口**（融合 / 仅文件名 / 仅正文 / 限定目录），保留 `/` 与 `ext:` 兼容；保留 `Enter` 打开、`Ctrl+Enter` 定位目录及已有快捷键；**输入框获焦时 `←` / `→` 正常移动光标** |
| **目录与预览** | 文件名与正文默认范围不统一，建库状态不明确 | 文件名和正文**默认搜索同一组根目录**（可在设置中查看、添加、移除）；首次建库时提示**「正文仍在索引」**；结果列表默认显示命中摘要，完整预览按需（`Alt+P`）展开 |
| **后置到 V2.2+** | — | `c ` / `d: ` 等同义前缀、`@` 交互菜单、`→` 动作菜单、复杂 `Tab` 行为、Frecency 使用频率加权排序 |

---

## 2. 核心交互设计（融合搜索与选中稳定性）

### 2.1 查询路由与可见筛选入口

搜索框保持单输入框，右侧/底栏提供一个清晰可见的筛选开关（支持鼠标点击切换：`融合(默认)` / `仅文件名` / `仅正文` / `限定目录`）：

| 触发方式 | 解析意图 (`QueryIntent`) | 实际检索行为 |
| :--- | :--- | :--- |
| 直接输入关键词（如 `预算`、`zb`） | **`Blended`（默认融合）** | 立即展示内存文件名/拼音匹配结果，同时异步查询全文索引并将**未出现过的文件正文命中**补充在后；若同路径已在文件名区命中，则**原行合并附带一句正文高亮摘要**，不重复列两行 |
| 筛选切换「仅文件名」（或输入 `f: 预算`） | **`FilenameOnly`（仅文件名）** | **显式跳过所有 SQLite 全文检索**，仅走内存文件名引擎 |
| 筛选切换「仅正文」（或输入 `/预算`） | **`ContentOnly`（仅正文）** | 跳过文件名匹配，仅展示正文命中及高亮摘要（保留 `/ext:rs,xlsx 预算` 过滤兼容；1 字提示至少输入 2 字） |
| 锁定目录（设置或 `Tab` 选中目录） | 附加 `scope: Option<PathBuf>` | 同时约束文件名与正文检索仅在该目录子树内执行 |

### 2.2 异步补入时的选中项稳定性（Selection Stability）

由于文件名检索（同步毫秒级）先于正文检索（异步合并）返回，必须保证**用户用 `↑`/`↓` 选中某一行后，后到的正文结果绝不抢走焦点或移位导致 `Enter` 误打开其他文件**：
- 状态同时维护 `selected_path: Option<PathBuf>` 与 `user_navigated: bool`：
  - 若 `user_navigated == false`（用户未手动按方向键），新结果到达后仍默认高亮第 0 行。
  - 一旦用户按了 `↑` / `↓` 或点击某行，`user_navigated = true` 且锚定 `selected_path`；后续异步正文命中补入或合并摘要后，重新定位 `selected_idx` 到该 `selected_path`（同文件只合并摘要、不插入新行；新文件一律追加在当前列表末尾，**绝不插入到当前选中行上方**）。

### 2.3 界面布局（Listary 6 浅色极简风格）

```text
+-----------------------------------------------------------------------------------+
| [限定: New project x]  预算                                               (O)     |
+-----------------------------------------+-----------------------------------------+
| [X]  2026Q3项目预算.xlsx                | 预览: 部门立项申请.docx (正文匹配)      |
|      D:\Documents\Work          Ctrl+1  | --------------------------------------- |
| [W]  部门立项申请.docx                  | ... 本年度核心研发[预算]控制在 120 万   |
|      "...本年度核心研发[预算]控制在..." | 以内，优先保障基础架构与测试资源...     |
|      D:\Documents\Work          Ctrl+2  |                                         |
| [PDF] 年度经营分析.pdf                  | (仅当 content_ok = 1 时从 doc_fts.body  |
|      "...人员成本与[预算]执行偏差..."   |  读取完整提取正文，覆盖 16KB 之后片段)  |
+-----------------------------------------+-----------------------------------------+
| ≡  | 正文仍在索引 (420/1,280) · [融合 v] [限定目录]               [Alt+P] 预览    |
+-----------------------------------------------------------------------------------+
```

* **键盘操作规范**：
  * **双击 `Ctrl`**：全局呼出/隐藏；隐藏后自动清空输入与结果，下次呼出保持空白。
  * **`←` / `→`**：输入框有焦点时**正常移动文本光标**，不劫持为翻页或菜单快捷键。
  * **`↑` / `↓`**：上下移动选中项并锚定 `selected_path`。
  * **`Enter`**：打开当前 `selected_path`（确保打开用户预期文件）并隐藏搜索条。
  * **`Ctrl + Enter`**：在资源管理器中定位并选中该文件（`explorer /select`）。
  * **`Ctrl + 1` ~ `Ctrl + 9`**：直接打开对应序号的结果并隐藏。
  * **`Alt + P`**：按需展开/收起右侧完整正文预览面板。
  * **`Esc`**：先清空输入框，再隐藏搜索条。

---

## 3. 总体架构、短词检索方案与性能口径

V2 彻底移除外部 `rg.exe` 子进程依赖，全部收口到单个 `omnisearch.exe` 内核中：

```mermaid
flowchart TD
    UI["Listary 风格浅色浮窗 (egui)<br/>单输入框 · 融合单行去重列表 · 筛选下拉 · Alt+P按需预览"]
    HK["Win32 原生集成<br/>双击 Ctrl (WH_KEYBOARD_LL) · 托盘常驻 · 开机自启"]
    QP["统一查询解析器 (UnifiedQueryParser)<br/>Blended / FilenameOnly / ContentOnly · / 与 ext: · Scope"]

    subgraph Engines ["双核本地索引引擎 (纯 Rust 单进程)"]
        FN["内存文件名引擎<br/>jwalk + nucleo-matcher + pinyin 首字母"]
        FTS["持久化正文引擎 (SQLite)<br/>doc_fts(body) FTS5 trigram (仅索引正文)<br/>二字短词路径经基准对比拍板"]
    end

    subgraph Pipeline ["后台异步文档提取管线 (低优先级限流)"]
        EX["多格式提取器 DocumentExtractor<br/>.docx/.xlsx/.pptx · 文本层.pdf · BOM优先 UTF-16/UTF-8/GBK"]
        WATCH["notify 实时增量监听 (500ms 防抖)"]
    end

    HK --> UI
    UI --> QP
    QP -->|"内存文件名检索"| FN
    QP -->|"Blended / ContentOnly (仅查 content_ok = 1)"| FTS
    FN -->|"立即展示 + 锚定选中路径"| UI
    FTS -->|"异步合并摘要 / 追加命中"| UI
    WATCH --> FN
    WATCH --> EX
    EX -->|"AUTOINCREMENT + content_version 乐观锁"| FTS
```

### 3.1 修正问题 1：正文索引限定到 `body` 列（杜绝文件名误命中）

V1 修订稿将 `(name, path, body)` 一起放入 `doc_fts` 会导致文件名为「年度预算表」、正文为「现金流」的文件在 `OnlyContent` 下被 `MATCH '年度预算'` 误命中且无法高亮摘要。
- **V2.1 强制约定**：`doc_fts` **仅存储并索引 `body` 一列**（`CREATE VIRTUAL TABLE IF NOT EXISTS doc_fts USING fts5(body, tokenize='trigram');`），`doc_fts.rowid = files.id`。
- 所有全文检索（`Blended` 的正文分支与 `ContentOnly`）**只匹配 `doc_fts.body`**，文件名匹配完全由内存文件名引擎负责，两者职责清晰分离、合并时按 `path` 去重。

### 3.2 二字短词检索（「预算」「主力」）方案与基准对比实验

SQLite FTS5 `trigram` 的 `MATCH` 至少需要 3 个 Unicode 字符，直接 `MATCH '预算'` 返回 0 行。为确保「预算」「主力」100% 召回，V2.1 在开工初期即用**同一批真实基准语料**对以下两种二字词实现方案做同场实测对比，再根据数据拍板是否保留专用二元表：

| 对比维度 | 方案 A：直接扫描过滤后的 `doc_fts.body` | 方案 B：专用去重二元倒排表 `doc_bigrams` |
| :--- | :--- | :--- |
| **实现方式** | 按 `files` 过滤范围（`content_ok = 1` + 目录/后缀）后扫描 `doc_fts.body` 做子串匹配 | 提取入库时写入去重 `(gram, file_id)` `WITHOUT ROWID` 表，查询 `WHERE gram = ?` 联表 `doc_fts.body` |
| **必须实测并记录的指标** | 1. **最后一次按键 → 首屏可操作耗时（含防抖）** 与 **查询派发 → 首屏耗时（P95）**<br/>2. **首次全量建库耗时**<br/>3. **SQLite 数据库体积 (`index.db`)**<br/>4. **单文件更新耗时**（含文档更新与删除成本） | 同左 4 项指标同语料对比（重点验证高频二字词如 `预算`、`主力` 及限定目录查询） |
| **拍板原则** | 若方案 A 在目标语料规模下已满足流畅交互，优先采用更简单的方案 A 减少索引体积与写放大；若扫描延迟明显超标，则启用方案 B | 实测数据出炉前**不预先拍板**，代码通过 `ContentIndex` 内部接口隔离，切换成本低 |

### 3.3 统一的性能计量口径（消除防抖冲突）

放弃未经实测拍脑袋写的“含防抖 ≤ 35 ms”冲突数字，统一采用两套清晰口径在基准语料上实测记录与验收：
1. **主用户指标：`最后一次按键 → 首屏可操作`（包含输入防抖时间）** — 直接衡量用户从打完字到看清带摘要结果并可按 `Enter` 的真实等待。
2. **工程定位指标：`查询派发 → 首屏可操作`（不含防抖）** — 拆分为「DB 查询耗时」+「摘要提取与首屏渲染耗时」，用于定位慢查询与优化索引结构。
3. **测试条件固定**：统一固定语料总文档数、平均正文长度、返回条数（`LIMIT 30`）、操作系统缓存冷/热态，并覆盖高频二字词（`预算`、`主力`）、三字以上词及限定目录查询。

---

## 4. SQLite Schema 与三大核心一致性契约

### 4.1 持久化 Schema（`%APPDATA%\OmniSearch\index.db`）

```sql
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;

-- 1. 文件元数据、纳秒版本与增量状态表
CREATE TABLE IF NOT EXISTS files (
    id              INTEGER PRIMARY KEY AUTOINCREMENT, -- 不可复用 ID，彻底杜绝删后重建误写
    path            TEXT NOT NULL UNIQUE,
    name            TEXT NOT NULL,
    parent_dir      TEXT NOT NULL,
    ext             TEXT NOT NULL,                     -- 小写扩展名，如 "docx", "pdf", ""
    category        INTEGER NOT NULL,                  -- 0:Dir, 1:Doc, 2:Code/Text, 3:Pic, ...
    is_dir          INTEGER NOT NULL,
    size            INTEGER NOT NULL,
    mtime_ns        INTEGER NOT NULL,                  -- 纳秒级 Unix 时间戳，捕获同秒改写
    content_version INTEGER NOT NULL DEFAULT 0,        -- 内容变更版本，防旧提取任务覆盖
    content_ok      INTEGER NOT NULL DEFAULT 0         -- 0:待提取, 1:有效已入库, 2:跳过/加密/失败/超限
);

CREATE INDEX IF NOT EXISTS idx_files_ext ON files(ext);
CREATE INDEX IF NOT EXISTS idx_files_category ON files(category);
CREATE INDEX IF NOT EXISTS idx_files_pending ON files(content_ok, mtime_ns DESC) WHERE content_ok = 0;

-- 2. 普通正文存储 FTS5 虚表（仅索引 body 列；严格约定 doc_fts.rowid = files.id）
CREATE VIRTUAL TABLE IF NOT EXISTS doc_fts USING fts5(
    body,
    tokenize='trigram'
);

-- 3. （可选，由基准实验决定是否启用）去重二元倒排索引表
CREATE TABLE IF NOT EXISTS doc_bigrams (
    gram    TEXT NOT NULL,
    file_id INTEGER NOT NULL,
    PRIMARY KEY (gram, file_id)
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_doc_bigrams_file ON doc_bigrams(file_id);
```

### 4.2 修正问题 2 & 3：不可复用主键 + 提取失败同事务清理旧索引

为彻底堵死“删除重建复用 ID 误写”和“可读文件变加密/损坏后仍搜到旧正文”两个一致性漏洞，所有写入遵循严格事务契约：

1. **不可复用标识（`AUTOINCREMENT`）**：
   * `files.id` 使用 `INTEGER PRIMARY KEY AUTOINCREMENT`。文件被删除后重建，即使路径、大小、`mtime_ns` 与初始 `content_version` 完全一致，新记录也会获得严格递增的新 `id`。携带旧 `file_id` 的迟到提取任务在 `WHERE id = ?1` 时影响行数恒为 **0**。
2. **提取成功回写契约**：
   * 提取前记录快照 `(file_id, expected_version, expected_mtime_ns, expected_size)`；提取完成提交前再次确认磁盘文件存在且 `fs::metadata` 未变化。
   * 在单个事务中执行：
     ```sql
     UPDATE files
     SET content_ok = 1
     WHERE id = ?1 AND content_version = ?2 AND mtime_ns = ?3 AND size = ?4;
     ```
     若 `changes() == 0`，立即回滚丢弃结果；若 `changes() == 1`，删除 `doc_fts`（`WHERE rowid = ?1`）及 `doc_bigrams`（若启用）旧数据后写入新正文。
3. **提取失败回写与旧正文失效契约（关键修正）**：
   * 原本可读的 `.pdf` 被替换为加密 PDF，或文件损坏/超过体积阈值导致提取失败时，**必须让旧正文立即失效**，同时**不得让旧失败任务破坏更新后的新版正文**。
   * 在单个事务中执行版本校验更新：
     ```sql
     UPDATE files
     SET content_ok = 2
     WHERE id = ?1 AND content_version = ?2 AND mtime_ns = ?3 AND size = ?4;
     ```
     * 若 `changes() == 0`：说明文件期间已被新版修改或删除，**直接回滚，绝不清理或覆盖新版状态**。
     * 若 `changes() == 1`：在**同一个事务**中立即执行 `DELETE FROM doc_fts WHERE rowid = ?1;`（及 `DELETE FROM doc_bigrams WHERE file_id = ?1;`）。
   * **全链路硬约束**：所有正文查询 SQL（FTS `MATCH`、二字查询）与右侧完整预览读取，**必须显式附加 `AND f.content_ok = 1`**。

### 4.3 核心数据结构、格式边界与编码识别

```rust
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryIntent {
    Blended,       // 默认：文件名 + 正文合并去重
    FilenameOnly,  // 可见筛选「仅文件名」或 f: —— 显式跳过 SQLite 全文查询
    ContentOnly,   // 可见筛选「仅正文」或 / 前缀 —— 仅查 doc_fts.body (content_ok = 1)
}

#[derive(Debug, Clone)]
pub struct UnifiedQuery {
    pub raw: String,
    pub intent: QueryIntent,
    pub keyword: String,
    pub extensions: Vec<String>,        // 兼容 ext:pdf,xlsx
    pub scope: Option<PathBuf>,         // 限定目录
}

#[derive(Debug, Clone)]
pub enum UnifiedHit {
    Filename {
        name: String,
        path: PathBuf,
        is_dir: bool,
        ext: String,
        score: u32,
        /// 若融合模式同时命中了该文件正文，原地附带一句高亮摘要，保持单文件只显示一行
        content_snippet: Option<String>,
    },
    Content {
        file_id: i64,
        name: String,
        path: PathBuf,
        ext: String,
        snippet: String,
        rank: f64,
    },
}

pub trait DocumentExtractor: Send + Sync {
    fn supports_ext(&self, ext_lower: &str) -> bool;
    fn extract_text(&self, path: &Path, max_chars: usize) -> anyhow::Result<String>;
}
```

* **格式支持清单与明确边界**：
  * **支持正文索引**：Word (`.docx`)、Excel (`.xlsx`)、PowerPoint (`.pptx`)、有文本层的 `.pdf`、纯文本/代码（`.txt`, `.md`, `.csv`, `.log`, `.rs`, `.py`, `.js`, `.ts`, `.json`, `.xml`, `.yaml`, `.toml`, `.sql` 等）。
  * **不支持正文索引（仅文件名可搜）**：旧版二进制 Office（`.doc`, `.xls`, `.ppt`）、加密 PDF、无文本层的纯扫描图片 PDF（标记 `content_ok = 2` 跳过）。
* **BOM 优先的文本编码识别顺序**：
  1. 先检文件头 BOM（不可在检 BOM 前用 `\0` 拒绝 UTF-16）：
     * `EF BB BF` → UTF-8
     * `FF FE` → `encoding_rs::UTF_16LE`（正常支持中英混排中的英文高字节 `\0`）
     * `FE FF` → `encoding_rs::UTF_16BE`
  2. 无 BOM 时探测前 8 KB：若含 `\0` 字节则判为二进制并跳过（`content_ok = 2`）；否则先按严格 UTF-8 解码，失败则回退 `encoding_rs::GB18030`（覆盖 GBK/GB2312）。
* **护栏**：跳过 `> 30 MB` 文档与 `> 2 MB` 纯文本；单文件最多提取 `200,000` 字符；启动阶段通过 `(mtime_ns, size)` 全量对账（捕获应用关闭期间同秒改写与文件删除）；运行时 `notify` 经 `500 ms` 防抖增量同步。

---

## 5. V2.1 模块结构与推荐依赖

### 5.1 模块布局

```text
omnisearch/
├── Cargo.toml
└── src/
    ├── main.rs                 # 单实例锁、托盘、全局快捷键、浅色主题
    ├── model.rs                # QueryIntent / UnifiedQuery / UnifiedHit
    ├── config.rs               # 统一的索引根目录、排除规则与体积阈值
    ├── extract/
    │   ├── mod.rs              # 多格式分发 + 200k 字符截断保护
    │   ├── office.rs           # .docx / .xlsx / .pptx (zip + quick-xml)
    │   ├── pdf.rs              # 有文本层 .pdf 提取 (pdf-extract)
    │   └── text.rs             # BOM 优先 (UTF-8 / UTF-16 LE&BE) + GB18030
    ├── engine/
    │   ├── mod.rs
    │   ├── local_index.rs      # 内存索引 + nucleo-matcher + pinyin 首字母
    │   ├── fts_index.rs        # SQLite(bundled) FTS5(body) + 版本乐观锁 + 清理契约
    │   └── coordinator.rs      # 融合查询调度 + 单文件去重合并
    ├── platform/               # 保持 V1 已有 Windows 原生集成
    └── ui/
        ├── mod.rs
        ├── app.rs              # 无模式单框融合列表、可见筛选、选中稳定性、Alt+P 预览
        └── preview.rs          # 按需读取 doc_fts.body (content_ok = 1) 高亮预览
```

### 5.2 新增纯 Rust 依赖（移除外部 `rg.exe` 依赖）

```toml
rusqlite = { version = "0.32", features = ["bundled"] }
zip = { version = "2", default-features = false, features = ["deflate"] }
quick-xml = "0.37"
pdf-extract = "0.7"
encoding_rs = "0.8"
pinyin = "0.10"
```

---

## 6. 分阶段路线与实操验收清单

### 6.1 实施路线

- **V2.1（首版交付核心闭环）**：
  - 实现 `extract/` 多格式提取 + `fts_index.rs`（`AUTOINCREMENT`、`doc_fts(body)`、失败原子清理、`mtime_ns` 启动对账与乐观锁）+ 完成二字词方案基准对比拍板。
  - 实现**默认融合搜索**（单行去重 + 选中锚定稳定 + 拼音首字母 + 可见筛选入口 + `Alt+P` 按需预览 + 输入框 `←`/`→` 正常移动光标）。
- **V2.2（后续增强）**：`\` 路径语法、`doc:`/`folder:`/`pic:` 扩展前缀、`@` 可视化过滤菜单、`→` 动作菜单、Frecency 使用频率排序。

### 6.2 V2.1 实操验收标准（必须逐项通过）

#### A. 找得到、认得出、开得对
- [ ] **单 exe 无依赖运行**：在无 `rg.exe`、无 Office 的干净环境中，仅凭单个 `omnisearch.exe` 即可索引并搜索 `.docx` / `.xlsx` / `.pptx` / 有文本层 `.pdf` 与文本文件。
- [ ] **融合搜正文**：双击 `Ctrl` 输入 `预算`，能搜到文件名**不含**「预算」的 `.xlsx` 表格，列表中该文件**只显示一行**并附带高亮原句，按 `Alt+P` 可看完整上下文，按 `Enter` 直接打开该表格。
- [ ] **拼音与快捷键**：输入 `zb` 能搜出 `周报`；输入框获焦时按 `←`/`→` 正常移动光标；`Ctrl+Enter` 能在资源管理器定位文件。
- [ ] **选中项稳定**：输入关键词后用 `↓` 选中第 2 项，当异步正文结果补入时，选中高亮仍停留在同一文件路径，按 `Enter` 打开预期文件而非其他文件。
- [ ] **「仅文件名」隔离 & 不误命中**：通过可见筛选切换到「仅文件名」后，验证完全跳过 SQLite 正文查询；文件名为「年度预算表」、正文为「现金流」的文件，在「仅正文」下搜 `年度预算` **不会**命中。

#### B. 内容变更与一致性（实操必测）
- [ ] **`.docx` >16 KB 后半段生命周期**：在文件名不含关键词的 `.docx` 中，将 `核心主力` 放在提取正文前 16 KB 之后、200k 字符上限之内；等待「正文仍在索引」完成后输入 `主力` 能命中并高亮该句 → 改写为 `核心团队` 并保存，更新后搜 `主力` 消失、搜 `核心团队` 命中 → 删除文件并重启，两次查询均不再返回该文件。
- [ ] **应用关闭期间同秒改写（启动对账）**：退出 OmniSearch 后，用等字节 `.txt` 文件在同秒内替换关键内容并保存（文件大小不变），重新启动软件后启动对账应识别 `mtime_ns` 变化并重提正文，旧词消失、新词命中。
- [ ] **删除重建防旧任务覆盖**：删除文件后立即以相同文件名/大小重建新文件，验证因 `AUTOINCREMENT` 生成了新 `id`，迟到的旧提取任务回写影响行数为 0，不会污染新文件索引。
- [ ] **可读 PDF 改为加密 PDF**：将原本已入库（`content_ok = 1`）的可读 `.pdf` 替换为同名加密 PDF，验证后台提取失败后将状态置为 `content_ok = 2` 并在同事务清理旧 `doc_fts` 记录，搜原正文关键词不再命中且预览不可用；且迟到的失败任务不会覆盖期间已换成正常新版的 PDF。
- [ ] **UTF-16 混合文本**：准备中英混排、含换行与数字的 UTF-16 LE（`FF FE`）与 UTF-16 BE（`FE FF`）文本文件，验证可正常提取检索且无乱码。

#### C. 基准性能记录（同语料实测定阈值）
- [ ] 在固定测试语料上实测并记录方案 A（直接扫描 `doc_fts.body`）vs 方案 B（`doc_bigrams`）的：**最后一次按键 → 首屏可操作 P95（含防抖）**、**查询派发 → 首屏 P95**、**首次建库总耗时**、**`index.db` 体积**、**单文件更新成本**（覆盖全局及限定目录的 `预算`、`主力` 二字词与长词查询），作为二字词最终实现选型依据。
