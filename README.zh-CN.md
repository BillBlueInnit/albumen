# Albumen

[English](README.md) · [下载](https://github.com/BillBlueInnit/albumen/releases) · [反馈问题](https://github.com/BillBlueInnit/albumen/issues)

[![CI](https://github.com/BillBlueInnit/albumen/actions/workflows/ci.yml/badge.svg)](https://github.com/BillBlueInnit/albumen/actions/workflows/ci.yml) [![MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

基于 Rust 和 Slint 的本地相册与看图工具，支持 **Windows 和 Linux**（另提供实验性 macOS 构建）。无需账号，离线可用，无遥测。建立索引不会移动、重命名或上传原始文件。

## 界面预览

界面截图仅使用合成照片，文件说明见 [`docs/images/`](docs/images/README.md)。

| 图库（浅色） | 图库（深色） |
| --- | --- |
| ![浅色模式下的 Albumen 时间轴](docs/images/home-light.png) | ![深色模式下的 Albumen 时间轴](docs/images/home-dark.png) |

| 看图 | 速览 |
| --- | --- |
| ![看图页面](docs/images/viewer-dark.png) | ![按住空格速览一张照片](docs/images/quick-look.png) |

## 下载

当前为早期 Beta 阶段。**Windows 和 Linux** 同步支持，**macOS** 为实验性版本。

| 平台 | 安装包 | 系统要求 | 说明 |
| --- | --- | --- | --- |
| Windows x64 / ARM64 / x86 | `.zip` | Windows 10 22H2+ 或 11 | 程序未签名，首次运行可能弹出 SmartScreen 提示 |
| Linux x64 | `.deb`、`.rpm`、`.pkg.tar.zst`、`.tar.gz` | glibc 2.35+ | HEIF/HEIC 使用可选的系统 `libheif` |
| macOS ARM64 | `.zip` | macOS 13+，Apple 芯片 | 实验性版本，未公证 |

在 [Releases](https://github.com/BillBlueInnit/albumen/releases) 下载对应版本。

- **Windows**：解压压缩包并运行 `albumen.exe`。由于可执行文件没有代码签名，首次运行可能会触发 SmartScreen 提示。
- **Linux**：安装 `.deb` / `.rpm` / `.pkg.tar.zst` 可获得菜单项与「打开方式」集成；也可解压 `.tar.gz` 直接运行。
- **macOS**：将 `Albumen.app` 拖入「应用程序」。由于尚未公证，首次打开可能需要在「隐私与安全性」中授权。

## 首次使用

首次打开时，确认后只扫描系统的**图片文件夹**。也可以选择其他文件夹，或明确选择**所有本地磁盘**。后者包括已连接的移动磁盘，可能会显示其他应用的图片。选**暂不扫描**不会保存授权或开始扫描。之后点**开始扫描**可以重新选择。

升级时，旧版的全盘扫描范围会自动收窄至系统图片文件夹，已有自选文件夹、原片和收藏都保留。找不到图片文件夹时，请自行选择。移除最后一个文件夹会停止扫描。在**设置**中点**添加文件夹**可输入本地绝对路径或浏览文件夹，也可在**扫描范围**中重新选择。默认跳过隐藏项和含 .nomedia 文件的文件夹，可在设置中更改。文档和聊天应用文件夹改为可选排除项。

**清理缓存**保留设置、收藏和离线照片记录。即使自动扫描设为「从不」，也会为可用的照片重建一次缩略图。确认**重置应用…**后，Albumen 会清除当前图库的索引、收藏、配对选择、撤销记录、设置和缓存，随后退出。下次启动会重新询问扫描范围。原片和其他存储位置的旧图库不受影响。

相册与磁盘上的真实文件夹一一对应，重命名相册会同时重命名真实文件夹。

## 功能

- 时间轴、搜索、收藏与基于真实文件夹的相册。
- 单击打开照片；按住 Ctrl/Cmd 或进入选择模式可多选。
- 指针停在缩略图上**按住空格**显示**速览**（视频和实况照片自动播放），松开就收起，选择和滚动位置不变。停在相册上则显示里面的照片。
- 左右方向键或触控板双指横滑翻页，双指捏合缩放。在完整查看器中，按住空格播放实况照片、松开恢复封面，或点击实况按钮播放一次。
- Windows 窗口未激活时，把指针移到未被遮挡的缩略图或相册上，再按住空格片刻即可速览。前台应用仍会收到空格，可能误触。
- **← / →** 切换照片和视频。普通视频里轻按**空格**播放或暂停，长按临时 3 倍速播放，松开恢复之前的速度和播放状态。速度菜单可选 0.5 至 2 倍，支持情况取决于系统解码器。
- 视频播放、实况照片与动态照片识别、精确与相似图片查重。
- EXIF/XMP 元数据编辑、批量修改与撤销，信息面板中显示只读 RGB 和亮度直方图。
- 整页编辑器支持裁剪框、校正角度标尺、旋转、调整尺寸、涂鸦与打码（马赛克不含原内容，无法还原，仅导出扁平化 PNG 副本）。点击保存后优先另存副本，覆盖可写原图需单独确认。
- 便携模式、离线磁盘记录保留，索引时不会自动下载云端占位文件。

## 格式与当前限制

- JPEG、PNG、WebP、GIF 使用 Rust 解码器；HEIF/HEIC、AVIF 使用系统解码器（Linux 使用可选的 `libheif`）。
- 视频播放在 Windows 使用 Media Foundation，在 Linux 使用 GStreamer，在 macOS 使用实验性 AVFoundation。H.264 与 HEVC 可用性取决于系统编解码器，不内置 FFmpeg 或 libmpv。
- **HDR 照片**（PQ、HLG、Ultra HDR 和 Apple 增益图）在打开了 HDR 的屏幕上显示真实高光：Windows 10 以上、macOS 14 以上，以及支持 `color-management-v1` 的 Wayland 合成器。其他情况显示 SDR。Windows 暂不支持 HEIC 里的增益图。这项功能还没有在真实的 HDR 屏幕上验证过。
- **HEIF 元数据原位写入为只读**，相关修改保存在图库数据库中。

## 从源码构建

安装 [rustup](https://rustup.rs/)。Windows 需要 MSVC Build Tools；Linux 需要 C 编译器、`pkg-config`、`fontconfig` 和 OpenSSL 开发头文件（`libheif` 运行时可选）。仓库通过 [`rust-toolchain.toml`](rust-toolchain.toml) 固定 Rust 工具链版本。

```sh
cargo run -p albumen
cargo build --release --locked -p albumen
cargo test --workspace --locked
```

开发环境与检查见 [CONTRIBUTING.md](CONTRIBUTING.md)，架构说明见 [ARCHITECTURE.md](ARCHITECTURE.md)，打包与发布条件见 [docs/RELEASE.md](docs/RELEASE.md)，当前进度见 [docs/ROADMAP.md](docs/ROADMAP.md)。

## 许可证

Albumen 原创代码与资源采用 MIT 协议。Slint 使用 Royalty-Free Desktop License 2.0（Made with Slint）。第三方依赖与编解码器许可见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
