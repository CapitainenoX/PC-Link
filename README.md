# PC-Link

Use a remote computer as if it were a drive plugged in next to you: a drive letter
in Explorer and in your IDE, plus terminals running **on** the remote machine. It
works from anywhere through a Cloudflare tunnel, with no port to open, no VPN and no
account.

```
 your PC                                        remote PC
 ┌───────────────────────┐   HTTPS/WSS     ┌────────────────────────┐
 │ Z:\  (WebDAV mount)   │ ──► Cloudflare ─►│ pclink serve D:\dev    │
 │ pclink connect <code> │    quick tunnel  │  files · PTY · exec    │
 └───────────────────────┘                  └────────────────────────┘
```

One Rust binary (`pclink.exe`, ~6 MB). Client side needs nothing else; the server needs
`cloudflared`, which it downloads by itself if it is missing.

## Use

**On the remote PC**
```powershell
pclink serve D:\dev
```
The screen shows a long code (`pcl1_…`). Press **C** to copy it. The code changes on
every start; **R** revokes it immediately.

**On your PC**
```powershell
pclink connect pcl1_xxxxxxxx…
```
→ the drive (e.g. `Z:`) appears in Explorer, and the workspace opens with terminals
running on the remote PC.

| Key | Action |
|---|---|
| F2 / `+` | new remote terminal |
| F3 / F4, click | switch tabs |
| F5 | open the drive in Explorer |
| F6 | show or hide the side panel |
| F8 | kill the terminal (on the server) |
| Shift+PgUp/PgDn, mouse wheel | scroll back through history |
| F10 | quit (unmounts; **remote terminals keep running**) |

Double-clicking `pclink.exe` opens a two-choice menu (share / connect).

## Shared, persistent terminals

Terminals live on the server:
- they survive a disconnect. A Minecraft server started in a tab keeps running; you
  find it again on the next `connect`;
- every connected client sees the same tabs, live (`◉2` = two people watching);
- a client that joins gets the screen history back (512 KB).

```powershell
pclink sessions          # list the terminals on the server
pclink shell 3           # join terminal #3 in the current console
pclink kill 3
```
On the server machine itself these commands work without a code (they read
`~/.pclink/server-code.txt`).

## For AI agents

```powershell
pclink exec -- cargo build --release      # runs ON the remote PC, real exit code
cd Z:\mon-projet\src ; pclink exec -- ls  # runs in D:\dev\mon-projet\src on the remote side
echo data | pclink exec -- 'Get-Content -'   # stdin is forwarded
```
- stdout and stderr are kept separate and streamed live; the exit code is the remote one;
- when the local working dir is on the mounted drive, the remote working dir follows it;
- the agent edits files on `Z:` and builds/runs with `pclink exec`. Heavy work (compiling, servers) runs on the remote CPU.

Without an active session: `--code <code>` or the `PCLINK_CODE` variable.

## Example: Minecraft server on the remote PC
```powershell
pclink connect <code>
# in a terminal tab (F2):
mkdir mc; cd mc
curl.exe -Lo server.jar <paper url>
java -Xmx4G -jar server.jar nogui     # keeps running after F10
```
Plugins and config are edited straight on `Z:\mc\`.

## Recommended Windows setup (once, as admin)
```powershell
pclink setup
```
It lifts the Windows WebDAV client limits: files over 50 MB, large directory listings,
and the long timeout. Without it everything works, but Windows refuses files over 50 MB
on the drive (the terminal and `exec` are not affected).

## Options
```
pclink serve [DIR] --no-tunnel (local test) --lan (local network) --port N --shell "bash" --headless
pclink connect <CODE> --drive Z --no-mount --headless
pclink status | disconnect | version
```

## How it works / performance
- **Server**: axum (Tokio) + WebDAV (`dav-server`) + ConPTY/PTY (`portable-pty`), with
  an `exec` WebSocket. It listens only on `127.0.0.1`; the Cloudflare tunnel is the only way in.
- **Client**: a local WebDAV gateway (`127.0.0.1`, random path) that Windows mounts
  without any driver. It keeps pooled HTTP/2 connections to Cloudflare, caches directory
  listings for 3 s (cleared on every write), drops Explorer junk lookups (`desktop.ini`,
  `thumbs.db`…), and splits uploads over 64 MB into 16 MB pieces (the Cloudflare limit
  is 100 MB per request).
- Terminal output is merged into large frames, so there are fewer round trips.
- DNS: a fresh quick-tunnel name takes about a minute to propagate. The server shows the
  code only once the name resolves, and the client falls back to DNS-over-HTTPS (1.1.1.1)
  when the local cache is stale.

## Security
- The code holds a random 256-bit key and the tunnel URL. **Code = full access**
  (shell included): treat it like a password. R on the server = new key.
- The key is checked in constant time on every request; TLS comes from Cloudflare.
- The server never listens on the network (except `--lan`, which you choose).

## Limits (honest)
- Quick tunnels (`trycloudflare.com`) carry no SLA and the URL changes on every start.
  For a fixed address, use a named Cloudflare tunnel pointed at the local port shown by
  `--no-tunnel`.
- The Windows WebDAV redirector stays slower than a local disk on thousands of small
  files. For a large `npm install` or `cargo build`, run it remotely (`pclink exec` or a
  terminal): that is what this tool is for.
- Automatic mounting is Windows only. On macOS and Linux the WebDAV URL is printed
  (Finder or davfs2 can mount it); terminals and `exec` work everywhere.

## Build
```powershell
cargo build --release     # target\release\pclink.exe
cargo test
```
