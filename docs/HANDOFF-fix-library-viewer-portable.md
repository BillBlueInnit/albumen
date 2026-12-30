# 交接文档：图库、查看器与便携模式六项修复

- **基线提交**：`origin/main` @ `024fb80`（`docs: refine README, add third-party notices, and bump setup-rust-toolchain to v2 (#3)`）
- **当前分支**：`fix/library-viewer-and-portable`（从 `024fb80` 新建）
- **提交范围说明**：本次仅提交并推送本交接文档，**未提交或推送任何未验证的本地代码改动**。原会话中断时工作区中尚有未完成的 WIP 修改（见文末附录），均保留在本地工作区供后续继续或审阅。
- **本地验证状态**：本轮尚未执行 `cargo fmt`、`cargo xtask lint`、`cargo clippy`、`cargo test`、内存实测、Release 体积实测或 `--smoke-library` 验收；不要覆盖用户正在运行的下载版。

---

## 六项需求总览

| # | 需求 | 当前状态 | 关键位置 |
|---|------|----------|----------|
| 1 | 设置里的照片预览条刚打开时未加载 | 原因已定位，待修 | `crates/app/src/shell/strip.rs`, `browse.rs`, `settings.rs`, `library.rs`, `crates/core-api/src/grid.rs` |
| 2 | Live Photo 无法正常识别，拆分成独立图片和视频 | 已有未验证底层 WIP，配对/Motion Photo/UI 均未开始 | `crates/media/src/live.rs`, `crates/db/src/{schema,index,lib}.rs`, `crates/core-api/src/engine/read.rs` |
| 3 | 查看 4K 图片内存占用高达 600–700 MB | 主要放大路径已定位，未做前后实测 | `crates/core-api/src/viewer.rs`, `crates/app/src/controllers/viewer.rs`, `browse.rs`, `thumb_cache.rs` |
| 4 | 应用本体约 20 MB，评估压缩空间 | 配置与体积基线规则已核对，未做 Release 实测 | `Cargo.toml`, `scripts/package_windows.py` |
| 5 | 顶部子文件夹多时不好翻且需横向拖动，参考大厂相册设计 | 已有未验证 WIP（快捷条 + 可搜索弹窗），缺层级路径与翻译 | `crates/app/ui/pages/library.slint`, `app-window.slint`, `crates/app/src/shell/browse.rs` |
| 6 | 设置「关于」增加 GitHub 链接、清理缓存、无 `portable.txt` 的便携模式开关（切换时自动迁移并清理旧残留） | 待设计并实现（仅用隔离测试目录验证迁移） | `crates/app/ui/pages/settings-view.slint`, `crates/core-api/src/{paths,shell_integration,settings}.rs`, `docs/adr/0016-*.md` |

---

## 1. 设置里的「预览条」刚打开时未加载

### 已确认原因
1. **调用时机单一**：`preview_strip(ui)`（`crates/app/src/shell/strip.rs:85-90`）仅在 `AppShell::open_view(AppView::Settings)`（`crates/app/src/shell/browse.rs:124-128`）中被调用一次。
   - 若用户刚启动就进入设置页，此时 `LibraryChanged` 尚未到达（`grid.item_count() == 0`），`fill_strip` 会调用 `state.set_has_strip(false)`（`strip.rs:137`），`settings-view.slint:309` 的 `if ViewerState.has-strip : StripPreview {}` 直接不挂载。后续 `show_changed_library()`（`browse.rs:274-277`）调用 `show_place()` 时不会重新调用 `preview_strip(ui)`。
   - 若用户在设置页内将「Photo Strip」从 `Hidden (0)` 改为 `Small/Medium/Large`，`set_filmstrip`（`crates/app/src/shell/settings.rs:444-448`）也不会刷新/请求预览条数据。
