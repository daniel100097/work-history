<p align="center"><img src="assets/logo.svg" width="128" alt=""></p>

# work-history

Records what you do on your computer, encrypted, and lets an AI agent search it for as long as you allow.

- Notices keyboard and mouse input and, while there is some, takes a screenshot of every screen (every 30 seconds
  by default). No input means no screenshots. A screen that did not change is not stored again, and nothing is
  recorded while the session is locked. It sees *that* you type or click, not *what*.
- Reads the text in the screenshots with a built-in Tesseract, so they can be searched.
- Stores everything in one SQLCipher (AES-256) database, `~/.local/share/work-history/history.db`.
- Runs on Wayland with KDE Plasma 6 and GNOME 46 or newer. Tested on GNOME 48 and 51. On KDE the screenshot itself has
  only been tested against a stand-in for KWin so far, so check that the count in the window goes up.

## Install

    curl -fL https://github.com/daniel100097/work-history/releases/latest/download/work-history-$(uname -m).tar.gz | tar xz
    ./work-history-$(uname -m)/install.sh

Everything is in the one program, there are no packages to install. It runs on x86_64 and aarch64 with glibc 2.39 or
newer, as in Ubuntu 24.04, Debian 13 and Fedora 40. (It uses the PipeWire, Wayland and xkbcommon libraries and the
graphics driver that KDE and GNOME bring along.)

This installs a user service and an application menu entry. Then a window opens in which you set a password.

**After every login the window opens again and nothing is recorded until you enter the password.** The key exists only
in memory. If you forget the password, the data is lost.

You can close the window, the recording goes on. The icon in the system tray brings it back and shows the state: grey
while locked, grey with a pause sign while paused, with an orange dot while agents have access. Its menu can also pause,
lock and switch off that access. On GNOME the tray needs the
[AppIndicator extension](https://extensions.gnome.org/extension/615/appindicator-support/), which Ubuntu already has.
Without it, open Work History from the application menu.

"Pause recording", in the window and in the tray menu, stops the recording for 5, 15 or 30 minutes, 1 hour or 4 hours,
and then it goes on by itself. Or choose "Until I resume it". "Resume recording" ends every pause and needs no password.
The history stays unlocked, so agents keep the access they have. "Lock" also forgets the key and ends the access.

Text recognition starts with English. Also included are German, French, Spanish, Italian, Portuguese, Dutch and Polish:
enter for example `eng+deu` in the settings. For other languages, put their
[`.traineddata` file](https://github.com/tesseract-ocr/tessdata_fast) into `~/.local/share/work-history/tessdata`.

## Look through it

After you have entered the password, the page "History" shows all screenshots, newest first. Search for words that were on
the screen, pick a day, and click a screenshot to see it large, with its text to copy. There you can also save it as a
PNG. The arrow keys go to the next one, Escape goes back. While you look at the history nothing is recorded, or every
search would find itself.

## Delete something

- One screenshot: open it and press Delete.
- Several: tick them, or click them with Ctrl, or with Shift for all in between, and press Delete.
- A time: the button "Delete" on the page "History" removes the last 15 minutes, the last hour, today, or the whole
  history. While you search or have picked a day, it also offers everything that was found.
- Automatically: set "Delete after days" in the settings.

If you delete a time, it is also forgotten that you were active then. If you delete single screenshots or what a search
found, that stays. The file does not get smaller by itself, new screenshots fill the space first. "Give it back" in the
settings frees it, and only that removes the last encrypted remains of what you deleted. Agents cannot delete anything.

## Updates

Once a day the program asks GitHub whether there is a new version, and shows it in the window and in the tray menu. It
installs one only when you click "Update and restart", because after that it needs your password again. The download is
checked against the SHA-256 sum that GitHub states for it. You can switch the question to GitHub off in the window.

Version 0.1.0 cannot do this yet. Install the new version over it with the two commands above; your history stays.

## Let an agent in

On the page "Agents", enter the password together with a number of minutes. Access ends by itself after that time, and also
when you switch it off, lock, or restart. The page shows the command to add the server to Claude Code. Other clients need
the URL `http://127.0.0.1:4774/mcp` (Streamable HTTP) and the header `Authorization: Bearer <token>`. The token stays
the same until you change it.

An agent can stay connected all the time: it always sees the tools, but every call is refused while access is off.

Only agents on this computer can connect, until you tick "Let agents on other computers connect" on the same page. The
server then listens on 0.0.0.0 instead of 127.0.0.1, and the command shows the address of this computer in its network.
Agents there need the token too, and get in only for the minutes you allow. But the connection is not encrypted: whoever
can listen in on the network can read the token and the screenshots, so do this only in a network you trust. A firewall
on this computer has to let TCP port 4774 through.

| Tool | Returns |
|---|---|
| `timeline` | when you were active |
| `search` | screenshots by text and/or time |
| `screenshot` | one image with its text |

Whatever the agent reads goes to the company that runs its model.

## Good to know

- GNOME shows its screen sharing symbol for a few seconds with every screenshot. Clicking it stops only that one.
- Screenshots contain whatever is visible, including passwords shown in clear text. Pause before
  you open something that should not be recorded.
- The encryption protects the file, for example in backups or on a stolen disk. It does not protect against programs
  running as your user while it is unlocked.
- `WORK_HISTORY_PORT` changes the port for agents. Set it with `systemctl --user edit work-history`, so that updates
  keep it: `[Service]` and below it `Environment=WORK_HISTORY_PORT=5000`.
- Logs: `journalctl --user -u work-history`

## Build it yourself

Clone the repository and run `./install.sh` there. That needs a Rust toolchain, a C++ compiler, CMake, `make`, `perl`,
`pkg-config`, libclang and the headers of PipeWire, xkbcommon and fontconfig (`libpipewire-0.3-dev libxkbcommon-dev
libfontconfig-dev`, or `pipewire-devel libxkbcommon-devel fontconfig-devel`). The first build downloads the source code of
Tesseract.

To release a version, raise it in `Cargo.toml` and push a tag with the same number, such as `v0.2.0`.

## Uninstall

    systemctl --user disable --now work-history
    rm ~/.local/bin/work-history ~/.config/systemd/user/work-history.service ~/.local/share/applications/work-history.desktop
    rm ~/.local/share/icons/hicolor/scalable/apps/work-history.svg
    rm -r ~/.local/share/work-history   # deletes the recorded history
