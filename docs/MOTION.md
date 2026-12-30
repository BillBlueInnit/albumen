# Motion

How things move in Albumen, and why. Every duration and curve is defined once in
[`crates/app/ui/motion.slint`](../crates/app/ui/motion.slint). Other files use its tokens and
never write a number of their own.

## What motion is for

Motion answers a question: where did this come from, where did that go, did my click work.
If an animation answers none, it is left out. The guidelines that this follows:

- Material 3, [motion](https://m3.material.io/styles/motion/overview): springs instead of fixed
  curves, and separate springs for movement and for color and opacity.
- Apple, [Human Interface Guidelines: Motion](https://developer.apple.com/design/human-interface-guidelines/motion):
  motion is brief, can be interrupted, and is never the only way to learn something.

## Tokens

| Token | Duration | Use |
|---|---|---|
| `effects-fast` | 120 ms | Hover, pressed, selection marks |
| `effects` | 200 ms | Pages, dialogs and menus that fade in |
| `spatial-fast` | 200 ms | Small things that move: switches, a selected tile, zoom steps |
| `spatial` | 300 ms | Panels, the sidebar, tiles that change their place |
| `spatial-slow` | 420 ms | A photo that opens to the whole window |

The curves are springs, so an animation that is interrupted goes on from where it is at the
speed it has. `spatial-curve` may overshoot slightly. `effects-curve` never does, because
opacity and color beyond their target would flicker. `rise` (16 px) is how far a page or a
menu travels while it fades in.

## Patterns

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
- **Other photos.** Switching to another page, folder or album fades the new photos in while
  they settle.
- **Scrolling.** A turn of the wheel glides to its target (a critically damped spring of 0.3 s).
  Slow notches are small and all alike, fast ones cover up to six times the distance. Touchpads
  report the movement of the finger and are followed directly.
- **Many photos at once.** Holding a button or an arrow key rolls the strip below the photo,
  faster after a moment, and pulling the strip does the same by hand. What is in the middle is
  the open photo, so the frame around it never leaves the middle by more than half a picture.
  Let go while it moves, and it rolls out. Photos that pass by are shown from their thumbnails.
  Decoding, metadata and playback wait until one of them stays for 120 ms.
- **Live Photos.** The movie fades in over the photo when its first picture is there and fades
  out when it ends, so the photo never jumps. Someone who opens the movie from the file manager
  sees it move at once.
- **Controls above a photo** fade after 2.5 s of inactivity. Moving the pointer or navigating by button,
  key or filmstrip resets the timer. Closing the viewer gives pointer input back to the grid
  immediately, even while the previous photo is still returning to its tile.

## Rules

1. Nothing waits for an animation. Input works at any time and redirects what is moving.
2. Hovering never moves or enlarges a photo.
3. Nothing animates while nobody does anything. Idle means no frames.
4. With reduced motion, movement is gone and short fades remain. The setting follows the
   system and can be changed in the app.
5. Animate `x`, `y`, `opacity` or a color. Animating the size of the photo grid would lay it
   out again for each frame.
