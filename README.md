# work-history

Records what you do on your computer, encrypted, and lets an AI agent search it for as long as you allow.

- Notices keyboard and mouse input and, while there is some, takes a screenshot of every screen (every 30 seconds
  by default). No input means no screenshots. A screen that did not change is not stored again, and nothing is
  recorded while the session is locked. It sees *that* you type or click, not *what*.
- Reads the text in the screenshots with Tesseract, so they can be searched.
- Stores everything in one SQLCipher (AES-256) database, `~/.local/share/work-history/history.db`.
- Runs on Wayland with KDE Plasma 6 and GNOME 46 or newer. Tested on GNOME 48 and 51. On KDE the screenshot itself has
  only been tested against a stand-in for KWin so far, so check that the count on the page goes up.

## Install

Install the packages it needs at runtime:

| | KDE | GNOME |
|---|---|---|
| Debian, Ubuntu | `tesseract-ocr` | `tesseract-ocr gstreamer1.0-tools gstreamer1.0-plugins-good gstreamer1.0-pipewire` |
| Fedora | `tesseract` | `tesseract gstreamer1 gstreamer1-plugins-good pipewire-gstreamer` |
| Arch | `tesseract tesseract-data-eng` | `tesseract tesseract-data-eng gst-plugins-base gst-plugins-good gst-plugin-pipewire` |

Install more Tesseract language packages if you need them, and enter their codes in the settings.

Then download and install the latest release (x86_64 or aarch64, glibc 2.39 or newer, as in Ubuntu 24.04, Debian 13 and
Fedora 40):

    curl -fL https://github.com/daniel100097/work-history/releases/latest/download/work-history-$(uname -m).tar.gz | tar xz
    ./work-history-$(uname -m)/install.sh

To build it yourself, clone the repository and run `./install.sh` there. That needs a Rust toolchain, a C compiler,
`make` and `perl`.

This installs a user service and an application menu entry. Then set a password at <http://127.0.0.1:4774/>.

**After every login the page opens again and nothing is recorded until you enter the password.** The key exists only
in memory. If you forget the password, the data is lost.

## Let an agent in

Enter the password on the page together with a number of minutes. Access ends by itself after that time, and also when
you switch it off, lock, or restart. The page shows the command to add the server to Claude Code. Other clients need
the URL `http://127.0.0.1:4774/mcp` (Streamable HTTP) and the header `Authorization: Bearer <token>`. The token stays
the same until you change it.

An agent can stay connected all the time: it always sees the tools, but every call is refused while access is off.

| Tool | Returns |
|---|---|
| `timeline` | when you were active |
| `search` | screenshots by text and/or time |
| `screenshot` | one image with its text |

Whatever the agent reads goes to the company that runs its model.

## Good to know

- GNOME shows its screen sharing symbol for a few seconds with every screenshot. Clicking it stops only that one.
- Screenshots contain whatever is visible, including passwords shown in clear text. "Stop recording and lock" pauses.
- The encryption protects the file, for example in backups or on a stolen disk. It does not protect against programs
  running as your user while it is unlocked.
- `WORK_HISTORY_PORT` changes the port. Set it for the service and for the menu entry.
- Logs: `journalctl --user -u work-history`

## Uninstall

    systemctl --user disable --now work-history
    rm ~/.local/bin/work-history ~/.config/systemd/user/work-history.service ~/.local/share/applications/work-history.desktop
    rm -r ~/.local/share/work-history   # deletes the recorded history