2. **依赖进入设置前的 `grid` 集合**：`open_view(AppView::Settings)` 中 `collection()` 返回 `None`，不重置 `grid`。如果用户是从空相册、空搜索、空文件夹或只有 1 张图的视图进入设置页，则 `grid.item_count() <= 1`，预览条不会显示（`has_strip = count > 1`）。
3. **请求去重与失败未清理**：
   - `Strip::asked`（`strip.rs:38, 139-148`）记录已发送过的 `FileId`；一旦所有 `wanted` ID 都在 `asked` 中，就不会再次发送 `CoreCommand::ReplacePictures`。
   - `CoreEvent::ThumbnailFailed`（`crates/app/src/shell/library.rs:185`）直接被忽略，未将失败 ID 从 `asked` 移除。
   - `configure_library()`（`library.rs:102`）切换/替换 `CoreHandle`（`replace_library`）时也未重置 `strip.asked` 与 `strip.base`。
4. **队列优先级**：`ReplacePictures { generation: STRIP_GENERATION }`（`crates/core-api/src/grid.rs:840-861, 916-937`）被放入 `queue.prefetch`，在 `worker_loop` 中排在 `PREVIEW_GENERATION` 和所有 `queue.visible` 网格缩略图之后；首次加载/扫库期间，设置预览条会等所有可见缩略图完成。

### 待完成改动
- 在 `LibraryChanged` 到达且当前处于 `AppView::Settings` 时重新调用 `preview_strip(ui)`；在 `set_filmstrip` 从 `Hidden` 切至可见档位时也触发一次。
- 在 `replace_library` 或重置图库时清空 `strip.asked`、`strip.base`、`strip.slots`；处理 `ThumbnailFailed`（至少对于 `STRIP_GENERATION` 移除 `asked` 记录以便重试）。
- 若从空集合或单图集合进入设置页，确认是否从完整图库快照取示例图，而非沿用当前空集合。
- 评估设置页预览条缩略图的调度优先级（避免被后台大量可见队列长期饿死），以及打开设置页时是否需要更早给出占位态/加载完成态。

### 验收方法
- 刚启动立即切到「设置」：在图库首次 `LibraryChanged` 到达后，预览条自动显示并加载出真实缩略图，无需离开再重进。
- 从空文件夹/空搜索/单图相册进入「设置」：确认预览条行为符合预期。
- 在「设置」内将预览条从「隐藏」切到「小/中/大」：立即出现并加载缩略图。
- 切换图库根目录或触发缩略图重建后回到「设置」：无永久空白。
- 补充 `shell_tests` / 单元测试覆盖「先打开设置页、后收到 `LibraryChanged`」和「`asked` 在 `replace_library` / 失败后清理」。

---

## 2. Live Photo 无法正常识别（显示为独立图片和视频）

### 已确认原因（基线 `024fb80`）
- 扫描与索引管线中虽已有 `MediaKind::LivePhoto` 枚举（`crates/model/src/lib.rs`）和 SQLite 编解码（`crates/db/src/schema.rs`），但**从未提取 Apple `ContentIdentifier` 或 Google/Samsung Motion Photo XMP**，也没有配对逻辑、关联表/字段、查看器动态播放或徽标 UI。

### 本地未完成的 WIP（未提交、未验证、未格式化）
- 新增 `crates/media/src/live.rs`（`#![forbid(unsafe_code)]`）：
  - `photo_identifier(bytes: &[u8]) -> Option<[u8; 16]>`：在前缀 `MAX_METADATA = 512 KiB` 内查找 `b"Apple iOS\0\0\x01MM"`，读取 MakerApple tag `17`（ASCII UUID，偏移相对于 MakerNote 起始）。
  - `movie_identifier(file: &mut (impl Read + Seek)) -> Option<[u8; 16]>`：遍历 ISO BMFF box（跳过 `mdat`），定位 `moov/meta` 或 `moov/udta/meta`（兼容省略 FullBox 4 字节 flags 的 QuickTime `meta`），解析 `keys` 中 `mdta` 的 `com.apple.quicktime.content.identifier` 并读取对应 `ilst/<index>/data` UUID。
  - **已知局限**：尚无单元测试；`photo_identifier` 仅覆盖大端 `"MM"` 与前 512 KiB 字节，未覆盖 EXIF 结构定位、大文件元数据位于 512 KiB 之后或 `"II"` 等变体。
