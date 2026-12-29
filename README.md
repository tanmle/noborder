# NoBorder

Use one mouse and keyboard across your Windows and Mac computers. Move the
pointer past the edge of one screen and it continues on the next machine, along
with whatever you copied.

NoBorder connects your computers directly over your own network. There is no
account and no server in between.

## What it does

- **Moves like one desk.** Screens are arranged by their real size, so the
  pointer keeps its height and speed between a 4K monitor and a MacBook.
- **Shares the clipboard.** Text with its formatting, images, files and folders
  (up to 500 MB) follow the pointer. This includes passwords, so turn sharing
  off in Settings if you don't want that.
- **Sends files.** Drop files on a screen or device to put them in its
  `Downloads/NoBorder` folder. On Windows you can also right-click a file and
  choose **Send to** (in Windows 11, under **Show more options**). A notification
  tells you once it has arrived.
- **Comes back.** If the machine you are controlling stops answering, your mouse
  and keyboard return within about a second.
- **Works with AI agents.** Claude Code and other MCP clients can see and use the
  machines that allow it. [How that works](#ai-agents)

## Install

Download the installer from the
[latest release](https://github.com/tanmle/noborder/releases/latest) and install
it on every computer you want to connect. Use the same version everywhere:
versions with a different protocol refuse to connect and say so.

- **Windows:** the installer is not signed with a Windows certificate yet, so
  SmartScreen may warn you. Choose *More info*, then *Run anyway*.
- **macOS:** the app is not notarized by Apple yet. If macOS refuses to open it,
  go to *System Settings → Privacy & Security* and choose *Open Anyway*. Then
  allow NoBorder under *Accessibility* when it asks.

## Connect two computers

1. Open NoBorder on both. They find each other if they are on the same network.
2. Press **Connect** next to the other computer and type the PIN it shows. Without
   the PIN, both screens show a code instead: confirm on both if it is the same.
3. Drag the screens on the map to match your desk.

If a computer does not show up, choose **Add by IP address**. NoBorder uses UDP
port 29483, which a firewall may be blocking.

| Shortcut | What it does |
| --- | --- |
| `Ctrl+Alt+F1` … `F9` | Jumps to a machine, counted from left to right |
| `Ctrl+Alt+Esc` | Brings the mouse and keyboard back |

A new Mac starts in Safe Mode: it can be controlled, but does not control others.
You can change that in Settings.

## AI agents

NoBorder includes an [MCP](https://modelcontextprotocol.io) server, so an agent on
one computer can work on the others: look at the screen, click, type, use the
clipboard and send files. Everything is off until you turn it on.

1. On the computer where the agent runs, open **Settings → AI agents** and turn on
   **Connect agents on this machine**. Run the command shown there to add NoBorder
   to Claude Code. Other clients need the same address and token.
2. On each computer the agent may use, open **Settings → AI agents** and allow it.

What keeps you in control:

- Each computer decides for itself which other computers' agents may use it.
- A sign with a **Stop** button stays on top of the screen while an agent is at work.
- Touching the mouse or keyboard interrupts the agent at once. It stays away until
  the computer has been left alone for 10 seconds. In Safe Mode, NoBorder can only
  notice the mouse, not the keyboard.
- The server accepts connections from its own computer only, and only with the token.

An agent that may use a computer can do whatever you can do there, including reading
what is on the screen and the clipboard. Allow it only where that is fine. On a Mac,
screenshots also need *Screen Recording* permission.

## Security

- Traffic is encrypted with TLS 1.3 over QUIC. Each computer has its own
  certificate, and only the one you paired with is accepted afterwards.
- The PIN is never sent. Both sides prove they know it (SPAKE2). It works once, and
  five wrong attempts replace it and lock pairing for a minute.
- Updates are installed only if they are signed with NoBorder's release key.
  To look for one, right-click the tray icon and choose **Check for updates**.

## Limits

- Windows does not let NoBorder control the sign-in screen, UAC prompts or apps
  running as administrator.
- Keys are sent by position. If two computers use different keyboard layouts,
  some characters differ.
- Linux is not supported.

## Measure the latency

The tool below reports how long a click takes to reach the other machine, idle and
during a file transfer:

```sh
# On one computer
cargo run --release -p noborder-net --example latency serve
# On the other, with the address and PIN it prints
cargo run --release -p noborder-net --example latency <ip:port> <pin>
```

## Build from source

You need [Rust](https://rustup.rs), Node.js 22 and the
[Tauri prerequisites](https://tauri.app/start/prerequisites/).

```sh
npm ci
npm run tauri dev      # run it
npm run tauri build    # make an installer
cargo test --workspace # run the tests
```

Set `NOBORDER_DATA_DIR` to a folder to run a second, separate copy for development.

## License

[MIT](LICENSE)
