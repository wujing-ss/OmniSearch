<p align="center">
  <img src="docs/ui/hero.svg" width="100%" alt="OmniSearch · Windows 本地搜索，双击 Ctrl 唤起">
</p>

<p align="center">
  <strong>双击 <kbd>Ctrl</kbd>，打开常用应用，搜到文档里的一句话，或找回一张照片。</strong>
</p>

<p align="center">
  <a href="https://github.com/wujing-ss/OmniSearch/releases/latest"><img src="docs/ui/download.svg" width="228" alt="下载 Windows x64 版"></a>
</p>

<p align="center">
  <a href="docs/guide.md">使用指南</a>　·　<a href="docs/architecture.md">代码架构</a>　·　<a href="https://github.com/wujing-ss/OmniSearch/issues">反馈问题</a>　·　<a href="LICENSE">MIT 许可</a>
</p>

<p align="center">
  <img src="docs/ui/liquid.gif" width="88%" alt="冰蓝色光晕随搜索框缓慢流动">
</p>

## 从两个字母开始

输入 `ar`，已安装的 Armoury Crate 会先出现，随后补上同名文件和正文结果。按 <kbd>Enter</kbd> 启动应用，或用 <kbd>Ctrl</kbd> + <kbd>数字</kbd> 直接打开列表里对应的那一项。

<p align="center">
  <img src="docs/ui/app-preview.png" width="100%" alt="应用模式下输入 ar，右侧预览选中的 Armoury Crate">
</p>

| 想找什么 | 试着输入 | 搜索范围 |
| :--- | :--- | :--- |
| 常用软件 | `app: wx` | 用拼音首字母打开微信，也可以给应用取别名 |
| 忘了放在哪的周报 | `f: zb` | 匹配文件和文件夹名称，包括拼音首字母 |
| 表格里的一笔预算 | `/预算 ext:xlsx` | 只查 Excel 工作簿正文，预览时高亮命中位置 |
| 截图上的字 | `img: 订单号` | 开启图片检索后，查找图片名称和 OCR 识别的文字 |
| 没写名字的照片 | `img: 海边日落` | 开启智能搜图后，按画面内容匹配 |

## 第一次使用

1. 从 [Releases](https://github.com/wujing-ss/OmniSearch/releases/latest) 下载 **Windows x64 ZIP**，解压后运行 `omnisearch.exe`。基础搜索无需 Python。
2. 双击 <kbd>Ctrl</kbd> 唤起搜索框。首次启动会在后台扫描本地固定磁盘，可在 **设置 → 索引范围** 选择要搜索的目录。
3. 可在 **设置 → 通用设置 → 自动更新** 开启后台更新。默认关闭，也可以手动检查。
4. 选中文件夹，按 <kbd>Tab</kbd> 在里面搜索。按 <kbd>Alt</kbd> + <kbd>P</kbd> 预览文件，按 <kbd>Ctrl</kbd> + <kbd>Enter</kbd> 定位到所在目录。

<details>
<summary><strong>更多键盘操作</strong></summary>

| 操作 | 快捷键 |
| --- | --- |
| 切换搜索分类 | <kbd>Ctrl</kbd> + <kbd>Tab</kbd> |
| 收藏、设别名或复制路径 | <kbd>Ctrl</kbd> + <kbd>K</kbd> |
| 回看本次运行的搜索记录 | 输入框为空时按 <kbd>↑</kbd> |
| 收起窗口并保留置顶设置 | 搜索页按 <kbd>Esc</kbd> |

完全退出时，右键单击托盘图标，选择「退出 OmniSearch」。

</details>

## 调成你喜欢的样子

冰蓝、薄荷、丁香……从 7 种预设色里选一种，或粘贴自己的色号。光晕、图标和匹配高亮会一起变化。点击图钉，切到其他窗口时也能保留搜索结果。

<table>
  <tr>
    <td width="50%" align="center"><img src="docs/ui/mint-results.png" alt="薄荷色搜索结果"><br><strong>薄荷主题</strong></td>
    <td width="50%" align="center"><img src="docs/ui/appearance.png" alt="在外观设置中自定义主题色"><br><strong>实时调色</strong></td>
  </tr>
</table>

## 按需开启图片检索

在 **设置 → 插件** 启用图片检索，再从索引范围内选择图片目录。默认关闭时，搜索栏会隐藏「图片」分类。

| 能力 | 引擎 | 额外下载 |
| --- | --- | --- |
| 搜截图、扫描件里的文字 | Windows OCR | 使用系统语言包 |
| 换用独立的文字识别引擎 | RapidOCR | 约 110 MB |
| 用自然语言描述照片 | Chinese-CLIP | 约 790 MB |

RapidOCR 和 Chinese-CLIP 需要 Python 3.12 x64 与 `py` 启动器。内置引擎在本机处理图片。索引包含路径和提取的文字，分享软件时请只发送发布包。[查看插件配置与本地数据说明](docs/guide.md)

## 参与开发

OmniSearch 使用 Rust、egui 和 SQLite FTS5。在 Windows 上安装 Rust 稳定版和对应的 C 工具链后运行以下命令。

```powershell
cargo build --release --locked
cargo test --release --locked
```

[架构导读](docs/architecture.md) · [历史性能记录](docs/benchmarks.md) · [MIT License](LICENSE)