- 修改 `crates/media/src/lib.rs`：导出 `movie_identifier`、`photo_identifier`。
- 修改 `crates/db/src/schema.rs`：将 `INDEX_SCHEMA_VERSION` 从 `5` 升至 `6`，`files` 表增加 `live_id BLOB` 列；`init_index` 在版本 `5` 时执行 `ALTER TABLE files ADD COLUMN live_id BLOB;`。
- 修改 `crates/db/src/index.rs`：
  - `IndexDb::open` 与 `index_is_healthy` 允许 `version == 5` 原地升级到 `6`。
  - `CONTENT_COLS` 和 `FileContents`、`store_contents_conn` 增加 `live_id`。
  - **注意**：`Option<[u8;16]>` 尚未 `cargo fmt`；v5 升级到 v6 的存量行 `live_id` 仍为 `NULL`，需要补填/重扫策略才能识别旧索引中的已有 Live Photo。
- 修改 `crates/db/src/lib.rs`：测试结构体补齐 `live_id: None`。
- 修改 `crates/core-api/src/engine/read.rs`：
  - `read_image` 对 `ImageFormat::Heif | ImageFormat::Jpeg` 调用 `albumen_media::photo_identifier`。
  - `read_video` 对 `.mov` 扩展名调用 `albumen_media::movie_identifier`。
  - 其余处填 `live_id: None`。

### 待完成改动
1. 为 `crates/media/src/live.rs` 补齐单元测试（含大/小端、偏移越界、QuickTime/ISO `meta`、超大 box、伪造 UUID 拒绝、缺失/损坏文件），并用「Albumen 测试图库」只读核对真实 Live Photo 样本（**绝不将个人样本提交到 Git**）。
2. 处理 v5 -> v6 迁移后的历史数据：为 `live_id IS NULL` 的 HEIF/JPEG/MOV 触发补扫或改为直接重建可重建索引（`index.db` 本身可重建）。
3. 实现配对逻辑（`crates/core-api/src/grid/snapshot.rs` 及视图层）：
   - 以同目录 + 相同 `live_id`（优先）或约定的 Apple `.heic`/`.jpg` + `.mov` 配对规则（遵循 ADR 0013），将主图合并为 `MediaKind::LivePhoto`，并隐藏配对的附属 `.mov` 行。
   - 处理孤立 `.mov` 或 `.heic`（未配对时保持各自独立显示）、重复副本、回收站删除（删除/恢复语义需明确，避免误留半边文件）。
4. 补充 Google/Samsung Motion Photo 检测（XMP `Container:Directory` / `MicroVideoOffset`）以及 `crates/platform-win/src/playback/stream.rs` 的只读字节范围流（按 `docs/ROADMAP.md` 与 ADR 0013）。
5. UI 与播放接入：时间轴卡片 Live 徽标、查看器中悬停/按住或开关播放动态片段及音频，以及 `zh_CN`/`en` `.po` 翻译和无障碍标签。
6. 格式化并验证所有 WIP 修改。

### 验收方法
- 使用真实（本地只读、不入库）Apple Live Photo 样本（`.heic`/`.jpg` + `.mov`）验证：时间轴仅显示 1 张带 Live 徽标的卡片，不再拆成图片和视频两张；可切换播放动态片段。
- 单独存在且 `live_id` 不匹配的图片和 `.mov` 仍独立显示。
- 伪造/损坏的 MakerNote 或 QuickTime box 不会 panic、不越界分配、不把任意 UUID 误判为 `live_id`。
- 运行 `cargo test -p albumen-media -p albumen-db -p albumen-core-api` 及隔离便携目录 `--smoke-library`。

---

## 3. 查看 4K 图片内存占用高达 600–700 MB

