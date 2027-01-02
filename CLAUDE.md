# Dr. Audiofile

A Linux TUI (Rust) that checks music files and writes ReplayGain tags by each file format's
specification, with a headless mode for unattended runs. Its command is `draudio`. **Read
`docs/SPEC.md` before changing behaviour.** It is the contract, and its opening section ranks the
sources every rule comes from.

**The project is public.** Nothing about anyone's setup, machines, accounts, library or music goes
in it: not in code, comments, tests, docs or commit messages. That belongs in notes of your own,
outside the project. A test that needs real files takes them from its arguments or an environment
variable, and something learned from a real library goes in as what it shows ("a frame-copying
splitter doubles a block at each cut"), not where it was found. Fixtures take made-up artists and
titles, like `Paper Lanterns`. The docs give each rule and its reason, never who asked for it or
when.

## What it is

- **What it's for**: a Swiss Army knife for music files. Open them up, look deep, honour the RFCs,
  and leave every file better than it was found. Popular formats matter; niche ones don't need the
  same depth. It's built for users all over the world, not for one setup, so it writes wherever
  it's pointed, network shares included.
- **Standards first.** Tags that players pick up, as close to an RFC as possible, while staying safe
  and fast. Picard is prior art, not a rule.
- **`draudio check`** is read-only: each file's structure and checksums, then a full decode, `flac`
  for FLAC and FFmpeg for the rest, with MP3s compared with the CRC in their LAME tag too. The
  report says how much each pass proves (§9). Every new writer brings a check for its format.
- **A writer for every format**: FLAC, MP3/MP2, M4A/MP4, WAV/AIFF, Ogg (Vorbis, Opus, Speex, FLAC)
  and APEv2 (WavPack, Monkey's Audio, Musepack, TAK). `tags::apply` picks by extension.
- **`draudio scan`**, with or without `--dry-run`: each album is measured in full before its first
  write, each file is cleaned and written in one edit, and each write proves itself by passing the
  audio check again, or it's undone and the run stops (§6). Each writer's `plan` is the first step
  of its `apply`, so a dry run can't disagree with a real run. Every real run keeps a record in
  `$XDG_STATE_HOME/draudio/runs`, which `--resume` and **`draudio undo`** use. `scan` and the TUI
  run `Journal::recover` at startup, through `ready_journal`.
- **`force_tidy`** lays a file out as a size-changing edit would, even if its tags are right, and
  **`tidy_moves_audio`** lets it copy a file with no room to make some. Every copy that moves audio
  is checked before the swap by `proved_copy`, which shares no parsing with the writer (§3).
- **`draudio logs`** proves tracks against the CRCs and AccurateRip checksums in EAC, dBpoweramp
  and XLD logs (`src/riplog/`, §9). Files are matched by their audio, never by name. EAC is read
  by its layout, since its logs come in the ripper's language.
- **CUE Medic** (`draudio cue-medic`, `src/medic/`, §10) cuts disc images by their CUE sheets and
  heals bad splits, proving every track before a journaled swap, and writes a heal report beside
  them. It's the one exception to never re-encoding.
- **Listening** (`check`, `scan`, `inspect`, §9): silence, the marks of a lossy encoder and
  upsampling, from FFmpeg's decoded audio with `rustfft`, and spectrograms saved as
  `<name>-spectrograph.png`. The proof of a write doesn't listen.
- **The TUI** (`src/tui/`, §7) runs `scan::prepare` for *Calculate* and `scan::commit` for *Save*,
  the same halves as `scan`, so the review is exactly what's written. Its settings screen shares
  `change_setting` and the rest with the command line through a `Note` callback, since anything
  printed would scribble over the screen. Inspect's wording comes from `inspect_report` in
  `main.rs`, so the TUI and `draudio inspect` can't drift apart. Graphs are shown as Sixel,
  kitty's protocol or half blocks: the terminal is asked once, in `graphics::detect`, before
  anything reads keys, and a picture is sent after each frame over cells marked
  `CellDiffOption::Skip`.
- **`draudio settings`** (§1), and everything else kept, follows the XDG Base Directory spec
  through `src/xdg.rs`, with new folders 0700. An edit changes one line and is read back, and the
  file is put back if the settings then don't load.
- **Releases** (§11): a static program for x86_64 and aarch64, each in a tarball and a Flatpak, built
  by `packaging/release.py`. `tests/oracle/flatpak_check.py` checks the Flatpaks.

## Working on it

- **The battery**: `tests/oracle/battery.py TESTDATA WORK` runs clippy, the unit and real-file
  tests and every oracle script on local copies, then proves the test data and the settings and
  state were never touched. Run it after any change to writing, the journal, the walk or the TUI's
  Save, and after any system upgrade before trusting a run. `safety_check.py` is its core.
- **Real files come from variables**: `DRAUDIO_TESTDATA`, the test data folder, which isn't part of
  the project (the battery sets it from TESTDATA); `DRAUDIO_RSGAIN`, or else `rsgain` on `$PATH`;
  `DRAUDIO_RIPLOGS`, a folder of real rip logs; and `DRAUDIO_BIN`, to test another build, such as a
  release. The test data's `draudio-tests.toml` names the albums each oracle script uses
  (`docs/SPEC.md` §8). `DRAUDIO_FORCE_TIDY=1` and `DRAUDIO_TIDY_MOVES_AUDIO=1` turn those settings
  on: run the id3, mp4, format and real-music checks with them after any change to tidying.
- **Never write to a real library to test anything, and never point a WORK argument at real
  data.** The oracle scripts refuse a WORK that isn't empty or made by them, but read a script's
  usage before running it. Work on copies (`cp --reflink`). Test with the XDG variables pointed at
  scratch folders, never the real `~/.config`, and give ad-hoc drivers absolute WORK paths under
  `target/`, or relative XDG paths fall back to the real ones. Never test a guard by running a
  write at the thing it guards.
- **Stop stray processes by PID.** `pkill -f` and `pgrep -f` match the shell running them when the
  pattern is in its own command line.
- **Any name has to work** (§6): any symbol, space or script, or bytes that aren't text. Run
  `tests/oracle/names_check.py WORK` after any change to names, paths or output. In `main.rs`,
  print with `say!` and `complain!`: clippy refuses `println!`, which would let a name reach the
  terminal raw. Show a path with `text::shown`, and in the TUI with `path_text`. Never write a
  `U+FFFD` into a tag: text that doesn't decode stays as its bytes.
- **No boxes anywhere** (§7): nothing the app outputs may show a placeholder box. GNU Unifont is
  built in from `assets/unifont`, and `font.rs` takes its own boxes out as it's read in.
- **Graphs**: any change to `graph.rs` has to keep saved graphs byte for byte. Compare
  `inspect --graphs` output from before and after, at the default size and over 1,112 tall, where
  the FFT has to grow. The listening thresholds came from known fakes and AccurateRip-proven
  tracks, so check any change with `tests/oracle/sound_check.py` and on real rips.
- **The TUI's tests**: ratatui's `TestBackend` in its unit tests, `tests/oracle/tui_check.py` (keys
  in a tmux server of its own, `tmux -L`, never the user's, with `DRAUDIO_GRAPHICS=blocks`), and
  `tests/oracle/terminal_check.py` for real foot and Ghostty on a headless GNOME Shell under
  `dbus-run-session`, which never reaches the desktop. The session, and all its bus starts, get a
  runtime folder and XDG folders in WORK: in the desktop's runtime folder, its document portal and
  gvfs took the desktop's own mounts with them, and every Flatpak failed to start until the
  desktop's portal was restarted. Each run checks that the desktop's mounts survive it. It records
  what draudio sends through a pty relay of its own and decodes Sixel itself; Sixel matches the
  PNG to within 2 in each channel.
- **Tag writing**: any change needs the round-trip tests and the reader check (§8) passing for
  every format. Every ID3 tag written is v2.4: old ones are upgraded, and ID3v1, Lyrics3 and
  MusicMatch blocks come off once what only they hold has moved. `TXXX` frames use the v2.4
  audio-changed flag `$20 $00`: `$40` made TagLib delete the frame (§3).
- **Efficiency is a goal.** Edits touch as few bytes as each format allows; FLAC padding moves
  right after the tags. Never re-encode audio, except in CUE Medic.
- **Licences**: Dr. Audiofile is 0BSD, and every crate built in has to be permissive. Check with
  `cargo tree -e normal --target x86_64-unknown-linux-musl --format '{p} {l}'` whenever a crate is
  added; a release's notices come from cargo-about, and a licence missing from
  `packaging/about.toml` stops the build.
- **Releases**: never hand out `target/release/draudio`, which needs the build machine's glibc (a
  Fedora 45 build needs 2.43 and won't start on Debian 13). musl 1.2.5 has no `renameat2`, so
  `medic::swap::rename_new` makes the system call, and its maths moves about 1 graph pixel in
  40,000, so compare graphs only with the same build. **rsgain 3.8, flac 1.5.0 and FFmpeg 9.0 are
  the oldest that will do**, the newest releases there are, in `src/tools.rs`: move them up when a
  newer release passes the battery. `tests/distros/run.py` tests a release on seven systems in
  containers; when a system fails, look at the tests' own tools first. Building from source takes
  Rust 1.91 (`rust-version`). **The version** is the release commit's time in UTC,
  `yyyy.m.dhhmm`, and reads the same everywhere, its tag being `v` and the version:
  `packaging/stamp.py` makes that commit and tag, only when asked for a release. The application ID,
  `ca.ngwnn.DrAudiofile`, can't change once it's out. The icon keeps to `assets/icon/README.md`, and
  `tests/oracle/packaging_check.py WORK` checks all of this.
- **The ReplayGain spec** is now the "Revised ReplayGain specification", a proposal marked under
  construction, and its site blocks automated access: look at it again before a release.
- Commit or push only when asked.

## Decisions already made

- **Keep calling rsgain.** Don't measure loudness in Rust. It's a solid ReplayGain 2.0
  implementation, and different decoders give slightly different peaks.
- **All options adjustable, defaults strictly standard**, plus "import from Picard.ini" as a
  convenience: `REPLAYGAIN_*` tags default to -18 LUFS, and Opus has its own settings section
  defaulting to RFC 7845 (R128 tags only, -23 LUFS, no clipping protection). Don't hard-code
  either.
- **Cleaning and writing are one edit per file**, not two passes, so a crash can't leave a file
  cleaned but not written. The report still lists them apart.
- **`MP3GAIN_UNDO` stays**: it's the only record of an edit to the audio itself. `RGAD` and `RVA2`
  named `track` or `album` come off, because Rockbox prefers `RVA2` to `TXXX` in ID3v2.4.
- **AES77 is an option, off by default**: ReplayGain defines album gain over all tracks
  concatenated. True peak and the reference tag stay off for the same kind of reason.
- **Clipping protection defaults to `positive` at 0 dB**, the same as rsgain's easy mode. It isn't
  the strict reading, since ReplayGain leaves preventing clipping to the player, so don't call it
  standard.
- **`skip_damaged` defaults to `album`**: an album with a damaged file is left alone rather than
  tagged without every track counted.
- **TUI flow**: select albums → Calculate → review old/new → Save. Headless `draudio scan` for
  overnight runs.
- **Formats for v1**: FLAC, MP3/MP2, M4A/MP4, Ogg Vorbis/Opus/Speex, WAV, AIFF, APEv2 family. WMA
  is out of scope.
- **Hand-written tag writers, one small module per container.** Decided by test: `lofty`, `id3`,
  `metaflac` and `mp4ameta` each failed the byte-level fidelity check (§3).
- **In-place edits go through the undo journal.** Most real FLACs have a picture between the tags
  and the padding, so an edit shifts hundreds of KiB, where a whole-file rewrite would cost far
  more across a library.
- **TUI stack**: `ratatui` 0.30 with its bundled `crossterm`, `clap`, `serde`/`toml`.
