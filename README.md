<p align="center">
  <img src="ui/mark.svg" alt="" width="72" height="72">
</p>

<h1 align="center">DiskFold</h1>

<p align="center">
  轻量的 Windows 磁盘空间分析工具，用一张可展开的空间图找出大文件。<br>
  <strong>单文件运行 · 无需安装 · 支持边扫描边浏览</strong>
</p>

<p align="center">
  <a href="https://github.com/PFBZSC/DiskFold/releases/latest">下载 Windows x64 版</a> ·
  <a href="#快捷键">快捷键</a> ·
  <a href="#从源码构建">从源码构建</a> ·
  <a href="LICENSE">GPLv3</a>
</p>

![DiskFold 浅色空间图。视频素材占 4.61 GiB，展开后可以直接比较海岸和城市两个子目录](docs/preview.png)

## 开始使用

从 [Releases](https://github.com/PFBZSC/DiskFold/releases) 下载 `DiskFold-版本号-windows-x64.zip`，解压后双击 **DiskFold.exe**。程序约 16 MiB，界面资源已内嵌，只需这一个 EXE 即可运行。

启动后选择磁盘或文件夹，也可以按 `Ctrl+L` 粘贴路径。默认使用多线程并行读取目录，项目会陆续出现在空间图里。扫描期间可以进入目录、查看明细或随时停止。

### 快速扫描 NTFS 整盘

默认以普通权限启动。选盘页上方的「始终以管理员身份运行」会请求 Windows 授权并重启 DiskFold。授权成功后，今后每次启动都会请求管理员权限。选择「不再提示」会收起提示，仍可随时点击右上角的**盾牌**调整设置。

- **仅本次提权**时，保持盾牌菜单中的开关关闭，点击「以管理员身份重启」。已有扫描结果时，重启后会重新扫描原来的根目录。
- **更改后续启动方式**时，打开或关闭「始终以管理员身份运行」。开关从下次启动生效。取消 Windows 授权后仍可使用普通扫描。偏好保存在 `%LOCALAPPDATA%\DiskFold\permissions`，不会更改 Windows 的兼容性设置。

以管理员身份选择本地固定磁盘的根目录，例如 `C:\`，DiskFold 会尝试只读访问 NTFS 主文件表（MFT）。扫描期间，空间图和侧栏会随扫描进度更新，可以随时进入目录或按 Esc 停止。部分文件需要等父目录或扩展记录读完才会显示，因此目录大小和排名还会变化。完成后底栏会标注「NTFS MFT」。

普通权限、单独的文件夹和其他文件系统都使用并行目录扫描。如果中途无法完整读取主文件表，DiskFold 会清空本次预览，从扫描根目录重新进行并行目录扫描。MFT 模式可能显示常规目录访问权限以外的文件名和大小。DiskFold 只提取文件元数据，不保存文件内容。扫描期间的文件变化和系统尚未写回的元数据可能造成统计差异。

扫描完成后会继续监听扫描目录。通过资源管理器创建、移动、重命名、修改或删除文件和目录时，空间图、路径列表及树视图通常会在约 200 毫秒后更新。连续删除会分批合并处理。正在浏览的目录被删除时，程序会退回最近仍存在的上级目录。扫描根目录被移动或删除后，需要重新选择扫描位置。移入同一 NTFS 卷回收站的文件可能仍占用磁盘空间，清空回收站后空间占用才会下降。

遇到暂时无法读取的路径时，DiskFold 会在下一批更新中重试一次。如果仍无法确认变更，或系统通知有遗漏，底栏会提示统计可能不完整。此时仍可继续浏览，后续变更也会继续更新。需要核对总量时，按 **F5** 确认重新扫描即可。

也可以从 PowerShell 直接打开一个目录。

```powershell
.\DiskFold.exe "D:\My Projects"
```

## 从一张图找到一个文件

上图的示例目录共有 12.06 GiB。最大的一块是「视频素材」，占 4.61 GiB。单击它可以原地展开，继续比较「海岸」和「城市」。双击「海岸」即可放大查看其中的文件。

| 操作 | 效果 |
| --- | --- |
| 悬停 | 查看名称、类型和大小。底栏显示路径，移到其他图块时提示立即更新 |
| 单击蓝色文件夹 | 展开下一层。点回上级可收起更深的层级，空间过小时直接进入目录 |
| 单击绿色文件 | 在侧栏查看大小及其占当前目录的比例 |
| 单击灰色「小项合计」 | 查看被合并的项目。扫描中的明细保留打开时的快照 |
| 双击文件夹或文件 | 放大进入文件夹，或在资源管理器中定位文件 |
| 右键 | 打开、打开路径或复制完整路径 |

右下角可设置默认显示的 1 至 5 层。地址栏会复用已有扫描结果，例如扫描过 `C:\` 后，输入已收录的 `C:\Users` 即可直接进入。

## 按大小、名称或时间比较

![DiskFold 深色树视图。展开视频素材和海岸目录，按大小排序并选中日出.mov](docs/tree-dark.png)

扫描完成后切换到**树视图**。点击表头排序，再次点击切换升降序。排序仅影响同级项目，占比条以直属父目录为基准。拖动列分隔线可调整宽度，双击可恢复默认宽度。

- **搜索**覆盖当前目录和所有子目录，按名称匹配，忽略大小写。输入 `.mov` 可以汇总查看名称中包含该后缀的项目。搜索结果的占比以当前浏览目录为基准。
- **刷新**需要确认，会重新扫描整个扫描根目录。若未在刷新中切换目录或选择项目，完成后会尝试恢复原来的位置、搜索词和视图。停止或失败时保留上次成功的结果。
- **外观**默认跟随 Windows。点击标题栏的月亮或太阳后，程序将选择保存在 `%LOCALAPPDATA%\DiskFold\theme`。删除此文件并重新启动即可恢复跟随系统。

## 快捷键

| 按键 | 功能 |
| --- | --- |
| `Ctrl+O` / `Ctrl+L` | 选择文件夹或磁盘 / 编辑地址栏 |
| `Ctrl+F` / `Ctrl+B` | 搜索 / 切换侧栏 |
| `Alt+←` / `Alt+→` | 后退 / 前进 |
| `Alt+↑` / `Alt+Home` | 上一级 / 返回扫描根目录 |
| `F5` | 请求刷新，按 Enter 确认 |
| `Esc` | 关闭弹窗、退出编辑、停止扫描、清空搜索或收起展开的层级 |
| `F1` | 查看版本和许可信息 |

## 为什么统计值与磁盘已用空间有差异？

DiskFold 扫描目录和文件元数据，按文件的**逻辑大小**汇总。硬链接的每个文件名都会计入，压缩、稀疏文件和磁盘分配单元也会造成差异。扫描会跳过无法读取的项目和 Windows 重解析点，包括符号链接、目录联接及部分云端占位文件。底栏会显示跳过的项目数。

图块设有最小尺寸以便点击。精确比较请查看侧栏或树视图，空目录和零字节文件也会列在那里。程序不提供删除功能，文件系统变化会自动同步，F5 仍可随时重新扫描。扫描索引保存在内存中，文件数量越多，占用的内存也越多。

## 从源码构建

使用 Windows x64、稳定版 Rust MSVC 工具链、Visual Studio C++ 构建工具和 Windows SDK。在项目根目录运行以下命令。

```powershell
cargo build --release --locked
.\target\release\DiskFold.exe
```

<details>
<summary>开发检查</summary>

```powershell
cargo fmt --check
cargo clippy --release --locked --all-targets -- -D warnings
cargo test --release --locked
```

在 PowerShell 中运行扫描基准。计时包含后台扫描、建树、排序和界面模型更新，不含编译、启动和实际窗口绘制。`first preview` 表示扫描期间首次生成非空图块的用时，`previews` 表示完成前更新非空空间图的次数。比较性能时请保持权限和目录一致，并分别记录首次与重复扫描。

```powershell
$env:DISKFOLD_BENCH_ROOT = 'C:\'
$env:DISKFOLD_BENCH_RUNS = '5'
cargo test --release --locked benchmark_scan -- --ignored --nocapture
```

管理员终端可另行运行 `cargo test --release --locked compare_mft_with_directories -- --ignored --nocapture`，使用同一环境变量指定 NTFS 盘符根目录，按路径对照两次扫描结果。此检查同时保留两棵目录树，会占用更多内存。

`src/scan.rs` 负责并行目录扫描与搜索，`src/scan/ntfs.rs` 负责主文件表读取与索引构建，`src/treemap.rs` 计算空间图布局，`src/view.rs` 生成界面模型。窗口和控件位于 `ui/`，由 Slint 在构建时编译。

</details>

## 致谢与许可

**Inspired by [SpaceSniffer](https://www.uderzo.it/main_products/space_sniffer/).** DiskFold 是使用 [Rust](https://www.rust-lang.org/) 和 [Slint](https://slint.dev/) 独立开发的开源项目，与原作无隶属关系。

Copyright © 2026 DiskFold contributors

DiskFold 采用 [GNU General Public License v3.0](LICENSE)（`GPL-3.0-only`），不提供任何担保。Slint 采用其 GPLv3 授权选项。依赖项保留各自的许可与版权，详见[第三方声明](THIRD-PARTY-NOTICES.txt)。