### 已确认的内存放大路径（尚未做前后实测）
1. **RGBA 缓冲整块拷贝**：`crates/app/src/controllers/viewer.rs:85-90` 的 `DecodedPhoto::from(ViewerFrame)` 调用 `SharedPixelBuffer::clone_from_slice(&frame.rgba8, frame.width, frame.height)`，在 `frame.rgba8` 尚未释放时复制一份完整 RGBA8 缓冲（峰值翻倍）。
2. **CPU + GPU 双份驻留**：FemtoVG 为每个 `slint::Image` 同时保留 CPU `SharedPixelBuffer` 与上传后的 GPU/GL 纹理（见 `crates/app/src/controllers/grid/thumb_cache.rs:13-16`）。
3. **查看器同时缓存 3 张帧**：`keep_window_cache`（`crates/app/src/controllers/viewer.rs:802-812`）同时保留 `prev` / `curr` / `next` 三张 `CachedViewerFrame`；如果用户放大触发 `sharpen()`（`viewer.rs:394-408`，只要 `drawn > frame.image.size().width * 1.02` 就以 `short_edge = None` 全分辨率重解），高像素图片（如 12–48 MP）会直接驻留多份全尺寸 CPU + GPU 内存。
4. **整文件读入内存**：`crates/core-api/src/viewer.rs:146-148` 在 `short_edge.is_some()` 时无条件执行 `read_local_file(path, MAX_IN_MEMORY)`（上限 `256 MiB`），即使走 WIC/PNG/GIF/WebP 并不需要 `req.bytes`（目前只有 `jpeg_decoder` 缩放解码依赖 `req.bytes`）。
5. **ICC 转换与旋转临时缓冲**：`crates/core-api/src/viewer.rs:157-170` 中 `apply_orientation_rgba_owned` 在方向为 `5..=8` 时可能额外分配一份完整 RGBA 缓冲；`DEFAULT_VIEWER_MAX_PIXELS = 128_000_000`（约 512 MiB RGBA）。
6. **周围缓存叠加**：
   - 网格缩略图 LRU：`DEFAULT_THUMB_CACHE_BYTES = 32 MiB` CPU（约 64 MiB CPU+GPU，`thumb_cache.rs:17`），查看器全屏覆盖时未回收。
   - 封面缓存：`MAX_COVERS = 150`（约 30 MiB CPU + GPU，`crates/app/src/shell/browse.rs:28`）。注意 WIP 已在 `folder_card`（`browse.rs:474-476`）中停止加载未使用的子文件夹封面（`cover: None`）。
   - 胶片条缓存：`MAX_PICTURES = 200`（< 5 MB）+ `MAX_PREVIEWS = 12`（~10 MB @ 384px），同样 CPU+GPU 双份（`crates/app/src/shell/strip.rs:24, 30`）。
   - SQLite 页缓存：`PRAGMA cache_size = -16384`（每连接 16 MiB，`crates/db/src/schema.rs:144`）。
   - 关闭查看器后 `ViewerState.image` 仍保留 `EXIT_CLEAR_MS = 450 ms`（`crates/app/src/shell/viewer.rs:24, 455-464`）。

### 待完成改动
1. 消除 `DecodedPhoto::from(ViewerFrame)` 的整块拷贝（改为移动/零拷贝转换，或直接构造 `SharedPixelBuffer`）。
2. 在 `fast_open_image_checked` 中仅对确实需要 `bytes` 缩放解码的格式（如 JPEG）读取整文件，并收紧不必要的 `MAX_IN_MEMORY`；同时核查 WIC/JPEG/PNG/WebP 在 `short_edge` 模式下的峰值分配。
3. 为查看器 `frame_cache` 引入**字节预算**（而非仅按 `prev/curr/next` 张数），并对相邻预取帧限制为屏幕分辨率（`screen_edge`），切离全尺寸图时及时释放或降级。
4. 在打开大图的查看器时评估暂停/收缩网格缩略图或封面缓存（尤其注意 `folder_card` 已不再加载无用封面），并复核 `MAX_COVERS`、`MAX_PREVIEWS`。
5. 先采集优化前基线（Working Set / Private Bytes / 峰值），再逐项优化并记录前后对比数据。

