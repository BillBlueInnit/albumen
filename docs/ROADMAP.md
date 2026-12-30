# Albumen — Milestone Roadmap

## Current state

M1 to M4 have landed: library, viewer, metadata, albums, search, duplicates, video, Live Photos and Motion Photos. Windows is the main platform. Linux has the same features. macOS on Apple silicon is experimental. The synthetic timeline remains available through `--items`, `--smoke-test` and `--bench-grid`. See the [build instructions](../README.md) and [how a release is made](RELEASE.md).

Use a disposable portable directory with a `data/config.toml` that lists test folders, and `albumen.exe --smoke-library`, for local integration tests. Keep test assets and personal paths outside Git. See the release checklist for hardware and packaging gates.

## 需求清单 · What the owner has asked for

项目负责人提过的全部要求。新的要求先写到这里，再开始做。“未在真机验证”表示只有自动测试或模拟环境的结果。

### 0.0.1-beta.3 · 进行中

#### 2026-12-30 交接检查点

继续 [草稿 PR #7](https://github.com/BillBlueInnit/albumen/pull/7) 的 `feat/beta3`。先核对远端最新提交、工作区和 Actions，再读 [UI 实现与调整入口](NATIVE-UI.md#beta-3-ui-handoff)。以下为分阶段记录，当前分支未获发布批准。

| 已处理 | 证据与待办 |
| --- | --- |
| macOS 窗口测试 | [原始失败](https://github.com/BillBlueInnit/albumen/actions/runs/52760075117) 在 Windows 窗钮模拟中保留了 Mac 左侧 76 px。复现后在 `fec39f4` 隔离并恢复宿主参数。原断言保留，本地通过。核对最新 macOS ARM64 系统服务、AVFoundation、Finder 与打包结果。 |
| 翻图、触控板与实况 | `38883b8`、`0b18677` 修正旧方向计时器、实时索引错位和迟到的预读。编号序列排除 02、06，覆盖反向、边界、刷新和拖动。当前打开的图库仍为有界快照。旧驱动如把触控板滚动报告为整刻度鼠标事件，仍可能触发缩放。用真实触控板复核。 |
| 速览与编辑 | `d2d234a` 引入速览。后续界面检查点移除关闭按钮，统一玻璃与圆角，加入整页图标编辑、校正标尺、裁剪框、保存选择及详情直方图。角度拖动松手后提交一次编辑，标尺回零。复查反复校正的重采样、窄窗、浅色对比度、键盘可用性和裁剪后直接保存。 |
| 本地验证 | Windows 150% 窗口使用 24 张合成图，程序向自身发送鼠标和按键事件，25 步最终停在 08。部分运行曾在速览或中途丢失输入，测试已加入窗口激活事件并成功重跑，仍须人工复核真实焦点丢失。带截图和编辑的调试进程峰值约 620–836 MB，须单独测量发布构建。横竖 64MP JPEG 在 FemtoVG 和软件路径共 16 帧中心像素检查通过。未核实低显存、跨屏与真实原片。 |
| 自动测试 | 较早工作树在 Windows 工作区 448 项通过、5 项按原设置忽略；新版编辑核心 4 项通过，界面阶段 89 项通过。Git Bash + MSVC 在 `0dd6b51` 支持独立 ABI 测试，43 个 Rust 库、7 个 FFI、动态 C 和静态 C++17 调用通过。[较早的 Windows/Linux CI](https://github.com/BillBlueInnit/albumen/actions/runs/52773535270) 对应 `d2d234a`，含 Linux C99 和 C++17。最新提交需重新执行完整检查。 |
| 界面重做 | 编辑器、直方图、速览、实况按钮、侧栏动画和图标回到 beta.2 的视觉语言，见[实现入口](NATIVE-UI.md#beta-3-ui-handoff)。Linux 上两种渲染器都看过实际画面；Windows 和 macOS 只看过模拟外观，须真机确认。24 张编号照片快速往返 25 步，两种渲染器均停在 08，每一步的标题、序号和胶片条一致。 |
| 索引审查 | 挂载、快照、系统目录、隐藏目录、符号链接和云端文件逐条加了测试。btrfs 子卷照常扫描。全盘模式下拔掉的盘显示为离线。取消授权后配置文件不变，已实测。 |
| 大图 | 放大时从文件读取所需部分，6400 万像素的内存峰值由约 300 MB 降到 45 MB（只计解码）。每块细节最多约 130 ms，所以多取窗口三分之一的边缘，小幅移动不用等。 |
| 发布阻塞 | 磁盘发现沿用 `d6384d0`，须复核挂载边界、云占位、应用缓存、断盘和重启后的离线条目，以及暂停和取消。三端原生 HDR 输出未完成。验证真实 Live Photo、Motion Photo、H.264/HEVC 的自动播放、停止及音频释放。查看 [发布清单](RELEASE.md) 中的全部硬件、安装、内存、包体积和同提交产物要求。 |

#### 随 beta.3 发布的已知问题

项目负责人决定先发布 beta.3，以下留到后续版本，发布说明也要写明。

| 未完成或未验证 | 现状 | 下一步 |
| --- | --- | --- |
| HDR 显示 | PQ、HLG 照片能解码并正确转成 SDR。查看器是 8 位，HDR 屏上仍输出 SDR。增益图只识别，不重建高光。 | 试验把照片放在透明窗口下方的原生表面（Wayland `wl_subsurface`、macOS `CAMetalLayer`）。离屏合成 Slint 的方案会丢失输入法和无障碍，已放弃。 |
| 触控板真机 | Windows 按触控板的接触报告区分滚轮，Wayland 由合成器标明来源并支持捏合和惯性，见[说明](NATIVE-UI.md#触控板和滚轮怎样区分)。逻辑和协议有自动测试，手感只能在真机上确认。没有精密触控板驱动的旧笔记本仍按步长判断。 | 在 Windows 和 niri 上各试一遍：横滑、捏合、上下滑、外接鼠标滚轮。 |
| Windows、macOS 真机 | 新界面只在 Linux 上用模拟外观看过。Windows 的测试和打包由 CI 运行。 | 按[发布检查](RELEASE.md)在真机走一遍：高 DPI、触控板、焦点、两种渲染器。 |
| macOS CI | GitHub 常分不到 Mac，beta.3 的提交还没有跑过。 | 有结果后查看 `debug-macos-pictures`。 |
| 视频原片 | H.264、HEVC、实况和动态照片用合成素材通过，Windows 和 macOS 后端只做过编译检查。 | 用手机原片在真机上听声音、测拖动和停止。 |
| 内存 | FemtoVG 看完整的 4800 万像素照片峰值约 220 MB，其中约 190 MB 是测试环境的软件显卡驱动。 | 在真实显卡上测量。 |
| 闲置 | 每 0.6 秒检查一次窗口所在的屏幕。 | 改为由系统通知。 |

#### 交互与功能要求

- 图库速览（Quick View）：指针停在缩略图上，按住空格才显示，松开就收起，从原图块弹出和缩回。实况照片和视频自动播放，收起时停止播放，保留原来的选择和滚动位置。动效参考 Apple 和 Google 官方规范。 空格不再用来选择照片。
- 编辑页参考 Windows 照片，方框铅笔入口、整页画布、下方拖动校正角度及裁剪框，涂鸦和打码用图标。点击保存再选另存或覆盖，覆盖需确认，打码仅另存。
- 直方图只在详情信息下方显示。RGB 和亮度曲线叠加，不可编辑，不单独加不透明背景。速览不放关闭按钮。玻璃透明度及弹窗圆角统一，动效非线性、可中断，核对小窗口与高 DPI。
- 快速翻图时以打开时可浏览的文件序列为准。连按、长按、反向和拖动后，主图、标题、序号和胶片条应始终指向同一文件。用编号照片回归并在 Windows 实测。
- 查看照片时支持触控板双指横滑，按速度平滑加速。忽略触控板上下滚动，保留捏合、鼠标滚轮缩放和胶片条拖动。
- 双指捏合优先于滚动，抑制交错的纵向滚轮事件和微小反向抖动。
- 打开照片后尽早淡出控件，移动鼠标或主动操作后延长显示时间。
- 侧栏收起时，扫描、查重和设置图标与上方导航共用中心线，检查展开、收起和悬停动效。
- 改进实况播放按钮和状态提示。按住空格播放，松开恢复封面；点击播放一次，结束回到封面。保留照片、视频切换。
- 大图按可见区域加载细节，验证连续缩放、平移、切图、跨屏和渲染回退。
- SDR 依据源和显示器配置转换颜色，未知配置回退 sRGB。Windows Advanced Color、macOS EDR、支持的 Wayland 需要高位深 HDR 输出，并明确显示 SDR 回退状态。
- 实际文件夹作为相册，喜欢单列，查重放在设置上方。单击打开，修饰键或选择模式多选。
- 实况照片只按可靠标识自动合并，支持确认候选和解除配对。
- 批量元数据跨重启撤销、冲突保护、逐项结果和小窗布局。
- 基础编辑、扁平化打码、另存和直方图。
- 扫描范围默认为全部本地磁盘。首页「开始索引」打开确认，取消不授权，重启记住确认。只有设置页可添加自定义目录，移除最后一个目录须再次确认。排除系统、网络、云端占位、应用数据和重复挂载。
- EXIF/XMP 保持独立 Rust 库和 C/C++ ABI，独立构建、测试，界面批量操作通过 facade。
- macOS 系统 AVFoundation 内嵌视频、实况播放，HEIF 广色域、HDR 原生 EDR 呈现与 SDR 回退。HDR 高光需真机验证。
- 中英文 README 分开维护，合并动效规范，AGENTS.md 为唯一代理入口，保留安全规则和构建依赖。
- Windows 和 Linux 同等重要，macOS 实验性。打包、视觉和媒体测试通过后再发布。
- 触控板在 Windows 和 Linux 上都要好用：横滑翻页、捏合缩放、惯性滚动，不和滚轮混淆。
- 编辑时随时可以左右转 90°，只是转照片，不进入裁剪。
- 新功能沿用原来的界面风格，图标粗细和大小一致，遵守各平台的原生设计。

### 产品原则

- 设计哲学参照 Apple：化繁为简、好用、动效流畅、一看就会，界面自己教人怎么用。具体准则见 [NATIVE-UI.md](NATIVE-UI.md#principles)。
- 闲置时也要省内存，什么都不做的设置页不该占用 180 MB。
- 发布的文件要少而清楚，没用的不打包（[RELEASE.md](RELEASE.md)）。
- 文档优先复用现有的，放不下再新建。

### 图库与看图

| 要求 | 状态 | 说明 |
| --- | --- | --- |
| 设置页的胶片条预览一打开就有内容 | 完成 | 图库就绪后会自动补上 |
| Live Photo、Motion Photo 识别成一张，能播放 | 待验证 HEIC 实况原片和 macOS 内嵌播放 | [ADR 0013](adr/0013-video-and-live-photo-os-media-backend.md) |
| 在资源管理器里点开动图的任意一半，都能识别并合并 | 完成 | 点开视频那一半会直接动起来 |
| 动图可以拆开查看 | 完成 | 实况按钮旁的箭头：照片 / 视频 |
| 从资源管理器打开图片，也有整个目录的预览条，翻页和应用内一样快 | 完成 | 与图库共用同一套缩略图和预读 |
| 文件夹很多时好找 | 完成 | 标题就是入口：树状列表加搜索 |
| 悬浮控件更透明，信息面板不要被一条直线切开 | 完成 | 面板是一块独立的玻璃 |
| 连续翻页时取消旧的解码 | 完成 | 预读在单独的线程，正在解码的相邻照片直接接管 |
| 透明图片核对 | 完成 | 修正了半透明边缘过亮 |
| 批量写元数据 | 完成 | 描述、作者、版权、关键字；可停止、可撤销、逐项说明失败原因 |
| 扫描边界情况：拔盘、权限不足、监听溢出后完整扫描 | 完成 | 插回后自动重新扫描；读不到的文件夹保留原记录 |
| 看 4K 图片不能占 600–700 MB | 完成 | 见下表 |
| Linux 视频播放 | 合成 H.264/H.265 样本通过，待验证手机原片 | 使用系统的 GStreamer |
| 无用代码清理 | 完成 | |

### 设置

| 要求 | 状态 | 说明 |
| --- | --- | --- |
| “关于”里有 GitHub 链接和清理缓存 | 完成 | |
| 不需要 `portable.txt` 就能切换便携模式，自动搬数据并清理旧位置 | 完成，Windows 未在真机验证 | [ADR 0016](adr/0016-data-layout-portable-mode-and-shell-integration.md) |

### 平台与发布

| 要求 | 状态 | 说明 |
| --- | --- | --- |
| Windows 出 x64、ARM64、x86 三个版本 | 完成 | |
| Linux 出 deb、rpm、Arch 包，另有一个独立运行的二进制 | 完成 | 安装包便于更新和设为打开方式 |
| macOS 只做 ARM 版，用原生风格，参考 Apple 的设计规范，靠 CI 验证 | 实验性 | [ADR 0025](adr/0025-macos-desktop-backend.md) |
| CI 要快，发布复用编译结果 | 完成 | 见 [RELEASE.md](RELEASE.md) |
| 应用体积约 20 MB，看能不能压缩 | 完成 | 去掉 3 MB 断词词典，见 [vendor/icu_segmenter_data](../vendor/icu_segmenter_data/README.md) |

### 内存实测

私有内存 / 峰值常驻内存，单位 MB。Linux 虚拟显示器，`femtovg` 渲染，100% 缩放。其中约 100 MB 是测试环境里软件模拟的显卡驱动，真实显卡会不同。

| 照片 | 打开（改前 → 改后） | 翻 4 张 | 看原始像素 |
| --- | --- | --- | --- |
| 4K PNG | 226 / 313 → 87 / 261 | 392 / 479 → 81 / 243 | → 129 / 228 |
| 4K JPEG | 144 / 232 → 90 / 177 | 166 / 274 → 92 / 204 | 263 / 351 → 136 / 239 |
| 4800 万像素 JPEG | 440 / 528 → 80 / 177 | 168 / 554 → 76 / 190 | 517 / 626 → 425 / 541 |

约 4.1 万张照片的图库在设置页闲置时，软件渲染从 72 MB 降到 13 MB，`femtovg` 从 153 MB 降到 88 MB。

### 还没做

- macOS 的公证、自动更新。
- 在真实的 Windows、GNOME、KDE 和 Mac 上完整走一遍 [发布检查表](RELEASE.md#release-checklist)。
- HEIF 直接写回文件。目前改动保存在图库里。

> Estimated for a solo developer at **10–20 hours/week** (~8–10 months to `v1.0.0`).
> Rule: **every milestone ships a usable, releasable artifact.** Never go months without a working build.

---

## 历史与后续验证

M0 验证十万项虚拟网格与无界面索引，M1 到 M4 依次引入看图、元数据、查重、视频及动态照片。早期虚拟相册与独立文件夹导航方案已撤销。以当前代码、[架构](../ARCHITECTURE.md)及 [ADR](adr/README.md) 为准。

发布前仍须通过 [发布检查](RELEASE.md)，包括跨屏颜色、HDR 实际输出、低显存大图缩放、macOS 媒体与长时间运行。继续跟踪崩溃恢复、降级保护、损坏输入模糊测试、离线磁盘及十万张图库的内存和响应时间。保留离线地图及可选本地模型作为后续提案。
