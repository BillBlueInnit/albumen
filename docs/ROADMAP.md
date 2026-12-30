# Albumen — Milestone Roadmap

## Current state

M1 to M4 have landed: library, viewer, metadata, albums, search, duplicates, video, Live Photos and Motion Photos. Windows is the main platform. Linux has the same features. macOS on Apple silicon is experimental. The synthetic timeline remains available through `--items`, `--smoke-test` and `--bench-grid`. See the [build instructions](../README.md) and [how a release is made](RELEASE.md).

Use a disposable portable directory with a `data/config.toml` that lists test folders, and `albumen.exe --smoke-library`, for local integration tests. Keep test assets and personal paths outside Git. See the release checklist for hardware and packaging gates.

## 需求清单 · What the owner has asked for

项目负责人提过的全部要求。新的要求先写到这里，再开始做。“未在真机验证”表示只有自动测试或模拟环境的结果。

### 0.0.1-beta.3 · 进行中

- 图库速览（Quick View）：指针停在缩略图上按空格，从原图块弹出预览。实况照片和视频自动播放；空格、Esc 或点击外部收起，停止播放，保留原来的选择和滚动位置。动效参考 Apple 和 Google 官方规范。
- 重新设计编辑页，突出画布，工具、撤销重做、另存及覆盖确认与查看器风格一致，核对小窗口和高 DPI。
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
- Windows 优先，Linux 同步，macOS 实验性。打包、视觉和媒体测试通过后再发布。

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