### 验收方法
- 在隔离便携目录与真实 4K JPEG/HEIF/PNG 样本（连续翻页 + 放大到 1:1 + 退出查看器）上记录优化前后的 Private Bytes、Working Set 和峰值。
- 运行 `cargo run --profile release-fast -p albumen -- --bench-grid`，确认网格滚动/内存/空闲 CPU 不回退（ADR 0002 / 0021：< 200 MB @ 100k 合成项）。
- 确认 `prev/curr/next` 切图延迟、缩放清晰度和关闭动画无明显退化。

---

## 4. 应用本体约 20 MB，评估压缩空间

### 已核对的现状
- `scripts/package_windows.py:12` 当前阈值：`LIMITS = {"exe": 20_000_000, "zip": 10_000_000}`（同时输出 PE 段大小、导入 DLL 与 `*-sizes.json`）。
- 本地 `target/` 中目前**没有** `release` profile 产物；仅见到历史产物：`target/debug/albumen.exe`（47,273,984 B）、`target/release-fast/albumen.exe`（32,339,456 B）、`target/portable-video-.../albumen.exe`（42,809,856 B）。这些不代表正式 `release` 体积。
- `Cargo.toml:174-201` 中 `[profile.release]` 已有：
  - `opt-level = "z"`, `lto = "fat"`, `codegen-units = 1`, `panic = "unwind"`, `strip = "none"`, `debug = "line-tables-only"`, `split-debuginfo = "packed"`。
  - 同时对 `albumen-thumb`, `albumen-decode`, `zune-jpeg`, `jpeg-decoder`, `mozjpeg-rs`, `blake3` 单独设置了 `opt-level = 3`（以体积换像素/哈希速度）。
- 资源文件极小：`albumen.ico`（20,622 B）、`albumen-256.png`（12,420 B）、`albumen.svg`（978 B）、`albumen-symbolic.svg`（529 B）。
- 主要体积候选（需用符号/bloat 分析确认，不可盲删）：
  - `slint`（`backend-winit`, `renderer-femtovg`, `renderer-software`, `accessibility`, `compat-1-2`）+ `fluent` 样式 + 传递依赖 `icu_*`（shaping/bidi/decimal）。
  - `rusqlite`（`bundled` SQLite）。
  - `zune-jpeg` 与 `jpeg-decoder` 并存（两套 JPEG 解码器）。
  - `ureq`（`native-tls`, `gzip`, `json`）+ `serde` / `serde_json` / `toml` + `tracing-subscriber`（`env-filter`）。
  - `moxcms`、`mozjpeg-rs`、`png`、`image-webp`、`gif`。

### 待完成改动
1. 先用正式 `release` profile 构建并跑 `scripts/package_windows.py` 记录优化前 **EXE、ZIP、PE 各段大小与导入表**。
2. 测量各选项实际收益（同时注意 ADR 0004/0020/0021 与最小改动原则）：
   - 检查 `strip = "symbols"` 或 `strip = "debuginfo"` 在保留独立 `.pdb` 归档前提下的 EXE 字节变化。
   - 评估 `panic = "abort"`（需先核实 panic hook、minidump 与测试/第三方库是否依赖 `catch_unwind`）。
   - 对比 `opt-level = "z"` vs 局部 `opt-level = 3`（解码/缩略图/哈希）的体积与速度权衡。
   - 排查 `cargo bloat` / `cargo tree` 中的重复或可裁剪 feature（如 `compat-1-2`、双 JPEG 解码器、不必要的 `tracing-subscriber` feature）。
   - **不建议默认使用 UPX/自解压加壳**：易触发杀毒误报、拖慢冷启动（< 300 ms 目标）并破坏符号/minidump 映射。

### 验收方法
- 提供前后对照表：EXE 字节、ZIP 字节、前 3 大 PE 段、`--bench-grid` 与解码耗时、冷启动是否受影响，并确认无新增外部 VC 运行时依赖（`package_windows.py` 自动校验）。

---

## 5. 顶部子文件夹导航优化（参考大厂相册设计）

