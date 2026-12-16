# OmniSearch · Windows x64

解压 ZIP 后运行 `omnisearch.exe`，双击 Ctrl 唤起搜索框。初次启动会扫描本地固定磁盘，可在「设置 → 索引范围」调整目录。

| 操作 | 输入或按键 |
| --- | --- |
| 搜索应用 | `app: wx` |
| 按拼音首字母查找周报 | `f: zb` |
| 搜索文档中的文字 | `/预算` |
| 预览选中的文件 | Alt + P |
| 打开 / 定位文件 | Enter / Ctrl + Enter |
| 收起搜索框 | Esc |

图片检索默认关闭，可在「设置 → 插件」按需开启。RapidOCR 和 Chinese-CLIP 需要 Python 3.12 x64 和 py 启动器。基础搜索不需要 Python。

可在「设置 → 通用设置」开启「自动更新」。默认关闭。开启后自动下载并校验新版本，收起窗口后安装。也可以手动检查并重启更新。

更改数据位置时，打开「设置 → 通用设置 → 数据目录」，点击「选择新目录…」。确认后程序会重启，迁移并校验索引、配置、使用记录和已有的图片向量库。请预留足够的磁盘空间。插件和模型保留原位。

完全退出时，右键单击托盘图标，选择「退出 OmniSearch」。

[使用指南](https://github.com/wujing-ss/OmniSearch/blob/main/docs/guide.md) · [下载更新](https://github.com/wujing-ss/OmniSearch/releases/latest) · [反馈问题](https://github.com/wujing-ss/OmniSearch/issues)
