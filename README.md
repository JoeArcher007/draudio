# Dr. Audiofile

A check-up for your music files, for Linux. Dr. Audiofile (`draudio` on the command line) looks deep
inside each file: it finds damaged, cut-off and silent audio, and lossy audio passed off as
lossless. It writes ReplayGain tags the way each format's specification calls for, measured with
[rsgain](https://github.com/complexlogic/rsgain), so your players actually use them. The audio
itself is never changed, except by CUE Medic, which cuts disc images into tracks, and old tags are
brought up to date on the way: ID3 becomes v2.4, and ID3v1, Lyrics3 and MusicMatch tags come off
once what they hold has moved into the real tags.

![The library on the left, and on the right one album's report, with each ReplayGain tag's old and new value](docs/screenshots/review.png)

| Lossy audio in a FLAC | A damaged file |
|---|---|
| ![A spectrogram of a FLAC made from an MP3, with a dashed line where its frequencies stop dead at 16.8 kHz](docs/screenshots/lossy.png) | ![A spectrogram with a striped gap where 21.3 seconds of audio are missing](docs/screenshots/damaged.png) |

- **Standards first**: uppercase keys, one entry per tag, and RFC 7845 `R128_*` tags for Opus.
- **TUI** (`draudio`, or `draudio FOLDER`): pick albums from an artist ▸ album tree, *Calculate*,
  review each tag's old → new value, then *Save*. It opens on your Music folder, writes through the
  same journal and proof as `scan`, and `draudio undo` takes its runs back too. `i` listens to
  albums, as `draudio inspect` does, and the review shows each file's report: damage, silence,
  lossy audio passed off as lossless. `p` shows each file's graph on the screen, as a picture in
  terminals that take Sixel or kitty's protocol (foot, kitty, Ghostty, WezTerm, Konsole, xterm) and
  in coloured blocks anywhere else, and `d` saves them beside the files. `s` changes settings, and
  `?` shows every key.
- **Every option adjustable** (target loudness, true peak, AES77, clipping protection, Opus
  mode, ...). `draudio settings` shows what's in effect and where each value comes from,
  `settings new` writes a file with every setting explained, `settings set` and `settings reset`
  change one without touching the file's comments, and `settings import-picard` copies Picard's,
  Flatpak and Snap installs included.
- **Albums by release**: an album is one MusicBrainz release, all discs, wherever they're kept.
  For a box set of albums that first came out on their own, `settings discs-apart FOLDER` (or `B`
  in the TUI) gives each disc an album gain of its own.
- **Follows the XDG Base Directory spec**: settings in `~/.config/draudio`, with system-wide ones
  in `/etc/xdg/draudio`, and run records and the undo journal in `~/.local/state/draudio`, or
  wherever `$XDG_CONFIG_HOME`, `$XDG_CONFIG_DIRS` and `$XDG_STATE_HOME` say.
- **Headless mode** (`draudio scan`) for unattended runs over a whole library.
- **Tidy files** (`force_tidy`, off by default): puts a FLAC's padding right after its tags, and
  gain tags last in other formats, even when no value needs to change, so later edits touch as
  little as possible. The audio never moves, unless `tidy_moves_audio` lets it give room to a file
  with none, and then only into a copy that has to match the original's audio byte for byte, keep
  every tag and decode as well as before.
- **Undo** (`draudio undo`): puts back every tag value a run changed, from the record each run
  keeps, and leaves alone any file changed since. An undo can be undone too.
- **Crash-proof, and safe to run twice at once**: every edit is journaled, so a crash, a kill, or a
  full disk leaves each file whole, and the next start puts back anything cut short. Two at once,
  say a scan overnight and the TUI, take turns with a file and never undo each other's work.
- Writes only files whose tags are missing or out of date.
- **Any name, any script**: file and folder names can hold any symbol, space or language, or bytes
  that aren't text at all, and the locale changes nothing that's written.
- **Audio health check** (`draudio check`): finds damaged, cut-off and silent files, and lossy audio
  or upsampling inside lossless files. It only reads.
- **Rip log check** (`draudio logs`): proves each track is still the audio that came off its CD,
  bit for bit, against the CRCs and AccurateRip checksums in the EAC, dBpoweramp, XLD, CUERipper,
  whipper or Rubyripper log beside it, in any language EAC writes, whether the track is FLAC, WAV,
  ALAC, AIFF, WavPack, Monkey's Audio or TAK. Files are matched by their audio, so renamed and retagged files
  still count, and a track from another master or a lossy copy is caught. It only reads.
- **Compare two copies** (`draudio compare A B`): says whether two copies of lossless audio hold
  the same samples, FLAC, ALAC, WAV, AIFF, WavPack, Monkey's Audio or TAK in any mix, file against
  file or a whole album against another, however each was cut into tracks. If they aren't the
  same, it finds where they differ to the sample: a read offset, tracks cut elsewhere, silence put
  between tracks, bonus tracks, a damaged stretch. A copy at another level shares no samples, so
  then it compares levels, and says what that suggests. Two lossy copies are compared packet for
  packet, with nothing decoded, so a retagged or re-cut copy of one encoding is told from a fresh
  encode. In the TUI, `C` compares the two albums selected. It only reads.
- **CUE Medic** (`draudio cue-medic`): cuts a disc image into tracks by its CUE sheet, whether the
  sheet is a `.cue` beside it in any code page, or inside the FLAC. It also heals tracks a splitter
  cut wrongly, as some cut FLAC on its own frames and doubled a block at every cut, by joining them
  back into the image their rip log's CRC proves and cutting it again, whether the log has a CRC of
  the image or of each track. Where the log has no table of contents to say where each track
  starts, one can be given with `--toc`, or found on MusicBrainz with `--musicbrainz` and checked
  with AccurateRip with `--accuraterip`, the only times Dr. Audiofile goes online. MusicBrainz is
  asked for the disc IDs of the release the tags name, then searched by the tracks' lengths, and when
  the disc that fits is another edition's, the report links the release to tag them as in Picard.
  Tracks that can't heal from themselves, as when one was damaged since, heal from the original image with `--from`, each
  keeping its name, tags and pictures, once it's found in the image where its track is. Every track
  starts on its own sample, with gaps where EAC leaves them, and is proved before it takes its
  place: the tracks join into the image, each matches the rip log's CRC and AccurateRip checksums,
  and each decodes on its own to what it was given. It's the one part of Dr. Audiofile that encodes
  audio, since a track can't start on its own sample any other way. The old audio goes to the trash,
  as a file manager would put it there, or into a `Wounded audio` folder, or away, as
  `cue_medic.replaced` says, and `draudio undo` takes it all back. Tracks are encoded at the most
  FLAC does within the format's Subset, on every core going spare, and each album cut then gets the
  whole kit, as `draudio scan` gives it: checked, measured, tagged and tidied.
- **Damaged files are your call** (`skip_damaged`): a scan leaves a damaged file's whole album alone
  until it's replaced, or leaves just the file alone and measures its album without it, or tags it
  anyway. Every one is listed, and kept in the run's record, so you know what to replace with a
  better copy.
- **Hard links are your call too** (`hard_links`): a file with more than one name, as a torrent
  client or a library manager makes, has its album left alone by default. `keep` writes it with
  every name kept on the one file, and `split` gives the name being written a file of its own, with
  the old one's inode on record so its other names can be found and linked again.
- **A file keeps who can read it**: when tags don't fit and a file has to be rebuilt, the new copy
  gets the old one's owner, group, permissions, ACL and extended attributes before it takes its
  place, or it doesn't take it. A file you can't write is read-only to Dr. Audiofile too: its album
  is left alone and listed, and the run carries on.
- **Only audio is touched**: every file is judged by what's inside it, not its name, so a picture or
  a music video with an audio file's extension is listed and left alone.
- **A close look at any file** (`draudio inspect`): everything measured about it, and with `--graphs
  FOLDER` a spectrogram that marks any audio that's missing. `draudio scan --graphs` saves one
  beside each file as it tags, as `<name>-spectrograph.png`. Settings choose their size in pixels.
  **A graph of a CD rip ends at 22 kHz, and nothing is missing above that**: digital audio can only
  hold frequencies up to half its sample rate, so a 44.1 kHz file stops at 22.05 kHz and a 96 kHz
  file at 48 kHz. Loud, bright music can run right into the top edge. What does suggest a lossy
  source is sound that stops dead below the top, with black above it.
- **Everything in one run**: `draudio scan --graphs --inspect -v PATH` checks and listens to every
  file, tags it, draws its graph beside it, and reports on it, all from one reading of the audio.

Graph titles are drawn with [GNU Unifont](https://unifoundry.com/unifont/), which is built in. See
[`assets/unifont`](assets/unifont) for where it came from and its licence.

## Made with AI

Dr. Audiofile is made with AI, and you should know that before you point it at your music. Its code,
tests and docs are written with Claude Code, Anthropic's coding tool, and its maintainer decides what
it does and how. [`CLAUDE.md`](CLAUDE.md) holds the instructions the AI works by.

So don't take its word for anything. [`docs/SPEC.md`](docs/SPEC.md) gives each rule and the reason
for it, the [tests](#testing) judge its work with other programs, `draudio check` and
`draudio scan --dry-run` change nothing, and `draudio undo` takes a run back. As with anything that
writes to your files, keep a backup.

## Status

In development. The TUI, `draudio check`, `logs`, `compare`, `inspect`, `scan`, `undo`,
`cue-medic` and `settings` work today. See [`docs/SPEC.md`](docs/SPEC.md), and [`docs/ROADMAP.md`](docs/ROADMAP.md) for what's
next.

## Install

Each release is a tarball for x86_64 or aarch64 (ARM64) Linux, with `SHA256SUMS` to check it by.
The program in it is static, so it runs on any distribution. Unpack it and run `./install.sh`:
as root it installs into `/usr/local`, and otherwise into `~/.local`, or wherever `--prefix` says,
with man pages for every command, completions for bash, zsh and fish, and an entry in your desktop's
menu.
`./install.sh --uninstall` takes away exactly what it put in.

Dr. Audiofile runs three programs, which have to be the newest releases or newer:
[rsgain](https://github.com/complexlogic/rsgain) 3.8, [flac](https://xiph.org/flac/) 1.5.0 and
[FFmpeg](https://ffmpeg.org/) 9.0. Fedora 45, Debian sid and Alpine edge package all three. Arch
and openSUSE Tumbleweed package flac and FFmpeg, and rsgain is in the AUR and openSUSE's
`multimedia:apps`. Debian 13 and Ubuntu 26.04 have older rsgain and FFmpeg, which Dr. Audiofile
won't use. `draudio settings` says which copies it finds, and whether they'll do. CUE Medic also needs
[curl](https://curl.se/), but only when you ask it to look a disc up with `--musicbrainz` or
`--accuraterip`.

To build it yourself, with Rust 1.91 or newer:

```sh
git clone https://github.com/JoeArcher007/draudio
cd draudio
cargo install --path .
```

Or run `packaging/release.py` on x86_64 for everything a release has, built in containers with podman:
the tarballs, and for each a Flatpak that brings its own rsgain, flac and FFmpeg, for systems whose
copies are too old. Install one with `flatpak install --user FILE`, and run it with `flatpak run
ca.ngwnn.DrAudiofile`. `--no-flatpak` makes the tarballs alone.

## Testing

`cargo test` runs the unit tests, and needs nothing but Rust: no music, and none of the programs
Dr. Audiofile runs.

Everything else is tested on real music, which isn't part of the project. Bring a test folder of
your own, laid out as [`docs/SPEC.md`](docs/SPEC.md) §8 describes, with a `draudio-tests.toml` at
its top that says which of its albums each check uses
([`tests/oracle/draudio-tests.example.toml`](tests/oracle/draudio-tests.example.toml) explains
each one). Then the battery runs every check there is, one after another, on copies:

```sh
tests/oracle/battery.py ~/test-music "$PWD/target/battery"
```

That's clippy, the unit tests, the real-file tests in `tests/`, and each script in `tests/oracle/`,
which judge Dr. Audiofile's work with other readers, such as FFmpeg and mutagen, and kill it at
every awkward moment. Nothing writes to the test folder, and at the end the battery proves that it,
your settings, and your state are as they were. The work folder has to be empty, or one the battery
made, since what's in it is deleted. It needs Python 3.11 or newer with mutagen, and rsgain, flac,
FFmpeg, `mac`, `wavpack`, curl and tmux:
[`tests/distros/fedora-45.Containerfile`](tests/distros/fedora-45.Containerfile) lists the packages.
Real terminals are tested too where GNOME Shell, foot and Ghostty are installed, unless
`--no-terminals` leaves them out. A real-file test can run on its own, such as
`DRAUDIO_TESTDATA=~/test-music cargo test --release --test real_music -- --ignored`.

`tests/distros/run.py` tests a release on seven distributions, in containers with podman.

## Licence

Dr. Audiofile is under the [Zero-Clause BSD licence](LICENSE) (`0BSD`): anyone may use, copy, change
and share it, for any purpose, with no conditions. GNU Unifont, which is built in, keeps its own
licence, the SIL Open Font License 1.1 ([`assets/unifont`](assets/unifont)), and the Rust crates
it's built from keep theirs, all of them permissive: MIT, Apache-2.0, BSD-3-Clause, Zlib,
Unicode-3.0 and the Unlicense.