### 已确认原因（基线 `024fb80`）
- 原 `FolderStrip`（`crates/app/ui/pages/library.slint`）是横向 `Flickable`（高 `48px`），子文件夹一多就必须横向拖动，难以检索和跳转。
- 侧栏 `nav_folders` 仅展示单根目录下的直接子文件夹，上限 `MAX_NAV_FOLDERS = 40`（`crates/app/src/shell/browse.rs:32`）。
- `Snapshot::subfolders()`（`crates/core-api/src/grid/view.rs:171-200`）只返回当前目录的**直接子级**，且 `FolderSummary` 只带 `name`（不含完整层级路径用于展示/搜索）。

### 本地未完成的 WIP（未提交、未验证）
- 修改 `crates/app/ui/pages/library.slint`：
  - 将 `FolderStrip` 改为固定高度的完整快捷芯片行（不裁切），溢出时左侧显示「`All folders ({})`」按钮。
  - 点击弹出 `PopupWindow`（`FolderPicker`）：包含搜索框（`@tr("Filter folders")`）、虚拟化 `ListView`、空状态提示（`@tr("No matching folders")`）、键盘上下/翻页/回车/Esc 与基础无障碍属性。
- 修改 `crates/app/ui/app-window.slint`：向 `FolderStrip` 传入 `available-height: body.height`。
- 修改 `crates/app/src/shell/browse.rs`：
  - 新增 `CardItem::folder_rows(cards, query)`：返回匹配项在完整模型中的索引，避免按显示名打开导致重名误跳转。
  - `folder_card` 将 `cover` 设为 `None`，避免仅为文件夹快捷条/弹窗加载大量未展示封面。

### 待完成改动
1. 参考 Lightroom 等成熟相册设计，**补充层级路径保留与展示**（当前 WIP 弹窗只搜 `card.label`，未保留/展示/检索嵌套层级路径；需确认是否支持多级相对路径搜索或展开树形层级）。
2. 为新增 UI 字符串补充 `crates/app/translations/en/LC_MESSAGES/albumen.po` 与 `zh_CN/LC_MESSAGES/albumen.po` 翻译：
   - `Offline`（如未存在）
   - `Filter folders`
   - `No matching folders`
   - `All folders ({})`
3. 检查弹窗定位、焦点管理、Esc 关闭、重名文件夹、离线图标、`available-height` 在极小窗口（`360×240`）和高 DPI 缩放下的表现，以及键盘/旁白（Narrator）可达性（`docs/NATIVE-UI.md`）。
4. 为 `CardItem::folder_rows` 与层级路径过滤补充单元测试，执行完整 UI/lint/test 验证。

### 验收方法
- 数十到数百个子文件夹场景下无横向拖动；快捷行只展示完整条目。
- 打开「全部文件夹」弹窗不挤动/重排照片网格；输入关键词可即时筛选，按方向键/PageUp/PageDown/Enter/Esc 操作正常；重名文件夹跳转准确。
- 窄窗口、暗色/亮色/高对比度主题、中英文切换下排版和翻译均完整无截断。

---

## 6. 设置「关于」：GitHub 链接、清理缓存、无 `portable.txt` 的便携模式与自动迁移

### 现状核对
- **GitHub 链接**：`Cargo.toml:26` 已定义 `repository = "https://github.com/BillBlueInnit/albumen"`，但 `settings-view.slint:429-464` 的 `About` 区块没有链接；`crates/core-api/src/shell_integration.rs` 只有 `open_folder` / `show_in_folder` / `open_with_another_app` / `open_default_apps_settings`，尚无经过 HTTPS 校验的通用 `open_url` 接口。
- **清理缓存**：目前无对应 UI 或核心命令。`cache_dir` 下包含：`index.db`（及 `-wal`/`-shm`）、`thumbs/`（`*.pack`）、`logs/`、`crashes/`、`poison.journal`、`updates/`（`crates/core-api/src/paths.rs:141-161`, `crates/app/src/shell/settings.rs:399`）。`HeadlessEngine`、`SearchController`、`DedupeController`、`diagnostics` 在运行时会持有其中的文件句柄或连接。
- **便携模式**：
  - `crates/core-api/src/paths.rs:11, 52` 仅通过 `<exe_dir>/portable.txt` 判定便携模式。
  - `crates/app/src/launch/mod.rs:94-128` 启动时先调用 `AppPaths::resolve_from_env(None)`，再读取该处的 `config.toml` 以处理 `custom_cache_dir`。
  - `settings-view.slint:450-455` 目前仅为只读展示。
  - `docs/adr/0016-data-layout-portable-mode-and-shell-integration.md` 当前仍以 `portable.txt` 作为唯一便携开关，变更后需同步更新 ADR 0016。

