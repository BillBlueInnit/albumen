# Native desktop UI references for Albumen

Read this alongside [ADR 0001](adr/0001-product-scope-and-platform-priority.md), [ADR 0002](adr/0002-ui-framework-slint-femtovg.md), [ADR 0015](adr/0015-theme-dark-mode-and-color-lint.md) and [ADR 0023](adr/0023-localization-and-accessibility.md). The linked platform guidelines describe conventions. Layout choices and test cases below are specific to Albumen.

## Principles

Albumen should feel like something Apple could have made: simple, fluid and clear without a manual. On every platform it still uses the colors, corners and fonts of that desktop.

1. **Take away before adding.** One obvious way to do a thing. A control that is only sometimes useful appears only then: the Live button on Live Photos, the pencil once several photos are selected. A row of folders above the photos is left out when the sidebar already shows them.
2. **The thing itself is the way in.** The title of a folder opens the list of folders. The arrow next to the Live button shows the photo or the video by itself. Nobody has to look for a menu.
3. **The app does the work.** Opening either half of a Live Photo shows the whole. Switching to portable mode moves the data and cleans up. A drive that is plugged in again is scanned by itself.
4. **Say what happened in plain words.** Name the file and the reason if something was left out, and offer to take it back. Never a code, never a promise that is not kept.
5. **The photo comes first.** What lies above it is clear glass, floats free of the edges and leaves when the pointer rests. Panels are pieces of the same glass. Nothing cuts the photo with a straight line.
6. **Everything answers at once.** Work happens in the background and never blocks a click. How things move is in [MOTION.md](MOTION.md).

## One layout across Windows, macOS and Linux

The same task should be in the same place on each desktop. Use one Slint component tree, one set of navigation actions and one selection model. Platform integration provides the frame, symbols, typography, keyboard modifiers, materials, focus treatment and control metrics. Keep platform details out of the library model.

| Region | Shared behavior | Design references |
| --- | --- | --- |
| Leading pane | Keep Timeline, Albums, Folders and Duplicates in that order. Keep Settings at the bottom. Show folders and albums one level deep, and leave out a root folder that is the only one. Deeper folders are in the menu of the title: a tree that can be searched, with the way to the current folder unfolded. Collapse to icons and then an on-demand pane. Preserve the selected item and scroll position. | [Windows NavigationView](https://learn.microsoft.com/en-us/windows/apps/develop/ui/controls/navigationview), [Apple sidebars](https://developer.apple.com/design/human-interface-guidelines/sidebars), [GNOME navigation](https://developer.gnome.org/hig/guidelines/navigation.html), [KDE layout](https://develop.kde.org/hig/layout_and_nav/) |
| Top search | Keep a single query across widths. A search button reveals the field on small windows. Start with the entire library, update results as the query changes, and reveal filters on demand. Distinguish zero matches from an indexing failure. | [Apple search fields](https://developer.apple.com/design/human-interface-guidelines/search-fields), [GNOME search](https://developer.gnome.org/hig/patterns/nav/search.html), [KDE input](https://develop.kde.org/hig/getting_input/) |
| Timeline levels | Years, months and all photos, switched at the right end of the header. A year leads to its months and a month to its photos. Changing the level keeps the date that is in view. | [Apple Photos](https://support.apple.com/guide/photos/browse-your-photo-library-pht53854a251/mac) |
| Main area | Keep photos in a regular grid, grouped by date. Use a list for textual folder paths and settings. Anchor the visible item when changing density. Keep action labels and cache diagnostics off thumbnails. | [Windows ItemsView](https://learn.microsoft.com/en-us/windows/apps/develop/ui/controls/itemsview), [Apple collections](https://developer.apple.com/design/human-interface-guidelines/collections), [GNOME grid views](https://developer.gnome.org/hig/patterns/containers/grid-views.html), [KDE content](https://develop.kde.org/hig/displaying_content/) |
| Selection and viewer | A click selects. Double-click or Enter opens. In the viewer, hold a button or an arrow key, or pull the filmstrip, to go through many photos. Distinguish selection from keyboard focus with a checkmark and a separate focus ring. Keep photo details on the trailing side and playback controls below the picture. With several photos selected, the pencil edits the information of all of them. Escape dismisses the innermost active layer first. | [Windows grid interaction](https://learn.microsoft.com/en-us/windows/apps/develop/ui/controls/listview-and-gridview), [GNOME selection](https://developer.gnome.org/hig/patterns/containers/selection-mode.html), [Apple split views](https://developer.apple.com/design/human-interface-guidelines/split-views) |
| Empty library | Give one direct Add Folder action. Replace it with progress during indexing. Keep an unavailable drive distinct from an empty local folder. No welcome tour, example library or permanent footer. | [GNOME placeholder pages](https://developer.gnome.org/hig/patterns/feedback/placeholders.html), [KDE simplicity](https://develop.kde.org/hig/simple_by_default/) |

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

1. Exercise the empty library, indexing, unavailable folder, populated timeline and empty search. The first local-folder action should open the picker directly. Cancel leaves the library unchanged.
2. Resize through 360 × 240, 800 × 500 and 1080 × 700 logical pixels. Check 100%, 150% and 200% scaling, English and Simplified Chinese, light, dark, high contrast and reduced motion.
3. On Windows, run `cargo run -p albumen -- --smoke-resize --items 0 --renderer software` and repeat with `--items 100000 --renderer femtovg`. On a desktop large enough for the initial 1080 × 680 window, this checks requested logical size, native client pixels, Slint surface size and navigation width through resize, maximize and restore. At 150% scaling the initial client should be 1620 × 1020. Winit and the frame subclass must agree on borderless sizing before first paint.
4. Check caption hit targets, drag space, Snap Layouts and moving between monitors on Windows. Offscreen tests cover layout and callbacks only.
5. Check Ctrl+F, Tab, arrow keys, Enter, Escape, and accessible names. Check that opening a photo and returning preserves the tile origin and scroll position.
6. Keep benchmark counters in the benchmark output. Compare frame time, idle redraw and memory against [the release checklist](RELEASE.md).
