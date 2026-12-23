# PC-Link

Use your other computers as if they were plugged into this one: their folders become drives,
their terminals open here, and any command can run there. From anywhere, end-to-end encrypted.

One `pclink.exe` for Windows 7, 10 and 11 (64-bit). No admin rights, no account, no port to open.

## Start

1. Open `pclink.exe`: the panel appears. Arrow keys + Enter, or the mouse.
2. **On the PC to share**: *Partager ce PC* → *Démarrer* → *Copier le code*.
3. **On your PC**: *Me connecter avec un code* → paste. Its disks appear as drives (`Z:`, `Y:`…).

*Réglages* → *Affichage* sets how much the panel shows: **simple** (share, connect), **moyen** (adds
accesses, local network, dashboard) or **avancé** (everything). It only hides things; whatever is set up
keeps working.

**F2** switches between the home page and the live dashboard (state, gauges, traffic).

You can close the window on both sides: sharing and connections keep running in the background.

The same exe is the portable app and the installer: *Réglages* → *Installation* checks, installs, repairs or
removes it. Installing adds an icon on the Desktop and in the Start menu, and the `pclink` command in
every new terminal. If something later breaks it (a cleaner, another installer), PC-Link repairs itself at
its next start. `pclink install --check` tells what is in place.

**C** copies the code from any page and in every mode; with several PCs it asks which one. *Copier le code* does the same. *Mettre le code dans un fichier TXT* writes it to
`Code PC-Link.txt` on the Desktop (also done by itself if copying fails); delete it once used, since
the code opens that PC.

### Mistakes

Whatever cuts, removes or gives rights is asked first, says what it costs and who is connected, and answers
*Annuler* by default: turning the terminal off or on, removing a folder, stopping the share, disconnecting a PC,
pausing an access, turning off the automatic start. What cannot be put back wants the word **OUI** typed: changing or
deleting a code, forgetting a PC. *Annuler les changements* drops settings that are not applied yet.

And if it was still a mistake: *Remettre l'ancien code* works for 10 minutes after a change (`pclink code --undo`), and
*Remettre* brings back a forgotten PC while the window is open. In a terminal tab, F8 must be pressed twice.
From a script nothing is asked; typed by hand, `pclink stop`, `code --new` and `uninstall` ask too (`--yes` skips it).

### Temporary session

*Session temporaire* (or `pclink temp CODE`) connects a PC only while the window is open. Nothing is
saved; closing the window, even by its cross, disconnects the PC and removes its drives.

### Get a code over the Wi-Fi, without copying anything

The shared PC and yours are on the same network: *PC du réseau* → pick the PC. Both screens show
the same number; press Enter on the shared PC. The code arrives on yours, already copied, ready to
use or to send to a friend. (`pclink find`, `pclink find NAME` do the same from a terminal.)

Windows asks once whether PC-Link may use the network: accept, or the PC stays invisible.

## Commands

```
pclink                          the panel
pclink terminal [PC]            tabs of terminals running on the remote PCs
pclink cargo build              run a command there: live output, real exit code
pclink open Z:\mc\start.bat     run a file on the PC of its drive, in a terminal tab
pclink connect CODE             connect and mount the drives, then return
pclink share D:\dev E:\         share the terminal and these folders, print the code
pclink put FILE [DEST]          pclink get FILE [DEST]
pclink status [--json]          pclink logs          pclink help
```

In these terminals `pclink` is always the version that shares that PC, installed or not, whatever old copy lies
in the current folder. An old copy started by hand hands over to the version in use.

### Right-click in Explorer

On a PC-Link drive, right-click a `.bat`, `.cmd`, `.exe`, `.ps1`, `.py` or `.jar` file → **Exécuter avec PC-Link**:
a terminal opens and the file runs **on the PC that owns the drive**, in its own folder. A double-click still runs
it on your PC. On a folder, **Ouvrir un terminal PC-Link ici** does what it says. Closing the window leaves the
program running over there. Windows 11 puts these entries under *Afficher plus d'options* (or Shift + right-click).
They only exist on PC-Link drives, need the terminal to be shared, and leave with the drives.

