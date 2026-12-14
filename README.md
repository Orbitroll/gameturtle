# Play From Outside

Play the games on this PC from any browser, with low latency. You sign in, see your games, pick one,
and only that game's window and sound are streamed. Nothing else on the PC is shown or controllable.

One Rust program (`dist\pfo-host.exe`), written for this project. It uses the NVIDIA driver's encoder directly;
no other streaming app is involved.

## How it works

| Part | File | What it does |
|---|---|---|
| Game library | `server/src/games.rs` | Finds Battle.net, Steam and Epic games, launches them, finds the game's window. |
| Capture | `server/src/capture.rs` | Captures that one window on the GPU (Windows.Graphics.Capture). |
| Encoder | `server/src/nvenc.rs` | NVENC directly (H.264 / HEVC / AV1), tuned for lowest latency. |
| Audio | `server/src/audio.rs` | Only the game's own sound (per-process loopback). |
| Input | `server/src/input.rs` | Mouse and keyboard go to the game only; Windows key and Alt+Tab are blocked. |
| Session | `server/src/session.rs` | One WebSocket carrying video, audio, cursor and input; lowers bitrate on a slow link. |
| Server | `server/src/main.rs` | HTTPS, sign-in with lockout, settings. |
| Certificates | `server/src/acme.rs` | Let's Encrypt via a Cloudflare DNS record, renewed automatically. |
| Browser page | `web/` | Game tiles, hardware video decode (WebCodecs), raw mouse input, pause menu. |

## Use

1. `set-password.cmd` once (12+ characters).
2. `get-cert.cmd play.example.com` once, for a trusted certificate (optional; needs a Cloudflare API token).
3. `start.cmd` and leave it open.
4. Open `https://<name-or-address>:8443` in Chrome or Edge, sign in, click a game.

While playing, hold **Esc** for two seconds (or Ctrl+Alt+Shift+Q) for the pause menu.

For the best result the PC's session should be on its own screen rather than inside Remote Desktop
(Remote Desktop limits games to about 30 frames per second). `go-console.cmd` moves it there.

## Settings

`dist\data\config.json`:

- `Port`: HTTPS port (default 8443).
- `DevHttpPort`: plain-http port reachable from this PC only, for local testing. `0` turns it off.
- `Games`: extra games to list, for example `[{ "Name": "My Game", "Exe": "D:\\Games\\MyGame\\game.exe", "Args": "" }]`.
- `CertPemPath` / `KeyPemPath`: certificate files of your own, instead of Let's Encrypt.
- `MaxBitrateKbps`.

`dist\pfo-host.exe games` lists the games it finds.

## Security

Signing in gives control of your games, so: long password, 5 wrong tries locks that address for 15 minutes,
sessions expire after 12 hours, and the stream only accepts connections from its own page.
The Cloudflare token is stored in `dist\data\cloudflare-token.txt`; keep that folder private.

## Rebuild

`build.cmd` (needs Rust and the Visual Studio C++ build tools).
`server\tools\gen.cmd` regenerates the encoder layout table from NVIDIA's header.
