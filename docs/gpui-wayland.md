# GPUI on Omarchy Wayland

## Host validation

On 2026-11-29, the host ran Omarchy 4.5.0, Linux 7.2.15-4-omarchy (x86_64), and Hyprland 0.56.2. It has an Intel Core Ultra 7 268V (8 cores), 30 GiB of visible RAM, and Intel Lunar Lake integrated graphics (PCI `8086:64a0`, kernel driver `xe`). The built-in panel runs at 1920×1200, 60 Hz, scale 1.25. The external display runs at 3840×2160, 60 Hz, scale 1.5.

On the desktop host, `loginctl show-session 1 -p Type -p Active -p Remote` returned `Type=wayland`, `Active=yes`, and `Remote=no`. `hyprctl version` and `hyprctl -j monitors` reached the compositor. The Recur sandbox inherited the display variables but hid `/dev/dri` and blocked compositor and D-Bus access. Run the following checks in a terminal in the logged-in session. Use the active session ID from `loginctl list-sessions` if it differs.

```sh
test -S "$XDG_RUNTIME_DIR/$WAYLAND_DISPLAY"
lspci -nnk -d ::03xx
ls -l /dev/dri
ffmpeg -hide_banner -loglevel verbose -init_hw_device vulkan=probe:0 \
  -f lavfi -i color=size=64x64:rate=1 \
  -vf format=nv12,hwupload,hwdownload,format=nv12 -frames:v 1 -f null -
busctl --user introspect org.freedesktop.portal.Desktop \
  /org/freedesktop/portal/desktop org.freedesktop.portal.FileChooser
```

FFmpeg selected Intel(R) Graphics (LNL) `0x64a0` and completed one upload/download through Vulkan. The portal exposed `OpenFile` at interface version 4. These are host checks. Lente's renderer and the file picker interaction still need a native launch.

## Native launch and list baseline

1. From a clean checkout of the GPUI commit, build with `cargo build --locked --release` using the repo toolchain. Record the commit, `rustc -V`, GPU/driver, output mode and scale, window size, and build profile. Start `target/release/lente` with `env -u DISPLAY`. While it is open, confirm the app window shows `xwayland: false` in `hyprctl -j clients` and record the selected GPU/backend from the app log if available.
2. With the log list focused, check Up/Down selection and Home/End jumps. Tab through focusable controls and back to the list. Use Ctrl+C on row 1 and compare `wl-paste --no-newline` with `       1  INFO   smoke/pod-000  Reconciled deployment`. Open the native picker with Ctrl+O, select a temporary file with a space in its name, and verify the path in the status line. Reopen and cancel it, then test Ctrl+Q.
3. The draft starts with 100,000 deterministic, 24-logical-pixel log rows and appends 100 rows every 100 ms (nominally 1,000 rows/s). Keep the window on one 60 Hz output at a fixed recorded size. Use one warm-up and three measured runs, relaunching between runs to reset the count. Run two phases with appends active. First scroll down for five seconds and back up for five seconds at a steady wheel rate and check that visible row IDs move and the row count grows. Then alternate Home and End for 100 jumps at 50 ms intervals, using `wtype -k End -s 50 -k Home` with the sequence repeated in one invocation. Record start/end count and observed append rate. The draft runs with appends enabled throughout.
4. Use a 120 fps or faster recording of keyboard and display to time 30 individual Home/End jumps from visible key actuation to the first changed list frame. In the paced wheel phase, report p95 and max intervals between visibly changed list frames, and count any stalls of 100 ms or longer while input continues. Report median, p95 (nearest rank), max, and camera sampling interval in ms for input latency. A separate `WAYLAND_DEBUG=client` run can measure client submission latency from an incoming Home/End `wl_keyboard.key` to the next main-window buffer commit. Report those timings separately because appends also submit frames and a commit precedes presentation.

**Result pending.** No Lente launch, interaction, or list measurements are available yet. The workload and shortcuts are based on the implementation worktree draft and should be rechecked against its commit.

## Dependencies and notices

| Area | Verified on this host | Check against the GPUI commit |
| --- | --- | --- |
| Graphics and input | `wayland` 1.26.0, `libxkbcommon` 1.13.2, `vulkan-icd-loader` 1.4.363.0 and `vulkan-intel`/Mesa 26.2.5. `pkg-config` also found `fontconfig` and `freetype2`. | Record the actual GPU/backend and native library requirements. Check the release binary with `ldd` and account for drivers and libraries loaded at runtime. |
| Native file picker | User D-Bus, `xdg-desktop-portal` 1.22.1, Hyprland backend 1.4.1 and GTK backend 1.15.3. The host prefers Hyprland then GTK, and GTK advertises FileChooser. | Cached `gpui-pre-linux 0.3.6` uses `ashpd` and the XDG FileChooser portal. Confirm the resolved backend and exercise selection and cancellation through Lente. |
| Clipboard | Hyprland Wayland session and `wl-clipboard` 2.3.0 installed. | `gpui-pre-linux 0.3.6` uses the Wayland data-device protocol. `wl-clipboard` provides independent test tools. Verify the clipboard contents from the running app. |

The draft pins `gpui-kit = 0.6.6` with `component` and Rust 1.98.0. On that toolchain, `cargo tree --locked --offline --target x86_64-unknown-linux-gnu -i gpui-pre` showed a single `gpui-pre 0.3.6` shared by Kit, Component, and the platform backend. The full target tree showed `wgpu 29.0.4` and `ashpd 0.13.13`. Repeat against the implementation commit and verify a clean build with the pinned toolchain.

The resolved GPUI crates declare Apache-2.0. Carry the GPUI Kit and GPUI Pre license texts and applicable upstream notices into distributions. Preserve `gpui-kit-assets 0.6.6`'s `LICENSE-LUCIDE` in full if its icons ship, including Lucide's ISC and Feather's MIT notices. The graph also declares MIT for `ashpd` and MIT OR Apache-2.0 for `wgpu`. Audit the locked target graph and embedded assets for the complete set before packaging. Use [THIRD-PARTY-NOTICES.md](../THIRD-PARTY-NOTICES.md) for the distribution inventory.