A command typed on a drive only ever goes to the PC of that drive, even while its link is coming back.

### Terminals that were already open

A window someone else opened on the shared PC, such as a Minecraft server started from `D:\mc`,
shows up as a tab (`»`) as long as a program in it runs **inside a shared folder**. You see its
screen live and can type in it; other windows of that PC stay private. If the PC shares only its
terminal, with no folder, every console window is listed. Windows started as administrator cannot be
read unless PC-Link runs as administrator there.

```
pclink terminals                w4242  PC-A  Minecraft server
pclink screen w4242             its screen, as text
pclink type w4242 say hello     type a line, then show the screen
```

### Scripts and AI agents

- Works the same from PowerShell and CMD. Quote a whole PowerShell line: `pclink "ls | select -First 3"`.
- `pclink exec [--pc NAME] [--cmd] [--cwd DIR] [--timeout S] -- command` when options are needed.
- stdout, stderr and stdin are separate; the exit code is the command's own. `255` = PC-Link could
  not run it, `124` = timeout. Interrupting `pclink` stops the remote command and its children.
- A program left running in the background does not block the call.
- From a mounted drive (`Z:\project`), commands run in that same folder on the remote PC.
- `PCLINK_CODE=…` or `--code` uses a code once, without saving it.

### Explaining PC-Link to an AI

*Réglages* → *Copier le prompt pour une IA*, then paste it into the conversation (or `pclink ai`). It
names your connected PCs and drives, and tells the AI how to run commands, read terminals and check
its work, without ever showing a code.

### Claude Code in auto mode

Auto mode blocks what it takes for an unknown machine. *Réglages* → *Claude Code en mode auto* tells it
the PCs are yours: confirm once, then open a new Claude session. It adds to
`%USERPROFILE%\.claude\settings.json`, leaves everything else in it alone, and keeps a copy next to it
(`settings.avant-pclink.json`). The same button updates or removes it.

Commands that only look (`status`, `terminals`, `screen`, `logs`) then run without a check. The rest is
still judged, on its real text; deletions and stops on the remote PC keep asking you. There is
deliberately no command for this: an AI cannot switch it on for itself. `pclink ai --settings` prints
the lines to add them by hand.

## Space and limits

A mounted drive shows the real space of the remote disk. To keep some for yourself, open the folder in
*Partager ce PC* and set a limit in GB (or `pclink share D:\mc --max 50`): others cannot add more than
that in total, and deleting gives room back. If the disk has less left than the limit, the drive shows
what is really left. The limit covers drives and `pclink put`; a command typed in the terminal is not
limited, so share *files only* when it must hold.

## Updating another PC from here

*Mes PC* → the PC → *Mettre à jour PC-Link*, or `pclink update NAME`. It fetches the official release,
checks it, restarts, and comes back by itself within a minute or two with the same code. Works from
version 0.2 on. Terminals opened with PC-Link there close, with what runs in them.

## Several PCs under one code

```
PC A   pclink share --terminal                     prints CODE
PC B   pclink share D:\mc E:\backup --files --join CODE
You    pclink connect CODE                         A's terminal + B's two disks
```

B reaches A by itself, so it needs no code of its own. When A changes
its code, give the new one to B again (*Code du groupe*, or `--join`): it is never sent to members,
because a stolen code is a reason to change it. In the panel: *Accès* → *groupe d'un autre PC*. Separate codes work side by side too.

## The Windows firewall question

Windows asks once per program file and per kind of network. PC-Link always uses the network from the same
file (the installed copy when there is one), so moving or updating the exe does not bring the question
back. *Installation* → *Autoriser le réseau une fois pour toutes* settles it for every network with a single
Windows confirmation; installing from the panel offers it by itself.

## State of each PC