### 待完成设计与改动

#### 6a. 项目 GitHub 链接
- 在 `crates/core-api/src/shell_integration.rs` 增加仅允许 `https://` 目标的 `open_url`（Windows/Linux 分别委托平台实现，必要时提供「复制链接」备选）。
- 在 `settings-view.slint` 的 `About` 区块展示项目仓库链接（如 `https://github.com/BillBlueInnit/albumen`），使用 `Theme` 颜色 token、`@tr(...)` 与无障碍属性。

#### 6b. 清理缓存
- 在 `settings-view.slint` 的 `About`（或存储模式相邻位置）增加「清理缓存」按钮与二次确认（展示当前缓存路径与可释放大小）。
- **硬边界**：绝不删除 `data/`（`library.db`, `config.toml`, `backups/`）。
- 明确清理清单与策略：
  - 可重建缓存：`index.db`（含 `-wal`/`-shm`）、`thumbs/*.pack`、`updates/`（暂存包）。
  - 需明确决定保留还是单独选项：`logs/`（Windows 上当前打开的日志文件不能直接删除）、`crashes/`、`poison.journal`（保留可避免再次触发已知崩溃文件）。
- 执行顺序：先关闭/暂停 `library`、`search`、`dedupe` 等持有 `index.db`/pack 句柄的后台服务 -> 删除目标缓存文件 -> 重启服务或触发全量重建扫描 -> 刷新 UI 提示与缓存体积。

#### 6c. 无 `portable.txt` 的便携模式开关与自动迁移
- **模式识别规则（无 `portable.txt`）**：
  - 保留对已有 `<exe_dir>/portable.txt` 的向后兼容识别。
  - 无 `portable.txt` 时，启动阶段通过检测数据目录存在性决定当前模式：若 `<exe_dir>/data/` 下存在 `config.toml` 或 `library.db`，则以**便携模式**（`is_portable = true`）启动，使用 `<exe_dir>/data` 和 `<exe_dir>/cache`；否则使用标准用户目录（Windows: `%LOCALAPPDATA%\Albumen\`，Linux: XDG `data_home`/`cache_home`）。
  - 若**两边同时存在**有效 Albumen 数据（如异常中断或手动复制）：禁止盲目覆盖或删除，给出明确提示/冲突处理。
  - `--smoke-library`（`crates/app/src/launch/mod.rs:99-108`）只要 `is_portable == true && config_path().is_file()` 即可继续兼容。
- **切换前置检查**：
  - 切至便携模式前校验 `<exe_dir>` 是否可写（排除 `C:\Program Files` 等只读目录），不可写时禁用开关并给出原因。
  - 校验目标磁盘剩余空间、源/目标非相同路径且不互相包含。
  - 提醒并处理 `HKCU` 系统集成：切到便携模式时默认禁用 shell 集成，若已有注册需提示清理或保持禁用（遵循 `shell_integration.rs:95`）。
  - 明确 `custom_cache_dir` 行为（保留原自定义路径还是迁回默认 `cache/`）。
- **安全原子迁移流程**：
  1. 停止所有后台工作线程、文件监听器、搜索/去重/元数据服务与日志句柄，关闭并 checkpoint `library.db` / `index.db`。
  2. 先将源 `data/`（`config.toml`, `library.db`, `backups/`）与待迁移的 `cache/` 拷贝到目标同级的临时暂存目录，执行 `sync_all`。
  3. 校验关键文件存在、大小一致（建议对 `library.db` 做只读完整性核验）。
  4. 将暂存目录原子重命名至目标路径（若目标为标准目录或 `<exe_dir>` 下无冲突）。
  5. **仅在目标校验成功后**删除源模式残留（切回标准模式时，若旧目录存在 `portable.txt` 也需一并清理，以免下次启动再次误判为便携模式）；任一步失败必须完整保留源数据并清理暂存目录。
  6. 完成后触发干净重启（可复用 `restart_after_exit` 机制，`crates/app/src/shell/mod.rs:248-252`），使日志、IPC、`AppPaths`、`SettingsState` 与数据库句柄全部切换到新位置。
- 同步更新 `docs/adr/0016-data-layout-portable-mode-and-shell-integration.md` 与 `zh_CN`/`en` `.po` 翻译。

### 验收方法
- GitHub 链接可正常打开且仅接受 `https://` URL。
- 清理缓存后 `library.db` / 相册 / 收藏 / 配置完整无损，缓存文件已清空并能自动重建索引与缩略图。
- **便携模式迁移仅在隔离临时目录测试（绝不对用户真实 `%LOCALAPPDATA%\Albumen` 做破坏性试验）**：
  - 标准 -> 便携：不生成 `portable.txt`；数据与缓存迁至 `<exe_dir>/data` 与 `<exe_dir>/cache`；旧标准目录残留已删除；重启后仍识别为便携模式且数据完整。
  - 便携（含无 `portable.txt` 与旧式有 `portable.txt` 两种初始态）-> 标准：数据迁至标准目录；`<exe_dir>/data`、`cache`（及旧 `portable.txt`）残留已删除；重启后回到标准模式且数据完整。
  - 模拟只读 `<exe_dir>`、两边同时有数据、拷贝中途失败：源数据均完好无损。

