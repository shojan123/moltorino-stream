# Moltorino Stream

Native Twitch stream dock for **Moltorino** (`Moltorino7.exe`, a Chatterino2 fork). Live Twitch streams play directly inside the chat client via native Windows Media Foundation + D3D11VA + WASAPI decoding (with automatic CPU/GDI fallback) and a low-latency LL-HLS pipeline — zero browser, zero `libmpv` bc no one cares abt tiktok yt kick live.

## Download & Run 

1. Go to [**Releases**](https://github.com/shojan123/moltorino-stream/releases/latest) and download **`Moltorino-Stream-win64.zip`**.
2. Right-click the zip → **Extract All...** into any folder you want.
3. Open the extracted **`Moltorino-Stream`** folder and double-click **`Moltorino7.exe`**.

- Nothing else to install — Qt, OpenSSL, VC++ runtime, and `molto_engine.dll` are all included.
- If you already use Moltorino or Chatterino, your existing logins, channels, and settings load automatically.
- Middle-click any Twitch channel header (or click **`+`** in the Stream pane) to watch a live stream — or silently open the latest VOD when offline.
- Scrub and rewind both VODs and live streams (in-memory DVR buffer) with hover timestamp previews, `-10s`/`+10s` skip buttons (`Shift` for `±30s`), and clickable `%` volume controls.

## Repo Layout

| Path | What it is |
| --- | --- |
| `rust-engine/` | **`molto_engine`**: pure-Rust `cdylib` loaded by Moltorino for Twitch GQL/Usher, LL-HLS prefetch, offline → latest-VOD playback, MPEG-TS & fMP4/CMAF demux, VOD seeking + live DVR ring buffer, and native Media Foundation / D3D11VA / WASAPI playback. C ABI in `include/molto_engine.h`. |
| `patches/moltorino-stream-dock.patch` | C++ patch against upstream Moltorino: `StreamDockWindow` (embedded multi-stream dock), `MoltoEngineApi.hpp`, split-header middle-click hook, and memory/performance tweaks. |