*Infos* (or *Mes PC* → a PC → *Infos et ressources*, or `pclink info [PC] [--json]`) shows its Windows,
processor, graphics card, uptime, and live use of the processor, memory, disks and network, with the
programs that weigh the most. It measures only while you look. A *files* code sees the processor and
memory only, not the other disks nor the programs.

An update button appears only for a PC that is behind the published version, on the home page and in its menu.

## Different codes for different people

One PC can hand out several codes, each with its own folders, limits and rights: *Accès* (medium and advanced modes), or
`pclink access`. Each code can be copied, renewed, paused or deleted alone; the others notice nothing.

| Level | Can do |
|---|---|
| Files | the folders you picked, nothing else |
| Files + terminal | also run commands, with your Windows account |
| Full management | also change PC-Link's settings there |

```
pclink access add Paul D:\photos --max 20        prints Paul's code
pclink access add Me --admin                     a code to manage this PC from another one
pclink access pause Paul                         pclink access remove Paul
```

**Managing a PC from another one**: connect with a full management code, then *Mes PC* → the PC →
*Gérer PC-Link* (or `--pc NAME` after `pclink access`). You get the same page as on the spot. PC-Link
refuses changes that would cut you off: your own code, or the way that PC connects.

Give *terminal* only to people you trust: a command can do anything your Windows account can, including
reading the other codes. *Files* is the level for everybody else.

## Security

- Over the Internet, PCs find each other with [iroh](https://iroh.computer): they meet through its public
  relays, then talk directly whenever their networks allow it. Relays see addresses and encrypted bytes,
  nothing else. `--cloudflare` uses a Cloudflare tunnel instead (also the automatic fallback).
- To let the two PCs talk directly (faster than through a relay), PC-Link asks the router to open one
  port for it (UPnP, NAT-PMP or PCP). It only leads to PC-Link's encrypted endpoint. Set the variable
  `PCLINK_NO_UPNP=1` to leave the router alone.
- Every connection is encrypted between the two PCs with Noise (`NNpsk0`, X25519,
  AES-256-GCM), with new keys each time (ChaCha20-Poly1305 with a PC still on 0.4.0 or older). The secret in the code is never sent: Cloudflare and
  the Wi-Fi only carry unreadable bytes, and a recorded session cannot be decrypted later.
- **The code is the key**: whoever has it gets everything the PC shares. *Changer le code* refuses
  the old one at once and cuts its connections.
- In a group, traffic for PC B goes through PC A, which can read it.
- Handing over a code on the local network needs a human at the shared PC, and the number on both
  screens exposes anyone sitting in between.
- Files only (`--files`): no command can run, and paths cannot leave the shared folders.

## Windows 7

- Same exe. Terminals use the embedded winpty, because Windows 7 has no ConPTY.
- Only `--cloudflare` needs cloudflared; there PC-Link fetches 2023.10.0, the last build that runs on
  Windows 7.
- PowerShell is version 2 unless updated. `--cmd` uses CMD instead.

## Good to know

- On the same network, PC-Link connects directly instead of going through the Internet.
- The code is ready at once and never changes, not even after a reboot, until you change it yourself.
  (With `--cloudflare` it changes after *Arrêter le partage* or a reboot, and a new address can take
  minutes to work.)
- *Démarrage automatique* brings sharing and connections back at logon.
- Files over 50 MB on a drive need *Optimiser Windows* once (admin), a limit of Windows itself.
  `pclink put` / `get` have no limit.
- Thousands of small files are slower on a drive than on a local disk: build on the remote PC.
- Drives are Windows only; terminals and commands also build for Linux and macOS.

## Updates

The panel checks GitHub releases every six hours and offers the new version; `pclink update` does it
from a terminal. A download that does not match its published SHA-256 is refused.

## Build

```
build.bat        Windows 7/10/11 exe in dist\pclink.exe (needs: rustup component add rust-src)
cargo test
```

State, keys and logs live in `%USERPROFILE%\.pclink`. winpty is MIT, see `assets/WINPTY-LICENSE.txt`.
