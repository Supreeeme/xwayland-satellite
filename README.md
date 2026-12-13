# xwayland-satellite
xwayland-satellite grants rootless Xwayland integration to any Wayland compositor implementing xdg_wm_base and viewporter.
This is particularly useful for compositors that (understandably) do not want to go through implementing support for rootless Xwayland themselves.

Found a bug? [Open a bug report.](https://github.com/Supreeeme/xwayland-satellite/issues/new?template=bug_report.yaml)

## Motivation

Supporting rootless XWayland involves writing an X11 window manager and dealing with all those quirks. X11's windowing model also does not cleanly map onto Wayland (i.e. there is no absolute positioning support in Wayland) so the compositor would have to do things differently specifically for X11 windows. Also, X11 is just poorly documented in my experience.

## Building

xwayland-satellite has the following dependencies:
- Xwayland >=23.1
- xcb
- xcb-util-cursor
- cargo (building only)
- clang (building only)
- git (building only, optional)

```
# dev build
cargo build
# release build
cargo build --release
```

In addition, xwayland-satellite also has the following optional features, which can be enabled by adding the `-F <feature>` flag to the `cargo build` command:

### `systemd`
With the `systemd` feature enabled, xwayland-satellite will send a state change notification when Xwayland has been initialized, allowing for services to depend on satellite's startup. This feature can be enabled without systemd installed, though it does nothing.

### `fontconfig`
The `fontconfig` feature uses fontconfig to load Open Sans at runtime instead of compiling Open Sans directly into the binary. The Open Sans font and `fontconfig` are runtime depenedencies when this feature is enabled.

## Running

Because xwayland-satellite is a Wayland client (in addition to being a Wayland compositor), it will need to launch after your compositor launches, but obviously before any X11 applications.

The `RUST_LOG` environment variable can be set to `debug` to output higher levels of logging.

### Manually
Run the `xwayland-satellite` binary, or use `cargo run` (with or without `--release`). You can specify an X display to use (i.e. `:12`). Be sure to set the same `DISPLAY` environment variable for any X11 clients. Setting the display allows you to choose which instance of `satellite` the X11 client communicates with, which can be useful for debugging crashes or bypassing automatically started instances (see below).

### Systemd support
An example service file is located in `resources/xwayland-satellite.service` - be sure to replace the `ExecStart` line with the proper location before using it.
It can be placed in a systemd user unit directory (i.e. `$XDG_CONFIG_HOME/systemd/user` or `/etc/systemd/user`),
and be launched and enabled with `systemctl --user enable --now xwayland-satellite`.
It will be started when the `graphical-session.target` is reached,
which is likely after your compositor is started if it supports systemd.

Note that you *do not* need the systemd service if the compositor already integrates xwayland-satellite (see below).

### Compositor integration
Satellite supports passing through the `-listenfd` Xwayland argument. What this means is you can integrate satellite
(and by extension Xwayland) into your compositor, and do things like on demand activation. Note that you *must* pass
a display number to satellite as the first argument, and then the `-listenfd` argument.

You can view [Niri's implementation of this integration](https://github.com/YaLTeR/niri/pull/1728/files) for understanding
how it should work.

If `satellite` is integrated into your compositor, updating either `xwayland-satellite` or your compositor's satellite settings requires restarting the compositor. To test latest commit and/or patches without restarting the compositor, add a display when launching `xwayland-satellite` and use the same `DISPLAY` environment variables for applications you wish to test.

## Wayland protocols
The host compositor **must** implement the following protocols/interfaces for satellite to function:
- Core interfaces (wl_output, wl_surface, wl_compositor, etc)
- xdg_shell (xdg_wm_base, xdg_surface, xdg_popup, xdg_toplevel)
- wp_viewporter - used for scaling

Additionally, satellite can *optionally* take advantage of the following protocols:
- Linux dmabuf
- XDG activation
- XDG decoration
- XDG foreign
- Pointer constraints
- Primary selection
- Tablet input
- Fractional scale

## Troubleshooting

Need help troubleshooting, or have some other general question? [Ask on GitHub Discussions.](https://github.com/Supreeeme/xwayland-satellite/discussions)

### Java applications
Some Java applications may present themselves as a blank screen by default with satellite. To fix this, simply set the environment variable
`_JAVA_AWT_WM_NONREPARENTING=1` before launching it to fix this. Although `satellite` cannot automatically do this, you can configure Java to do this by adding `set _JAVA_AWT_WM_NONREPARENTING=1` to `/etc/profile.d/jre.sh`.

### Scaling/HiDPI
For most GTK and Qt apps, xwayland-satellite should automatically scale them properly.

Compositor-side scaling is enabled by default. Satellite uses the highest detected output scale for X11 and lets the Wayland compositor downscale on lower-DPI outputs. This can increase the size of X11 buffers, including on lower-DPI outputs.

Set `XWAYLAND_SATELLITE_BASE_SCALE=1.0` to use a 1× X11 render scale while retaining the compositor-scaling placement path. Finite numeric overrides are clamped to 1.0–8.0; invalid values are ignored.

To return to the legacy scaling path, set `XWAYLAND_SATELLITE_DISABLE_COMPOSITOR_SCALING=1`. This also disables the base-scale override. Set these variables in the environment that launches satellite, not just the X11 application, and restart satellite to apply them.

Other miscellaneous apps (such as Wine apps) may have small text on HiDPI displays. It is application dependent on getting apps to scale properly with satellite,
so you will have to figure out what app specific config needs to be set. See [the Arch Wiki on HiDPI](https://wiki.archlinux.org/title/HiDPI) for a good place start.

Satellite acts as an Xsettings manager for setting scaling related settings, but will get out of the way of other Xsettings managers.
To manually set these settings, try [xsettingsd](https://codeberg.org/derat/xsettingsd) or another Xsettings manager.
