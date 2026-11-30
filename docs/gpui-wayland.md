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

FFmpeg selected Intel(R) Graphics (LNL) `0x64a0` and completed one upload/download through Vulkan. The portal exposed `OpenFile` at interface version 4.

## Native launch and list baseline

1. From a clean checkout, build with `cargo build --locked --release -p lente` using the repo toolchain. Record the commit, `rustc -V`, GPU/driver, output mode and scale, window size, and build profile. Start the synthetic list with `env -u DISPLAY target/release/lente --smoke`. While it is open, confirm the app window shows `xwayland: false` in `hyprctl -j clients` and record the selected GPU/backend from the app log if available.
2. With the log list focused, check Up/Down selection and Home/End jumps. Tab through focusable controls and back to the list. Use Ctrl+C on row 1 and compare `wl-paste --no-newline` with `       1  INFO   smoke/pod-000  Reconciled deployment`. Open the native picker with Ctrl+O, select a temporary file with a space in its name, and verify the path in the status line. Reopen and cancel it, then test Ctrl+Q.
3. The app starts with 100,000 deterministic, 24-logical-pixel log rows and appends 100 rows every 100 ms (nominally 1,000 rows/s). Keep a fixed window size and output. Use one warm-up and three measured runs, relaunching between runs. Alternate Home and End for 100 jumps on a 50 ms schedule. The baseline used `hyprctl dispatch 'hl.dsp.send_shortcut({mods="",key="End",window="address:<Lente window address>"})'`, alternating `End` and `Home`. Discard runs with fewer than 100 key-down events in the trace. To measure growth, read the selected row with End and Ctrl+C at the start and end of a separate five-second run.
4. Rerun with `WAYLAND_DEBUG=client` and match each Home/End key-down to the next main-window buffer commit. Report median, p95 (nearest rank), and max. For a display-side follow-up, record keyboard and display together at 120 fps or faster. Measure 30 jumps from visible key actuation to the first changed frame. Also scroll down and up for five seconds each at a steady wheel rate. Report p95 and max gaps between visibly changed list frames and count stalls of 100 ms or longer while input continues.

The locked release build succeeded from implementation commit `1091708` with Rust 1.98.0. With `DISPLAY` unset, Hyprland reported `io.github.sigmauno.Lente` and `xwayland: false`. Lente reported Intel(R) Graphics (LNL), Intel Mesa 26.2.5-arch1.1, and `software=false`. The trace showed Mesa Vulkan buffer submissions and the process opened `/dev/dri/renderD128`. Down selection, Home/End jumps, and exact Ctrl+C clipboard contents were checked. Ctrl+O opened the GTK portal picker. Lente displayed the selected file path and separately confirmed cancellation. Ctrl+Q exited with status 0.

| Release baseline | Samples | Median | p95 | Max |
| --- | ---: | ---: | ---: | ---: |
| Key-down to next Vulkan buffer commit on the main Wayland surface | 300 | 3.97 ms | 11.14 ms | 15.00 ms |
| Time between consecutive buffer commits during the input sequences | 448 | 41.49 ms | 51.61 ms | 53.59 ms |

Three complete runs used the external 3840×2160 output at 60 Hz and scale 1.5, with a 1261×1390 logical window. Every key-down had a distinct next buffer commit within 50 ms. Commit gaps were measured from the first key-down through 50 ms after the last. A separate paced run grew from 100,300 to 105,300 rows in 5.000 seconds (1,000 rows/s). Appends can also submit buffers, so the baseline measures client submissions. Display-side latency and wheel frame pacing remain unmeasured.

## Dependencies and notices

| Area | Verified on this host | Check against the GPUI commit |
| --- | --- | --- |
| Graphics and input | `wayland` 1.26.0, `libxkbcommon` 1.13.2, `vulkan-icd-loader` 1.4.363.0 and `vulkan-intel`/Mesa 26.2.5. `pkg-config` also found `fontconfig` and `freetype2`. | The release links `libxcb`, `libxkbcommon` and `libxkbcommon-x11`. The native process loaded the Wayland client library, Vulkan loader and Intel ICD, and Mesa EGL libraries at runtime. |
| Native file picker | User D-Bus, `xdg-desktop-portal` 1.22.1, Hyprland backend 1.4.1 and GTK backend 1.15.3. The host prefers Hyprland then GTK, and GTK advertises FileChooser. | Cached `gpui-pre-linux 0.3.6` uses `ashpd` and the XDG FileChooser portal. Confirm the resolved backend and exercise selection and cancellation through Lente. |
| Clipboard | Hyprland Wayland session and `wl-clipboard` 2.3.0 installed. | `gpui-pre-linux 0.3.6` uses the Wayland data-device protocol. `wl-clipboard` provides independent test tools. Verify the clipboard contents from the running app. |

The app pins `gpui-kit = 0.6.6` with `component` and Rust 1.98.0. On that toolchain, `cargo tree --locked --offline --target x86_64-unknown-linux-gnu -i gpui-pre` showed a single `gpui-pre 0.3.6` shared by Kit, Component, and the platform backend. The full target tree showed `wgpu 29.0.4` and `ashpd 0.13.13`.

The resolved GPUI crates declare Apache-2.0. Carry the GPUI Kit and GPUI Pre license texts and applicable upstream notices into distributions. Preserve `gpui-kit-assets 0.6.6`'s `LICENSE-LUCIDE` in full if its icons ship, including Lucide's ISC and Feather's MIT notices. The graph also declares MIT for `ashpd` and MIT OR Apache-2.0 for `wgpu`. Audit the locked target graph and embedded assets for the complete set before packaging. Use [THIRD-PARTY-NOTICES.md](../THIRD-PARTY-NOTICES.md) for the distribution inventory.
