# ChatGPT Mini overlay on Niri

The reported configuration was Niri 26.04, Xwayland 24.1 and ChatGPT 26.1120, with one 3120 × 2080 output at 2× scale. ChatGPT's pet was visible, but dragging the sprite hit the window beneath it.

The X11 input shape is in X11 pixels. For this oversized popup, send a scaled copy to the compositor and leave X11's original shape intact. Preserve the popup's requested position, including negative coordinates. While the left button is held, account for the difference between Niri's press-time grab origin and Xwayland's current window origin.

The compatibility path is limited to Niri and the oversized, fixed-size, override-redirect ChatGPT window. When Niri offers layer shell, Mini uses its own desktop overlay on the output selected when the window opens. It stays visible across window and workspace switches. A compositor without layer shell retains the popup fallback.

## Reproduce on a separate X display

These commands require the build dependencies in the project README, a running Niri session, and development packages for Cairo, libX11 and libXext. Use an unused X display number.

```sh
cargo build --release --locked
cc -Wall -Wextra tests/manual/mini-overlay.c -o /tmp/mini-overlay \
  $(pkg-config --cflags --libs cairo x11 xext)
target/release/xwayland-satellite :77 -nolisten tcp
```

In another shell, switch to an empty Niri workspace and run:

```sh
DISPLAY=:77 /tmp/mini-overlay
```

A solid orange rectangle represents the pet. Click a transparent area around it, then drag the rectangle up and right. Release and drag it down and left. The fixture should log the background click, two presses and two releases. The rectangle should move by the same amount as the pointer and stay at the release positions. Switch to another window on the same output, then switch to another workspace and back. The orange rectangle should stay at the last release position throughout. With a keyboard focus on another window, click a transparent part of the overlay and confirm the background receives the click. On Niri, `niri msg layers` should list `chatgpt-mini` in the overlay layer while the fixture runs. Set `MINI_TEST_OTHER_CLASS=1` to exercise the ordinary popup path.

To use the build with Niri's integrated Xwayland, set the binary path in your Niri config and start a new desktop session:

```kdl
xwayland-satellite {
    path "/absolute/path/to/xwayland-satellite"
}
```

Remove that block or restore its previous path to return to your distribution's build. Restart the desktop session to use the restored path.