---

## 通用验证清单（恢复开发并完成修改后执行）

```powershell
cargo fmt --all -- --check
cargo xtask lint
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
cargo run -p albumen -- --smoke-test
```

按需专项验证：
- 隔离便携目录 + `data/config.toml`：`albumen.exe --smoke-library`（不触碰真实用户目录、不覆盖运行中的下载版）
- 合成性能回归：`cargo run --profile release-fast -p albumen -- --bench-grid`
- Release 体积测量：`python scripts/package_windows.py x64 <version>`
- 提交规范（`AGENTS.md` §6）：Conventional Commits；作者/提交者保持当前 Git 用户；**不包含任何 AI/代理署名或 trailer**；提交后用 `git log -1 --format=fuller` 复核。

---

## 附录：当前本地工作区中未提交/未推送的 WIP 文件

以下改动仍保留在开发机本地工作区（基于 `024fb80`），**未包含在本次文档推送中**：

| 文件 | 状态 | 概要 |
|------|------|------|
| `crates/media/src/live.rs` | 未跟踪 | Apple Live Photo 标识符解析草案（`photo_identifier` / `movie_identifier`），无测试 |
| `crates/media/src/lib.rs` | 已修改 | 声明并导出 `live` 模块接口 |
| `crates/db/src/schema.rs` | 已修改 | `INDEX_SCHEMA_VERSION` 升至 `6`，`files` 增加 `live_id BLOB` 与 v5->v6 `ALTER TABLE` |
| `crates/db/src/index.rs` | 已修改 | 兼容 v5 打开升级，`CONTENT_COLS` / `FileContents` / `store_contents_conn` 接入 `live_id`（未 `rustfmt`） |
| `crates/db/src/lib.rs` | 已修改 | 测试夹具补齐 `live_id: None` |
| `crates/core-api/src/engine/read.rs` | 已修改 | 图片（HEIF/JPEG）与 `.mov` 读取时提取 `live_id` |
| `crates/app/src/shell/browse.rs` | 已修改 | `folder_card` 去掉未用封面（`None`）；新增 `CardItem::folder_rows` 并接线 |
| `crates/app/ui/app-window.slint` | 已修改 | 向 `FolderStrip` 传入 `available-height: body.height` |
| `crates/app/ui/pages/library.slint` | 已修改 | 将 `FolderStrip` 从横向 `Flickable` 改为快捷条 + `FolderPicker` 可搜索 `PopupWindow`（缺层级路径与翻译） |
