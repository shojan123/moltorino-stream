# Moltorino Stream

Native Twitch stream dock for **Moltorino** (`Moltorino7.exe`, a Chatterino2 fork). Live Twitch streams play directly inside the chat client via native Windows Media Foundation + D3D11VA + WASAPI decoding (with automatic CPU/GDI fallback) and a low-latency LL-HLS pipeline — zero browser, zero `libmpv`.

## Download & Run (Windows — no terminal needed)

1. Go to [**Releases**](https://github.com/shojan123/moltorino-stream/releases/latest) and download **`Moltorino-Stream-win64.zip`**.
2. Right-click the zip → **Extract All...** into any folder you want.
3. Open the extracted **`Moltorino-Stream`** folder and double-click **`Moltorino7.exe`**.

- Nothing else to install — Qt, OpenSSL, VC++ runtime, and `molto_engine.dll` are all included.
- If you already use Moltorino or Chatterino, your existing logins, channels, and settings load automatically.
- Middle-click any Twitch channel header (or click **`+`** in the Stream pane) to watch a stream inside Moltorino.

## Repo Layout

| Path | What it is |
| --- | --- |
| `rust-engine/` | **`molto_engine`**: pure-Rust `cdylib` loaded by Moltorino for Twitch GQL/Usher, LL-HLS prefetch, MPEG-TS demux, and native Media Foundation / D3D11VA / WASAPI playback. C ABI in `include/molto_engine.h`. |
| `patches/moltorino-stream-dock.patch` | C++ patch against upstream Moltorino: `StreamDockWindow` (embedded multi-stream dock), `MoltoEngineApi.hpp`, split-header middle-click hook, and memory/performance tweaks. |

## Building from Source (Optional)

### Rust engine (`molto_engine.dll`)

Requires Rust (`x86_64-pc-windows-msvc`) and Visual Studio / MSVC Build Tools:

```powershell
cd rust-engine
cargo build --release
```

### Moltorino (`Moltorino7.exe`)

```powershell
git clone https://github.com/EEVA-inc/Moltorino.git
cd Moltorino
git checkout 5a6e433d8a5aecc487e9b7474230209870ddd88e
git apply ..\patches\moltorino-stream-dock.patch
# build following upstream BUILDING_ON_WINDOWS.md (Conan + CMake + Qt 6)
```

Place `molto_engine.dll` next to `Moltorino7.exe`.
