# Albumen

[English](README.md) · [下载](https://github.com/BillBlueInnit/albumen/releases) · [反馈问题](https://github.com/BillBlueInnit/albumen/issues)

[![CI](https://github.com/BillBlueInnit/albumen/actions/workflows/ci.yml/badge.svg)](https://github.com/BillBlueInnit/albumen/actions/workflows/ci.yml) [![MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)

一款基于 Rust 和 Slint 的轻量桌面相册与快速看图工具。只索引你选择的目录，原始照片保留在原处。无需账号，离线可用，无遥测。首次扫描前需确认目录，也可以稍后添加。

## 功能

- 时间轴、搜索、收藏。相册与磁盘上的真实文件夹一一对应。更改相册名会同时重命名文件夹。
- 快速浏览和缩放大尺寸图片，根据图片与屏幕配置管理色彩。
- 图片与视频浏览、实况照片识别和手动确认配对、精确与相似图片去重。
- EXIF/XMP 元数据编辑、批量修改与撤销。裁剪、调整尺寸、涂鸦和不可逆打码，默认另存副本。
- 便携模式、离线磁盘支持。索引时不会自动下载云端占位文件。

## 下载

目前处于早期 Beta 阶段。Windows 是主要开发平台，Linux 已支持，macOS 为实验性版本。

| 平台 | 安装包 | 系统要求 |
| --- | --- | --- |
| Windows x64 / ARM64 / x86 | `.zip` | Windows 10 22H2+ 或 11 |
| Linux x64 | `.deb`、`.rpm`、`.pkg.tar.zst`、`.tar.gz` | glibc 2.35+ |
| macOS ARM64 | `.zip` | macOS 13+，Apple 芯片 |

在 [Releases](https://github.com/BillBlueInnit/albumen/releases) 下载对应版本。Windows 解压后运行 `albumen.exe`。macOS 将 `Albumen.app` 拖入「应用程序」，由于尚未公证，首次打开可能需要在「隐私与安全性」中授权。

JPEG、PNG、WebP、GIF 使用 Rust 解码器。HEIF/HEIC、AVIF 依赖系统解码器（Linux 使用可选的 libheif）。Windows、Linux、macOS 分别通过 Media Foundation、GStreamer、AVFoundation 在应用内播放视频，不内置 FFmpeg。macOS 播放仍在实验阶段。当前共享看图界面在 HDR 屏幕上也使用 SDR 输出。

## 源码构建

安装 [rustup](https://rustup.rs/)，Windows 需要 MSVC Build Tools，Linux 需要 C 编译器、pkg-config、fontconfig 和 OpenSSL 开发头文件。仓库已固定 Rust 工具链版本。

```sh
cargo run -p albumen
cargo build --release --locked -p albumen
cargo test --workspace --locked
```

开发与测试见 [CONTRIBUTING.md](CONTRIBUTING.md)，内部设计见 [ARCHITECTURE.md](ARCHITECTURE.md)，当前进度见 [路线图](docs/ROADMAP.md)。

## 许可证

Albumen 原创代码与资源采用 MIT 协议。Slint 使用 Royalty-Free Desktop License 2.0（Made with Slint）。第三方依赖和编解码器的许可见 [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md)。
