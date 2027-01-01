# wheelsync

[![CI](https://github.com/allesgeklaut/wheelsync/actions/workflows/ci.yml/badge.svg)](https://github.com/allesgeklaut/wheelsync/actions/workflows/ci.yml)

Copies a [Navidrome](https://www.navidrome.org) library to a click-wheel iPod over your local network, on Linux. It can reach the server directly or through an SSH tunnel.

It also syncs podcasts with [Audiobookshelf](https://www.audiobookshelf.org) and single-file audiobooks with [Storyteller](https://storyteller.sh/), including listening positions.

![The first screen of wheelsync, with a drawing of a click-wheel player, what is ready to copy and the new songs by album](docs/screenshot.png)

*Demo data: `cargo run --example tui_demo`*

## Before you use it

- **Early and little tested.** It has been used with a single iPod Video 5.5G, on Pop!_OS 24.04. The iPod Video 5G should work but is untested. Other models are not supported yet.
- **Back up your iPod first** if it holds anything you have nowhere else. wheelsync changes the iPod's database and can delete files.
- **Largely written with AI.** Most of the code and its review were done by Claude, directed and tried out by a person. No one else has audited it.
- **Hobby project.** Bug reports are welcome, but no support is promised.

## Install

**Ready-made**, for 64-bit PCs with Ubuntu 24.04, Pop!_OS 24.04 or similar. You also need `ssh` and `udisksctl`, which are usually there.

```bash
sudo apt install libgpod4t64 ffmpeg
```

Then download the `.tar.gz` from [Releases](https://github.com/allesgeklaut/wheelsync/releases), unpack it and put `wheelsync` somewhere in your `PATH`, such as `~/.local/bin`. The file is built by GitHub from this source, and you can check that with the GitHub CLI:

```bash
gh attestation verify wheelsync-*.tar.gz --repo allesgeklaut/wheelsync
```

**From source**, on Debian, Ubuntu and Pop!_OS:

```bash
sudo apt install rustup libgpod-dev ffmpeg
rustup default stable
cargo install --locked --git https://github.com/allesgeklaut/wheelsync
```

## Use

```bash
wheelsync init      # write an example config, then edit it
wheelsync plan      # show what would be copied; changes nothing
wheelsync sync      # copy missing songs
wheelsync           # open the terminal interface
wheelsync podcasts  # podcasts and listening positions, see below
wheelsync eject     # before you unplug the iPod
```

Try a few songs first: `wheelsync sync --limit 5`.

## Terminal interface

Run `wheelsync` with nothing after it. The first screen says what is waiting and Enter syncs it: selected audiobooks and bookmarks, podcasts, new songs, then missing covers. The key bar at the bottom shows what works right now, and `?` explains the rest.

| Screen | What it is for |
| --- | --- |
| Sync | Copy everything that is new. ↓ looks through the new songs. |
| Podcasts | Press `p` to choose shows. The preview lists listening positions, new episodes and episodes leaving. Enter on the preview syncs only podcasts. |
| Books | Choose Storyteller audiobooks and preview transfers and bookmark changes. Enter after saving syncs only books. |
| iPod | Switch between songs and audiobooks (`b`), search (`/`), mark (Space) and remove (`d`). |
| History | What happened since the program started. |

Switch screens with the number keys, Tab or the mouse. `c` stops a sync and keeps what was copied, `r` checks again, `e` ejects, `q` quits. Podcasts and Books appear when their servers are configured.

**Choose what to sync.** In Books or the Podcasts show picker, use ↑/↓ and Space
or click a row. `a` selects all, `u` selects none. Enter saves changes to
`iPod_Control/wheelsync/selections.json` on this iPod and refreshes the preview.
Esc discards changes. Saving the selection never starts a transfer. Unchecking
a book pauses transfers and bookmark updates. Books stay until you remove them
manually. Unchecking a show schedules its wheelsync episodes for removal from
the iPod on the next podcast sync, including partly heard episodes. Check the
preview before syncing. Wheelsync tries to sync listening progress first. If
it cannot confirm a bookmark, it still removes the deselected episode and warns
you in the summary and History. Removal itself never clears server progress.
Episodes of selected shows stay for retry if a progress update fails.
If Audiobookshelf refuses a login during progress updates, only explicitly
deselected episodes can be removed. Any warnings about completed removals
remain in the report. If an audiobook fails during a full sync, wheelsync
skips the podcast step so you can review your bookmark choices again.

**Choosing a listening position for one sync**

On Books, highlight a selected book already synced by wheelsync and press `b`.
On Podcasts, press `b` to see unfinished episodes with different positions,
move with ↑/↓, then press `b` on an episode. Enter or Esc returns to the preview.

`b` cycles through **Auto** (the usual rules), **iPod ↑** (send the iPod
position to the server), and **Server ↓** (copy the server position to the
iPod). Either choice can rewind. Missing positions are skipped. A ⚠ marks
items where both sides changed. Books wait for your decision; podcasts show
the automatic direction unless you override it.

Changing the source only updates the preview. Sync to apply it. Overrides
clear after a sync attempt for that media type, on refresh (`r`), or on exit.

Without `[audiobookshelf]` nothing about podcasts appears. With it, a problem on one side does not hold up the other: if Audiobookshelf is down or you skip its password, the music is still copied, and the other way round.

## What it does to your iPod

- It only adds songs. Removing songs that are not on the server needs `sync --delete`, or a choice in the interface, and is confirmed first.
- It repairs what is broken: a song whose file is missing or cut short is copied again, keeping its rating, play count and playlists, and a song without a cover gets one.
- Before writing, it copies the song database to `iTunesDB.wheelsync-backup` next to the original. This does not back up the music itself.
- Files the iPod cannot play, such as FLAC or 24-bit audio, are converted.

## Podcasts

wheelsync copies episodes from [Audiobookshelf](https://www.audiobookshelf.org) to the iPod's Podcasts menu, and carries your listening position both ways.

Add a section to the config file. The server is reached the same way as the music server (through the same SSH tunnel, or directly), and the music server does not have to be running.

```toml
[audiobookshelf]
port = 13378
# host = "127.0.0.1"    # default: the [server] host
username = "alice"      # leave out to use an API key instead of a password
# episodes = 5          # newest unfinished episodes per podcast
# podcasts = ["Title"]  # default: all
```

With a password, the Audiobookshelf user needs the "Can Download" permission (in Audiobookshelf: Settings, Users, the user).

Episodes that other programs put on the iPod are left alone. The Podcasts screen lists them, and `d` there removes them after asking.

The config's `podcasts` list is the default until you save a selection. The saved
list also applies to `wheelsync podcasts`. Newly added shows then start unchecked.
Only changing a show from checked to unchecked schedules removal. Saving another
change leaves already unchecked shows alone, including shows missing from older
selection files. An earlier explicit deselection still applies if the show
disappears from the catalog.

In the terminal interface the Podcasts screen shows what would happen, and Enter there does it. Enter on the Sync screen does it too, before the music. It does not ask about finished episodes leaving the iPod, but says how many beforehand. On the command line:

```bash
wheelsync podcasts --dry-run    # show what would happen; changes nothing
wheelsync podcasts --limit 1    # copy one episode, remove none
wheelsync podcasts              # the whole thing, after asking
```

Run it after you have listened, before you listen somewhere else.

**What goes onto the iPod**

- The newest unfinished episodes of each selected podcast, 5 unless you say otherwise. While the show is selected, an episode you have begun stays until it is finished, even when newer ones arrive.
- Finished episodes are removed from the iPod, as are ones you have not begun once newer ones push them out, and ones deleted on the server.
- Files the iPod cannot play (Opus, Ogg, FLAC and so on) are converted to AAC 128 kbit/s. Hours of audio take minutes to convert.
- If the iPod is full, you are told. Nothing unfinished is removed to make room.

**Listening positions**

- An episode counts as finished when you play it to its end (less than 10 seconds left is enough).
- If you listened both on the iPod and elsewhere since the last sync, the most recent listening wins. For this the iPod's clock and time zone have to be right: set the time zone to the computer's, and mind the iPod's daylight saving setting. If the iPod's time cannot be believed, the position that is further wins.
- Finished on the server stays finished. Restarting an episode from the very beginning is not carried over, in either direction.

wheelsync keeps notes in `iPod_Control/wheelsync/podcasts.json` on the iPod, so any computer can sync it. It only touches the episodes it added itself; podcasts from other programs are left alone, and the music commands (including `sync --delete` and `--fresh`) never touch podcasts.

## Storyteller audiobooks (experimental)

To check a Storyteller login, add this to your config, using your own port and username:

```toml
[storyteller]
port = 8001
username = "alice"
```

Run `wheelsync storyteller-login --remember` to verify the password and store it in
the system keyring. It uses the music server's SSH settings and defaults to its
host. You can override `host` in `[storyteller]`. Use SSH or direct HTTPS to protect your password.
This command does not touch the iPod or change listening progress.

```bash
wheelsync books                             # list titles
wheelsync books --title "My book" --dry-run # preview changes
wheelsync books --title "My book"           # copy or sync after confirmation
```

The Books tab initially selects books already copied through wheelsync. Choose
new titles there or use `wheelsync books --title` for a single book regardless
of the selection. The first sync copies the file to the Audiobooks menu with its
current bookmark. A matching title added by another program is left alone to
protect its existing bookmark. Later syncs move
the bookmark in either direction. If both sides changed, Auto leaves both
positions alone until you choose a source. It never removes finished books. A cleared iPod
bookmark (zero) does not reset the server or mark the book finished.
A real Storyteller position of `0:00:00` can be chosen to rewind to the start.
Cancelling stops a download after the current read or interrupts conversion.
If copying the book to the iPod has started, wheelsync finishes the copy and
database write before stopping.

Use a single audio file such as an M4B. For aligned read-aloud books, wheelsync
uses Storyteller's chapter times and sentence alignment. Resuming in Storyteller
can repeat the start of the sentence. A gap without aligned text can prevent
an upload. The displayed reading percentage may differ from the audio percentage.
To remove books
manually, open the iPod screen and press `b`. Select a book or mark several with
Space, then press `d` and confirm. This removes the iPod copies and their local
bookmarks only. Sync any listening progress you want to keep first. This list
includes audiobooks added by other programs. Press `b` again to return to songs.

## Passwords

- The config file never contains passwords.
- You are asked each time, unless you choose to store them in the system keyring (`--remember`, or the checkbox in the interface). This includes the Audiobookshelf password or API key. `wheelsync forget-passwords` deletes them.
- An SSH key is safer than a stored SSH password. On the command line, without `--remember`, `ssh` asks for its password itself and wheelsync never sees it.
- A direct connection with `https = false` is not encrypted. Use the SSH tunnel or HTTPS if you do not trust the network.

## License

MIT. It links to [libgpod](https://sourceforge.net/projects/gtkpod/), which is LGPL.
