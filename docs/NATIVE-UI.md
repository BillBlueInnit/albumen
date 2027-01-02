# Native desktop UI references for Albumen

Read this alongside [ADR 0001](adr/0001-product-scope-and-platform-priority.md), [ADR 0002](adr/0002-ui-framework-slint-femtovg.md), [ADR 0015](adr/0015-theme-dark-mode-and-color-lint.md) and [ADR 0023](adr/0023-localization-and-accessibility.md). The linked platform guidelines describe conventions. Layout choices and test cases below are specific to Albumen.

## Principles

Albumen should feel like something Apple could have made: simple, fluid and clear without a manual. On every platform it still uses the colors, corners and fonts of that desktop.

1. **Take away before adding.** One obvious way to do a thing. A control that is only sometimes useful appears only then: the Live button on Live Photos, the pencil on an editable photo.
2. **The thing itself is the way in.** An album opens the photos directly in its folder. The arrow next to the Live button shows the photo or the video by itself. Nobody has to look for a menu.
3. **The app does the work.** Opening either half of a Live Photo shows the whole. Switching to portable mode moves the data and cleans up. A drive that is plugged in again is scanned by itself.
4. **Say what happened in plain words.** Name the file and the reason if something was left out, and offer to take it back. Never a code, never a promise that is not kept.
5. **The photo comes first.** What lies above it is clear glass, floats free of the edges and leaves when the pointer rests. Panels are pieces of the same glass. Nothing cuts the photo with a straight line.
6. **Everything answers at once.** Work happens in the background and never blocks a click. How things move is in [Motion](#motion).

## One layout across Windows, macOS and Linux

The same task should be in the same place on each desktop. Use one Slint component tree, one set of navigation actions and one selection model. Platform integration provides the frame, symbols, typography, keyboard modifiers, materials, focus treatment and control metrics. Keep platform details out of the library model.

| Region | Shared behavior | Design references |
| --- | --- | --- |
| Leading pane | Timeline, Favorites and Albums. Duplicates is a tool immediately above Settings. Preserve selection and scroll position when collapsing the pane. | [Windows NavigationView](https://learn.microsoft.com/en-us/windows/apps/develop/ui/controls/navigationview), [Apple sidebars](https://developer.apple.com/design/human-interface-guidelines/sidebars), [GNOME navigation](https://developer.gnome.org/hig/guidelines/navigation.html), [KDE layout](https://develop.kde.org/hig/layout_and_nav/) |
| Top search | Keep a single query across widths. A search button reveals the field on small windows. Start with the entire library, update results as the query changes, and reveal filters on demand. Distinguish zero matches from an indexing failure. | [Apple search fields](https://developer.apple.com/design/human-interface-guidelines/search-fields), [GNOME search](https://developer.gnome.org/hig/patterns/nav/search.html), [KDE input](https://develop.kde.org/hig/getting_input/) |
| Timeline levels | Years, months and all photos, switched at the right end of the header. A year leads to its months and a month to its photos. Changing the level keeps the date that is in view. | [Apple Photos](https://support.apple.com/guide/photos/browse-your-photo-library-pht53854a251/mac) |
| Main area | Keep photos in a regular grid, grouped by date. Use a list for textual folder paths and settings. Anchor the visible item when changing density. Keep action labels and cache diagnostics off thumbnails. | [Windows ItemsView](https://learn.microsoft.com/en-us/windows/apps/develop/ui/controls/itemsview), [Apple collections](https://developer.apple.com/design/human-interface-guidelines/collections), [GNOME grid views](https://developer.gnome.org/hig/patterns/containers/grid-views.html), [KDE content](https://develop.kde.org/hig/displaying_content/) |
| Selection and viewer | Click or Enter opens. Ctrl/Cmd, Shift and selection mode select items. Holding Space over a tile shows Quick Look until it is let go. Without a pointer on the photos it shows the one that the arrow keys are at. Space never selects: use the circle on a tile, Ctrl/Cmd or Shift with a click, Shift with the arrow keys, or Ctrl/Cmd+A. Distinguish keyboard focus and selection. Escape dismisses the innermost active layer first. | [Windows grid interaction](https://learn.microsoft.com/en-us/windows/apps/develop/ui/controls/listview-and-gridview), [GNOME selection](https://developer.gnome.org/hig/patterns/containers/selection-mode.html), [Apple split views](https://developer.apple.com/design/human-interface-guidelines/split-views) |
| Empty library | Ask once at launch, with Pictures selected. All Local Drives reveals the warning and hidden-items switch together. Cancel saves nothing. Start scanning reopens the choice. Add Folder also accepts a local path. One row in Settings sums up what is skipped. It opens to a switch for each default and a button to remove each folder. Interface text never names other products. Text follows the [wording rules](#wording). Keep an unavailable drive distinct from an empty folder. | [GNOME placeholder pages](https://developer.gnome.org/hig/patterns/feedback/placeholders.html), [KDE simplicity](https://develop.kde.org/hig/simple_by_default/) |

These are Albumen decisions. Use [WCAG focus visibility](https://www.w3.org/WAI/WCAG22/Understanding/focus-not-obscured-minimum.html), [non-text contrast](https://www.w3.org/WAI/WCAG22/Understanding/non-text-contrast.html) and [target sizing](https://www.w3.org/WAI/WCAG22/Understanding/target-size-minimum.html) as cross-platform review aids. Verify native desktop accessibility separately. Check the full hit area, including padding, and make every action usable without hover.

### Buttons of the window

Their place and look belong to the desktop, so the app draws them only where nobody else does.

| Desktop | Who draws them | What Albumen does |
| --- | --- | --- |
| Windows | Albumen, all on the right. The native frame takes the clicks. | `WindowButtons` in the title bar. They join the glass bar while a photo is open. |
| macOS | The system, at the top left, centered in a bar of 52 px. | The content reaches up to the top edge below them, and `Metrics.buttons-left` is the room they need. The left glass bar unfolds behind them. |
| KDE Plasma and others with server-side frames | The compositor, with the user's theme and order. | Nothing. |
| GNOME, elementary OS | The frame that comes with winit, in the order of the desktop's `button-layout`: right, left or one on each side. | Nothing. |
| Tiling compositors | Nobody, if the compositor takes over the frame and draws none. | Nothing, for tiled and floating windows alike. An app is not told which of them it is, and buttons that come and go would move the controls next to them. |

The empty part of the title bar moves the window on every desktop, and so does the space between the two bars above an open photo. Windows does this in the native frame, the others use `WindowMoveArea`.

`Metrics.buttons-left` and `Metrics.buttons-right` reserve room on each side separately. Both are zero when the frame is outside of the content.

## Windows 10 and 11

Use [Windows UI Kit](https://learn.microsoft.com/en-us/windows/apps/design/downloads/) for measurements, [WinUI Gallery](https://github.com/microsoft/WinUI-Gallery) for control behavior, and [Microsoft Photos](https://support.microsoft.com/en-us/onedrive/windows/browse-your-photos-on-windows) for the local-folder workflow. Albumen uses Slint's Fluent style with native window management. It does not host WinUI controls.

| Surface | Albumen decision | Source |
| --- | --- | --- |
| Window | Use a 48 logical pixel title bar when global search is present. Center search, reserve system captions on the right, and let unoccupied areas drag. Keep an accessible search action when the field no longer fits. | [Title bar](https://learn.microsoft.com/en-us/windows/apps/design/basics/titlebar-design) |
| Navigation | Use a left pane for library destinations, nested folders and albums. Pin Settings at the bottom. Default to expanded at 1008 logical pixels and above, icons from 641 to 1007, and the menu button alone at 640 and below. In the two narrower modes, expand over the content without reflowing the grid. | [NavigationView, adaptive behavior and hierarchy](https://learn.microsoft.com/en-us/windows/apps/develop/ui/controls/navigationview) |
| Commands | Put actions close to their content. Avoid showing unavailable photo commands in an empty library. Preserve secondary actions when space runs out. | [CommandBar](https://learn.microsoft.com/en-us/windows/apps/develop/ui/controls/command-bar) |
| Appearance | Use system accent for selection and the primary action. Use neutral surfaces, standard control corners, system text and contrast colors. A solid backdrop works without transparency. | [Color](https://learn.microsoft.com/en-us/windows/apps/design/signature-experiences/color), [layering](https://learn.microsoft.com/en-us/windows/apps/design/signature-experiences/layering) |
| Text and symbols | Segoe UI for Latin text, Microsoft YaHei UI for Simplified Chinese. Prefer system symbols from Segoe Fluent Icons on Windows 11 and Segoe MDL2 Assets on Windows 10. Use explicit accessible names. | [Typography](https://learn.microsoft.com/en-us/windows/apps/design/signature-experiences/typography), [Fluent Icons](https://learn.microsoft.com/en-us/windows/apps/design/iconography/segoe-fluent-icons-font), [MDL2 Assets](https://learn.microsoft.com/en-us/windows/apps/design/style/segoe-ui-symbol-font) |

## macOS

Start with [Designing for macOS](https://developer.apple.com/design/human-interface-guidelines/designing-for-macos), [Apple Design Resources](https://developer.apple.com/design/resources/) and the [Photos user guide](https://support.apple.com/guide/photos/browse-your-photo-library-pht53854a251/mac).

| Surface | Albumen decision |
| --- | --- |
| Window | An empty [unified toolbar](https://developer.apple.com/design/human-interface-guidelines/toolbars) gives the title bar its height. The app draws into it and never draws the three buttons. |
| Colors | Window, content, group and separator colors of AppKit in light and dark, the accent color of the user, white on accent. |
| Controls | Corners of 6 px, 12 px for menus and dialogs, switches with a large white knob, text of 13 px in the system font. |
| Files | The system's folder dialog, trash and "Open With". Files from the Finder open in the running app. |

- Expose library collections in a [sidebar](https://developer.apple.com/design/human-interface-guidelines/sidebars). Let people hide it from View to give images more room. Reserve the trailing inspector for the selected photo.
- Preserve macOS window controls, menu bar commands, Command-key shortcuts and native window behavior. Group actions and search by purpose in the [toolbar](https://developer.apple.com/design/human-interface-guidelines/toolbars). Use platform typography, symbols and materials appropriate to the deployment target.
- Verify keyboard navigation, sidebar visibility, window resizing, multiple displays, and reduced motion and transparency on a Mac.

## Linux desktops

Keep a single Linux layout. GNOME and KDE affect presentation, window decoration, icon selection and input conventions. Both use the shared navigation and content regions above.

### GNOME

Use the [GNOME HIG](https://developer.gnome.org/hig/), [design tools and Adwaita Demo](https://developer.gnome.org/hig/resources.html) and [libadwaita split views](https://gnome.pages.gitlab.gnome.org/libadwaita/doc/main/class.OverlaySplitView.html). Keep frequent actions in a [header bar](https://developer.gnome.org/hig/patterns/containers/header-bars.html). Collapse secondary panes when the content needs room. Distinguish an empty collection, an empty search, and an error in [placeholder pages](https://developer.gnome.org/hig/patterns/feedback/placeholders.html). Test system text scaling and symbolic icons.

### KDE Plasma

Use the [KDE HIG](https://develop.kde.org/hig/), [Kirigami components](https://develop.kde.org/docs/getting-started/kirigami/) and [Gwenview](https://apps.kde.org/gwenview/). Follow [layout and navigation](https://develop.kde.org/hig/layout_and_nav/) for global menus, contextual toolbars and side panels. Respect the user's color scheme, icon theme and spacing. Check keyboard shortcuts, the context menu, and the transition between browsing and viewing.

## Implementation boundaries

- [AppWindow](../crates/app/ui/app-window.slint) owns the adaptive layout and state. The [desktop adapter](../crates/app/src/chrome.rs), [theme](../crates/app/ui/theme.slint) and [symbol component](../crates/app/ui/widgets/glyph.slint) supply platform presentation. Keep platform checks out of the feature pages.
- The [build script](../crates/app/build.rs) selects Fluent on every platform, because Slint has announced that its [other styles will be deprecated](https://slint.dev/blog/default-native-style-change) and the style cannot change at run time. The theme supplies what differs between platforms. Non-Windows builds leave system captions to the window manager and have a vector icon fallback.
- Linux takes the color scheme, accent color, contrast and reduced motion from the desktop portal and follows changes while running ([ADR 0024](adr/0024-linux-desktop-backend.md)). macOS is asked every two seconds ([ADR 0025](adr/0025-macos-desktop-backend.md)). Testing on real Macs and on real GNOME and KDE desktops is pending.
- GNOME recommends a [dark default for apps that show images or video](https://developer.gnome.org/hig/guidelines/ui-styling.html). The viewer backdrop is dark on every platform, and the library follows the desktop.
- Run `cargo test -p albumen library_shell_across_sizes` for the [offscreen regression test](../crates/app/src/shell_tests/mod.rs). It simulates clicks and typing without opening a folder or reading any photos.

## Review a Windows change

1. Exercise the empty library, indexing, unavailable folder, populated timeline and empty search. Start scanning opens a confirmation. Add Folder in Settings opens the picker directly. Cancel leaves the library unchanged.
2. Resize through 360 × 240, 800 × 500 and 1080 × 700 logical pixels. Check 100%, 150% and 200% scaling, English and Simplified Chinese, light, dark, high contrast and reduced motion.
3. On Windows, run `cargo run -p albumen -- --smoke-resize --items 0 --renderer software` and repeat with `--items 100000 --renderer femtovg`. On a desktop large enough for the initial 1080 × 680 window, this checks requested logical size, native client pixels, Slint surface size and navigation width through resize, maximize and restore. At 150% scaling the initial client should be 1620 × 1020. Winit and the frame subclass must agree on borderless sizing before first paint.
4. Check caption hit targets, drag space, Snap Layouts and moving between monitors on Windows. Offscreen tests cover layout and callbacks only.
5. Check Ctrl+F, Tab, arrow keys, Enter, Escape, and accessible names. Check that opening a photo and returning preserves the tile origin and scroll position.
6. Keep benchmark counters in the benchmark output. Compare frame time, idle redraw and memory against [the release checklist](RELEASE.md).

## Wording

Text says what the app does, not why. First the effect, then a condition if there is one.

- Titles are nouns, buttons are verbs, and the text of a switch says what it does when it is on.
- One sentence has no full stop. Two or more have, and so does the body of a dialog.
- No vague words such as “mostly” or “some”, no reasons, and no names of other products.
- Whatever cannot be undone is said plainly: overwritten, removed for good, cannot be restored.
- One word for one thing. 图库, 相册, 照片, 扫描 (never 索引), 排除, 收藏, 移到回收站, 保存, 存储空间, 应用, 磁盘. In English library, album, photo, scan, exclude, favorite, move to the Recycle Bin, save, app, drive.
- Chinese quotation marks are “ ”, and the ellipsis is …

## Beta 3 UI handoff

以下是 `feat/beta3` 的界面实现和后续修改入口。验收进度见[路线图](ROADMAP.md)，测试环境及发布条件见[发布检查](RELEASE.md)。文件路径以 `crates/app/` 为起点。

| 区域 | 已做的交互和布局 | 修改位置 |
| --- | --- | --- |
| 首页与索引 | 空图库显示「图库中还没有照片」。首次启动即显示「选择扫描范围」，默认选中系统图片文件夹。全盘选项展开提示和隐藏项开关。取消不保存，之后可点「开始扫描」重选。侧栏所有图标在 48 px 栏的中线上，展开收起时不移动。扫描是一行普通条目：图标、上次更新时间，扫描时图标变成进度圆环，点击暂停。查重紧邻设置上方。 | [窗口](../crates/app/ui/app-window.slint)、[侧栏 `ScanRow`](../crates/app/ui/frame/pane.slint)、[标题栏](../crates/app/ui/frame/header.slint)、[设置](../crates/app/ui/pages/settings-view.slint) |
| 图库和速览 | 悬停的图块由 `GridState.hovered-index` 标识。按住空格，照片从图块长出来，松开就缩回图块，照片本身不变透明，只有背景淡入淡出。图块是方的，所以缩小时把照片裁成图块的形状（`PeekPanel` 的 `cut-w`、`cut-h`），不会有一截留在图块两侧。面板上的内容用 `content-w`、`content-h` 排版，不能用 `parent`，它和整个窗口一样大。无关闭按钮，按 Esc、点外侧或窗口失去焦点也会收起，保留选择和滚动位置。视频与已配对的实况自动播放，退出释放播放器。快速滚动时顶部日期固定为月份（`Rush`）。宽度或图块大小改变时整行平移，换行的照片从一边滑出、从下一行滑入，中途可以反向（[`flow.rs`](../crates/app/src/controllers/grid/flow.rs)）。速览有三档大小，在设置里可以试。按住空格时，指针下的相册（卡片或侧栏条目）以同样的方式显示里面最多 24 张照片（[`album-look.slint`](../crates/app/ui/pages/album-look.slint)）。指针位置记在 [`pointer.slint`](../crates/app/ui/pointer.slint)，因为内容会在静止的指针下滚动。设置里的示例图由 [`scenery.rs`](../crates/app/src/shell/scenery.rs) 绘制，不联网。 | [网格](../crates/app/ui/pages/timeline-grid.slint)、[速览](../crates/app/ui/viewer/quick-view.slint)、[网格回调](../crates/app/src/shell/timeline.rs)、[播放](../crates/app/src/shell/video.rs) |
| 查看器 | 首次打开 1 秒后淡出控件，指针恰好停在控件上也一样。指针移动超过 12 px 才算操作，之后延长到 3 秒，停在控件上时不隐藏。实况按钮和其他按钮同一样式：同心圆加「实况」，播放时变黄，窄窗只留图标。点一次播放一遍，空格按住播放、松开还原封面。单独播放视频时空格仍为暂停或继续。提示条在胶片条上方。 | [查看器和 `LiveButton`](../crates/app/ui/viewer/viewer.slint)、[状态](../crates/app/ui/viewer/viewer-state.slint)、[玻璃和角落的工具条](../crates/app/ui/viewer/glass.slint)、[视频控制器](../crates/app/src/controllers/video.rs) |
| 翻页与手势 | 普通键、系统重复键和屏幕按钮都按相邻项目翻页，主图、序号和胶片条使用同一序列，拖动胶片条允许跨图。双指横滑时照片跟着手指移动，慢滑一张张看；快速一甩，照片继续飞过并逐渐慢下来，越快飞得越远，手指再放上去就停。手画弧线也不断。甩动由 `Gestures::release` 决定，胶片条的 `fling` 执行，与拖动胶片条同一套减速；Windows 和 macOS 的惯性由系统提供。看图时触控板上下滑动不起作用，滚轮缩放。图库里捏合按约三分之一一档改变图块大小，滑动松手后有惯性，手指再放上去就停。Windows 上系统不一定报告手指离开，图库在触控板停报后按刚才的速度继续走，再慢慢减速（`GridController::on_scroll`）。 | [胶片条](../crates/app/ui/viewer/filmstrip.slint)、[看图手势](../crates/app/src/shell/viewer/gestures.rs)、[触控板事件](../crates/app/src/shell/touchpad.rs)、[图库滚动](../crates/app/src/controllers/grid/mod.rs)、[解码和代次](../crates/app/src/controllers/viewer.rs) 翻页途中关闭、缩放、改变窗口大小都不会跳：两页作为一个整体缩回（`viewer.slint` 的 `page-scale-*`），离开的那张从它当时显示的位置出发（`AppWindow.photo-place`）。手指往回划时照片不离开手指，第一张和最后一张有阻力（`Gestures::carried`、`follow_swipe`）。滑到尽头后立刻回弹，惯性不能继续往外拉（`refused`、胶片条两端）。Windows 上手指离开后的惯性事件不再把照片条按在尽头外面；拖动中途停住也不会被当成松手。照片条缩略图在拖动时接着加载，不因下一步而取消还要显示的图。到了尽头，翻页按钮变灰并留在原位（`has-others`），否则连续点击会落到照片上，两下就成了放大。 |
| 编辑 | 编辑页就是换了控件的查看器：同样的背景，同样位置的玻璃条，照片从原位缩小进框。左上返回、文件名和尺寸，右上撤销、重做、保存。底部工具条左边是左右转 90°，随时可用，与所选工具无关；右边依次为裁剪、涂鸦、打码、尺寸，选项直接放在背景上。裁剪框拖边角，拖中间移动照片，松手后画面重新铺满；标尺 ±45°，拖动时显示三分线，角度的数字对准中线，正负号和度数符号挂在两侧。点保存弹出菜单，先列保存副本，覆盖再次确认。有改动时返回会询问。打码只能另存。 | [控件](../crates/app/ui/viewer/photo-editor.slint)、[画布和标尺](../crates/app/ui/viewer/edit-stage.slint)、[状态和布局](../crates/app/ui/viewer/edit-state.slint)、[回调](../crates/app/src/shell/editor.rs) |
| 详情 | 直方图固定在信息栏底部，不随内容滚动，由矢量曲线绘制，三个通道重叠处颜色相加，亮度是一条线。最高的一点正好到顶，任何通道都不削平。没有背景框，只有底线。「全部」展开时字段按最终宽度排好，由移动的边缘露出（`final-width`），换列的字段滑到新位置（`glides`）。约一百个字段先做看得见的，其余等画面静止后再做（`all-made`）。看图时信息栏和其他控件是同一种深色玻璃，与背景设置无关（`Theme.above-photo`）；编辑页的文字直接写在背景上，所以仍跟随背景（`Theme.on-backdrop`）。编辑器不显示直方图。统计的是查看器预览像素，不能用它测量原片 HDR 亮度。 | [信息布局 `Histogram`](../crates/app/ui/viewer/metadata-editor.slint)、[统计](../crates/core-api/src/editor/histogram.rs)、[曲线](../crates/app/src/shell/editor.rs) |

### 编辑器怎样保存改动

- 裁剪、角度、转向和尺寸只是数字（[`Frame`](../crates/core-api/src/editor/frame.rs)），可以反复调整。角度变小时，被让出的画面会回来。
- 涂鸦和打码以原图坐标记录（[`Mark`](../crates/core-api/src/editor/marks.rs)），裁剪和旋转之后仍在原处。打码向外多盖 3.5 个像素，因为旋转后的一个像素由相邻两个像素混成。普通马赛克是底下内容的平均色，文字和号码可以试出来，所以这里的色块只取自周围看得见的像素，加固定的明暗变化（`mosaic`）。测试要求：两张照片只有被遮的部分不同时，保存结果逐像素相同。
- 保存时重新读取原图，一次完成全部采样（[`sample.rs`](../crates/core-api/src/editor/sample.rs)）。没有角度时逐像素照搬。JPEG 和 WebP 只转向时，覆盖原图只改方向标记，像素和元数据不变。
- 覆盖后收藏跟着新内容走，没有拍摄时间的文件保留原来的时间。
- 软件渲染器不能旋转图片（macOS 默认使用它），由 `Editor::turned` 先算好再显示。

### 触控板和滚轮怎样区分

工具库对两者报告同样的滚动，步长也不可靠：高精度滚轮会发很小的步长，有的触控板发整刻度。[`pointer.rs`](../crates/core-api/src/pointer.rs) 按系统取得来源，取不到时才按步长猜。

| 系统 | 来源 | 捏合 | 惯性 |
| --- | --- | --- | --- |
| Windows | [原始输入](../crates/platform-win/src/touchpad.rs)：精密触控板只在被触摸时报告。滚动开始时手指在板上，就算触控板，直到滚完。只在窗口位于前台时监听。 | 系统转成 Ctrl 加滚轮 | 系统自带 |
| Linux Wayland | [合成器的 `axis_source`](../crates/platform-linux/src/touchpad.rs)，在同一连接上另取一个 `wl_pointer`，独立线程等待，没有轮询。 | `zwp_pointer_gestures_v1`，winit 0.30 没有实现 | 松手由 `axis_stop` 得知，应用自己做 |
| Linux X11 | 按步长猜 | 没有 | 没有 |
| macOS | 按步长猜 | 系统手势 | 系统自带 |

### HDR 照片怎样显示

界面始终用 8 位颜色绘制，照片先以 SDR 显示。照片停稳后，系统把它的高亮度版本精确叠在上面，500 毫秒内渐亮。这一层在整个窗口之上，不接收任何输入，所以盖住照片的东西都要留出缺口：`viewer.slint` 的 `light` 列出每个控件的位置和透明度，`glows` 决定什么时候可以亮。翻页、菜单、对话框、编辑、实况播放时立即收起。新增会盖住照片的控件时，必须加进这个列表。

| 系统 | 做法 | 屏幕能亮多少 |
| --- | --- | --- |
| Windows 10 1703 以上 | [DirectComposition 上的 scRGB 半精度交换链](../crates/platform-win/src/hdr.rs)，白色按用户设置的 SDR 亮度换算 | DXGI 报告的峰值除以 SDR 白 |
| macOS 14 以上 | [带扩展动态范围的图层](../crates/platform-mac/src/hdr.rs)，1 就是界面的白 | `NSScreen` 的最大潜在值 |
| Linux Wayland | [子表面加 `color-management-v1`](../crates/platform-linux/src/hdr.rs)，线性 BT.2020，参考白 203 cd/m² | 合成器给出的目标亮度除以参考白 |
| X11、其他 Wayland 合成器、SDR 屏幕 | 保持 SDR | |

解码在 [`hdr/photo.rs`](../crates/core-api/src/hdr/photo.rs)：PQ、HLG（PNG、HEIF、AVIF）和增益图（Ultra HDR、ISO 21496-1、Apple）。比屏幕更亮的内容按 BT.2390 压缩。元数据缺失或矛盾时按普通照片显示。Windows 还不能读取 HEIC 里的增益图。放大时，1600 万像素以内的照片读取全部像素，更大的只在适合窗口时显示高光。在设置里可以关闭。

### 图标

[`glyph.slint`](../crates/app/ui/widgets/glyph.slint) 里自绘的图标占满 24 网格的 3.5 到 20.5，线宽统一，Windows 上与系统符号字体一致。新增图标先和相邻图标并排放大检查，不能单独加大尺寸来补偿。

### 调整样式和验证

- 在 Linux 上看其他系统的样子：调试版设置 `ALBUMEN_STYLE=windows`、`mac`、`gnome` 或 `plasma`。它不含 Segoe 图标字体，也不能代替真机。
- 判断键盘归谁时，不要靠计数或记录焦点：持有焦点的控件可能直接消失，没有任何通知。`Peek.who` 会让一个没人使用的按键走一遍窗口，当场得到答案。
- 鼠标点击按钮不拿走键盘焦点，焦点框只给用 Tab 走过来的人看。
- 动画属性在关闭时也要被读取，否则打开时直接跳到终点。写 `visible` 时不要用短路条件挡住它，把其他条件写在后面。从速览进入看图曾因此没有过渡。

- 在 [theme.slint](../crates/app/ui/theme.slint) 调整 `Theme.glass-opacity` 和 `Metrics.radius-overlay`。玻璃统一使用 0.76 透明通道值，明暗模式允许底色不同，高对比度优先保证可读性。Windows 悬浮面板、菜单和弹窗统一 8 个逻辑像素。圆形播放和翻页按钮保留圆形。
- 在 [motion.slint](../crates/app/ui/motion.slint) 调整共用动效。移动和大小用空间弹簧，透明度和颜色用不越界的效果曲线。关闭、重开、反向都应从当前画面继续。手指拖动时直接跟随，不排队播放旧动画。减少动态效果时移除位移。参考下方 Apple 和 Google 文档。
- 调整布局后运行 `cargo test -p albumen --locked`。检查 `library_shell_across_sizes`、`space_previews_the_hovered_tile_without_disturbing_selection`、`large_photo_switches_between_overview_and_detail` 和 `navigation_tests`。设置 `ALBUMEN_TEST_FRAMES` 为已有空目录可保留离屏输出。用 [Windows 真窗口测试](../crates/app/src/launch/harness/navigation.rs) 复查 150% 缩放。离屏测试和自动注入按键不能代替实体触控板、硬件 HDR 或真机编解码验证。

### Beta 5 interaction checks

Check the scope dialog at narrow widths, in both themes and with reduced motion. Interrupt the expansion by switching back to Pictures. Clear Cache and Reset App have different confirmations. Reset discloses the loss of favorites, pairing choices, undo history and settings and closes on success.

In Quick Look keep the preview stable over its own panel. Only sidebar album contents fade early on return. Windows background looks need an unobstructed pointer and a fresh 200 ms Space hold. Never capture or suppress input to the foreground app. Check partial occlusion and focus handoff.

A fast page turn keeps the outgoing layer until the next preview arrives. Horizontal arrows always browse. Tap Space to toggle playback in a video. A long hold temporarily plays at 3×. Restore the previous rate and play or pause state on release or focus loss.

## Motion

How things move in Albumen, and why. Every duration and curve is defined once in
[`crates/app/ui/motion.slint`](../crates/app/ui/motion.slint). Other files use its tokens and
never write a number of their own.

### What motion is for

Motion answers a question: where did this come from, where did that go, did my click work.
If an animation answers none, it is left out. The guidelines that this follows:

- Material 3, [motion](https://m3.material.io/styles/motion/overview): springs instead of fixed
  curves, and separate springs for movement and for color and opacity.
- Apple, [Human Interface Guidelines: Motion](https://developer.apple.com/design/human-interface-guidelines/motion):
  motion is brief, can be interrupted, and is never the only way to learn something.

### Tokens

| Token | Duration | Use |
|---|---|---|
| `effects-fast` | 120 ms | Hover, pressed, selection marks |
| `effects` | 200 ms | Pages, dialogs and menus that fade in |
| `spatial-fast` | 200 ms | Small things that move: switches, a selected tile, zoom steps |
| `spatial` | 300 ms | Panels, the sidebar, tiles that change their place |
| `spatial-slow` | 420 ms | A photo that opens to the whole window |
| `look`, `look-away` | 150 ms, 110 ms | Quick Look, which follows a key |
| `effects-out`, `handover` | 60 ms, 30 ms | A page that leaves, and how long the next one waits for it |
| `glow` | 500 ms | The highlights of an HDR photo |

The curves are springs, so an animation that is interrupted goes on from where it is at the
speed it has. `spatial-curve` may overshoot slightly. `effects-curve` never does, because
opacity and color beyond their target would flicker. `rise` (16 px) is how far a page or a
menu travels while it fades in.

### Patterns

- **Editing.** Follow [Microsoft Photos](https://support.microsoft.com/en-us/windows/apps/photos/edit-photos-and-videos-in-windows) for crop handles and straightening. Use the whole page. Keep the save choice behind one action and require confirmation before replacing an eligible original. The RGB and luminance plot belongs below the Info rows. It is read-only.
- **Surface geometry.** Share one opacity for viewer glass and one radius for all overlays. [DWM exposes a corner preference](https://learn.microsoft.com/en-us/windows/win32/api/dwmapi/ne-dwmapi-dwm_window_corner_preference). Use [Windows 11's 8 logical pixel radius](https://learn.microsoft.com/en-us/windows/apps/design/signature-experiences/geometry) for dialogs, viewer panels and Quick Look on Windows. Leave top-level maximized window clipping to the system.
- **Quick Look.** Holding Space shows what is below the pointer: a photo, an album, a duplicate or the picture in the settings. Space can be pressed first and the pointer moved there afterwards. While it is held, moving on or an arrow key shows the next one, and a click or Enter opens it from where it is. Letting go ends it. Keep the selection and scroll position. Start the movie of a Live Photo or video automatically and stop it on dismissal. Escape and a click outside return to the grid as well. Start at the tile and let the transition reverse mid-flight. Use the spatial spring for bounds, a non-overshooting effects curve for the backdrop, and only a fade with reduced motion. A look from the sidebar uses `spatial-fast`, so it is not quicker than the rest of the window. A look from an album card keeps the cover as one picture: it fills the card at the start, moves to its cell as the other pictures and the title come out, and goes back the same way. The card must not reappear as a sudden single photo after the panel has shrunk. See [Apple, Animate with springs](https://developer.apple.com/videos/play/wwdc2023/10158/) and [Google, Material 3 MotionScheme](https://developer.android.com/reference/kotlin/androidx/compose/material3/MotionScheme).
- **Opening a photo.** The photo grows out of its tile and returns to the tile of the photo
  that is shown last. Decoding starts when the mouse button goes down.
- **Buttons of the window.** Where the app draws them (Windows), there is one set. When a photo
  opens, it moves from the title bar into the glass bar above the photo, which unfolds from
  behind it, and closing plays the same way back. The colors change over while the backdrop is
  halfway, so the symbols stay readable on both. The buttons never leave the areas in which
  the system takes the clicks.
- **The sidebar.** Its edge uncovers what is written there, so nothing is laid out again on the
  way. Folders and albums unfold below their page and push the rest along.
- **Years and months.** Going closer, the periods grow a little while they fade in. Going back,
  they shrink. The switch itself never moves.
- **A new layout.** Tiles slide to their new place when their size changes, a panel opens or
  photos are deleted. While the edge of the window is dragged, they follow without delay.
- **Other photos.** Switching to another page, folder or album takes the old content away first.
  Then the new one fades in while it settles. The two are never seen through each other.
- **HDR.** The highlights of a photo open up slowly once it has come to rest. Whatever moves or
  covers the photo takes them away within a frame.
- **Scrolling.** A turn of the wheel glides to its target (a critically damped spring of 0.3 s).
  Slow notches are small and all alike, fast ones cover up to six times the distance. Touchpads
  report the movement of the finger and are followed directly. When the fingers leave, the grid
  keeps the speed they had and slows down on its own, even if the system does not say that they
  left. At the first and last photo, a swipe may give way a little and then springs back at once.
- **Many photos at once.** The system repeats arrow keys. Each event takes one step through
  the same local files as the strip. Photos lie side by side like in the strip, so going on pushes
  the open one out on one side while the next comes in on the other, without getting darker.
  Photos that follow each other within 250 ms change at once. Holding an on-screen button accelerates. A horizontal
  swipe accumulates steps with a smooth speed curve. Pinch magnifies around the pointer.
  Ignore continuous vertical scrolling over photos. In the strip, a frame stands in the middle
  and the pictures pass below it on one spring, with a size and brightness that depend on their
  place only. The strip in the settings is the same component with the same rules.
  Let go while it moves, and it rolls out. Photos that pass by are shown from their thumbnails.
  Decoding, metadata and playback wait until one of them stays for 120 ms.
- **Live Photos.** A click plays once. Holding Space plays until release or the end of the clip.
  The movie fades in over the photo when its first picture is there and fades
  out when it ends, so the photo never jumps. Someone who opens the movie from the file manager
  sees it move at once.
- **Controls above a photo** fade after 1.2 s on first open and after 3 s of inactivity following interaction. Moving the pointer or navigating by button,
  key or filmstrip resets the timer. Closing the viewer gives pointer input back to the grid
  immediately, even while the previous photo is still returning to its tile.

### What an animation may cost

A clip with round corners, a `drop-shadow` and an `opacity` on something with children are drawn
into a texture of their own first. While the size stays the same, that texture is used again. If
the size changes, every frame needs a new one, and on Windows that showed as black blocks. So
nothing that grows, shrinks or slides has any of the three around it:

- Corners of photos are covered by a frame in the color of the ground (`RoundCorners`), and the
  shadows of panels are stretched pictures (`SoftShadow`), both in
  [`surface.slint`](../crates/app/ui/widgets/surface.slint).
- The content next to the sidebar is cut off by a plain rectangle, and groups fade part by part.
- A photo with round corners that has to grow keeps the texture of its final size, and only what is
  drawn is scaled: the panel of Quick Look and the pictures around the middle of the strip.
- What fades as a group can lie partly outside the window, which cuts the texture off. If it moves
  across that edge, the element that fades has room for everything in it (`strip-place` in
  [`viewer.slint`](../crates/app/ui/viewer/viewer.slint)).
- A panel that gets wider is a plain rectangle with a clip that has no round corners, and what is
  in it glides instead of fading. In the information panel, this took a frame from 40 to 60 ms down
  to 16 to 20 ms with a graphics card that is emulated.
- `scripts/bench_ui.py` reports the layers of each frame. At rest and in motion there should be
  the same few.

### Rules

1. Nothing waits for an animation. Input works at any time and redirects what is moving.
2. Hovering never moves or enlarges a photo.
3. Nothing animates while nobody does anything. Idle means no frames.
4. With reduced motion, movement is gone and short fades remain. The setting follows the
   system and can be changed in the app.
5. A movement that no `animate` describes goes on once for every picture on the screen, by the time
   that has passed. Reading `animation-tick()` does that, and only while something moves. Timers
   have a rate of their own. What rolls out uses `Motion.slowed` and `Motion.rolled`, so it goes as
   far on every screen.
6. Animate `x`, `y`, `opacity` or a color. Animating the size of the photo grid would lay it
   out again for each frame.
