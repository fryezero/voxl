# voxl (fork)

This is a fork of **[tembo/voxl](https://github.com/tembo/voxl)** focused on macOS hardware acceleration, text sharpness, idle efficiency, lossy-network resilience, and daily-driver usability.

> For full documentation, benchmarks, Linux/Windows usage, agent APIs (`/screenshot`, `/record`, `/wait`), and general setup, see the original repository: **[https://github.com/tembo/voxl](https://github.com/tembo/voxl)**.

## Improvements Over Upstream (`tembo/voxl`)

### Performance & Encoding

- **Zero-copy Apple VideoToolbox hardware encoder (`--encoder=auto|videotoolbox|x264`):** Feeds ScreenCaptureKit's GPU-backed NV12 `CVPixelBuffer` directly into `VTCompressionSession` (`src/mac/vt.rs`) with no CPU lock/readback or NV12 → I420 conversion, dramatically cutting CPU usage and encode latency. Automatically patches Apple VideoToolbox's H.264 High Profile SPS VUI with `max_num_reorder_frames = 0`, `max_dec_frame_buffering = 1`, and sRGB/BT.601 colorimetry so WebCodecs hardware decoders output frames immediately with zero reorder deadlock.
- **HEVC & Chroma 4:4:4 support (`--codec=auto|h264|hevc|h264-444`):**
  - Hardware-encoded **HEVC** via VideoToolbox with full HEVC SPS (`hvc1.*`) parsing, `VideoDecoder.isConfigSupported` hardware probing (`prefer-hardware`), and automatic client capability negotiation (`auto` uses HEVC when all connected viewers support it, and H.264 otherwise).
  - **H.264 High 4:4:4 Predictive** (`X264_CSP_I444` / `high444`) with macOS BGRA capture and multithreaded BT.601 BGRA → I444 conversion for sharp colored text in terminals and IDEs.
- **On-demand capture & graceful sleep/display recovery (`--on-demand`):** Enabled by default on macOS. Starts with ScreenCaptureKit suspended (`capture_active: false`), wakes the display and starts capture automatically when a viewer connects or `/screenshot` / `/record` / `/wait` is requested, and suspends back to idle 5 seconds after the last viewer leaves. Recovers cleanly from display sleep/wake and automatically re-detects changed CoreGraphics display IDs for both video and audio instead of exiting.
- **WebGL2 / optional WebGPU zero-copy renderer with Contrast Adaptive Sharpening (CAS):** Decoded `VideoFrame`s render on the GPU via WebGL2 `OffscreenCanvas` (sharing D3D11 directly with Windows `D3D11VideoDecoder` and Metal/ANGLE on macOS; optional WebGPU `importExternalTexture` via `?renderer=webgpu`) with a toggleable 5-tap CAS text-sharpening shader and `hardwareAcceleration: 'prefer-hardware'` WebCodecs decoding.
- **Optional WebTransport (HTTP/3 QUIC) + faster lossy-network recovery (`--webtransport`):** Serves video frames over per-frame unidirectional QUIC streams and Opus audio over QUIC datagrams using an auto-generated 14-day ECDSA certificate (`src/wt.rs`) advertised via `hello.webtransport`. Browsers automatically upgrade when UDP is reachable and stay seamlessly on WebSocket behind TCP-only proxies (such as Cloudflare Tunnel). Also tightens stall resync and congestion step-down in `src/video.rs`.

### Usability & macOS Integration

- **Live client settings popover & controls:** Adds a settings menu in the top-right toolbar with live reconfiguration over WebSocket (`cf,...`) without restarting the server:
  - **Quality preset:** *Crisp*, *Balanced*, *Smooth*, *Low BW*
  - **Video codec:** *H.264*, *HEVC*, *4:4:4* (automatically disables codecs unsupported by the viewer's browser)
  - **Max frame rate:** *30*, *60*, *100*, *120 fps*
  - **Text sharpening (WebGPU/WebGL CAS)** toggle
  - **Swap `Ctrl` / `Cmd`** mode (*Auto*, *Swap*, *Raw*)
  - **Desktop audio** mute button and volume slider
  - **Stats overlay** toggle (FPS, Mbps, WebGPU/WebGL2/2D renderer, HW/SW decode, WT/WS transport, encoder backend/codec, queue)
  - **Quick shortcuts bar** (`Esc`, `Tab`, `⌘ Space`, `⌘ Tab`, `⌘ C`, `⌘ V`, `⌃ C`)
- **Native macOS Menu Bar app (`src/mac/menubar.rs`):** Runs as a menu bar accessory (no Dock icon, disableable via `--no-menubar`) showing live viewer/encoder status, **Pause / Resume Streaming**, **Copy Public / Local URL**, clickable **Screen Recording** and **Accessibility** permission status links, **Open Logs**, and **Quit**.
- **File transfer mode (`--mode=files`):** Runs voxl as a plain file server: the URL opens a full-window file browser (browse, download files or folders as zips, upload files and folders with the buttons or by drag-and-drop) under `--files-root`, with no screen capture, input, audio or Screen Recording/Accessibility prompts. `/ws`, `/stats`, `/screenshot`, `/record` and `/wait` are not served. The menu bar's **Switch to File Transfer Mode / Switch to Remote Desktop Mode** restarts voxl in place (same process, so launchd and the logs carry on) with the other mode; logging in again starts voxl with the LaunchAgent's own flags. `GET /files/config` returns the transfer settings in both modes.
- **Launch scripts and Raycast commands (`scripts/voxl-launch.sh`, `scripts/raycast/`):** `voxl-launch.sh files|full|stop|status` loads the `com.tembo.voxl` launchd job in file transfer or full remote desktop mode, stops it, or reports what is running. voxl only runs when launched: the job's plist lives in `~/Library/Application Support/Voxl/` (one found in `~/Library/LaunchAgents` is moved there), so nothing starts it at login. It also switches the job to `KeepAlive { SuccessfulExit = false }`, so launchd restarts voxl after a crash but not after a deliberate quit, and starts the Cloudflare tunnel agent if it is installed but not loaded. `scripts/raycast/` has **Voxl Files**, **Voxl Full** and **Voxl Stop** Script Commands: add that folder in Raycast (Settings → Extensions → Script Commands → Add Directories). The menu bar's **Quit Voxl Completely** unloads the launchd job, so voxl stays closed until it is launched again.
- **Persistent local Keychain code signing (`scripts/build-macos-app.sh`):** Builds, packages `/Applications/Voxl.app`, and signs with a persistent local `"Voxl Local Signing"` certificate in your login keychain so macOS Screen Recording and Accessibility permissions survive rebuilds.

## New CLI Flags

| Flag | Default | Description |
| --- | --- | --- |
| `--codec` | `auto` (macOS), `h264` (other) | Video codec: `auto`, `h264`, `hevc`, or `h264-444` |
| `--encoder` | `auto` | Encoder backend: `auto` (VideoToolbox on macOS, x264 elsewhere), `videotoolbox`, or `x264` |
| `--on-demand` | `true` (macOS), `false` (other) | Suspend capture when no viewers or API requests are active |
| `--mode` | `desktop` | `files` serves only the file browser (upload/download under `--files-root`); no capture or input |
| `--webtransport` | `false` | Enable optional HTTP/3 QUIC WebTransport listener |
| `--webtransport-port` | `port + 1` | UDP port for WebTransport |
| `--no-menubar` | `false` | Disable the macOS menu bar icon |

## Building `/Applications/Voxl.app` on macOS

```sh
brew install x264 opus pkgconf esbuild rust
./scripts/build-macos-app.sh
```

See [tembo/voxl](https://github.com/tembo/voxl) for full platform build instructions, configuration flags, and license details.
