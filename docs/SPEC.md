# Dr. Audiofile specification

Dr. Audiofile analyzes music with rsgain and writes ReplayGain tags the way each file format's
own specification calls for, so that players read them correctly. It changes nothing else in the
file. Its command is `draudio`.

Dr. Audiofile is an application in its own right. MusicBrainz Picard's ReplayGain 2.0 plugin is
useful prior art, not a contract.

## Sources of truth

There is no RFC for ReplayGain itself, so the rules come from several places. When they
disagree, the order is:

1. **Published specifications**, where one exists (table below).
2. **What real readers do.** Tags only matter if players pick them up.
   `tests/oracle/format_check.py` asks FFmpeg and GStreamer what they read.
3. **rsgain's conventions**, for what no specification covers. It implements ReplayGain 2.0.
4. **Prior art.** Picard and its ReplayGain plugin hold hard-won fidelity edge cases, but don't
   decide what the right tag is.

| Topic | Specification | What it says |
|---|---|---|
| Opus | [RFC 7845] §5.2 | `R128_TRACK_GAIN`, `R128_ALBUM_GAIN`: integer -32768..32767 in Q7.8 dB, relative to the header output gain, on the EBU R128 reference. At most one of each. `REPLAYGAIN_*` tags SHOULD NOT be present. |
| FLAC | [RFC 9639] §8.3, §8.6 | Field names are compared case-insensitively. Padding is there so metadata can change without moving the audio. Says nothing about ReplayGain. |
| Ogg Vorbis, Speex | [Vorbis comment] | Field names are case-insensitive. |
| MP3, MP2 | [ID3v2.4], ID3v2.3 | User text goes in `TXXX`, at most one frame per description. |
| APEv2 | [APEv2] | Keys that differ only in case are forbidden. Readers should ignore case. The tag sits before any ID3v1 tag. |
| MP4 | None public | iTunes freeform atoms are the de facto standard. |
| WAV, AIFF | None | An ID3v2 chunk is the de facto standard. |
| ReplayGain | [Revised ReplayGain specification] | Reference level -18 LUFS, four tags, value formats, album gain measured with all tracks concatenated, peak as the maximum sample value. |

The ReplayGain page is the nearest thing to a standard, but it's a proposal marked "Under
Construction". It was revised in January 2026 and no longer uses the name "ReplayGain 2.0" ([forum
thread]). This spec was checked against revision 38812, from a saved copy, since the site refuses
automated access. Its tag names and value formats match rsgain's. Two details below deliberately
differ from its text: the MP4 storage box and the ID3v2.4 frame flag (§3).

[RFC 7845]: https://www.rfc-editor.org/rfc/rfc7845
[RFC 9639]: https://www.rfc-editor.org/rfc/rfc9639
[Vorbis comment]: https://xiph.org/vorbis/doc/v-comment.html
[ID3v2.4]: https://id3.org/id3v2.4.0-frames
[APEv2]: https://mutagen-specs.readthedocs.io/en/latest/apev2/apev2.html
[Revised ReplayGain specification]: https://wiki.hydrogenaudio.org/index.php?title=Revised_ReplayGain_specification
[forum thread]: https://hydrogenaudio.org/index.php/topic,129032.0.html

## 1. Settings

Every option is user-adjustable, and the defaults are the strict standard. The settings screen
groups them as below, with a "Restore standard defaults" action.

**All formats**

| Option | Default | rsgain flag | Notes |
|---|---|---|---|
| rsgain command | `rsgain` | - | `rsgain` means the newest copy found on `$PATH`, in `~/.local/bin`, or in a folder named `rsgain*` in `/opt` or `~/programs`, falling back to `$PATH`. Anything else, such as a full path, is used as given. Show its version. 3.8 or newer (below) |
| Write album tags | on | `-a` | |
| AES77 album loudness | off | `-e` | album loudness = loudest track. ReplayGain measures all tracks concatenated, so turning this on departs from it |
| True peak | off | `-t` | ReplayGain's text says maximum sample value. Its forum thread hasn't settled this, so it stays an option |
| Preserve file timestamps | off | - | a new mtime is what tells backups and media servers the file changed |
| Check audio health | on | - | reads each file a second time, and decodes it (§9) |
| Skip damaged files (`skip_damaged`) | album | - | album / file / nothing: what a run leaves alone when a file's audio is damaged (§9). Needs the health check. No standard covers damage, so the default leaves the album for a re-rip rather than give it tags that don't count every track |
| Discs apart (`discs_apart`) | none | - | MusicBrainz release IDs whose discs are each an album of their own, for box sets of albums that first came out apart (§4). Nothing is listed by default, since an album is one release, all discs |
| Hard links (`hard_links`) | leave | - | leave / keep / split: what a run does with a file that has more than one name (§6). The default is the cautious one: whatever made the other names, such as a torrent client, may need the old file exactly as it is |
| Prove writes | on | - | checks each changed file again after writing it, which reads and decodes it once more (§6) |
| Tidy by moving audio (`tidy_moves_audio`) | off | - | lets force tidy copy a file to give it room: 4 KiB of padding for a FLAC with none, room after the comments for Ogg Vorbis and Opus. Refused unless check_health and prove_writes are on (§3) |
| Force tidy (`force_tidy`) | off | - | lays out a file the way an edit would leave it even if its tags are right: padding right after the tags in FLAC, gain tags last elsewhere (§3). The user asked for it, and turns it on |
| `flac` command | `flac` | - | path or name on `$PATH`, for decoding FLACs in the health check. 1.5.0 or newer (below) |
| `ffmpeg` command | `ffmpeg` | - | path or name on `$PATH`, for decoding everything else in the health check. 9.0 or newer (below) |
| Parallel jobs | number of CPUs | - | |

**`REPLAYGAIN_*` tags**

| Option | Default | rsgain flag | Notes |
|---|---|---|---|
| Target loudness (LUFS) | -18 | `-l N` | ReplayGain's only reference, so any other value departs from it; whole numbers, -30..-5 |
| Clipping protection | positive gain only | `-c n\|p\|a` | disabled / positive only / always. The same as rsgain's easy mode, since a quiet track can be turned up at the amplifier but clipping can't be undone. ReplayGain leaves preventing clipping to the player, which has the peak tag, so `disabled` is the strict reading. On the test data it lowers 4 of 399 tracks, by 1.1 to 3.8 dB, and no album |
| Max peak (dB) | 0 | `-m N` | -5..0, decimals allowed |
| Write reference loudness tag | off | - | `REPLAYGAIN_REFERENCE_LOUDNESS`. The ReplayGain page calls it harmful, since there is only one reference |

**Opus**

| Option | Default | rsgain flag | Notes |
|---|---|---|---|
| Tag format | R128 tags | - | R128 tags / standard tags / both. RFC 7845 asks for R128 only. |
| R128 target loudness (LUFS) | -23 | `-l N` | the EBU R128 reference RFC 7845 requires; whole numbers, -30..-5 |
| R128 clipping protection | disabled | `-c n\|p\|a` | RFC 7845 needs the true gain (§2) |
| R128 max peak (dB) | 0 | `-m N` | -5..0, decimals allowed |

`REPLAYGAIN_*` tags in an Opus file (standard or both) use the `REPLAYGAIN_*` group, so they
match every other file.

**Graphs**

| Option | Default | Notes |
|---|---|---|
| Width in pixels (`graphs.width`) | 1920 | the whole picture, margins included; 640..16384. Wider shows shorter moments |
| Height in pixels (`graphs.height`) | 1080 | the whole picture, margins included; 240..16384. Taller shows closer frequencies |

Config files are checked on load, so a mistake is an error rather than a surprise, naming the file
and the line. An unknown setting is refused, because a misspelled one would otherwise quietly use
its default. A target must be a whole number, because rsgain silently drops a fraction: `-18.5`
gives the same result as `-18`.

**Why the two targets differ.** -23 LUFS is what RFC 7845 requires of Opus's `R128_*` tags, and
it governs nothing else. Players treat `REPLAYGAIN_*` as ReplayGain 2.0's -18 reference:
mpv adds 5 dB to R128 values on that assumption, so `REPLAYGAIN_*` tags written at -23 would sit
5 dB below Opus files. It would gain nothing either. Across the 66 test tracks, -18 and -23 level
every track equally and neither ever hits clipping protection, so -23 is only 5 dB quieter.

**Import from Picard** is a convenience for people moving over. It reads the first Picard.ini
it finds: the desktop's `$XDG_CONFIG_HOME/MusicBrainz/Picard.ini`, since Picard's Qt follows XDG, then
Flatpak's `~/.var/app/org.musicbrainz.Picard/config/MusicBrainz/Picard.ini`, then Snap's
`~/snap/picard/current/.config/MusicBrainz/Picard.ini`, and says if it saw more than one. The
file is Qt INI: Picard 3 keeps the plugin's options in
`[plugin.74807b76-c451-419f-bbd4-42a78e2444a6]`, Picard 2 kept them in `[setting]`, with
`clip_mode` as an index (0=n, 1=p, 2=a). Values: `true`/`false`, numbers, `clip_mode=p`,
`opus_mode=0|1|2`. `preserve_timestamps` is Picard's own, in `[setting]`. Only what the file holds
is imported, and only what differs from the settings in effect is written, each change listed as
old -> new. Imported values replace the defaults, including any that step away from a
specification. The plugin has one target, so `opus_m23=true` means an R128 target of -23 and
`false` means the main target. It has no separate Opus clipping option, so that stays disabled.
A file with none of the plugin's options is refused, since there's nothing to import.

### Where settings live

Everything Dr. Audiofile keeps follows the [XDG Base Directory Specification] 0.8.

- **Settings** come from `$XDG_CONFIG_HOME/draudio/config.toml` (`~/.config/draudio/config.toml`),
  then the same path in each folder of `$XDG_CONFIG_DIRS` (`/etc/xdg`), which is where settings
  for everyone on a computer go. The first is the most important, and they're taken one setting at
  a time: a file sets only what it names, and what it leaves out comes from the next file down,
  then the defaults. `--config FILE`, which every command takes, uses that file alone, and it has
  to exist.
- **Run records and the undo journal** are state, so they go in `$XDG_STATE_HOME/draudio`
  (`~/.local/state/draudio`). Nothing goes in a cache or data folder.
- A variable that's unset, empty or a relative path means its default, as the spec says. A file
  that isn't there is passed over, and so is one that can't be opened, with a warning. One that
  opens but is wrong is an error, so a mistake never quietly becomes a default.
- Every folder Dr. Audiofile makes is open to its owner only (0700), as the spec asks, and one
  that's already there keeps its permissions. The journal holds pieces of the music, and the records
  hold every name in the library.
- `~/.local/bin`, where the spec puts a user's own programs, is searched for rsgain even when it
  isn't on `$PATH`, as in a job run by cron or systemd.

`draudio settings` shows the settings in effect as TOML, which file each one comes from, and which
rsgain, flac and FFmpeg would run. Its subcommands change the user's own file, or the `--config`
one:

| Command | What it does |
|---|---|
| `settings new` | Writes a file with every setting explained, each at its default and commented out, so a later version's defaults still reach it. Never replaces a file |
| `settings set NAME VALUE` | Sets one, like `clip_mode disabled` or `opus.mode both`, making the file first if there isn't one |
| `settings reset NAME` | Comments it out again, so its default applies, or a system-wide file's value |
| `settings import-picard [INI]` | Copies Picard's settings, as above |
| `settings discs-apart PATH...` | Adds the releases of the audio files in PATH to `discs_apart`, by the release IDs in their tags (§4) |
| `settings discs-together PATH...` | Takes them out again |

An edit changes only the line that holds the setting: one that's commented out loses its `#`, and a
reset puts it back, so a set and a reset give the file back byte for byte, comments and all, and a
comment after a value stays. A setting with no line goes after the last one in its table. Each
edit is read back to prove that only that setting changed, and it's refused if it can't be, such as
in a file that writes `opus.mode = "both"` as a dotted key. A value out of range is refused with
the reason. The new file is written beside the old one and renamed into place, so a crash leaves
one or the other. A settings file that's a symbolic link, as dotfile managers make, stays one, and
the file it points to is replaced. The file keeps its permissions. TOML is UTF-8, so a command
whose path isn't valid UTF-8 can't be named in a settings file; a link to it with a plain name can.

[XDG Base Directory Specification]: https://specifications.freedesktop.org/basedir/latest/

### The programs it runs

| Program | Oldest that will do | What for |
|---|---|---|
| rsgain | 3.8 | measuring loudness: `scan`, the TUI's *Calculate*, and the scan after a heal |
| flac | 1.5.0 | decoding FLACs to check them and prove writes, comparing them with rip logs, and CUE Medic's decoding and encoding |
| FFmpeg | 9.0 | decoding everything else, listening, and CUE Medic's Monkey's Audio, WavPack and TAK |

**The oldest that will do is the newest release** there is when Dr. Audiofile is tested, because
that's what its checks are proved against: they rely on exactly what FFmpeg prints and how it exits,
and on what rsgain prints. When a newer release passes the battery, the oldest moves up to it
(`src/tools.rs`). In November 2026 Fedora 45, Debian sid and Alpine edge package all three, Arch and
openSUSE Tumbleweed all but rsgain, which the AUR and `multimedia:apps` have, and Debian 13 and
Ubuntu 26.04 none: they have rsgain 3.6, and FFmpeg 7.1 and 8.0.

- **A copy older than that is one that can't be run**, and every message about it names the copy,
  its version and the oldest that will do: `` `/usr/bin/flac` is flac 1.4.3, and Dr. Audiofile
  needs flac 1.5.0 or newer ``. `scan` and CUE Medic stop, `check` and `logs` go on without that
  decoder, as they do when it isn't there, and `settings` lists each.
- **The version is what the program says it is** when asked with `--version` (FFmpeg's
  `-version`): the word after `version`, as FFmpeg has it, with the `n` of a build from a
  release's branch taken off, or else the first word that starts with a digit, as flac and rsgain
  have it. A build from FFmpeg's own git has no release number (`N-121234-g...`), so it goes by its
  libavcodec: 63, FFmpeg 9.0's, or newer. A version that can't be read won't do.

### rsgain command line

```
rsgain custom -O -s s [-a] [-e] [-t] -l <target> -c <n|p|a> -m <max_peak> FILE...
```

`-s s` = analyze only, never write tags. The numbers are formatted as `-18` and `0`, with no
trailing `.0`.

**One scan per tag family.** `REPLAYGAIN_*` and `R128_*` tags each have their own target and
clipping settings, so an album gets one rsgain run for each family its files need, using that
family's settings. Every run covers all the album's files, so the `Album` row is always the
whole album. An ordinary album needs one run. Only an album mixing Opus with other formats, or
Opus tag format "both", needs two. `-t` is left off an R128 scan unless clipping protection is
on, because nothing else uses its peak and true peak is slower.

`-e` came after Fedora's 3.6, which stopped with `Unrecognized option 'e'`. Every rsgain new
enough has it, but a build without it would fail every album, so if AES77 is on, check `rsgain
custom --help` for `--album-aes77` before starting and refuse with a clear message.

Versions compare as numbers, so 3.10 is newer than 3.8, and a tie goes to the first copy found. A
copy that doesn't run, or doesn't say it's rsgain, is passed over. `--resume` compares rsgain's
version, not where it was found, so a second copy of the same version repeats nothing.

### rsgain output

A header line, then one row per input file **in input order**, then (with `-a`) an `Album`
row. Tab-separated, 7 columns:
`filename, loudness, gain, peak, peak_db, peak_type, clipping_adjustment`.

- Use plain `-O`. `-O a` sorts the rows, which would break the input-order guarantee.
- Split each row **from the right** (`rsplitn(7, '\t')`), so tabs in filenames are safe.
- rsgain prints the **basename** even when given a full path. Verify each row's filename
  equals the path passed in or its basename, and refuse to write on any mismatch.
- Keep `gain` (2 decimals, e.g. `-6.54`) and `peak` (6 decimals, e.g. `0.988553`) as the
  **exact strings** rsgain printed, never parsed and re-formatted.
- An all-silent album's `Album` row has gain `inf` and loudness `-∞`, while its tracks show
  `0.00`. No tag can hold that (§2).
- Non-zero exit: the whole album fails. Killed by a signal: treat as "interrupted", not an
  error.
- rsgain happily mixes formats in one album run.
- The portable rsgain 3.8 build measures nothing in an MP4 whose audio is AC-3, with or without
  video, and says nothing: it exits 0 having printed only its header. The same audio as AAC
  measures. The album then fails, saying rsgain measured nothing. Fedora 45's rsgain 3.8, built on
  the system's FFmpeg 9, measures it. The one real case found is a DVD's video
  on a compilation, which is now left alone as a video (§6), so neither build sees it.
- Peaks vary between rsgain builds: the same MP2 clip gave `0.088623` on 3.6 and `0.088593` on 3.8.
  Only compare runs made with the same rsgain. Builds of one version can agree: Fedora 45's 3.8 and
  rsgain's portable 3.8 gave every value alike, to the last digit, on all 502 tracks and albums of
  the test data (FLAC, MP3, M4A, Ogg Vorbis, Opus and Ogg FLAC), with sample peak and with true
  peak.

## 2. Tag values

Dr. Audiofile manages these 13 tags. Each file ends up with the ones below that apply, and the rest
are removed. The `*_RANGE`, `*_MINMAX` and `*_ALGORITHM` tags are always removed: rsgain doesn't
produce them, so any that exist describe an older analysis by another tool.

```
REPLAYGAIN_TRACK_GAIN  REPLAYGAIN_TRACK_PEAK  REPLAYGAIN_TRACK_RANGE  REPLAYGAIN_TRACK_MINMAX
REPLAYGAIN_ALBUM_GAIN  REPLAYGAIN_ALBUM_PEAK  REPLAYGAIN_ALBUM_RANGE  REPLAYGAIN_ALBUM_MINMAX
REPLAYGAIN_REFERENCE_LOUDNESS  REPLAYGAIN_ALGORITHM  REPLAYGAIN_REFERENCE_ALGORITHM
R128_TRACK_GAIN  R128_ALBUM_GAIN
```

**Everything except Opus:**

- `REPLAYGAIN_TRACK_GAIN` = `"{gain} dB"`, `REPLAYGAIN_TRACK_PEAK` = `"{peak}"`
- if album tags are on: `REPLAYGAIN_ALBUM_GAIN` / `REPLAYGAIN_ALBUM_PEAK` from the album result
- if reference loudness is on: `REPLAYGAIN_REFERENCE_LOUDNESS` = `format!("{:.2} LUFS", target)`,
  giving `-18.00 LUFS`

**Opus** depends on the Opus mode:

- R128 (the default): only `R128_TRACK_GAIN` = R128(track), and `R128_ALBUM_GAIN` = R128(album)
  if album tags are on, from the R128 scan. RFC 7845 defines no peak tag.
- Standard: the same tags as every other format, and no `R128_*`.
- Both: all of them. This breaks RFC 7845's SHOULD NOT, but see §3 on GStreamer.

`R128(x) = round(gain * 256)` as a base-10 integer string (Q7.8, RFC 7845), rounding half to even
(`f64::round_ties_even`). rsgain measures Opus after
applying the header output gain: a +6 dB header moved its gain by exactly -6.00 dB, so the
result is already relative to that field, as RFC 7845 requires. Never change the output gain
field.

**R128 clipping protection is off by default.** RFC 7845 says these tags MUST correctly
represent the normalization gain, and it has no peak tag. On a quiet clip with one loud peak,
`-c p` at -18 followed by a -5 dB offset turned the correct +6.81 dB into -5.00 dB. Users can
turn it on, which steps away from the RFC. Any non-Opus files on the same album keep their own
scan and peak tags.

**A gain must be a finite number.** A value that fails this, such as a silent album's `inf`,
fails that album and nothing is written. mpv rejects such a value outright and GStreamer
ignores `inf dB`, so no player gets anything useful from it. Check explicitly, because a Rust
float-to-integer cast saturates silently. An R128 value outside -32768..32767 fails the same
way, since RFC 7845 makes that range a MUST.

**Standalone tracks** (see §4) use the track result as the album result, so that a player in
album mode treats them like every other track.

## 3. Storage per format

General rules:

- **Only the ReplayGain tags change.** Every other tag, tag ordering where the container
  allows it, picture, and the audio stream must be preserved. Padding may move, because it holds
  no content. The exceptions are in MP3: an old ID3 tag is upgraded, keeping the same content in
  v2.4's form, and an ID3v1 tag is removed once its content is safe (see below).
- **Write only when needed.** Compute the diff first. If the file already holds exactly the
  wanted tags, don't open it for writing.
- **Use existing padding.** It exists so metadata can change without moving the audio (RFC 9639
  §8.3). In a sample of 656 library FLACs, 636 have enough of it.
- **In-place edits are journaled.** A library may be on a network share, such as a `soft` CIFS
  mount, where a write can fail halfway. Before each edit, the original bytes go to a local undo
  entry in `$XDG_STATE_HOME/draudio/journal` (`~/.local/state/draudio/journal`), synced to disk. The
  entry is deleted once the edit is synced. At startup, before any new edit, `Journal::recover` puts
  back anything a crash left half done, and keeps entries for files it can't reach yet. Rewrite as
  few bytes as possible.
- **If the tags don't fit, rewrite the whole file**: build it in a temp file in the same folder,
  sync it, give it everything the original has but its bytes, and rename it over the original. Leave 4 KiB of fresh padding
  right after the tags, so it only happens once. This is the last resort: it moves about 40 times as much data as an
  edit, and any ZFS snapshots keep the old copy.
  - The temp file is on record in the journal before it's made, so if the process dies before the
    rename, the next `recover` deletes it, and a crash can't leave a copy of a song in its folder.
  - A symlink stays a symlink: the file it points to is the one rebuilt, beside itself, the same as
    an edit in place, which writes through the link.
  - The new file is made readable by its maker only (0600), then given the original's owner and
    group, permissions, ACL and every extended attribute, SELinux label included, before a byte of
    it is written (`src/attributes.rs`), and checked again just before the rename, after its
    permissions are set once more, since writing a file clears its set-user-ID and set-group-ID
    bits. One it can't be given, such as an owner that isn't the user's, refuses the copy: the
    original is left as it was, the file is listed as failed, and the run goes on. Keeping only the
    permissions would be worse than nothing with an ACL: a file's group bits then hold the ACL's
    mask, so `video: r--` would become the user's own group with `rw-`.
  - `security.ima` and `security.evm` aren't copied: the kernel keeps them from the file's bytes.
    Neither are `chattr` flags, which `cp -a` and `rsync -a` don't copy either.
  - On a CIFS share the server keeps the ACL, which `listxattr` doesn't list, so `system.cifs_ntsd`
    (owner, group and ACL) is compared too. If it differs, the ACL is set through `system.cifs_acl`,
    which leaves the owner as the share made it, and if the owner differs too, the whole descriptor
    is set through `system.cifs_ntsd`, which the server allows only to some: refused, the copy is
    refused too. On a real library on a share, every file sampled has the same descriptor as its
    folder, the mode mapped to an NT ACL, so a copy made by the same user matches. This hasn't been
    tried on a share, since tests never write to one.
  - **A file the user can't write is left alone, however it would be written** (`access(W_OK)`), and
    its album with it. An edit in place couldn't write it, and a new copy, which only needs to write
    the folder, would quietly replace a file someone made read-only. Picard and mutagen refuse them
    too. It isn't a failure: the user needs to know what was skipped, but an overnight run that
    stopped at B would waste the night. So the album is left whole before it's checked or measured,
    listed as `left alone, because 1 is read-only` with each such file named `read-only:`, counted
    in the summary, and kept in the record as `skipped`, with `left` saying `read-only` and no
    stamp: making a file writable leaves its size and time as they were, so `--resume` tries its
    album again. One found read-only at the write, as a TUI *Save* can, is left the same way. An
    undo leaves an album with one whole too, and picks the run again later. The writers still refuse
    a read-only file themselves, behind all of that.
  - A file with other names (hard links) is never swapped: that would quietly leave the other names
    on the old file. `hard_links` (§6) decides first, and when it keeps them, the new bytes go back
    into the one file in place, through the journal, as any edit in place does.
- After writing, **re-read and verify** the diff is now empty; report an error if not.
- If "preserve timestamps" is on, restore atime/mtime (nanoseconds) after saving.

**Efficient layout.** A tag edit should touch as few bytes as possible, using only what each
format's specification already allows. Audio is never re-encoded: only CUE Medic encodes, to
cut and heal tracks, which it can't do any other way (§10).

- **FLAC**: padding goes right after the tags. Only 14% of the sample had it there: usually a
  picture sits in between, so a tag size change shifts about 400 KiB. Any edit that changes the
  tags' size moves the padding at no extra cost, because that edit has to shift those blocks
  anyway. On a real file, later size changes then touch 2.8 KB instead of 448 KB. An edit that
  keeps the same size moves nothing and touches a few KB at most.
- **MP3, MP2**: padding already follows the last frame. Across 1,655 tagged files in a real library,
  four new tags took a whole-file rewrite in 32. An edit to a current tag touches a median of
  164 bytes, and upgrading a v2.3 tag about 172 KB once, because every frame header changes. New `TXXX` frames go last, so pictures never shift. A
  same-length change stays where it is. Any other change to an existing gain frame has to shift
  what follows, so all the gain frames move to the end of the tag, and later edits don't touch
  the picture.
- **M4A, MP4**: `free` follows `ilst` in 1,281 of 1,288 real files, with a median of 32 KB, and
  64 have less than the 400 bytes four new tags take. New items go at the end of `ilst`, and the
  same rule as MP3 applies to existing ones. `ilst` holds the cover art, about 335 KB, so an edit
  changes bytes on both sides of it. The journal takes several edits as one, so the picture isn't
  rewritten, and an edit changes a median of 273 bytes. New tags took a rewrite in 57 of the 1,288.
  Keep `moov` before `mdat` where it is (1,287 of 1,288), since that lets files start
  playing before they've fully downloaded. From cheapest to last resort:
  1. Take the room from the `free` right after `ilst`. Nothing else moves.
  2. If that's not enough and a top-level `free` follows `moov`, as in 26 files, `moov` grows into
     it. The audio still doesn't move, so `stco` stays right.
  3. Otherwise rewrite the file. The audio moves, so every `stco` and `co64` entry pointing past
     `moov` shifts by the same amount, in every track. One wrong offset and the song is noise.

  A `free` atom can't be smaller than its 8-byte header, so room of 1 to 7 bytes doesn't count.
  Fragmented files (`moof`) are refused, because their offsets live elsewhere. A file with no
  `udta`, `meta` or `ilst` gets them. `mdat` may run past the end of a cut-off file, which isn't a
  reason to refuse it: the writer doesn't touch the audio, and the health check reports it.
- **APEv2, WAV, AIFF**: the tag normally sits at the end of the file, so an edit only touches the
  tail, and the file's length changes with it. The journal covers that too: a crash puts the old
  tail and the old length back. A WAV or AIFF tag that isn't the last chunk moves there once.
  Its ID3 tag keeps 4 KiB of padding, so most later edits don't change the length at all.
- **Ogg**: tags are a packet near the start, so a size change moves everything after them, and
  every later page needs a new sequence number and CRC if the page count changes. Padding avoids
  that. Vorbis, Opus and Speex allow bytes after the comments, so a rewrite leaves 4 KiB there, and
  later edits only touch those pages. FLAC in Ogg has no such room and is always rewritten.
  Multiplexed and chained streams are refused. Opus data after its comments that starts with a set
  bit is someone else's and is kept.

**Force tidy** (`force_tidy`, off by default) lays a file out the way any edit that changes its
tags' size would, even when the tags are already right, so that a file Picard saved is tidy again
without waiting for a gain value to change. In FLAC the nearest padding moves right after the tags,
as above. In MP3, MP2, WAV, AIFF, M4A, MP4 and the APEv2 family, the gain tags move to the end of
the tag, after any pictures. Nothing moves the audio, so a FLAC with no padding at all, and an Ogg
Vorbis or Opus file with no room after its comments, are left for an edit that has to move it,
unless `tidy_moves_audio` is on too. Then each is copied into a new file with 4 KiB of room, padding
right after the tags or after the comments, which renumbers every Ogg page. Ogg FLAC has no room to
give. Tidying is a write like any other, through the journal and proved, and shows up as a `layout`
change in dry runs, reports and the run record, which `undo` doesn't reverse, since no tag changed.
On a FLAC with its picture between the tags and the padding, it shifts the picture once, about 400
KiB. Albums skipped by `--missing-only`, `--resume` or `skip_damaged` aren't tidied. With Picard's
save as the test, 136 untidy files came out tidy with every tag and all their audio exactly as they
were.

**A copy has to prove itself before it takes the file's place**, whenever the audio moves in FLAC or
Ogg, whether the tags didn't fit or tidying asked for it. The rules: the audio must still play, and
the tags must stay alive. The new file is read back from disk and checked against the old one by
code that shares nothing with the writer's, then put through the audio check of §6, and only then
renamed into place. Anything wrong deletes the copy and stops the run.

- **FLAC**: the audio has to be where both this check and the writer say, the same length, and
  the same byte for byte, apart from old tags after it coming off. Whatever's before the stream,
  every block but the tags and the padding, in order, and the vendor and every tag but the gain
  tags, in order, have to be the same. Only old tags moving in may add any. `flac --test` then
  checks the audio against its MD5.
- **Ogg**: the new pages have to be one stream, numbered in order from 0, each with a right CRC.
  Every packet but the comments has to be the same, and every page after the headers has to keep
  its flags and granule position, which are the audio's timing. The original's CRCs aren't
  checked, since a damaged file is what it is.

**After a Picard save.** Tested with Picard's real save code and one user's real settings:

- Gain tags survive, even when a file is matched to an album with `clear_existing_tags` on,
  because Picard treats them as calculated from the audio and keeps them in `copy_metadata`.
  Upper-case keys stay upper case.
- FLAC padding goes back to the end, because mutagen always writes it last. Nothing else that
  matters here changes, and the audio doesn't move. `free` in M4A and padding in MP3 stay put.
- Dr. Audiofile needs no special handling. A file with the right tags isn't written, and the next
  edit that changes the tags' size tidies the padding again.
- Picard's ReplayGain plugin is a different matter: with different settings it and Dr. Audiofile
  will keep overwriting each other's values. Use one of them for ReplayGain.

**Writers are hand-written, one small module per container.** No library passed the byte-level
test on real files. All were tested with the same four tags:

| Library | Result |
|---|---|
| `metaflac` 0.2.8 | Fine except that it stores tags in a `HashMap`, which loses their order |
| `lofty` 0.25.5, generic API | FLAC: moved blocks, grew the file, renamed `KEY`. MP3: changed v2.3 to v2.4, dropped `TYER`. M4A: lost `disk` and `tmpo` |
| `id3` 1.17.2 | Kept every frame, but dropped all the padding and re-encoded `TYER`, so the audio moved |
| `mp4ameta` 0.13.0 | Kept every tag exactly, but ignored `free` space, so the audio moved |

`lofty` may do better through its format-specific APIs, which weren't tested, but its FLAC writer
doesn't use existing padding either way.

| Format | Extensions | Container | Key |
|---|---|---|---|
| FLAC | .flac | Vorbis comment | `REPLAYGAIN_TRACK_GAIN` … |
| Ogg Vorbis / Speex / Ogg FLAC | .ogg .oga .spx | Vorbis comment | same |
| Opus | .opus (and .ogg holding Opus) | Vorbis comment | `R128_TRACK_GAIN`, `R128_ALBUM_GAIN` |
| MP3 / MP2 | .mp3 .mp2 | ID3v2 `TXXX` | desc `REPLAYGAIN_TRACK_GAIN` … |
| WAV / AIFF | .wav .aiff .aif | ID3v2 chunk, `TXXX` | same |
| MP4 | .m4a .mp4 | iTunes freeform | `----:com.apple.iTunes:REPLAYGAIN_TRACK_GAIN` … |
| WavPack / APE / Musepack / TAK | .wv .ape .mpc .tak | APEv2 | `REPLAYGAIN_TRACK_GAIN` … |

**Keys: one spelling, upper case.** Match existing keys case-insensitively, and finish with
exactly one entry per tag under the upper-case key. A right value under any other spelling, or
the same tag twice, counts as a change.

The ReplayGain page spells keys in upper case and tells players to accept other capitalization.
Its forum thread notes that the tools that invented these tags wrote lower case, so upper case
isn't a hard rule, but it's what the page and rsgain use. Writing a single spelling is what the
specifications do require: Vorbis comments compare names
case-insensitively, APEv2 forbids keys that differ only in case, ID3 allows one `TXXX` per
description and RFC 7845 one of each R128 tag. In testing, GStreamer read upper, lower and
mixed case the same in every format it could read, and FFmpeg's lookups ignore case too.

**`R128_*` outside Opus is left alone**, neither written nor removed. RFC 7845 defines those
tags for Opus only, so in any other file they belong to whatever wrote them.

**The older forms of gain in ID3 come off.** That's `RGAD`, and `RVA2` named `track` or `album`,
the two legacy schemes the ReplayGain page names. It says players should only fall back on them
when `TXXX` isn't there, but Rockbox prefers `RVA2` to `TXXX` in ID3v2.4, which is what
Dr. Audiofile writes, so a stale frame could outvote the new tags. An `RVA2` with any other name is
someone's own volume setting, and stays. So does `RVAD`, which doesn't say what it's for. No real
MP3 tested has any of these. An APEv2 tag on an MP3 is left alone: none tested has one, so nothing
is built for it, but a player that prefers APE would read old gain tags from one.

**What other tools keep for themselves stays.** `MP3GAIN_UNDO` is the only record of an edit made to
the audio itself (§9), and is still true after tagging, so `MP3GAIN_*` isn't touched. Neither is
`iTunNORM`, which is what Apple's own players use.

**What players do with these tags:**

| Reader | Uses the tags? | Notes |
|---|---|---|
| Navidrome | Yes | Lower-cases keys before matching, so upper-case works. Prefers `REPLAYGAIN_*`, then `R128_*` + 5 dB. Exposes them to apps through OpenSubsonic. Its web player defaults to no gain |
| mpv | Yes | Same `R128_*` + 5 dB handling |
| FFmpeg | Yes | Exposes every tag, including `R128_*` and WAV's ID3 chunk |
| GStreamer | Mostly | Ignores `R128_*`, so an RFC-correct Opus file gets no gain. Opus tag format "both" is there for those players. Doesn't read an ID3 chunk in WAV under either chunk name |
| Plex, Plexamp | Apparently not | Forum reports say the server runs its own EBU R128 analysis and keeps the results in its database. No official statement was found |

Format details that bite:

- **ID3 version: every tag Dr. Audiofile writes is ID3v2.4.** A file with an older tag counts as
  needing a change, so a run upgrades it even if its gain tags are right. "Missing only" skips
  complete albums without opening them for writing, so it leaves those alone. Picard can be set to
  write v2.4 too, so that it won't undo this.
  - The content stays, in v2.4's form. Text keeps its encoding, since v2.3's are all valid in
    v2.4, and `/` in a v2.3 value stays as it is, because `AC/DC` is one name:

    | Old | v2.4 |
    |---|---|
    | Frame sizes and flags | v2.4 layout (sizes are syncsafe, flag bits move) |
    | `TYER` + `TDAT` + `TIME` | `TDRC`, e.g. `2001-05-04T13:45` |
    | `TORY` | `TDOR` |
    | `IPLS` | `TIPL` |
    | `TCON` `(18)Techno` | two values, `18` and `Techno` |
    | v2.2 frame IDs, `PIC` | four-letter IDs, `APIC` |
    | Whole-tag unsynchronisation, extended header | removed; the header's CRC can't stay valid |

  - Nothing is lost: an old date or genre that doesn't fit its format, or an old frame whose
    replacement already exists, stays as it is. So do `TRDA`, `TSIZ`, `RVAD` and `EQUA`, which
    have no v2.4 equivalent. Readers skip them.
  - Refused, with nothing written: compressed or encrypted v2.3 frames, v2.3 chapters, v2.2
    frames with no equivalent, and any tag that doesn't parse cleanly.
  - In a real library, all 1,655 tags parse cleanly: 844 v2.3, 811 v2.4, none older. None use
    compression, encryption, unsynchronisation, extended headers, frame flags or chapters. The
    upgrade changes `TYER` (814 files), `TDAT` (619), `TORY` (772), `IPLS` (150) and one `(18)`.
    Mutagen deletes the frames with no equivalent, so it's only a comparison for the rest.
  - Frame encoding for `TXXX` is always ISO-8859-1 (0), as the ReplayGain page specifies. The
    values are plain ASCII, it's valid in both v2.3 and v2.4, and both readers tested handle it.
  - Frame flags mean "discard if the audio changes", which is `$20 $00` in v2.4. The ReplayGain
    page gives `$40 $00`, but that's the v2.3 position: in v2.4 it means "discard if the *tag*
    changes", and TagLib 2.3.1 deleted a frame flagged that way on its next save. `$20 $00`
    survived TagLib and mutagen saves, and FFmpeg, GStreamer, mutagen and TagLib read it. A frame
    with the right value but other flags is not a change.
  - Unknown frames must survive.
- **ID3v1 comes off MP3, MP2 and FLAC files.** FLAC has no place for it at all, and `flac --test`
  fails a file with one even though the audio is whole. Like an old ID3 version, it counts as a
  change, so "Missing only" leaves it on complete albums. In FLAC, what moves becomes Vorbis
  comments: `TITLE`, `ARTIST`, `ALBUM`, `DATE`, `TRACKNUMBER`, `GENRE` by name, `COMMENT`, `LYRICS`
  and `LYRICIST`.
  - Nothing is lost. Anything only ID3v1 holds moves into the v2.4 tag first: title, artist,
    album, year, track, genre (as its number) and comment (as `COMM` `ID3v1 Comment`). Where both
    have a field, v2 wins, because ID3v1 cuts text off at 30 characters. A comment that's already
    in a `COMM` frame isn't copied, and `Track 7` isn't a comment at all: rippers fill it in.
  - The cut and the tag edit are one journal entry, since what the old tag holds moves into the new
    one, so a crash undoes both or neither. A file that has to be rewritten anyway just leaves it
    out.
  - Lyrics3 blocks come off too, v1 and v2, even if their ID3v1 tag is already gone, and whatever
    they hold moves first:

    | Lyrics3 | v2.4 |
    |---|---|
    | `LYR` | `USLT`, language `XXX`, description `Lyrics3` |
    | `INF` | `COMM`, language `XXX`, description `Lyrics3 Information` |
    | `AUT` | `TEXT` |
    | `ETT`, `EAR`, `EAL` | `TIT2`, `TPE1`, `TALB` |

    As with ID3v1 the v2 tag wins, and lyrics or information it already holds aren't copied.
    Different lyrics get a frame of their own, once. Anything with no home goes with the block:
    `IND`, `CRC`, `IMG` links to files, and fields ID3 has no place for. Timestamps in `LYR` stay
    in the text. Removing a block also takes away a stray 200-byte packet FFmpeg reads as audio,
    and every real audio packet stays identical.
  - MusicMatch Jukebox blocks go the same way. Only the title, album and artist have a home, and
    the rest is a play time, a serial number, a path on the PC that made it and filler. No public
    description of the format was found, so only the layout seen in 44 real blocks is
    touched (version 3.12 with no image), and a block with an image stays.
  - Blocks are found by their start markers, `LYRICSBEGIN` and the MusicMatch header, not by
    their size fields, so a damaged size doesn't matter. A block with no start marker stays,
    because nothing separates it from the audio, and any ID3v1 tag stays with it. So does `TAG+`,
    which no file tested has.
  - Inside a Lyrics3v2 block a field's length is only believed if it ends on another field or the
    end of the block. Otherwise the value runs to the next field, so that damage doesn't lose what
    follows it. Anything that doesn't read as text, because it holds control characters or isn't
    valid in the block's encoding, is garbage and goes with the block.
  - Old tags never say what encoding they use, so `chardetng`, Firefox's detector, works it out
    from all the text in a tag at once. Fifteen samples across Japanese, Chinese, Korean, Russian,
    Greek, Hebrew, Arabic, Thai, Turkish, Polish, French and German all came out right. It needs
    text to work with: of pieces cut from those samples it got 100% from 30 characters up, 98% at
    20, 97% at 15, 88% at 10 and 73% at 6. So lyrics are safe, and a very short ID3v1 name with no
    v2 frame could come out garbled. `apply` reports `moved into the ID3v2 tag` when something
    moved, so that a run can say so.
  - Never delete by where the audio seems to end. A frame walk stops at the first hole, and audio
    can resume after one, as it does in one library file (§9).
  - It only counts as ID3v1 if `TAG` is followed by a real year field, or a blank one 90 bytes on,
    so audio that happens to end in `TAG` is safe. A file whose last 32 bytes start with
    `APETAGEX` has no ID3v1, whatever the bytes 128 from the end say.
  - In a real library, 327 files have one and nothing is held only there. 100 files have a Lyrics3v2
    block, 96 of them already without an ID3v1 tag and three with one block stacked on another,
    and none has any lyrics in it, so nothing moves. 44 files have a MusicMatch block, and the v2
    tags already hold everything worth keeping. No text in any of them uses a non-ASCII character,
    and no block is damaged. 395 FLACs across 31 albums have an ID3v1 tag, and no Lyrics3 or
    MusicMatch. Its comment is `Track N` or empty in all of them, and only 16 hold anything their
    comments don't: a genre. Another 361 FLACs have an ID3v2 tag in front of the stream, which is
    left alone for now because removing it means rewriting the whole file.
- **APEv2**: an ID3v1 tag after it comes off like any other, with the same rules. APEv1 tags
  become APEv2, which means their text becomes UTF-8, the way ID3 tags become v2.4.
- **WAV, AIFF**: the tag is an ID3v2.4 tag in an `id3 ` chunk in WAV and an `ID3 ` chunk in AIFF.
  An existing chunk keeps its name. RF64 files are refused.
- **MP4**: values are UTF-8 text (`data` atom type 1). The ReplayGain page lists ID3v2 in an
  `ID32` box instead, but freeform atoms stay: that list is disputed in its own forum thread,
  and freeform is what FFmpeg and GStreamer read in `tests/oracle/format_check.py`. No reader
  has been tested with `ID32`.
- **Opus detection** is by stream type, not extension (`.ogg` can hold Opus).
- **WMA is out of scope.** The library's 15 WMA files are copy-protected stubs from a CD-ROM section,
  each holding 12 milliseconds of audio, so there's nothing to tag and nothing real to test on.
  List them as unsupported.

## 4. Albums (what album gain is computed over)

An album is **one release, all discs**.

1. Files with a release ID form one album per release:
   - Vorbis: `MUSICBRAINZ_ALBUMID`
   - ID3: `TXXX:MusicBrainz Album Id`
   - MP4: `----:com.apple.iTunes:MusicBrainz Album Id`
   - APE: `MUSICBRAINZ_ALBUMID`
2. A release can exist in several copies (e.g. a FLAC and an MP3 rip in different folders).
   Split the release's files into copies:
   - Go through its folders in sorted order.
   - Merge each folder into an existing copy if none of its tracks are already in that copy.
     Track identity is `MUSICBRAINZ_RELEASETRACKID`, else (disc, track number).
   - Among the copies that qualify, prefer the one sharing the longest path prefix.
   - Otherwise start a new copy.

   This puts `Album/DISC 01` + `Album/DISC 02` together and keeps duplicate rips apart.
3. **Non-album tracks** have a recording ID but no release ID: Vorbis `MUSICBRAINZ_TRACKID`,
   ID3 `UFID:http://musicbrainz.org`, MP4/APE `… Track Id`. They are **standalone**: album
   values = track values. Several can share one rsgain call (batches of ~50); just ignore the
   album row.
4. Files with no MusicBrainz IDs but an album name group by (folder, lower-cased album name).
   Without an album name they are standalone.

**Discs apart.** A release listed in `discs_apart` (§1) is an album a disc: its files group by
(release, disc number), and the copies of each disc are split as in 2. It's for box sets of albums
that first came out on their own, where each disc was mastered as an album and is played as one, so
each disc's album gain is the one its own release would have had. Nothing is guessed, since a
box of discs that belong together looks the same, so a release is only taken apart when it's
listed. It's listed by release ID, not by folder, so it holds wherever the files move and however
they're laid out: a folder a disc, or every disc in one folder. A disc apart is named with its
number, `Box Set, disc 3`, since discs in one folder share its label.

`draudio settings discs-apart PATH...` reads the release IDs from the files' tags and lists them,
and `discs-together` takes them out. Neither changes a file: the next scan measures each album
afresh and writes the gains that changed. A release with one disc, which would change nothing, is
left out and said so, as are files with no release ID, which already group by folder (4). In the
TUI, `B` does the same for the album under the cursor (§7). Changing `discs_apart` doesn't stand
in the way of `--resume` (§6), whose test is each album's files: a release regrouped since is
measured again rather than skipped.

Album names are compared by what they say, not by how they're stored: trimmed, in Unicode
Normalization Form C, and in lower case. `é` can be one character or two, and tags from different
programs differ that way, so without this one album would split in two and get two album gains.

## 5. "Missing only"

An album is skipped without analysis if **every** file has every tag the current settings
would set (non-empty, in any case). If reference loudness is on, its value must also equal the
expected one (e.g. `-18.00 LUFS`). If one file is missing anything, the whole album is
analyzed, because album gain depends on every track.

## 6. Safety

A run takes each album through three stages:

1. **Scan.** Every file is measured and has its audio checked, and all its tags are worked out,
   before the first write. Stopping here leaves the album as it was, and the writes that follow
   are over quickly.
2. **Clean and write.** Each file gets one edit that does both: gain tags, stale tags, an upgrade
   and old tags after the audio all land together. Two passes would write twice and could leave a
   file cleaned but not written after a crash, and the old tags' contents move into the new ones,
   so neither half can stand alone. The report lists them separately.
3. **Prove.** With `prove_writes` on, the file's audio check runs again, and it has to come out as
   healthy as it went in: no problem it didn't already have, and proved at least as far. A damaged
   file tagged anyway, with `skip_damaged = "nothing"` (§9), only has to stay the same.

- **A write that fails its proof doesn't stand, and stops the run.** A whole new file is tested
  before it takes the old one's place, so a failure just deletes it. An edit in place can't be
  tested until it's done, so its undo entry stays until it passes, and a failure puts the original
  bytes, length and timestamps back. The rest of that album is still written, each file with its
  own proof, because a bug that fails one file would otherwise repeat across a whole library, but
  no new album starts.
- A proof is only as strong as the check behind it: WAV and AIFF only have their structure
  checked, and Musepack, TAK 1.0 and Monkey's Audio before 3.80 get no proof at all. It costs one
  more read and decode of each changed file. On a NAS the read may come from the client's cache, so it shows
  what the file looks like from here and not necessarily what the server stored.
- A crash while an edit waits for its proof leaves it finished and unproved: `recover` sees a
  finished edit and keeps it. `draudio check` will test it.
- A write that can't be finished, or that failed its proof and then couldn't be put back, stops the
  run too, and is reported as that, not as put back. Its undo entry stays for `recover`.
- **More than one Dr. Audiofile can run at once**, say a scan overnight and the TUI, or the same
  scan started twice by mistake. If every start recovered every entry in the journal, a second
  draudio would undo an edit the first was still making, or take away the entry the first needed to
  put a file back.
  - Each journal has an owner, unique to the process and the moment it started, whose name starts
    each of its entries, and it keeps `<owner>.live` locked (`flock`) while it's open. `recover`
    leaves alone the entries of an owner whose lock is held, since those edits are still going. A
    lock nobody holds means a crash, and its entries are recovered. Its lock is held while that
    happens, so two draudios starting at once can't both recover them.
  - A file is written under a hold, `<device>-<inode>.hold` locked in the journal folder, from
    just before its write to the end of its proof or its undo, so two draudios, or two threads of
    one, take turns with a file and never write it at once. It's named after the file, not the
    name, so a symlink and a hard link share it, and it's checked again once it's held: if
    another draudio put a new file in the name's place meanwhile, the hold moves to that one. Its size and time are compared with how it was when it was
    planned again under the hold, so a file the other one wrote in the meantime is left alone, as
    changed since it was calculated.
  - Locks and holds are removed while still locked, and whoever takes one checks it's still the
    file at that name, so one being removed is never mistaken for a free one.
- **A file with more than one name is `hard_links`' choice.** A torrent client, or a library manager
  that links in what it downloads, leaves files whose other names it still needs as they are, and no
  standard covers them.
  - `leave` (the default): an album holding one is left alone as a whole, unchecked, unmeasured and
    unwritten, so no album is half tagged, and each such file is listed with how many names it has.
    If a file gains a name after it was planned, nothing in its album is written. `undo` follows it
    too: an album with such a file to put back is left as the run left it, and the run is picked
    again by the next `undo`, so it can be finished once the setting allows.
  - `keep`: it's written, and every name stays on the one file, so they all see the new tags. An edit
    in place does that already. One that would have needed a new copy is built as one, checked, and
    written back into the file in place instead, through the journal, which then holds the whole
    file from its first change onwards. Two names of one file in one album are written once. One
    file in two albums can hold only one album gain, so the last album written wins.
  - `split`: the name being written gets a new file of its own, and the other names keep the old one,
    untouched, even where the edit could have been made in place. The copy is a reflink where the
    filesystem has them (`copy_file_range`), gets everything the old file has but its bytes, is
    written as any file of its format is, and passes the proof before it takes the name. The run's
    record keeps the old file's device and inode under `links`, so `find MOUNT -xdev -inum INODE`
    finds the other names, to link them again with `ln -f` if wanted. A name that's the last on its
    file by the time it's written, its others split off earlier in the run, has nothing to split
    from and is written as any file is, without `links`.
  - Only names inside the folders a run is given are files it reads: the others can be anywhere on
    the filesystem, so they're found by inode, not by name.
  - Names are counted with `statx` and `AT_STATX_FORCE_SYNC`, so a network share's client asks the
    server rather than answering from what it noted as it listed the folder. On a real library on a
    share, all 68,023 files have one name.
- **Every real run keeps a record, for good**, in `$XDG_STATE_HOME/draudio/runs`
  (`~/.local/state/draudio/runs`): one JSON Lines file per run, named after its start time (a
  second record one process starts in the same second, as CUE Medic does with the scan after it,
  waits for the next). The journal covers a write that goes wrong, and its entries go once a
  write is proved. The record covers one that went right. A dry run changes nothing, so it leaves
  none.
  - `run` comes first: when, Dr. Audiofile's and rsgain's versions, the settings and paths given.
  - `writing` comes before an album's first write, and holds every change planned for its files,
    with old and new values. It's synced to disk before anything is touched, so no file is written
    without its old values on record. If it can't be saved, the album isn't written and the run
    stops, and if no record can be started, the run is refused.
  - `finished` comes after the album, and holds how each file ended (`written`, `unchanged`,
    `skipped` for damaged audio or hard links, its own or another's in its album, or `failed`, with
    the reason), what's wrong with any damaged file under `damaged`, whatever was done with it,
    `links` (`names`, `device`, `inode`) for a file that had more than one name as it was written,
    or as it was planned if it wasn't,
    and the size and modification time of those that didn't fail. A skipped file counts as finished, so
    `--resume` passes over it until it changes, as a better copy would.
  - `failed` means the album couldn't be measured, so nothing happened to it.
  - The old value is what `Change` holds, so it covers tag values, with a tag held more than once
    joined by `; `. An upgrade to ID3v2.4 or an old tag coming off is noted by name. A path that
    isn't text is kept as hex under `raw` too, since what's shown of it can't be turned back.
- **`draudio undo` puts back what a run changed**, from its record, as the way to back out of a run.
  With no run named, it's the newest that wrote anything and hasn't been undone, and `--list` shows
  them all. `--dry-run` says what would come back and writes nothing. The TUI's `u` does the same
  through the same code (§7), except for CUE Medic's runs, which it leaves to `draudio undo`.
  - A file is put back only if it still holds every value the run wrote. If it holds the old ones
    it's passed over, and if anything else has changed it since, like Picard or a later run, it's
    left as it is and listed, since putting the old values back would undo that too. Undo the
    later run first. Only the tags the run changed are written, so nothing else in the file moves.
  - Each file is written like any other: through the undo journal, and proved by its audio check
    unless `prove_writes` is off. A failed proof puts it back and stops the undo, and so does
    Ctrl-C, after the albums under way.
  - The undo keeps its own record, naming the run it undid under `undoes`, so it can be undone in
    turn, which puts the run's values back on. Its finishes never count for `--resume`, so albums
    it put back are measured again. Run with no name again, `undo` never picks an undo, and passes
    over a run that's been undone, unless that undo left files alone for `hard_links`.
  - What a record can't reverse stays as the run left it, and the summary says how much: an
    upgrade to ID3v2.4 or APEv2, old ID3v1, Lyrics3 and MusicMatch tags, whose contents moved into
    the new tag, and old `RVA2` and `RGAD` frames. Names come back in upper case. A tag held more
    than once with different values gets only its first back, which is the one players read, and
    the summary counts those files.
- **`--resume` skips an album only if the latest word on every one of its files is a finish**,
  across all records, read oldest first. They all have to come from one finished album with the
  same number of tracks, with the same versions of Dr. Audiofile and rsgain, the same settings apart
  from `jobs`, those of graphs and CUE Medic, which write no tags, and `discs_apart`, whose albums
  are already told apart by their files, and each file's size and modification time unchanged. Anything else is measured
  again, which only costs time. That covers a failed file, an album a crash cut short, and a later
  run that started writing a file and never finished, whatever an older record says. Tags are
  still read first, because albums can't be grouped without them, so it saves the measuring and
  the audio checks. `--missing-only` is no substitute: it only asks if tags are there, so it would
  also skip albums whose values are wrong.
- Never write a file whose rsgain row didn't verify (§1).
- Ctrl-C / quit during a run:
  - Kill or let die the running rsgain processes.
  - **Finish writing any album whose writes have started**, so an album never ends up with
    mixed album gains.
  - Start no new albums.
- Write errors on one file (permissions, NAS hiccup) are reported. Other files and albums
  continue.
- Only regular files are read. A pipe, socket or device with a music file's name is left out and
  counted, since reading one could wait forever (a pipe named `song.flac` would hold `check` and
  `scan` up for good). Symlinks are followed, and each folder is walked once, so a symlink back up
  the tree can't send the walk round forever, and an album reached two ways is found once.
- Leave out what isn't music: `._*` AppleDouble files, `@eaDir`, `#recycle`, `#snapshot`,
  `lost+found`, and hidden folders, meaning a dot and then a letter, like `.cache` or `.Trash-1000`.
  Other dotfiles are processed. Albums can start with a dot too, like `...And Then Some` and `.5 The
  Half Measure`, and those aren't hidden. One like `.hack` can't be told from a hidden folder, so
  every run says how many it left out and names one, and a hidden folder named on the command line
  counts.
- **Pictures and videos are left alone**: Dr. Audiofile is for audio. A file is judged by its bytes,
  not its name (`src/content.rs`). JPEG, PNG, GIF, WebP, TIFF and BMP pictures, MPEG program and
  video streams, MPEG transport streams and AVI are known by their first bytes. An MP4 is known by
  its tracks: one with a video track, or with no sound track, isn't audio, but still pictures in a
  track, like an audiobook's chapter art, aren't video. HEIF and AVIF pictures share MP4's box
  format and say so in their brand. Only a sure sign counts, so a damaged audio file still gets
  checked. Each one is listed as `not audio:` with what it is, and it doesn't make a run fail. Of
  37,378 files in a real library, that's 11: a DVD's three jacket pictures, which are MPEG-2 video
  stills named `.MP2`, and eight music videos.

**Any name works.** Linux lets a name hold anything but a slash and a NUL, and it needn't be text at
all. `tests/oracle/names_check.py` holds Dr. Audiofile to all of this:

- Paths stay bytes from start to finish, in the journal too, so a name that isn't valid UTF-8 is
  written back exactly. Wherever one has to be shown, in the terminal, a graph's title or a run
  record, its bad bytes show as `\xE9`, which is what's there, and never as a replacement
  character. `--resume` measures such an album again rather than risk taking the name for a
  similar one.
- A row of rsgain's output is found by the name it has to start with. Names can hold tabs and
  newlines, so splitting the output into lines or columns first would misread them.
- rsgain gets relative paths as `./name`, so that none can pass for an option or a URL. FFmpeg gets
  `file:name`, and `flac` reads a pipe.
- A file's temporary twin is `.draudio-<owner>-<number>`, where the owner is the journal's (§6),
  because a name built from the file's own wouldn't fit beside a name as long as the disk allows,
  which is 255 bytes and not 255 characters.
- A graph's name is cut to fit if it has to, between characters, with a hash of the whole name so
  that two long names that start the same don't share a graph.
- Everything printed goes through `printable`, which shows controls and what can turn text around
  as escapes like `\u{1b}`. A name would otherwise reach the terminal as a command to it, or as a
  line of output it didn't write. It does the same for a replacement character. All other text
  prints as it is, so how an emoji looks in a terminal is down to the terminal's own font.
- No replacement character is ever written into a file. Text that doesn't decode stays as its
  original bytes, or if it's an old tag with nothing else to go on, it's dropped like any other
  garbage. A replacement character written back would be permanent, and it would show up as a box
  in every player.
- Locales change nothing. rsgain prints `.` as its decimal point in every one tested, including
  those that write a comma, and tag keys compare in ASCII, so a Turkish locale finds `TITLE`.

## 7. User interface

### TUI (default when run in a terminal)

`draudio` with no command opens the TUI on the folders named, or on the Music folder that
`xdg-user-dirs` names in `$XDG_CONFIG_HOME/user-dirs.dirs`, else `~/Music` (`xdg::music_dir`).
A folder named like a command needs a `./` in front. Without a terminal it says to use `scan`, and
exits 2.

The flow is *select → Calculate → review → Save*, and it runs the same two halves as `scan`:
`scan::prepare` measures, checks and plans an album, writing nothing, and `scan::commit` writes it.
So what the review shows is what gets written, through the same journal, proof and run record, and
`draudio undo`, or `u`, takes back a TUI run like any other. Before the screen opens, it runs
`Journal::recover`, chooses rsgain with `rsgain::choose`, and finds the decoders, and its log says
what was found.

- **Library pane**: a tree of artist ▸ album, from reading tags only, with a count of files read
  while it loads. An album is listed under the album artist most of its files name, then the
  artist, then the folder above it. Artists start unfolded when there are 20 or fewer.
  - Each album shows its file count, its formats (`FLAC`, `MP3, M4A`), what listening found
    once it has (*1 damaged, 3 lossy*), and its status: no gain tags, some, tagged, finished by an
    earlier run (as `--resume` judges it, below), then waiting, calculating, listening, drawing
    graphs, *N would change*, up to date, left alone (for damaged audio, hard links or a read-only
    file, before *Save* or found by it), saved, or failed.
  - Albums of one artist with one title, like editions or a FLAC and an Ogg copy, show where their
    folders differ, without the folders they all start or end with: `(music)` and `(ogg/flac)`.
    Names that don't fit are cut short at a whole character, keeping half the room for that, so
    the count and status stay in sight at the right.
  - `/` filters by artist, album or folder.
- **Selection**: space selects an album, or all of an artist's. `a` selects every album shown,
  `n` none. With nothing selected, a command works on the album or artist under the cursor. Two
  select what `scan`'s options would measure, by the same tests:
  - `m` every album shown that's missing a gain tag the settings call for, as `--missing-only`
    measures them (§5).
  - `r` every album shown that no earlier run finished, as `--resume` measures them (§6): with the
    same versions, the same settings, and every file as that run left it. Which albums those are
    is worked out away from the screen from the run records, when the library is read, and again
    after a change of settings, a *Save* or an undo. It needs rsgain, whose version is part of the
    test.
- **Calculate** (`c`): `jobs` albums at a time (§1). A gauge shows how many are done, an estimate
  of the time left from the albums so far, and which are running, and the log lists each one as
  it finishes. Nothing is written. With `check_health` on, each file keeps inspect's report, as
  `scan --inspect` does, at no cost, because the health check has decoded and listened to it
  anyway. With it off, nothing is decoded, so there's no report, and `i` gives one.
- **Inspect** (`i`): listens to every file of the chosen albums, as `draudio inspect` does, and
  writes nothing. It needs no rsgain, only FFmpeg or flac, and runs `jobs` files at a time, not
  albums, so that one long album doesn't take a single job. The log says what each album's files
  came to. What it finds stays with the album, through Calculate and Save, since neither changes
  the audio. Meanwhile one more thread compares each album's files with the rip logs beside them,
  an album at a time, and what a log says of a file ends its report, whichever comes first: the
  log says how many were proved as ripped, how many weren't, and how many couldn't be. A file that
  isn't as ripped is marked `not as ripped`, beside `lossy` and the rest. Inspecting an album again
  replaces all its logs said before, since a log may be gone. That thread is one of the job's own,
  so nothing regroups the library while it still has albums to report on by their places in it.
- **Graphs** (`p`): a spectrogram of each file of the album under the cursor, filling the screen,
  with inspect's report under it. `←` `→` go through its files, and `↑` `↓` go to the album before
  or after, which the library's cursor follows. It's drawn by the same code as the graphs
  `scan --graphs` saves, at the screen's own size in pixels, so it's as sharp as the terminal
  allows. Nothing is written. Each file is decoded when it's shown, and the next one is drawn
  while it's looked at, so moving on is quick. What's heard on the way stays with the album, as
  with `i`. It needs FFmpeg.
  - A terminal that can show pictures gets one, through kitty's graphics protocol (kitty, Ghostty,
    WezTerm) or else Sixel (foot, xterm, mlterm, Konsole, Windows Terminal, and tmux built with
    it). Before the screen opens, the terminal is asked which it takes and how big its cells are,
    and the window's size in pixels is asked again before each picture, so a bigger font gets a
    picture to fit. `DRAUDIO_GRAPHICS` set to `sixel`, `kitty` or `blocks` says instead, for a
    terminal that answers wrongly. A Sixel picture is a little short of its space if it has to be,
    since Sixel goes six rows at a time and a picture mustn't run into the border.
  - Anywhere else, and in less room than a graph's labels need (640x240 pixels), it's drawn in
    blocks: two coloured squares a cell, the plot alone, with its frequencies and times as text and
    a dashed line where the audio stops, if that's a finding. `b` switches between a picture and
    blocks.
  - A picture isn't part of the screen's text. It's sent after each frame, over cells the frame
    leaves alone, and taken down once it's no longer what's wanted: a kitty picture by asking, and
    Sixel by clearing the screen, which then draws every cell again. The viewer has no popups, so
    nothing is ever drawn over one.
- **Graphs beside the files** (`d`): after asking, saves a graph beside each file of the chosen
  albums, as `scan --graphs` does: `<name>-spectrograph.png`, at the size `[graphs]` sets (§1), in
  place of the last one, and taking that name only once it's whole. It listens to each file too, as
  `i` does, and the review says where each graph went. It writes nothing else, and needs FFmpeg.
- **Review pane**: the album under the cursor. Under each file's name comes inspect's report on
  it, if it's been listened to, in inspect's words: sample rate, channels, length, peak and
  average, quiet stretches, where the frequencies stop, whether it's whole and how far that's
  proved, and any damage, silence, lossy encoder's marks or upsampling, coloured by which. `v`
  shows all of it, or only what stands out. Long lines wrap under their own indent. Then, before
  it's calculated, the file's gain tags as they are. After, its changes as `TAG  old → new  kind`,
  with the tag named as files hold it (`REPLAYGAIN_TRACK_GAIN`) and R128 values in dB too, since
  RFC 7845's 256ths of a dB say little. Files left alone and files that can't be written say so,
  and after a save, whether each write passed its proof. Tab moves into it to scroll.
- **Save** (`w`): asks, then writes every calculated album that would change, under one run
  record. A file changed since it was calculated stops its album with nothing written, and the
  album says to calculate it again (§6). Calculated albums with nothing to write go in the record
  too, as a scan enters every album it measures, so `--resume` and `r` pass over them. Each file
  written has its tags read again, so the library holds what's in it. `A` saves by itself after
  each Calculate.
- **Undo** (`u`): the runs on record, newest first, in `draudio undo --list`'s words, with the
  cursor on the one `draudio undo` would pick. Enter asks, then puts back what that run changed,
  as `draudio undo` does, through `undo::undo_album`: only into files that still hold what it
  wrote, through the journal and the proof, under a record of its own, so it can be undone in turn,
  and an undo picked from the list puts its run's values back on. The log says what came of each
  album and sums it up in `undo`'s words. Albums it put files back in have their tags read again,
  and need calculating again. A run of CUE Medic is left to `draudio undo`, since the TUI doesn't
  cut, and nothing is undone while albums are being worked on.
- **Discs apart** (`B`): makes each disc of the release of the album under the cursor an album of
  its own, named `Box Set (disc 3)`, or all its discs one album again, saved in `discs_apart` as
  `settings discs-apart` does (§4). The library is grouped again without reading the files again:
  an album whose files are the same keeps its calculation, selection and graphs, and the new ones
  are selected if their files' album was, and need calculating. Not while albums are being worked on.
- **Compare** (`C`): compares the two albums selected as `draudio compare` compares two folders
  (§9), each album's files in the order they play, A the one the library lists first. The report
  is the command line's own lines, made by the same code, so the two can't say different things,
  with the verdict coloured by how it came out, as the exit code would be: the same audio, not, or
  something left out. `v` shows it as `-v` does, and the wheel scrolls it, by the rows its lines
  wrap to on the screen, or its end couldn't be reached. It reads every file's
  audio and writes nothing, and nothing else starts until it's done. Its screen can be closed
  while it reads, and opens again with the report if nothing else is open by then. The log keeps
  the verdict.
- **Quitting**: `q` while albums are being worked on lets the running ones, or the files being
  listened to, finish and starts no more. A comparison is left, since it only reads: `q` quits at
  once. A second Ctrl-C quits at once, and the journal covers any edit it cuts short.
- **Settings screen** (`s`): every setting of §1 in its group, Opus and graphs in their own, each
  with its value, the file it comes from or `default`, and what it does. It also shows the rsgain
  and decoders found.
  - Enter turns a switch over, moves a choice to the next one, and asks for anything else to be
    typed. `r` resets one setting, `D` restores every default after asking, and `p` imports
    Picard's settings.
  - Each change goes through the same code as `draudio settings set`, so the user's own file keeps
    its comments. If the settings then don't load, such as `tidy_moves_audio` without
    `check_health`, the file is put back and nothing changes. The command line does the same.
  - Albums calculated under the old settings have to be calculated again before they can be saved.
- `?` shows every key.
- **The mouse**: a click on a row goes to it, on an album's box selects it, and on an artist opens
  or folds it. A click on a key in the bar at the foot presses it, each part of `a/m/r/n` its own.
  The wheel moves through the library, the review, the settings or the runs, whichever it's over,
  and through the files in the graph viewer. A popup takes a click on `y` as `y` and any other as
  any other key, and help closes at a click. While the settings or the runs are open, a click goes
  to a row of theirs or a key in the bar, never to what's behind. What a click lands on is recorded
  as the screen is drawn, so it's always what's shown there. The terminal is asked for clicks and
  the wheel only, in SGR's form (modes 1000 and 1006), not for movement, which would wake the screen
  at every move, and gets them back on every way out, a panic included. While it reports them, the
  terminal's own selection is shift and drag.
- **Nothing on the screen can steer the terminal.** Tags, artist and album names go through
  `printable`, and paths through `printable` over `shown`, because `shown` keeps a name exactly for
  run records, escape characters and all. Escapes, newlines and direction overrides show as
  `\u{1b}` and so on, and bytes that aren't text as `\xFF`.

### Headless mode

For unattended or overnight runs (same binary):

```
draudio scan [--dry-run] [--missing-only] [--resume] [--graphs] [--inspect] [--jobs N] [-v] PATH...
draudio check [--fast] [--jobs N] PATH...
draudio inspect [--graphs FOLDER] [--jobs N] PATH...
draudio logs [--jobs N] [-v] [--log FILE]... PATH...
draudio compare [-v] A B
draudio cue-medic [--dry-run] [--jobs N] [-v] [--no-scan] [--graphs] [--inspect]
                  [--log FILE]... [--from IMAGE] [--toc TOC] [--musicbrainz] [--accuraterip]
                  PATH...
draudio settings [show | new | set NAME VALUE | reset NAME | import-picard [INI]
                  | discs-apart PATH... | discs-together PATH...]
draudio undo [--dry-run] [--list] [--jobs N] [-v] [RUN]
```

Every command takes `--config FILE` (§1).

**One run can do everything**: `scan --graphs --inspect -v` checks and listens to each file, tags
it, draws its graph beside it, and prints `inspect`'s report on it, with the tags that changed,
under its name, so that one command does the whole lot. It costs nothing extra: the
report and the graph come from the audio the health check already decoded. `--inspect` changes
nothing that's written, so a dry run plans the same with it or without it.

`check` runs the audio health check of §9, listens to each file, and writes nothing, so it's safe
anywhere. It exits 1 if a file is damaged, unreadable or silent. Marks of a lossy encoder are worth
knowing but aren't a failure.

`inspect` prints everything measured about each file. With `--graphs` it also draws a spectrogram of
each into `FOLDER`, which is the only thing it writes. No graph ever replaces a file: a name that's
taken gets ` (2)` and so on.

Its report ends with what the rip log beside a file says of it, if one does, as `draudio logs` would
judge it (§9): `Rip log: bit for bit as ripped, track 3 of EAC V1.3's rip`, or `not the rip` with
how, or that it matches only the AccurateRip checksum, is an image never cut, is a track of an image
cut somewhere else, or isn't in any log there. A file inspected alone is still compared with every
file its log covers, since a disc's files are judged together: the log is found in the file's folder
or up to two above it, or in a folder beside it holding another disc of its release, as the search
of `draudio logs` finds them. A path is looked above from where it really is, however it was typed,
and of the folders beside it only another disc's is read, never a whole library kept in one flat
folder. Folders with logs are compared first, `--jobs` at a time, and a file no log covers gets no
line. `scan --inspect` and *Calculate* don't compare logs.

`scan --graphs` also draws a graph beside each file, named `<name>-spectrograph.png`, from the audio
the health check has already decoded, so nothing is read twice. It's a write like any other, so a
dry run draws nothing. Each graph takes the place of the last one under that name, and only takes
the name once it's whole. Its audio is let go of as soon as it's drawn, so an album's worth doesn't
stay in memory, and only what it draws is kept while it's decoded. For a FLAC that passed its check,
whose header says how long it is, that's the stretches its FFTs fall on, a small part of a long
recording; anything else keeps all its audio, and a FLAC that decodes to another length than its
header says is decoded again, so a graph is never drawn from the wrong samples. `inspect --graphs`
and the TUI keep the same way. Damaged files get one too, since that's where a graph says the most.
A graph that can't be saved never stops the tags: it's reported, and the run exits 1. `--graphs`
needs FFmpeg, and draws even with the health check off. Albums that `--resume` or `--missing-only`
skip, or that rsgain can't measure, get none, and formats `check` doesn't cover (Musepack, TAK 1.0,
Monkey's Audio before 3.80) are reported as having none. Two files that differ only by extension
would share a graph, with the later one winning. The library has none.

A graph's title is the file's name in GNU Unifont 18 (`assets/unifont`), so it needs no fonts on
the system. Names are composed first, Arabic letters are joined up, right-to-left text is turned
around by the Unicode bidirectional algorithm, and each combining mark goes where Unifont's own
table says, on the letter before it.

**No box ever reaches a title.** Unifont draws boxes itself, as ordinary glyphs, so they're taken
out as it's read in, and each kind goes its own way:

| What | How it shows |
|---|---|
| Everything Unifont really draws: 88,162 letters, including every modern script, all emoji, and musical and mathematical symbols | As itself. Emoji are in one colour, and sequences show their parts: a family is four people |
| Characters with no drawing here, which is 77,505 of the 155,063 in Unicode 16: rare and historic Chinese characters, Tangut, Egyptian, Cuneiform, Anatolian and Bamum | As their code, like `U+20BB7` |
| Code points that aren't characters, or aren't assigned yet | As their code |
| Joiners, selectors, soft hyphens, fillers, controls, skin tone swatches, keycaps' frames and the tags in some flags | Nothing, because they have no look of their own |
| The letters that make up flags | As plain letters, so 🇨🇦 is `CA` |
| Bytes that aren't text | As `\xE9` |
| A replacement character that's really in a name | As `?` |

⬛, □, 🏧 and 🅰 are real characters that happen to be boxes, so they stay. Scripts that need shaping,
like Devanagari, show their letters without it, and Persian letters aren't joined up. None of this
touches the file or its name.

Graphs are PNGs with a palette, one byte a pixel, because a spectrogram is too noisy to compress:
about 1.4 MB each at the default size. At 1380x488, RGB took 870 KB where a palette takes 380 KB. The colour map has 240 steps of about 0.4 dB to fit,
which can't be seen. Navidrome only takes art from `cover.*`, `folder.*` and `front.*`, and Plex from
`album`, `cover`, `default`, `folder` and `poster`, so these aren't mistaken for album art, and
Picard's `move_additional_files` pattern moves them with their albums.

A graph's top is half the file's sample rate, the highest frequency the file can hold: 22.05 kHz at
44.1 kHz, 48 kHz at 96 kHz. One scale for every file would leave a black band over a CD rip that looks
just like a lossy encoder's cut-off. Loud, bright music reaches the top edge and can look cut off
there, so the README and the help for `--graphs` say it isn't.

`graphs.width` and `graphs.height` (§1) size every graph, from `scan` and `inspect` alike. The
margins stay the same, so everything added goes to the plot, and the ticks on both axes get closer
as there's room for them. A plot over 1,024 rows tall gets a longer FFT, doubling as the rows outgrow
it, so 3840x2160 uses 8,192 points in place of 2,048. A row with no bin of its own would be drawn as
missing audio, and spreading the same bins over more rows wouldn't show anything new. A longer FFT
sees closer frequencies but blurs time a little more, and because levels are measured as a sine's,
noise-like sound draws about 3 dB darker with each doubling, while a steady tone doesn't change.
Size changes nothing in a file, so `--resume` doesn't compare it.

| Size | Each graph | The library's 37,363 files | 66 tracks at 12 jobs, decoding included |
|---|---|---|---|
| 1380x488 | 0.4 MB | 14 GB | 2.6 s |
| 1920x1080 (the default) | 1.4 MB | 52 GB | 3.1 s |
| 2560x1440 | 2.6 MB | 96 GB | 4.0 s |
| 3840x2160 | 5.8 MB | 218 GB | 6.3 s |
| 7680x4320 | 17 MB | 619 GB | 20.5 s |

`scan --dry-run` does everything a run does except write: it reads every tag, groups albums,
measures them with rsgain, runs the health check, and reports what would change and why. It doesn't
run `Journal::recover` either, because that can write. Each writer has a `plan` that decides what
to change, and `apply` starts with the same `plan`, so the two can't disagree.

Without `--dry-run`, `scan` writes:

- `Journal::recover` runs first, leaving alone the entries of any other draudio still running
  (§6). If an entry's file can't be reached, the run stops: writing to that file now would be
  undone when the entry finally runs.
- Every file's tags are worked out before the first write to an album, so a gain no tag can hold
  fails the album with nothing written.
- It reports what was written, cleaned and proved, separately, and where the run's record is.

Exit status 0 = ok, 1 = some files failed, a write failed its proof, the record couldn't be added
to or the run was refused, 2 =
rsgain unusable, 130 = interrupted. A second Ctrl-C quits at once, and the journal covers any edit it cuts short.

## 8. Verification

1. **Unit tests**: settings parsing, rsgain argument building, value formatting, the RFC 7845
   limits, grouping.
2. **Format round-trip tests**: generate clips with ffmpeg, write, then assert:
   - each tag is present exactly once, upper case, with the exact value;
   - every non-RG tag is unchanged;
   - the audio bitstream md5 is unchanged (`ffmpeg -map 0:a -c copy -f md5`);
   - timestamps are kept when that setting is on;
   - a second run writes nothing (file hash unchanged).

   Cases: ID3v2.3 + v2.4-only frames + ID3v1, bare MP3, MP2, lower-case keys, the same key
   twice in different cases, stale `_RANGE` tag, R128 in FLAC left alone, every Opus mode, a quiet
   Opus clip with a loud peak keeping its true -23 LUFS gain, an album mixing Opus and FLAC, MP4
   freeform keys, the `.mp4` extension, WavPack + ID3v1, Opus inside `.ogg`, and the `.oga`,
   `.spx` and `.aif` extensions.
3. **Real music**: the test data folder, `$DRAUDIO_TESTDATA`, which isn't part of the project, holds
   in `music/` 65 FLACs and one M4A across four albums, none with ReplayGain tags yet.
   `tests/real_music.rs` runs the whole pipeline on a copy of it (`cargo test --release --test
   real_music -- --ignored`); the battery sets the variable itself. On btrfs the copy is a reflink,
   instant and taking no extra space. Use `DRAUDIO_KEEP=<dir>` to keep the results for checking with
   `flac --test`, `metaflac`, FFmpeg and GStreamer. Beside `music/` it holds `mp3/`, `m4a/`, `ogg/`,
   `tag-samples/` and `packed/`, and `draudio-tests.toml`, which says which of its albums each
   oracle script uses: an album ripped track by track beside its EAC log, one beside its dBpoweramp
   log, the albums `safety_check.py` and `tui_check.py` write to, and a damaged MP3 for
   `terminal_check.py`. So the project names none of them. `tests/oracle/workdir.py` reads it, and
   `tests/oracle/draudio-tests.example.toml` shows what goes in one.
4. **Crash safety**: cut a real edit off at every byte, and land its sectors in random order, then
   check recovery restores the file exactly. Refused writes (`/dev/full`, read-only files) must
   lose nothing. A real power cut and a NAS dropping mid-write are still untested.
5. **Reader check**: `tests/oracle/format_check.py` encodes real audio for every format FFmpeg can
   make, plain, tagged and with a 100 KB tag, and writes tags through Dr. Audiofile. Mutagen must
   read every other tag the same, FFmpeg must see every packet unchanged and decode without an
   error, FFmpeg and GStreamer must read the gain tags, and `draudio check` must pass the file and
   fail a cut-off copy. Monkey's Audio, Musepack and TAK have no encoder in FFmpeg, so their tags
   are only unit-tested on stand-ins. `tests/oracle/id3_check.py` and `tests/oracle/mp4_check.py`
   compare every real library tag the same way.
6. **Audio health**: `tests/oracle/health_check.py` damages copies of real files and compares
   `draudio check` with `flac --test` (§9). `tests/oracle/decode_check.py` does the same for every
   other decoded format on freshly encoded audio, and fails on any false alarm.
7. **Listening**: `tests/oracle/sound_check.py` puts real tracks through lossy encoders and back to
   FLAC. They have to be found, and untouched cuts of the same audio have to pass. Silence, audio too
   quiet to hear, ALAC made from an MP3, upsampled audio and files cut short are all tested too.
   `test_high_rates` makes every cut 96 and 192 kHz with FFmpeg's resampler and SoX's, plus noise
   made at 48 kHz, which must all be found; noise made at 96 and 192 kHz, which must pass; and the
   lossy fakes that rely on dropouts made 192 kHz, which must be found as often as at 44.1 kHz.
   The build before it fails 4 of its checks.
8. **Whole runs**: `tests/oracle/scan_check.py` runs `draudio scan` for real on local copies. A run
   must do what its dry run said, keep every packet and every other tag, and bring tracks to
   -18 LUFS once FFmpeg applies the tags. It also covers Ctrl-C, a crash found at the next start,
   an edit that can't be undone yet, and files that can't be read or written. A messy library in
   six formats has to come out with exactly the right tags, and a fake `flac` that fails on cue has
   to get a file put back byte for byte, with its timestamps, a new file abandoned, and the next
   album never started. Never test a guard by running a write at the thing it guards: test what
   it decides, without writing.
9. **Cross-check against real tags** (read-only): an album of two discs and 25 tracks that
   Picard 2.13 tagged.
   - With sample peak, no AES77 and reference loudness on, the computed values must equal the
     tags already in those 25 files, with either rsgain.
   - With true peak + AES77 (rsgain 3.8), the album gain and peak must be the values noted for it.

10. **Any name**: `tests/oracle/names_check.py` puts over 100 hostile names through `scan`, `check`
   and `inspect`, one at a time and all at once, as files and as folders and in every format, and
   judges each by what's in the files afterwards. It covers every kind of space and symbol, names
   that look like options, URLs and rsgain's own output, controls, bytes that aren't text, every
   major script, and names as long as a disk allows. It also covers 12 locales, command lines,
   settings in unusual places, tags in every encoding, tags that don't decode, gain tags that make
   no sense, album names that differ only in encoding, and a crash on a name that isn't text. No
   output may be anything but valid UTF-8, and no replacement character may appear in any output,
   record or tag. `src/sound/font.rs` checks that the font it reads in holds no boxes, and that no
   character in Unicode can stop a title.
11. **Everything that can go wrong around a write**: `tests/oracle/safety_check.py`. On copies of
   real albums in four formats, plus albums in eight formats with no room for their tags, so that
   every write shifts, grows or copies something, with `force_tidy` and `tidy_moves_audio` on: other
   draudios starting while a scan writes, two scans of one library at once, kills at random moments
   and kills timed to land mid-write, a disk that fills up partway (`RLIMIT_FSIZE`) at four sizes,
   an undo killed partway, symlinks, a pipe, a loop, a folder that can't be written to, and every
   format spoilt ten ways. New copies have to keep each file's owner, group, permissions, ACL and
   extended attributes, in four groups and three modes. Files with a second name are run in each
   `hard_links` mode, in an album written by copies and one edited in place, then killed mid-write
   in `keep` and `split`: `leave` writes nothing in their albums, `keep` leaves one file that every
   name sees, and `split` leaves the other name untouched and findable by the inode on record. Two
   names of one file in one album are written once by `keep` and put back once by its undo, which
   `leave` refuses for the album as a whole, and `split` records only the name it really split. A
   read-only file leaves its album unwritten, in place, as a copy and under `keep` and `split`, and
   the run finishes; once it's writable, `--resume` tags it, and an undo left whole by it finishes
   when run again. Every file has to keep every audio packet, hold all its old tags or all its new
   ones, leave no copy behind once the next draudio starts, and end up byte for byte as an
   undisturbed run leaves it once a run is let finish.
12. **The TUI**: `tests/oracle/tui_check.py` drives it by its keys in a tmux server of its own.
   Looking (listening, the graph viewer, the filter, settings, help) changes no byte, time or
   folder; Save writes byte for byte what `scan` writes; a file changed between Calculate and Save
   isn't written; closing the terminal mid-Save leaves every file whole for the next start to
   finish; q mid-Save finishes the albums under way; `d` adds a graph beside each file and
   nothing else; `u` undoes a Save, and that undo, byte for byte as `draudio undo` does, with
   records `undo --list` shows; `r` selects what `scan --resume` would measure, with an album
   found up to date by a Save passed over; clicks and the wheel, sent as a terminal sends them,
   do what's under them, with the mouse given back at the end; and `C` shows every line `draudio
   compare` prints for the same two albums, writes nothing, and doesn't keep `q` waiting or leave
   a decoder running.
13. **Real terminals**: `tests/oracle/terminal_check.py` runs foot and Ghostty on a headless GNOME
   Shell with a private D-Bus session. draudio has to pick Sixel in foot and kitty's protocol in
   Ghostty by asking, send pixel for pixel the graph `inspect --graphs` saves at that size, show it
   on the screen pixel for pixel, swap it for blocks and back to the same pixels, leave nothing of
   it behind once the viewer closes, and draw twice the pixels at a scale of 2. It records what
   draudio sends with a pty relay of its own and decodes Sixel itself, since ImageMagick 7 can't.
14. **Packaging**: `tests/oracle/packaging_check.py WORK` holds the menu entry and the AppStream
   metadata to `desktop-file-validate` and `appstreamcli`, and the icon to its contrast (§11). It
   installs into folders with awkward names, has GLib read the menu entry back as a desktop does,
   and takes it all out again. In a clone it makes a release commit, whose version has to be its
   time.
15. **All of it**: `tests/oracle/battery.py TESTDATA WORK` runs clippy, the unit tests, the
   real-music tests with and without tidying, and every check above that runs on local copies, then
   proves the test data, the user's settings and the user's state folders were never touched.
16. **The Flatpak**: `tests/oracle/flatpak_check.py TESTDATA FLATPAK WORK` installs it for a user whose
   home folder is in WORK, and has `check`, `scan` and `undo` leave copied albums byte for byte as
   the native program leaves them. The tools it brings have to be new enough, its menu entry has to
   start it, a name that isn't text has to get through, and an image CUE Medic cuts has to land in
   the desktop's trash and come back. On x86_64 it checks an aarch64 Flatpak under QEMU, in a
   container, against the x86_64 program, which is no test of real ARM hardware. FFmpeg's MP3 decoder
   rounds differently on ARM, so there a peak may be one 16-bit step (1/32768) out, and nothing else.
   The battery doesn't run it, since it needs a Flatpak built.

## 9. Audio health

A file's tags can be perfect while its audio is damaged, so Dr. Audiofile checks that too. The check
only reads. Lost audio can't be put back, so it reports which files need replacing and repairs
nothing. The real fix is a better copy of the file.

**What happens to a damaged file is `skip_damaged`'s choice** (§1). rsgain only hears the audio
that's left, so a damaged file's gain isn't its song's, and it pulls its album's gain too: 76
seconds left of a hollow track measured +5.57 dB beside neighbours around -3 dB.

| Choice | The damaged file | The rest of its album |
|---|---|---|
| `album` (default) | Left exactly as it was, any old gain tags included | Left exactly as it was, and not measured |
| `file` | Left exactly as it was | Measured and tagged without it, so its album gain is the other tracks' |
| `nothing` | Tagged like any other file, from the audio it has left | Measured with it |

Whatever the choice, each damaged file is listed with what's wrong and what was done, as `damaged,
left alone:` or `damaged:`, the summary counts each kind and says the fix is a better copy, and the
run's record keeps it under `damaged` (§6). `album` is the default, to re-rip before an album gets
tags that don't count every track. An album whose every track is damaged is left alone under `file`
too. Damage means what this check finds, so an album whose tracks all end a second or two early,
like one real soundtrack's, is left alone by the default.

`scan` runs the check before measuring each album, so that a damaged file can be left out of the
measuring, and the TUI will run it as part of Calculate, behind an "Check audio health" setting
that's on by default, and show damaged files in the album's status and the review pane. It reads
each whole file a second time, besides rsgain's reading, so turning it off makes a big run over
a network share faster, but it also turns off the proof of each write (§6) and `skip_damaged`, since
nothing else finds damage.

| Format | Check | Finds |
|---|---|---|
| MP3, MP2 | Follows every frame by the length in its header, compares the count with the Xing or Info header if there is one, compares the audio with the encoder's CRC in the LAME tag if there is one, then decodes with FFmpeg | Stretches that aren't audio, audio that stops early, frames that won't decode, changed bytes where there's a CRC, and volume edits |
| FLAC | Follows every frame by its number, and checks each frame's CRC-16 and the total sample count in `STREAMINFO`, then decodes the whole file with `flac --test` | Changed bytes, missing frames, audio that stops early, frames that won't decode, and audio that doesn't match its MD5 |
| M4A, MP4 | Follows every audio sample through `stsz`, `stsc` and `stco`, checks it's inside the file, then decodes with FFmpeg | Audio that stops early, and frames that won't decode |
| Ogg | Checks every page's CRC-32 and number, and that the last page is marked, then decodes with FFmpeg | Changed bytes, missing pages, audio that stops early, and packets that won't decode |
| WAV, AIFF | Compares the audio chunk's size with the file | Audio that stops early |
| WavPack | Follows the sample numbers in each block, and the total in the first, then decodes with FFmpeg, which checks each block's CRC, as CUE Medic does, counting the samples against the total | Changed bytes, missing blocks, damaged block headers, and audio that stops early |
| Monkey's Audio, TAK | Reads the header, then decodes with FFmpeg as CUE Medic does, which checks every frame's checksum, in Monkey's Audio a CRC of its decoded samples, in TAK a CRC-24 of the coded frame, and counts the samples against the header's length | Changed bytes, a damaged header or seek table, audio that stops early, and frames that won't decode |
| Musepack, TAK 1.0, Monkey's Audio before 3.80 | Not covered: FFmpeg can't decode the old TAK and Monkey's Audio, and Musepack isn't done yet | |

- **FLAC is decoded by the reference decoder.** `check` hands `flac --test` the file through a
  pipe, so it's only read once, after taking off any old tags, because `flac` fails a file for
  those even though its audio is whole. A file with structural problems isn't decoded as well,
  since it's already known to be damaged. `flac_command` says which `flac` to use. A frame can
  match its CRC and still be shorter than its own data, which only a decode shows: two real
  tracks have one, cut short and given a fresh CRC.
- **Everything else is decoded by FFmpeg**, which `ffmpeg_command` names. `-max_error_rate 0` makes
  it exit 69 if any packet fails to decode, and nothing else gives that code, so no log text has
  to be parsed and a missing decoder can't look like a damaged file. Any other failure means
  FFmpeg couldn't try, so the file counts as not decoded and isn't reported, except for WavPack,
  Monkey's Audio and TAK below. `-err_detect crccheck`
  turns on the checks decoders skip by default. A file that fails gets a second run with
  `-xerror`, which stops at the first bad frame, to say where it is.
- **For WavPack, Monkey's Audio and TAK a failed checksum is fatal**, with `-err_detect
  crccheck+explode`. Without `explode`, FFmpeg logs a WavPack block whose CRC is wrong, hands on its
  wrong samples, and exits 0, so `check` would pass such a file as matching its checksums. In music
  a changed bit mostly throws the decoder off as well, which is why the damage `decode_check.py`
  made was found anyway; in audio as dense as noise the block still decodes, and only its CRC shows
  it. `decode_check.py` has such a file, made by the reference `wavpack`, with four kinds of damage
  only `explode` finds, a zeroed 4 KiB sector among them. The other formats keep plain `crccheck`,
  since `explode` would make minor faults in real MP3s count.
- **WavPack, Monkey's Audio and TAK are decoded the one way CUE Medic decodes them**
  (`pcm::ffmpeg_decoding`), and held to their header's length, wherever the header is of a kind CUE
  Medic cuts: anything FFmpeg says fails the file, even if it ends well, and the samples that come
  out are counted. Spoiling every byte of the headers of a WavPack and of FFmpeg's Monkey's Audio
  and TAK samples in turn shows why: of the 299 copies whose audio changed, a looser check missed
  79: a Monkey's Audio file whose seek table is damaged, which FFmpeg decodes only partway,
  silently, and ends well (up to 10 MB of 10.7 MB gone), a WavPack whose first block says too many
  samples or the wrong rate, which FFmpeg decodes to the wrong audio and ends well, and files FFmpeg
  wouldn't start on, which passed as checked without decoding. FFmpeg refusing one of these formats
  is damage, if it has the decoder (`-h decoder=NAME` says so, and status 8 is a missing decoder),
  since only the header has been read and it's one FFmpeg takes. A signal stopping FFmpeg (status
  255) proves nothing. `decode_check.py` makes the same sweep in the battery. Lossy hybrid,
  floating-point and DSD WavPack, which FFmpeg decodes but nothing cuts, are decoded as the other
  formats are. Monkey's Audio's header has no checksum of its own, so a version no release writes
  (one byte spoilt) reads as one FFmpeg doesn't know, and is not covered, the one thing the sweep
  allows. Values no encoder writes, like 3,480 channels, are damage. FFmpeg's decoder of Monkey's
  Audio takes mono and stereo at 8, 16 and 24 bits only, though Monkey's Audio itself now writes 32
  channels and 32-bit, so those are not covered.
- **Each file is only read once**, but WavPack. MP3 and Ogg are piped from memory. WavPack is read
  for its own check, then decoded by path as CUE Medic decodes it, so it's read twice: WavPack is
  rare, and one decode that both agree on is worth it. M4A goes by path, since the check before it
  doesn't read the audio. It can't be piped: with `moov` at the end, FFmpeg exits 0 through a pipe
  without decoding anything. Monkey's Audio and TAK go by path too, since FFmpeg finds Monkey's
  Audio's frames by a table of where they are. Paths get a `file:` prefix so that a colon doesn't
  make them a URL.
- **Files read whole share a budget**: half the memory there was room for when the first was read,
  the less of the system's `MemAvailable` and the room under any control group's limit, such as a
  container's. A job whose file wouldn't fit waits for others to let go of theirs, and one file
  always goes alone, however large. A folder of disc images checked a job each would otherwise hold
  an image a job, more than a small machine has.
- **An MP3 is trimmed to its frames first.** FFmpeg counts anything after the audio as a failure,
  and about 145 real MP3s tested have a Lyrics3 block or a partial last frame there.
- **`--fast` decodes nothing**, and if a decoder can't be run, or is older than the oldest that
  will do (§1), `check` says so and leaves those files undecoded.
- **A pass has levels, and the report keeps them apart**, because a decoder exits 0 either way:

  | Report | Proves | Files |
  |---|---|---|
  | Proved by their MD5 | Every sample is what was encoded | FLAC with an MD5 |
  | Match the checksums in the file | Every byte of audio is as the checksum saw it, and it decodes | MP3 with a matching CRC, FLAC with no MD5, Ogg, WavPack, Monkey's Audio, TAK |
  | Match once a volume edit is undone | The same, apart from that edit | MP3 |
  | Nothing to prove it against | It decodes | M4A, and MP3 with no CRC |
  | Checked without decoding | Its structure and any checksums | WAV, AIFF, and anything with `--fast` or no decoder |

  A checksum only speaks for the bytes as they were when it was worked out, which is why a file
  has to decode as well. Of 332 FLACs one splitter made, 317 have no MD5.
- **Ogg is as strong as FLAC**, since every page has a CRC-32. A file cut off cleanly between
  pages shows too, because the last page is marked. WavPack's checksums cover the decoded audio,
  so a changed byte can't be found without decoding.
- **M4A has no checksum at all** in AAC or ALAC, so decoding is the only test of the audio. A
  damaged sector showed every time in testing, but a single changed bit usually still decodes: 1 of
  8 was found for each. `--fast` reads only `moov` and the file's length, and finds neither.
- **MP3 frames have no checksum worth relying on**, because the CRC is optional and rarely present,
  but LAME and FFmpeg leave a CRC-16/ARC of the audio in the LAME tag, after the Xing fields. That
  covers everything from the frame after the header to the end of the audio, so a single changed
  bit shows, and tags and an ID3v1 tag after the audio aren't in it. The tag's own CRC, over the
  frame up to that field, shows it's a real tag: 72 `Lavf` tags and 18 LAME 3.90 tags in the
  library fail it, so those files have nothing to compare with. A file shorter than the tag says has lost part of what the
  CRC covers, so it can't be compared. The tag's length is no guide to the CRC's end, since 62 files
  from LAME 3.98 and 3.99 alphas give a length 128 bytes short.
- **A volume edit is seen through.** MP3Gain and its kind add the same number to `global_gain` in
  every granule, which leaves the CRC wrong for a file that's otherwise exact. If undoing that
  gives the CRC back, trying 40 steps of 1.5 dB each way, the file is reported as edited rather
  than damaged. They leave a gain of zero alone, so this does too. A file that matches neither way
  is reported as damaged: no real file tested has one, so no known tool sets that off.
- **A decoder that patches over a bad frame isn't caught.** FFmpeg's AC-3 decoder logs two bad blocks
  in one real music video without failing, so that file passes.
- A run of three frames is needed before something counts as audio, because `FF` bytes turn up by
  chance, and a hole only counts if audio resumes after it.
- A partial last frame isn't reported. 111 real MP3s tested end in one, and at most about 26 ms goes
  missing. Free-format MP3s aren't supported and show up as having no audio. An MP3 with no Xing
  or Info header, and any MP2, has nothing to say how long it should be, so a file cut off
  cleanly between frames can't be told from a whole one.
- `flac --test` fails a file with an ID3v1 tag after the audio even though it decoded everything.
  `draudio check` doesn't report that, because the audio is whole, and any write removes the tag.
  The same goes for anything after a FLAC's last frame, like zeros a copy left: `flac` fails it
  once every sample is out. Every part of draudio that decodes FLAC holds to one rule for it,
  `check`, `logs`, `compare` and CUE Medic alike: a failure is only something after the audio if
  every sample STREAMINFO counts came out, by `flac`'s own word and by draudio's count, and it
  wasn't the MD5 that failed. A file cut short and made up to size with zeros is still damaged.
  Before, `logs` and CUE Medic failed such a file though `check` called it whole: in a real
  library, a track whose every sample is its rip, with 472 zero bytes after its last frame, went
  unproven as damaged.
- In a real library, of 1,658 MP3s and MP2s, one has a hole, 33 end 0.1 to 1.6 seconds early, and 3
  aren't audio at all but a DVD's jacket pictures (§6). Those 33 all stop partway through a frame,
  which an encoder never does, and their own headers count more frames, so they really were cut
  after encoding. Nothing explains how yet. Of 1,288 M4As and MP4s, the 16 tracks of one soundtrack
  end early the same way. Decoding all 2,946 finds one more: 45 frames of one track won't decode, in
  its first 2.6 seconds. Of the rest, 773 MP3s match their encoder's CRC, 105 match once a volume
  edit is undone, and none are left that don't match. 395 FLACs with ID3v1 tags and 300 picked at
  random are whole, and agree with `flac --test` once that tag is accounted for. The rest haven't
  been checked: at `--jobs 4` the whole library would take about 2.8 hours, going by one artist's
  303 tracks, and listening adds about a fifth of that.

### Listening

A clean check only says a file is what was encoded, and what was encoded can be silence, or a lossy
file. FLAC's MD5 covers what the encoder was handed, so 14 tracks of one real album are
bit-perfect copies of nothing: EAC's log for the rip shows Peak level 0.0 % above a "Copy OK", and
all 24 tracks match its CRCs. So `check`, `scan` and `inspect` also measure the decoded audio.

- **How it hears.** FFmpeg decodes the first audio stream to 32-bit floats in a WAV stream through a
  pipe, whose header gives the sample rate and channels, so nothing has to be probed first. A
  decoder of its own is needed, since `flac --test` hands nothing over, but it's fed from the read
  the check already made, except M4A, WAV and AIFF, which go by path and are read twice. Levels and
  spectra are worked out as the audio passes, so `check` doesn't hold the decoded audio. Above
  48 kHz or two channels FFmpeg writes the extensible WAV header. Anything that can't be understood
  kills the decoder, because nothing would be reading it any more: it would wait to write, and the
  thread feeding it would wait to write to it, for ever. 96 kHz files did exactly that once.
- **A damaged file is listened to as far as it goes**, and `--fast` listens to nothing. The proof of
  a write doesn't listen: it's about the audio surviving, which the health check settles.
- **Silence.** A peak of exactly zero is reported as `silent`, and so is a peak under -60 dBFS, which
  is too quiet to hear. A file with `[silence]` in its name, MusicBrainz's title for a track that's
  meant to be, is counted but not reported. A real library had 88 of those, 59 of them on one
  album.
- **The marks of a lossy encoder** only mean something in a lossless file, so they're looked for in
  FLAC, WAV, AIFF, WavPack, Monkey's Audio, TAK and ALAC. M4A has to be asked: `stsd` says whether it
  holds ALAC, as 53 of 60 sampled do, or AAC. There are two marks, and either is enough:
  - **A cliff.** Encoders throw away everything above a set frequency in every frame. A spectrum is
    built from the 95th percentile of each band over the frames louder than -40 dBFS, since the very
    top would let in the few frames a decoder clipped. A fall of 15 dB in about 170 Hz that never
    comes back, from 11 kHz up and below 20.2 kHz, counts. Real CDs mostly have a cliff too, from
    their converters, but from about 20.4 kHz up: a 1983 CD falls 32 dB at 20.4 kHz.
  - **Dropouts.** Encoders that keep the top of the spectrum, like LAME at V0, leave no cliff, but
    run short of bits and give up on a band for a moment. Short frames are compared between 16 and
    20 kHz: a band under -100 dB, with the frames either side at least 15 dB above it, is a dropout.
    Real recordings always have something up there. 3 in 1,000 counts. The frames are about 23 ms
    and the bands about 700 Hz at any rate: 1,024 samples at 44.1 and 48 kHz, 2,048 at 88.2 and 96
    kHz, 4,096 at 176.4 and 192 kHz. 1,024 samples at every rate would leave no band between 16 and
    20 kHz at 192 kHz, and frames shorter than a dropout at 96 kHz, so lossy audio made a high rate
    would go unheard.
- **Upsampled.** A file above 48 kHz that stops below 27 kHz was made from audio at 48 kHz or less.
  A resampler falls more slowly than an encoder, so these get a second look for a fall of 15 dB over
  1 kHz between 18 and 26 kHz. FFmpeg's resampler, the slowest tried, puts the middle of its fall at
  24.6 to 25 kHz from a CD and 26.7 kHz from 48 kHz audio. A resampler also leaves faint images of
  the old audio's bass at multiples of the old rate (at 44.1 and 88.2 kHz, 40 to 60 dB under the
  music but far over the near-nothing around them), so in that second look up to 2% of the bands
  above a fall may rise out of it; music that comes back fills far more. A cliff in this range comes
  before one further up, which is just the file's own converter: if a resampler's image let that one
  win, 19 of 28 files FFmpeg made 96 or 192 kHz wouldn't be called upsampled. None of this applies
  to files at 48 kHz or less.
  An encoder's cliff is looked for before any of this, from 11 to 20.2 kHz alone, with the same 2%
  allowed over it: a resampler can leave a sudden cliff of its own where a CD's audio ends, deeper
  than the encoder's, and the deepest anywhere used to win. Of 184 MP3s at 128k and 192k made 192
  kHz with soxr, six went unmarked that way, from LAME 4.0 and 4.1 alike, and none do now, while
  171 cuts of real 88.2, 96 and 192 kHz tracks are judged as before.
- **These marks mean the audio went through an encoder, not that the file is fake.** AccurateRip
  proves a rip matches the pressing, and some pressings look to have been made from MP3s. Of 578
  tracks from albums where every track of every disc matched AccurateRip, 7 show a mark: a mixtape,
  DJ releases, a live bonus track and one compilation track that looks like a false alarm. So a mark
  on a real CD isn't something to replace, and it isn't a failure of `check`.
- **What was measured.** Thresholds were set on known audio, and these are the results:

  | Audio | Found |
  |---|---|
  | MP3 128k, 256k, V2, V5, Vorbis q3, Opus 96k | 100% of 31 tracks each |
  | MP3 160k, 192k, FDK AAC 128k to 256k, Opus 160k | 97% |
  | MP3 320k, V0, Vorbis q6 | 87% |
  | FFmpeg's own AAC at 256k | None: it leaves neither mark |
  | Real library MP3s, judged as if they were FLACs | 96% of 260 |
  | Untouched cuts of the same tracks | 0 of 32 |
  | Tracks from albums AccurateRip fully proved | 7 of 578 (1.2%) |
  | Random FLACs from a real library | 21 of 600 (3.5%) |
  | One artist's every track | 1 of 303: a noisy interlude, a false alarm |

  So a clean result doesn't prove a file was never lossy, above all at high bitrates, and a mark is
  a reason to look at its graph.
- **Graphs** run the whole length the file claims, because FFmpeg's only draws what decodes, so a
  broken track just looks like a shorter song. `Problem::Hole` and `Problem::EndsEarly` say what's
  missing, and it's drawn in stripes, so it can't be taken for silence, in colour or in greyscale.
  The colours are the inferno map, and a cutoff that's a mark gets a dashed line. A small bitmap font
  labels them, so no fonts are needed, and characters it hasn't got show as `?`.

### Rip logs

`draudio logs PATH...` compares tracks with the rip logs beside them, and only reads. A clean
`check` says a FLAC is what its encoder was handed, by its MD5. A log says what came off the disc,
so a match proves the file is the rip, bit for bit, whatever has happened to its name, tags or
encoding since. That catches what an MD5 can't: a track swapped for another edition's, a file
encoded again from a lossy copy, or a folder whose log came with someone else's rip.

- **Which logs.** EAC from 0.95 to 1.6 in whatever language EAC was set to, dBpoweramp's Secure
  Ripping Logs and its older `ripinfo.txt`, XLD, CUERipper, whipper and Rubyripper. A log is any
  `.log` or `.txt` up to 4 MiB that reads as one of those, in UTF-16 with or without a byte order mark, UTF-8, or an old code page
  such as Windows-1251. A file can hold several rips, as EAC adds a re-rip to the log it wrote, and
  each is read. CUE Medic's heal report (§10) is never one, whatever it quotes: it starts
  `Dr. Audiofile heal report`, and holds every track's CRC, so read as a log it would prove its own
  heal. Named with `--log`, it's refused as not a rip log.
- **EAC is read by its layout, not its words**, because a Russian log says `CRC копии`, not
  `Copy CRC`. A log is known by its first lines: `Exact Audio Copy V…` from 0.99 on, and before
  that only the line EAC opens it with, such as `EAC extraction logfile from 15. January 2009,
  14:29`, `Отчёт EAC об извлечении, выполненном 14. февраля 2007, 10:53` or `EAC Auslese-Logdatei
  vom 13. April 2007, 12:13`. Every translation keeps EAC's name, the year and the time of day, so
  a line that isn't indented with all three opens a log in any language; in English it can have no
  date. Older EAC wrote in the language's own code page, such as Windows-1251 for Russian, which
  is read as such. A track is a line ending in its number with its details indented under it. Among
  those, a line ending in eight hex digits is a CRC, the test read's and then the copy's, and the
  line with a checksum in brackets is AccurateRip's: one checksum if it agreed, a second if the
  database returned another. A line naming AccurateRip with no checksum, right after the copy's
  CRC, says the database didn't have the track: `Track not present in AccurateRip database`, or
  `Трек не обнаружен в базе AccurateRip`, since every language keeps AccurateRip's name. Only
  there: a log's ending names AccurateRip too, and in a log whose spaces were taken out, the last
  track runs into it. A disc ripped as one image has its CRCs under a heading with no number, and
  AccurateRip's per track in a summary under a heading naming it, of `Track  1 ... [checksum]`
  lines, or `Track  3  not present in database` for a track the database didn't have. That line
  doesn't name AccurateRip, so it's only read under the heading. The CUETools database's plug-in
  says the same of its own database, `disk not present in database`, which isn't AccurateRip's
  and is left alone. A data track after a session gap is left out of the TOC. A log saved somewhere
  that took out its spaces is read with each track running to the next one's heading.
- **CUERipper writes its log in EAC's layout by default**, in English, under a line naming itself,
  `CUERipper v2.2.6 Copyright (C) 2008-2025 Grigory Chudov`, so EAC's reader takes it, and the
  line names the ripper. Its checksum in brackets is AccurateRip's first, v1, as EAC's was before
  1.0, which CUETools' code that writes it shows. Its own layout, a choice in its settings, opens
  `Extraction logfile from :` under the same line, and gives CUETools' tables: each track's
  AccurateRip v1 and v2 in lowercase hex, `[ab2bb0b9|955d4d4b] (06+13/21)`, the rips agreeing with
  each out of all the database has, then each track's CRC-32 with silence and without, and the
  whole disc's on the row numbered `--`. Tables under `Offsetted by 6:` are the disc read at
  another offset, which the files don't hold, and aren't read. One file for the disc is an image.
  CUETools' `.accurip` log has the same tables, of files checked rather than ripped, and opens
  `[CUETools log;`, so it's never taken for a rip.
- **whipper's log is YAML**, opened by `Log created by: whipper`: its table of contents gives each
  track's first and last sector from the start of track 1, as EAC's does, and whipper rips from
  each track's index 1 to the next one's, so a file holds the gap after it. Each track has its
  `Test CRC` and `Copy CRC`, a CRC-32 of every sample, and an `AccurateRip v1` and `v2` block whose
  `Local CRC` is the rip's own checksum, which whipper doesn't always pad to eight digits. The
  track is accurate if either block found an exact match. Its HTOA, track 0, is in the table only
  if it was kept, and isn't a track of the disc.
- **Rubyripper's log, since 0.6,** has a heading for each track, `Track  1`, or `Disc Image` for an
  image, with a CRC-32 of the samples for each trial read, `Trial 1 (Copy) CRC`, and, when the
  trials differed and were put right, a `Corrected CRC` of what was kept, last. So the last CRC is
  the file's and the first the first read's, in any language. Rubyripper 0.5 kept only an `MD5
  sum` of each WAV file, header and all, so its tracks are read but can't be proved: in a real
  library, its two logs' sums aren't even hex.
- **An image log with no table of contents**, as EAC 0.95 wrote for a range it was given to rip,
  says nothing of how many tracks the disc had or where each starts. Its tracks are then the files
  no other log has, in name order, if their join gives its CRC (numbers in names go by their value
  here and wherever files are taken in name order, so `2 Song` comes before `10 Song`): each is bit
  for bit its stretch of the rip, cut wherever its split cut it, which nothing can check, and the
  report says `an image with no table of contents, in 12 files`. If they don't give it they aren't
  its rip, which fails the report as any image that doesn't join does. With every file another
  log's, as when the log of another rip shares a folder with the log of the tracks there, the rip
  isn't here, and nothing fails. Comparing the join of no files at all, which a disc with no tracks
  would, failed rips that are bit for bit: in a real library, 12 of 15 such logs prove their tracks,
  one is of a split whose every cut doubled a frame, one of tracks AccurateRip calls accurate that
  aren't its rip, and one of another rip beside the log of the tracks. **Files of more than one
  disc** are tried a disc at a time first, by the folder each is in and the disc number in its name,
  the log's own folder's first, and only then all together: a folder beside is taken in as another
  disc of the release, and its tracks, which no log has, made the join fail. In a real library that
  failed two rips whose every track is bit for bit, a double album's first disc beside its bonus
  disc, and a live album's second disc beside its third.
- **A log of a range of the disc**, which EAC writes as `Selected range (Sectors 0-32999)` when it
  was given sectors to rip rather than the whole disc, has a CRC of that range alone. The rip then
  holds only what's in the range: the tracks in it, counted from its first sector, where its image
  starts, and the stretch before track 1 as track 0, the hidden track, if it's in it. The report
  says `the hidden track before track 1, ripped as a range of its own`, or `a range of 2 tracks of
  the disc`, and the disc's other tracks are no part of it. A range of the whole disc, with or
  without that stretch, is an image like any other, and one that doesn't start and end where
  tracks do is judged by its files as an image with no table of contents. Taken for the whole
  disc, a real log of a hidden track ripped on its own left the hidden track in no log and the
  disc's seven tracks unproven, though its CRC is the hidden track's to the sample.
- **XLD writes the CRC of every track in turn under `All Tracks`.** When it names a file there, the
  disc was ripped to that one file, so it's an image's CRC, beside a CRC for each track worked out
  from the image, and the tracks have to join into it as any image's do. Without a file named, the
  tracks were ripped one by one and prove themselves. Of 64 real XLD logs, 44 have `All Tracks` and
  one names a file: an image rip whose tracks are a bad split CUE Medic heals (§10). An enhanced
  CD's data track ends XLD's TOC too, after its session's gap, with no section of its own, since
  nothing was ripped from it, and it's left out as EAC's is, or an image of the disc would be taken
  to run on to the data track's end. A track past such a gap that has a section, audio in a second
  session, stays. Three of those XLD logs have a data track, and none a section for it.
- **In a real library**, every one of the 1,831 rip logs among 1,958 `.log` and `.txt` files beside
  the music is read: 1,884 rips, 1,637 by EAC, 180 by dBpoweramp, 65 by XLD and 2 by Rubyripper 0.5,
  575 of them images, with 22,832 tracks. whipper's and CUERipper's readers were checked against
  the format strings in their own code, and whipper's against two real logs. 8 rips have a track with no CRC, because the rip was stopped; a re-rip in the
  same log usually has it. `tests/real_riplogs.rs` reads a folder of copies of them
  (`DRAUDIO_RIPLOGS`), and every log it knows the ripper of has to be read.
- **A file's fingerprint.** FLAC is decoded by the reference decoder, from stdin so that no name
  can be taken for an option, and WAV is read as it is. ALAC, AIFF, WavPack, Monkey's Audio and TAK
  go through FFmpeg, strictly, as `draudio compare` and CUE Medic decode them, held to the length a
  header gives, and FFmpeg is only looked for when a folder has one of them. An M4A that isn't ALAC
  is AAC, and lossy. Only CD audio, 16-bit stereo at 44.1 kHz, can be a rip, so other audio is `not
  compared`, as are lossy files. One pass gives the
  CRC-32 of the samples as little-endian bytes; the CRC-32 of only the samples that aren't zero,
  which is EAC's with "Null samples used in CRC calculations: No", proved on EAC 0.99 logs; and
  AccurateRip v1 and v2. AccurateRip multiplies each frame, read as a 32-bit number, by its place
  in the track from 1, keeping the low 32 bits (v1) or adding the high ones too (v2). It leaves out
  the first 5 sectors but one frame of a disc's first track and the last 5 sectors of its last,
  and a file can't say where on its disc it was, so a middle, first, last and only track are all
  worked out. Each was checked against the values EAC and dBpoweramp wrote for real rips.
- **Matching is by audio, never by name**, since names rarely survive tagging and many logs were
  written on someone else's computer. A file is a track if its CRC is the log's (bit for bit as
  ripped), or failing that its AccurateRip checksum. An image's tracks then played in order, their
  CRCs joined without reading them again, have to give the image's CRC, which proves them bit for
  bit, each file where the log's table of contents puts its track; with no AccurateRip to place
  them, the files in name order are tried. A join proves every sample is there, but not where the
  cuts are: a split that put each gap at the start of the next track joins into the image, and no
  file is its track. Such tracks aren't called bit for bit: the report says so (`image:`), the
  tracks are paired as leftovers, and CUE Medic cuts them again. An image starts at the disc's first
  sector, so if track 1 starts later, its CRC counts the pregap before track 1 too. The join is then
  tried after a file of its own exactly that long, the hidden track, and failing that after that
  much silence, which most splits leave out. `-v` says which (`pregap:`). Rips are one disc if the
  tracks both have sit in the same sectors, as a re-rip of a few tracks or a log kept as it came
  beside a cleaned one does, and a track is proved by any of them. dBpoweramp's LBAs give its rips a
  TOC for this.
- **Several discs' tracks in one folder, with an image log each**, as some releases of several discs
  have. With an AccurateRip checksum for each track, the checksums place the files. With only the
  image's CRC, as some such logs have, each disc's tracks are the one run of that many files, in
  name order, whose join gives it, with the file before as the pregap's if it's as long. Two runs
  that both give it are no answer.
- **A file is one track of a disc, never two.** Tracks with the same audio, as silent tracks of one
  length are, each take a file of their own: first every track takes the file whose name starts with
  its number, then the tracks left share out the rest in name order. A file another disc took is
  shared only if nothing else fits, as two discs can share a track. Otherwise one file would take
  every track with its audio, so an album of 58 silent tracks would have `10. [silence].flac` as
  tracks 10 to 67 and its other 57 silent files `in no log`. A CRC or AccurateRip checksum that's
  silence's (`00000000` without the zeros, or AccurateRip's 0) fits silence of any length, so a file
  only matches one if it's as long as the log says.
- **Silence a log proves, with no file, has lost nothing.** The track is `silent`, not `missing`,
  and doesn't fail the report. A log proves it with a CRC of every sample that's the CRC of that
  many zeros, which proves the length too; a CRC of only the samples that aren't zero of `00000000`,
  of none; or AccurateRip checksums of 0, but not on the first or last track, where AccurateRip
  leaves out sectors that could hold sound. A CRC is never taken for silence of a length the log
  doesn't give: with thousands of lengths to try, one would sooner or later be a real track's. An
  image whose tracks don't add up is tried again with the silence of each such track where its file
  would be, which settles even a first or last track by the image's CRC. Two real albums each have a
  0.41 s silent track after their Enhanced CD's data session that nobody kept; both CRCs are
  `66A7698D`, 31 sectors of zeros. CUE Medic makes such a track again (§10).
- **Then the leftovers are paired.** A track nothing matched takes the one left-over file with its
  length, or failing that the number its name starts with, which then `differs`, saying how much
  longer or shorter it is. With no checksum in the log to compare, it's `unproven` instead.
  Otherwise the track is `silent` if its log proves it was silence, or `missing`, and a file no log
  has is `in no log`. The hidden track before
  track 1, which dBpoweramp records as track 0, isn't missing if it wasn't kept, since it rarely
  is. A file that won't decode whole is `damaged`.
- **An image never cut**, kept as one file as a rip with its CUE sheet often is, is the file left
  over whose CRC is the image's, as it is or after the silence before track 1 that a join of a
  split's tracks leaves out, and every track is in it: `all bit for bit as ripped, in one file of
  the whole disc`. It has to be as long as the table of contents says, too: a CRC of only the
  samples that aren't zero, as EAC gives with null samples left out, says nothing of the silence, a
  log doesn't always say which kind its CRC is, and of a file with no zero samples the two are the
  same. Failing that, a file as long as the image, with or without that silence, is the image but
  not the rip, the first by name of two copies, so a second can't hide the first. It fails the
  report, which counts it apart from an image whose tracks don't join: `kept whole in one file,
  never cut into tracks, but not the disc its log's CRC is of`. Of several discs, one whose files
  are told apart looks only among its own. `-v` names the file once, as `uncut:`. A CRC of
  `00000000` is passed over, as silence of any length gives it. A disc ripped track by track has no
  image CRC, so its tracks joined into one file aren't proved. **Tracks with files of their own are
  judged by them**, however good an image beside them is: the image is only looked for in a disc of
  more than one track, none of whose tracks matched a file or lined up with others into the image,
  and only taken if no file left over is then paired with a track. Of such a disc, a file that's the
  whole disc, by the image's CRC or its length, is never lined up as one of its tracks. So an image
  kept beside the tracks cut from it can't hide that they don't join into it, or aren't cut where
  the log's are. A disc of one track's one file is its track, never an image uncut, so one that
  isn't the rip differs as a track. **The hidden track** before track 1 can be in a file of its own,
  as long as the pregap, beside an image from track 1 on: played in turn, they're the image, as a
  split's tracks are after it. A log that has the hidden track as track 0 has it in the image only
  if the file holds the pregap: in its own file it's that file, bit for bit, and left out it's left
  out, as with any image, not counted as a track the image holds.
- **A log covers** the audio in its folder and up to two folders down, like `DISC 01`, unless a
  nearer folder has a log of its own. In a real library, no folder with a log is under another.
- **And the discs beside it.** Picard, giving each disc of a release a folder, moves every disc's
  log into the first disc's, so `DISC 02` has none and `DISC 01` has all. Audio that no log covers
  is covered by the logs of a folder beside it, among the folders searched, when the first file of
  each is another disc of the same release: the same MusicBrainz release ID, or with neither having
  one, the same album name, and each with a disc number, not the same one. A folder with a CUE sheet
  isn't, since a log covering an image is taken for the image's. Each disc is then proved by
  whichever log its CRCs are of, as when the discs share a folder. Which file a track is said to
  differ from goes by each disc's own files where they can be told apart, by the disc number in
  their names or the folder they're in, so `01-01.` and `02-01.` aren't both track 1's. A disc's own
  files are those its matched tracks are among, or failing that, the only ones left that are as many
  as its tracks, or one more; this decides no proof.
- **Logs named by hand**, so that the files healed are exactly the ones meant. `draudio logs --log
  FILE PATH...` proves by the logs named, `--log` once for each, and no other: none is searched for.
  The PATHs are then the audio: each file named, and the audio directly in each folder named, but
  not in the folders under it, so a disc in `DISC 01` is named by that folder. The logs a search
  would have used, beside the audio or up to two folders above it, are listed as not used. A log
  named is read whatever its extension, and the command stops before reading any audio if a log
  named isn't one it reads, or a path named isn't there, isn't audio, or is a folder with no audio
  of its own. It's for a log kept apart from its audio, as when the audio was moved and its log
  wasn't, and for folders where a search can't tell which log is whose.
- **The report** has a line per disc, like `EAC V1.3, 12 tracks: all bit for bit as ripped.
  AccurateRip: all 12 accurate`, a line for each track that isn't, and a summary. `-v` names every
  match. It fails if a track differs, an image isn't whole or isn't cut where its log's tracks are,
  or a file is damaged. Missing tracks and lossy copies are listed without failing it. An image cut
  elsewhere fails it even if its log has no checksum for any track, since the join and the table of
  contents prove the cuts wrong all the same.
- **What a sample of a real library showed** (read only): the EAC, dBpoweramp and XLD rips tried,
  including a Russian log, a log with its spaces gone, an aborted rip followed by a re-rip, and two
  image rips, are bit for bit as ripped. Four folders of image rips hold other audio than their
  image logs: every track is between 0.03 and 10 seconds off its rip. A splitter that copied FLAC
  frames cut them, and CUE Medic heals them (§10). `tests/oracle/riplog_check.py` changes copies of
  real albums every way above and checks each verdict, with the CRCs of any log it makes worked out
  by Python.

### Comparing two copies

`draudio compare [-v] A B` says whether two copies of lossless audio hold the same samples, and
where they differ if they don't, and only reads. A and B are each a file or a folder. A folder's
audio files, in the folders under it too, play one after another in the order of their paths, a
number in a name taken by its value so that `2` comes before `10`, as a disc's tracks do. So an
album can be compared with its image, a FLAC rip with an ALAC download of the same CD, or two
pressings with each other, however each was cut into files. A rip log proves a copy against its
CD; this proves one copy against another, where there's no log, or the log is of another pressing.
The TUI's `C` compares two albums the same way, with the same report (§7).

- **What it reads.** FLAC, WAV, AIFF and AIFF-C, ALAC, WavPack, Monkey's Audio and TAK, in any mix.
  Every sample is taken as 32 bits with the file's own bits at the top, so a 16-bit file and a
  24-bit one padded with zeros below the same 16 bits are the same samples, as they are. FLAC is
  decoded by `flac`, WAV read as it is, and the rest decoded by FFmpeg as strictly as `check`
  decodes them (`-err_detect crccheck+explode -xerror`, with any message a failure). A file whose
  header gives its length has to decode to that length. An ALAC's is every sample's duration in
  its `stts` table, which FFmpeg decodes whole, as iTunes and FFmpeg write them; it's only held to
  that when there's no edit list or one that plays the whole track from its start, as FFmpeg's own
  does, since an edit can play a track from elsewhere, or less of it, and when its timescale gives a
  whole number of frames. A fragmented file's samples are listed in its fragments instead, so its
  length isn't held to that table. A file is left out,
  with the reason, if it's lossy, since a lossy copy is never the same samples and comparing it
  proves nothing: an MP3, Ogg or Opus file, or an M4A that isn't ALAC. So is one that doesn't
  decode whole, one at another rate or with other channels than its side's first file, since a side
  plays as one stream, and an 8-bit WAV, whose samples are unsigned. Hidden folders aren't looked
  in, and are listed. A file left out makes the command exit 2, whatever the verdict on the rest.
- **How it finds what's the same.** Each side is read once, both at the same time. As it's read,
  its samples are cut into stretches where the music says, by a rolling hash of its last 64 frames:
  a stretch ends where that hash is a multiple of a fifth of the rate, so about every 0.2 s, never
  before 64 frames, and never while those frames are silence. Each stretch keeps a 128-bit hash of
  its samples and how many of its frames are silence. The same music is cut in the same places
  whatever comes before it, so the stretches of two copies line up however differently each was
  cut into files, shifted or padded. A stretch of A whose hash and length are one of B's starts a
  run of the same audio, carried on while the next stretch of each is the next of the other, silence
  too, or the one nearest the last run's shift starts another, one no run has yet if B has it more
  than once: so where both have some audio twice, each copy goes with one of the other's. Stretches
  of silence start none, since every copy has silence; two sides of nothing but silence are lined
  up from their starts. Only then is anything read again: the samples around each end of every
  run, as far as the next run each way, up to 2^18 frames, from only the files they're in, so that
  each run can be taken to the first and last sample it holds, and runs that meet are joined.
  What's between runs and isn't kept is counted, never kept. What's kept is held to the smaller of
  128 MiB and a quarter of the memory free, for each side, shared evenly by every end of every run:
  if that stops an end before the samples differ, which takes thousands of runs, the report says
  so, since what it calls different there may begin the same. So a comparison holds a few numbers
  for each stretch of the whole, and a bounded number of samples near the runs' ends.
- **The verdict**, best first:
  - *Bit for bit*: every file of A is a file of B, sample for sample, and B has nothing more.
  - *The same audio*: every sample of each is in the other, laid out otherwise: shifted, cut
    elsewhere, in another order, or with silence only one has.
  - *All of A's audio is in B*, or B's in A: the other has more, such as bonus tracks, or a track
    twice.
  - *Partly the same*: each has audio the other hasn't.
  - *Not the same samples*: nothing is in both, or less than 1% of each side's sound is. That much
    can be alike without one being a copy of the other: a copy at another level keeps its faintest
    samples as they were, since ±2 lowered 2 dB rounds back to ±2. Sides at another rate or with
    other channels can't have a sample alike, and are said to be so without reading any twice.

  **Lossy copies are compared packet for packet** when neither side has lossless audio and both have
  lossy files: each frame of MP3, MP2, AAC, Opus or Vorbis as it's stored, which FFmpeg hands over
  without decoding (`-c copy -f framemd5`), so nothing is decoded. Tags and containers aren't
  packets, so a copy tagged again, joined into one file or kept in another container is packet for
  packet, exit 0, and so are the same packets in another order. An encode of its own, or a copy
  edited in place, as MP3Gain edits every frame, has no packets alike, which says nothing of whether
  it's the same music. Digital silence encodes to one packet whatever the bitrate, and two encodes
  can share a frame between music and silence, so a run of packets alike counts only if it holds 8
  packets a side has once; packets both sides have again and again carry a run on, and where two
  runs meet go with the file they're in. A side with lossless files is compared by its samples, its
  lossy files left out, as before. FLAC or another lossless codec in an Ogg or MP4 isn't a lossy
  copy: two encodes of the same samples have different packets, so it's left out, with why.

  Silence is no part of the verdict, which is of the music: a copy that puts two seconds between
  its tracks, or the silence a drive's read offset moves at either end, is the same audio, and two
  files of nothing but silence are the same, however long. Audio is counted as many times as a side
  has it: a side with a track twice, or a folder with an album in two formats, has more than one
  with it once, though every sample of it is in the other. It exits 0 for the first two, 1 for the
  rest, and 2 if a file was left out or a side has nothing to compare.
- **The report** gives each side's files, their kind, bits, rate and length, then the verdict and
  how the same audio is laid out: how much later or earlier B's is than A's, in samples, and in CD
  frames of 588 samples for stereo at 44.1 kHz; how many of A's files are bit for bit one of B's,
  and how many are in B cut elsewhere, by up to how much; and whether B has them in another order.
  Then each stretch only one side has: how long, how much of it isn't silence, and where, file by
  file, to the millisecond; and each stretch one side has again, after the copy the other's is
  lined up with, the same way. A side's list stops at twelve without `-v`. With `-v`, each of A's files
  is placed in B: bit for bit which file, or in which, starting and ending how far from it, or how
  much of it is in B at all.
- **What it can only suggest.** Another master, or the same at another level, has no samples alike,
  so there's nothing to prove. Then each of A's files is paired with one of B's that's as long to
  within half a second, in order, and their levels compared, at their peaks and on average. If in
  every pair B is louder or quieter by the same amount at its peak and on average, to within
  0.05 dB, that's most likely the same master at another level; if that amount is under 0.005 dB,
  the same master at another rate, with other channels, at another bit depth, or rounded or
  dithered otherwise, whichever the files show; otherwise another master. The report says it's
  only a guess. A side of nothing but silence is said to be, not guessed at. Sides partly the same
  get the same guess for the files mostly not in the other.
- **What real copies showed** (read only): of three albums ripped to FLAC from one pressing and
  bought as ALAC from another, one is the same audio 646 samples earlier, a read offset, with every
  track cut elsewhere by up to 2.1 s and two bonus tracks more; one has 5 tracks bit for bit and 8
  cut elsewhere by up to 39 CD frames, 12 CD frames of silence later, and two bonus tracks more; and
  one has no samples alike, but is 2.00 dB quieter at its peak and on average in every track as long
  as one of the other's. Of one artist's FLAC albums and a download of them, ten are bit for bit,
  one is the same audio 582 samples earlier, one put two seconds of silence between tracks and
  differs in the 35 or so samples at each join, and one has no samples alike, but is 0.10 dB louder
  in the same way. `tests/oracle/compare_check.py` makes every kind of case above from
  copies of real tracks, encoded again in each format, padded to 24 bits, shifted, cut elsewhere,
  reordered, with silence put between them, a track more, a track twice and an album twice,
  another level and another bit depth, a damaged stretch, one changed sample and nothing but
  silence, and checks each verdict to the sample; it checks that lossy, damaged and
  mismatched files are left out with their reasons, that any name reaches the terminal safely, and
  that nothing compared changes.

## 10. CUE Medic

`draudio cue-medic [--dry-run] [-v] [--jobs N] [--log FILE]... [--from IMAGE] [--toc TOC]
[--musicbrainz] [--accuraterip] PATH...` cuts disc images into tracks by their CUE sheets, and heals
tracks a splitter cut wrongly, so that every track is exactly the audio of its track on the CD.

**It's the one part of Dr. Audiofile that encodes audio.** Everywhere else the rule is never
re-encode, and this is the one exception, since healing the true audio needs it. A track can only
start on its own sample by decoding and encoding again. A CD track can start at any sector, every
588 samples, but FLAC frames come every 4,096, so copying frames is exactly what broke the albums
below. FLAC is lossless, and every track is proved before it takes a place in its album.

### What it treats

Each folder is looked at on its own.

- **An image** is an audio file, FLAC, WAV, Monkey's Audio, WavPack or TAK, that holds more than
  one track by a CUE sheet. The sheet can be a `.cue` beside it whose `FILE` names it. The
  extension can differ, since EAC names the `.wav` it ripped to before compressing. The sheet can
  also be inside a FLAC, as a `CUESHEET` tag or a CUESHEET block (RFC 9639 §8.7), or in the APEv2
  tag of the others, as the `Cuesheet` item foobar2000 writes. A sheet with several `FILE`s is read as one disc, with
  the files played in turn, and every one of them is replaced. A sheet whose files hold one track
  each has nothing to cut. Two sheets of the same audio, as `Album.cue` beside
  `Album (CUETools).cue`, cut it once, by the first by name, and the other is passed over.
- **A bad split** is a set of tracks in a folder with an image log, which has the CRC of the whole
  disc. The tracks don't come out as the rip, but joined back up they're the image. They're
  joined and cut again.
  - Found in four folders of a real library. A splitter that copied FLAC frames cut them all, most
    likely the Microsoft Store's CUE Splitter.
  - The signs: every track but the last is a whole number of 4,096-sample frames, the frame at
    each cut is in both tracks beside it, and every MD5 is empty. Three of one album's cuts came
    2.2, 10.3 and 3.4 seconds early, most likely each track's pregap put at the start of the next.
  - Joined back without the doubled frames, each folder is its log's image to the bit.
  - A dry run looked at one artist's every album. Of 32 folders with image logs, 28 are bad splits
    from the same splitter: 22 proved as they were, and 6 once a pregap before track 1 was allowed
    for (*Where tracks start*). Bad splits are likely common wherever that splitter was used.
- **Several discs' bad splits in one folder.** Three of the four folders that dry run left alone
  have two or three discs' tracks side by side, named `01-01.` to `03-03.`, with an image log for
  each disc. No one join can be every disc's, so its tracks are told apart by their disc numbers,
  each file's `DISCNUMBER` tag or failing that the number before the dash in `02-03. Title.flac`,
  and each disc's are healed on their own, by whichever image log's CRC their join gives. Which log
  is which disc's is never read from its name. If any file has no disc number, nothing is guessed,
  and the folder is left alone as before. Files all of one disc are that disc, which any of the logs
  may be: the first disc's folder Picard leaves holds every disc's log. A hidden track is named like
  track 1, `02-00. Hidden track.flac` beside `02-01. Back on the Road.flac`. On local copies, 6 of
  the 7 discs healed bit for bit: the seventh, a bonus disc, has a track that doesn't decode whole
  and needs ripping again, and is left alone.
- **How a bad split is joined.** The only frames taken out are those at a cut that end one track
  and also start the next, one encoder block long. Even then, the image is only used if its CRC is
  the log's: where more than one choice would give it, nothing is guessed and the folder is left
  alone. Finding a bad split means decoding every track in a folder with a log, as `draudio logs`
  does.
- **A bad split of tracks ripped one by one.** Tracks ripped on their own, with a log that has a
  CRC of each and a table of contents, join into the image too, if someone joined them and a
  frame-copying splitter cut them again. The image's CRC is then worked out from the log's own
  figures, with no audio read: each track's CRC combined over its length in the table of
  contents, from track 1 to the end, so a join is proved as an image log's is, and each new track
  by its own CRC after. It counts every sample with each track's gap at its end, as rippers lay
  tracks out by default. A log of tracks whose gaps were left out, or whose CRCs skip zeros, gives
  a CRC no join has, and the folder is left alone. Nearly every folder with a log of each track is
  beside its own tracks, so only those a frame-copying splitter could have cut are looked at: FLACs
  of one block size, every one but the last a whole number of blocks long, read from their headers
  alone. A track ripped on its own is a whole number of 588-sample sectors, which is a whole
  number of 4,096-sample blocks once in 1,024 tracks, so a library's good rips cost a header or
  two a folder. An image log's CRC comes first where a folder has both. None has turned up in a
  real library.
- A folder of tracks that are already the rip is passed over, and so is one with no log to prove a
  join, since nothing there says where the cuts belong. A log whose audio holds an image is the
  image's, even when the image is in a folder under the log's, and isn't also tried as a bad split.
  An image never cut, beside its log with no sheet, is said to be what it is: the whole disc in one
  file, the rip or not by its log, with no CUE sheet to cut it by. The rip needs nothing, and one
  that isn't is left alone.
- **Logs and audio named by hand.** `draudio cue-medic --log FILE PATH...` takes them as
  `draudio logs --log` does (§9): only the logs named prove anything, and only the audio named is
  cut, healed or made whole, with the CUE sheets in its folders. An image among it is cut by its
  sheet and proved by the logs named too. A sheet that names audio that wasn't named is passed over.
  Otherwise the audio is one set, a bad split healed by the image log named or tracks beside a
  silent one. A split heals by one disc's image log, so an album whose two discs are in folders of
  their own, with both image logs in the album's folder, is left alone by a search, and healed a
  disc at a time by naming each disc's log and folder. A log named whose CRC no join gives leaves
  the audio alone, even if a log beside it would heal it.
- **Tracks healed from their image.** `draudio cue-medic --log FILE --from IMAGE PATH...` cuts the
  disc image the tracks named were cut from again, and puts each new track in its old track's
  place, with its name, tags and pictures. It's for tracks that can't heal from themselves: a bad
  split with a track damaged since, as one real box set had, whose 16 KiB of zeros cost one block
  of a track, or a split cut wrongly some other way, where the original image is still about. Its
  rules:
  - **The image is only read.** It stays where it is, downloaded or kept elsewhere, and doesn't go
    out with the old tracks. If it's among the audio named, as in the tracks' own folder, it's no
    track to heal.
  - **It's proved as a bad split's join is.** It has to be the rip of one of the logs named, by the
    log's image CRC, or that CRC after the pregap's silence, for an image that starts at track 1.
    It has to decode whole, as long as its header says, and the disc is cut by the log's table of
    contents, not by any sheet beside the image, with the pregap before track 1 handled as a bad
    split's is (*Where tracks start*). Each track is then proved as any is (*How each track is
    proved*).
  - **Every track of the disc is named**, one for each of the log's, and maybe the pregap's own file
    first: a heal replaces the whole disc, so that the join can prove it. Only FLAC and WAV, as a
    bad split's are, and the tracks of one disc: the logs named can be of any number of discs, and
    the image's CRC picks one.
  - **Each old track has to be found in the image where its track is**, since its tags are about to
    go onto audio from elsewhere, and a wrong folder named would label a whole album as another.
    Old tracks are taken in the order of their numbers, as a bad split's are. Each is decoded, and
    a sector of its audio is taken from each of five places spread along it, the first at or after
    each place in the next 10 s whose first two frames aren't silence and at least half of whose
    samples aren't zeros. Each stretch is looked for in the image at every frame, not only on
    FLAC's grid, so that it's found whatever cut the track and at any read offset. An old track is
    the track, by the log's table of contents, that most of its stretches are found in: one cut a
    little early or late, as at the gap before it, is still mostly its own, even beside a track
    shorter than the shift, which a rule by where it starts would get wrong. Found as often in two,
    it's the one whose start is nearest where its stretches say it starts. A track none of whose
    stretches is found is no track of this rip, and one that's mostly another's is in the wrong
    place. Either leaves the album alone. A track that's silence all through has nothing to look
    for, and is taken by its place among the others.
  - **A damaged old track is found by what's left of it.** One that doesn't decode whole is read
    again past its damage, `flac -F` giving silence for what won't decode, only to find its
    stretches, which is never proof of anything. The heal report says which tracks those were, and
    why.
  - **Each new track keeps its old track's name, tags and pictures**, but for its gain tags, as a
    healed track does, and the old tracks go where `replaced` says. The heal report names the image
    the tracks were cut from. `undo` puts the old tracks back, and the image was never touched.
  - Tracks that are already the rip need nothing, and it says so, with `-v` or without.
- **A silent track no file kept.** When a log proves a track was silence and no file is it (§9),
  it's made again: as many frames of zeros as the log says, encoded at the medic's level, beside the
  nearest track of its disc that's there. Its name follows that track's, `16. [silence].flac` beside
  `14. Hollow Wood.flac` or `01-17. [silence].flac` beside `01-15. Too Late Now.flac`, and its title
  is `[silence]`, MusicBrainz's for a silent track, which `check` takes as meant. Its tags are its
  album's, from that track: album, album artist, dates, label, catalogue number, disc, release and
  MusicBrainz album IDs, and the cover, with the album artist as its artist and its own track
  number. It never takes the other track's title, ISRC, recording or release-track ID, lyrics or
  gain, so it's grouped and measured with its album and is no copy of another track. It's proved
  before it's put in place: nothing but silence, as long as the log says, and with the album's
  files, the very track the log has. Nothing goes out, so the swap only adds it, `undo` takes it
  out, and undoing that puts it back. It runs after any heal of the same folder, beside the healed
  tracks, and the whole kit after scans the album once. A silent track its log gives no length for,
  or with no track of its disc beside it, isn't made, and the report says why. Missing music is
  never made.

- **Images in Monkey's Audio, WavPack and TAK**, as downloaded images often come. They're tested on
  files made by `mac` and `wavpack`, and on FFmpeg's own samples for TAK, which nothing on Linux can
  make. FFmpeg decodes all three, with `-err_detect crccheck+explode -xerror`, so that a frame whose
  checksum fails stops it, and anything at all it says on its error channel fails the cut, since it
  can report a bad frame and still end well (§9). Each header is read first, as FFmpeg's demuxer
  reads it, for the format and the length, and FFmpeg's output has to be exactly that long. Monkey's
  own decoder is the proof that FFmpeg's is right: it gives the same samples for the Monkey's Audio
  sample, and FFmpeg's TAK sample of the same song is its first 9.5 s, bit for bit.
  - The image's APEv2 tag goes with each track, as a FLAC image's comments do, named as Picard names
    them: `Year` becomes `DATE`, `Album Artist` `ALBUMARTIST`, and `Disc 1/2` `DISCNUMBER=1` and
    `DISCTOTAL=2`. Its cover art goes too, as FLAC pictures (RFC 9639 §8.8). APEv2 keeps a picture
    as a binary item named by its kind, `Cover Art (Front)`, holding a file name, a zero byte and
    the picture, with nothing said of what kind of picture it is or its size. So both are read from
    the picture's own bytes, by the rules `metaflac --import-picture-from` reads them by: a JPEG's
    frame header, a PNG's `IHDR` (and `PLTE` for its colours), a GIF's screen descriptor. The kind
    becomes the picture type, as foobar2000 and Mp3tag name them, `Other` for one they don't, and a
    `PNG Icon` that isn't a 32x32 PNG is an `Other`, as RFC 9639 asks. The description is left
    empty, since the file name isn't one. A picture that's none of the three, or that's over the 16
    MiB a FLAC block can hold, is left behind, and the plan says so. Like a FLAC image's pictures,
    they're read again as each track's tags are written, and held to the lengths the plan counted
    on.
  - Left alone, with the reason: WavPack's lossy hybrid mode (FFmpeg can't read the correction
    file that makes it lossless), floating-point samples, DSD, TAK 1.0, which FFmpeg can't decode,
    Monkey's Audio before 3.80, and Monkey's Audio of more than two channels or 32-bit samples,
    which `mac` writes and FFmpeg's decoder doesn't take. An image that doesn't decode whole fails,
    and nothing changes. So does a header no encoder writes, like 3,480 channels: Monkey's Audio
    has no checksum over its header, so that's one read from the wrong place.
  - The run says it's decoding with FFmpeg, and its version, when there's such an image, or why
    `ffmpeg_command` won't do: it can't be run, or it's older than 9.0 (§1). CUE Medic doesn't
    start without a flac that will do.

### Where tracks start

- **At each track's INDEX 01**, counted in whole CD frames of 1/75 s (588 samples at 44.1 kHz),
  never in seconds. A sample rate 75 doesn't divide isn't cut, and neither is audio whose header
  gives it no channels or no rate, or samples that aren't whole bytes: it's left alone with the
  reason.
- **The gap before a track**, from its INDEX 00 to its INDEX 01, ends the track before it. That's
  how EAC leaves gaps by default, and how AccurateRip checks a track.
- **Audio before track 1's INDEX 01** is a hidden track, and becomes track 00, as dBpoweramp names
  it. If it's all zeros it's left out, as a CD player skips it, and the report says how long it was.
  Named here, it's titled as it's named, `Hidden track`. One with something in it but nothing to
  hear, never louder than the level §9 calls too quiet to hear, as one real image's 0.49 s of
  dither, is kept, since its samples are the disc's, but named and titled `[silence]`, MusicBrainz's
  title for silence on purpose, `00. [silence].flac`, so no scan calls it a fault, and the report
  says why. A pregap in a file of its own keeps its name and tags.
- **A bad split is cut by its log's table of contents**, which gives each track's INDEX 01. With no
  table of contents, as EAC 0.95's logs of a range have none, the log's CRC still proves the join,
  but nothing in it says where each track starts: a frame-copying split doubles the frame each cut
  falls in, and two sectors can start in one frame. Tracks another log already proves are said to be
  the rip first, and tracks that join into the log's CRC as `draudio logs` finds them, a disc at a
  time (§9), need nothing. Of several such logs, which nothing but their CRCs tells apart, the split
  is of the one whose CRC the join gives. The layout can come from elsewhere, only when asked:
  - **`--toc TOC`**: a CUE sheet of the image, or the numbers MusicBrainz shows for a disc ID, `1
    12 251982 150 17565 ...`: the first track, the last, where the audio ends, and where each
    track starts, each 150 sectors on from the disc's first. One that's neither stops the run
    before anything is read.
  - **`--musicbrainz`**: the disc IDs MusicBrainz has for the release the tracks'
    `MUSICBRAINZ_ALBUMID` tags name, every medium's, asked once a release, no more than once a
    second, as MusicBrainz asks. Only an ID shaped like one goes into the request. When none of
    those discs is held up by the split's cuts, or the tracks have no release ID, MusicBrainz's
    **search by track lengths** is asked too (`/ws/2/discid/-?toc=`), with a table of contents
    worked out from the split: track 1 at the join's start, each track after it in the middle of
    the block doubled at its cut, and the join's end. A tagger can match a split to another
    edition of its album, often a club or a reissue whose pressing is laid out otherwise, and a
    search by lengths finds the pressing ripped. Every disc of every release it finds is held to
    the gate below like any other, so a near match never cuts anything. The search asks for each
    release's labels and artists too, so a report can tell editions apart. MusicBrainz's answer
    that it's busy, a 503, is waited out and asked again, twice.
  - **`--accuraterip`**: each layout the other two give is looked up in AccurateRip's database by
    the disc's name there, worked out from it, and every track it cuts is held to AccurateRip's
    checksums, v1 or v2, worked out from the join before anything is cut. It gives no layout of its
    own, since a disc's name there needs the layout first.
  - **The gate.** A layout first has to be the join's length to the sector, from the disc's first
    sector or track 1's, with as many tracks as files. Then it's used if **either** holds: every
    track after the first starts inside the block the splitter doubled at its cut, or right at a
    cut where it doubled none, which is the only place the track can have started; or AccurateRip
    agrees with every track, with at least one rip each. A split cut at a track's gap rather than
    its start fails the first, so only AccurateRip can then say. Layouts that would cut in
    different places and both pass leave the folder alone, and so does none passing, with what
    each source said. The report says which held, and after cutting, every track is checked
    against AccurateRip again, from its own audio. AccurateRip's answer is in the report even
    when the split's cuts alone held the layout up: that it has no such disc, that it has
    another track, or that it couldn't be asked.
  - **Silence before track 1.** A split's cuts say where tracks 2 onward start, never track 1.
    MusicBrainz often has one pressing twice, once with track 1 at the disc's first sector and once
    after a short pregap, since a pressing's first track can start a few frames later. When the
    join starts with nothing but digital silence up to a layout's track 1, nothing in the audio
    tells that silence from the start of track 1, and a log with no table of contents counts it
    in its CRC. So it stays at the start of track 1, where the split and the rip have it, and two
    layouts that then cut every track in the same place are one answer, not two: the one held up
    more ways is taken, then the one with no silence kept, and the others are named in the report.
    AccurateRip's disc is still named by the layout's own TOC, and its track 1 starts after the
    silence, so after cutting, track 1 isn't held to it. A pregap with sound in it is the disc's,
    and cut as the layout says.
  - **The release the disc is of.** When the disc that fits came from the search, and isn't on a
    release the tags name, the report says the tracks were most likely tagged as another edition,
    and names each release the disc, or discs that cut alike, are on: its link, artist, title,
    disambiguation, country and date, each label and catalogue number, and barcode. A tagger such
    as Picard can then be given the link to tag the tracks as the edition ripped. Dr. Audiofile
    doesn't retag them itself: tags from MusicBrainz stay a tagger's job, as after any heal.
  - **Nothing goes online otherwise.** Both are asked through curl, which has to be there when
    either is asked for, as `draudio/` and the version, and only about splits whose logs have no
    table of contents. What goes out is a release ID from the tracks' tags, the numbers of a table
    of contents, and the disc's name in AccurateRip's database: never a file's name, path, tags or
    audio. `DRAUDIO_MUSICBRAINZ_URL` and `DRAUDIO_ACCURATERIP_URL` point them
    elsewhere, as the tests do at a server of their own. AccurateRip's disc names were checked
    against the names CUETools gives real discs in its logs.
- **The pregap before track 1, however the split kept it.** An image starts at the disc's first
  sector, so if track 1 starts later, the log's CRC counts the pregap too. A split can keep it three
  ways:
  - **At the start of track 1.** The joined files start at the first sector, and the pregap is cut
    off as the hidden track. All six such albums tested were split this way, at each track's INDEX
    00.
  - **Left out.** The joined files start at track 1. The log's CRC is tried after that much
    silence, and if that's what gives it, the silence stays out of the new tracks, as a CD player
    skips it, and the report says so. Music a split left out is gone, so no join gives the CRC,
    and the folder is left alone.
  - **In a file of its own**, one more than the log's tracks, first by name. It's cut again with
    the rest: as music it keeps its name and tags, and as silence it goes with the old tracks.
  - Joined, the files have to be exactly the disc from the first sector, or from track 1 when the
    pregap was left out. Otherwise the folder is left alone.
- **Data tracks aren't in an image's audio**, and are passed over.

### How each track is proved, before it takes a place

1. **Every sample is there, once.** The new tracks, played in order, have the image's CRC: worked
   out as the image is read, and the log's Copy CRC if there is one, after the silence before track
   1 that a split left out. For a bad split, the log's CRC is the only proof that the image is
   right. Each file has to give exactly the frames its plan counted on, whatever its decoder says:
   an image's header, by which every later file's place in the disc is worked out, or what a split's
   track gave when it was surveyed. `flac` says nothing of a FLAC that holds more than its header
   says (one that says more fails), so without this a sheet of two files, the first's header short
   and the last's length not known, would be cut in the wrong places without a word, where there's
   no log (`cue_check.py`'s `test_lengths_held`).
2. **Every cut is in the right place.** Each track's CRC and AccurateRip checksums are compared with
   every log in the folder, as `draudio logs` compares them, and no track may differ or be missing.
   The joined CRC can't show this on its own, because tracks cut anywhere join up the same. A track
   a log has no checksum for, as an image log's are, has to sit where the log's table of contents
   puts it, as `draudio logs` places them. So a sheet that starts a track elsewhere than its log's
   TOC fails, as it would against a log with a CRC for each track (`cue_check.py`'s
   `test_sheet_off_the_toc`). With no log, the sheet is all there is.
3. **Every file is whole.** It's encoded by `flac` with `--verify`, which also gives it an MD5 of
   its audio. Then it's decoded again on its own, and its CRC compared with what went in.
4. **A track that fails takes its album with it**, and nothing in that album changes.

### The new tracks

- **FLAC, at `cue_medic.compression_level`**: a level from 0 to 8, or `"max"`, the default.
  - `"max"` is the most `flac` does within the Subset every player plays: `-8` with an exhaustive
    model search (`-e`), a search of the coefficients' precision (`-p`), Rice partitions to order
    8 (`-r 8`) and `subdivide_tukey(5)` windows.
  - On three real tracks it came to 0.48% smaller than `-5` and 0.15% smaller than `-8`,
    for about 70 times `-8`'s work.
  - From `flac` 1.5, each track is encoded on the cores the run's other albums leave over (`-j`).
    A 73-minute image took about 1.5 minutes on an 8-core desktop, against about 17 on one core.
  - Every level decodes to the same samples, so the CRCs, AccurateRip checksums and MD5 are the
    same whatever it's set to. Only the file's bytes differ.
- **Named** `NN. Title.flac` from the CUE sheet, or `NN. Track NN.flac` without a title. A healed
  track keeps the old track's name, with `.flac` in place of a WAV's `.wav`.
  - In a folder with more than one image, as downloaded images often come (`CD1.cue`,
    `CD2.cue`), each name starts with its disc's number, as in `2-01. Title.flac`. The number is
    each sheet's `REM DISCNUMBER` if they all differ, and otherwise the images' order by name, and
    `DISCNUMBER` is tagged with it.
  - Control characters become spaces, and a `/` becomes `∕`.
  - A name is cut to fit 255 bytes between characters.
- **No name is ever written over.** A track whose name is taken by anything but the audio being
  replaced stops its album.
- **Tagged from the image's own tags and the CUE sheet:** `ALBUM`, `ALBUMARTIST`, `ARTIST`, `TITLE`,
  `TRACKNUMBER`, `TRACKTOTAL`, `DISCNUMBER`, `DISCTOTAL`, `DATE`, `GENRE`, `ISRC`, `COMPOSER` and
  `BARCODE` (the sheet's `CATALOG`).
  - The image's pictures are copied byte for byte, however large. `flac` is asked for padding of
    up to 15 MiB (flac 1.5.0 refuses more than 16,777,212 bytes), and pictures past that move the
    new track's audio along to make room, before it's decoded again on its own.
  - A sheet of several files tags each track from the file it starts in. A file of one track's own
    keeps its tags, its title and ISRC too where the sheet has none, so no track takes another's.
  - A hidden track takes only its album's tags, as a silent track does (*What it treats*), when it
    comes from a file of track 1's own: never track 1's title, ISRC, recording or lyrics.
  - A healed track keeps every tag and picture of the old track it replaces, except its gain tags,
    which measured audio that has changed, so the next `scan` measures it.
  - A new track gets the owner, group, permissions, ACL and extended attributes of the file it comes
    from, as a copy does (§6).
  - Its padding comes right after its comments, before its pictures, as `force_tidy` would leave
    it. So the scan after has nothing to tidy, and the gain tags it adds move no picture along.

### Then the whole kit

After the cutting, each album cut or healed is scanned (§6), exactly as `draudio scan` would scan
it. That covers:

- its audio checked,
- its ReplayGain measured and written,
- old tags cleaned and brought up to the current standards, such as ID3v2.4,
- the file tidied by `force_tidy`.

`--graphs` and `--inspect` pass on to it. `--no-scan` only cuts.

**The scan takes in the rest of each release** a heal is part of, since an album is one release, all
discs (§4), wherever its discs are. Without that, Picard's `DISC 0N` layout gives each disc healed
an album gain of its own:

- It's looked for in the folders beside the one cut and in the folder they're in, by their own
  files, not their subfolders'. A folder there is read in full only if its first file is of the
  release.
- Nothing is looked for when the folders cut hold every disc their tags count (`DISCTOTAL`,
  `TOTALDISCS`, or the total in `1/2`), so a single disc's neighbours aren't read at all.
- What's taken in is what §4 groups with the files cut, so a second copy of a disc stays out.
- Nothing is looked for in a release whose discs are apart (`discs_apart`, §4), since each disc
  cut is an album already.
- An image's tracks don't carry its release's IDs, so only heals and silent tracks made again are
  looked for, in a dry run as in a real one. Each says which folders it takes in, and how many
  files.

The scan keeps its own run record, after the cut's. So the first `draudio undo` takes its tags back,
and the next one the cut. A healed album's gain tags were dropped as it was cut, so this is where
they're measured again. Tags from MusicBrainz stay a tagger's job, such as Picard's: the scan only
makes the upgrades any scan makes, such as to ID3v2.4.

### What becomes of the old audio

The old audio is the image and its CUE sheet, or the bad split. Once every new track is proved,
**`cue_medic.replaced` decides**:

- **`trash`, the default**, uses the freedesktop.org Trash, as a file manager would.
  - A file on the home folder's filesystem goes to the home trash, which is the desktop's even when
    Dr. Audiofile is a Flatpak (§11). Any other goes to `.Trash/<uid>`
    (if `.Trash` is a sticky folder that isn't a link) or to `.Trash-<uid>`, at the top of the
    file's own filesystem.
  - That makes it a rename, never a copy over a network.
  - Where there's no trash to use, it goes into the folder instead, and the report says why.
  - Dr. Audiofile's walk leaves a hidden folder like `.Trash-1000` out (§6), so it never finds what
    it trashed.
- **`folder`** uses a `Wounded audio` folder in the album. Each name gets `.woundedaudio` on the
  end, so no player or tagger takes it for music.
- **`delete`** deletes it.

The rip logs stay where they are, because they prove the new tracks.

### The heal report

Each folder whose audio CUE Medic changes gets **`draudio-heal-report.txt`**, a report for people to
read, beside the tracks: one file for everything done to them, since the run's record is in the
state folder, for `undo`, and the rip logs are the ripper's. Each change adds an entry, newest last,
so a folder healed a disc at a time, or healed and then given its silent tracks, has one report.

- **An entry says** when, and what was done: `Healed`, `Cut`, `Made again` or `Undone`, with the
  headline the terminal gives. Then the proof, every line of it, and the notes, among them what was
  wrong with the old tracks, such as the block doubled at each cut, and for a split healed by a disc
  MusicBrainz's search found, the release it's on, with its link to tag the tracks by. Then the rip logs its tracks
  were compared with, each new track's start, length and the CRC32 of its audio (a ripper's Copy
  CRC, which anyone can check with any tool), and each old file and where it went, the trash's
  path included. Last is the run's record and the command that takes it back,
  `draudio undo <record>`.
- **An undo adds an entry too**: what came back, what went out and where, and the record that
  takes the undo back, so the report never says a folder holds tracks it doesn't.
- **So does each scan after it**, the one after a heal or any `draudio scan` or Save in the TUI,
  that writes to files in a folder with a report: `Scanned`, how many files it wrote, the album gain
  and over how many files and folders it was measured, every change to each file, as the scan's own
  report gives it (`replaygain_track_gain  (none) -> -7.03 dB`, or a `layout` tidied), and the
  record that takes it back. An undo of the scan adds an `Undone` entry with what each file went
  back to. A scan never begins a report where CUE Medic changed nothing, and one that can't be added
  to is said, and fails the run, as for CUE Medic.
- **It's written only once its audio has changed**, after the swap: never in a dry run, and never
  when an album is left alone or fails. A crash between the swap and the report leaves no entry,
  and the run's record still has it all.
- **It's written whole, then renamed into place**, as a copy is, from a `.draudio-` file the
  journal knows, under a hold on its name. So a kill leaves the last report as it was, and two
  draudios add their entries in turn. A report that's there keeps its owner, group, permissions,
  ACL and extended attributes.
- **Anything else at its name is left alone**: a file that doesn't start with its first line, a
  link, a pipe, a folder, or a read-only report. The audio's change stands, the album's lines say
  why there's no report, and the run ends with a failure, as one with a graph it couldn't draw
  does.
- **Names are spelled out**, as on the terminal (§7): no name can start a line of its own, or put
  a control character or a box in the report.
- It isn't a rip log (§9), and nothing reads it but people.

### Safety

- **Swapping old audio for new is one journal entry**: every rename in order, then any deletions.
  A crash before the last new track has its name puts everything back. A crash after that finishes
  the swap. So an album is never part old and part new, and its audio is always somewhere.
  - The entry is marked once every rename is made, before the first deletion: a deleted file can't
    show that its move was made, and with `delete`, a recovery that took the swap for unfinished
    would have deleted the new tracks after the old. A move is made when its file is at its new
    name, whatever is at its old one, since a healed track takes its old track's name.
  - If a file or its folder can't be reached, as when a share is down, the entry waits for the next
    start, and nothing is put back or finished on a guess.
- **Each old file is held** while it's swapped, and is left alone if it has changed since it was
  read (§6), by its size, time and inode from before its tags were read: a tagger saving new tags
  during a long cut leaves the audio's MD5 as it was, but the new tracks would have the old tags. A
  folder's images are cut one after another, never at once, and each swap has its own lines in
  the run's record, known by its first old file.
- **Looking costs little.** Finding a CUE sheet inside a FLAC reads only its block headers and its
  tags, never its pictures, which are often hundreds of KiB, since a whole library's worth would
  be read over the network for nothing. Planning a cut reads only how long each picture is. The
  pictures themselves are read as each new track's tags are written, one track at a time, so a dry
  run reads none, and a box set's covers are never all in memory at once. One that has changed
  length since the plan fails its track, since the room made for it was counted by the old one.
- A folder with a read-only file, or a file with more names unless `hard_links` is `split`, is
  left alone and listed, without failing the run. A new track is a new file, so it can't be put
  into every name of the old one as `keep` would want, and only `split` lets a name go its own way:
  the other names keep the old audio.
- **A run keeps a record** in the runs folder (§6), saved before each album's swap.
- **`draudio undo` takes a run back.**
  - The new tracks go where `replaced` says, and the old audio comes back from the trash or the
    folder.
  - A new track is only taken out if it still has the audio it was given, by the MD5 of its audio,
    so tags written to it since don't stop the undo.
  - If old audio was deleted, or something else now holds its name, that album is left as it is and
    listed.
  - An undo keeps a record of its own, and undoing that does the run again.
  - Each adds its entry to the folder's heal report.
  - A swap whose end the record never saw, because the run was killed after it, is undone too if
    every new file it put in is there.
- **Ctrl-C** stops before the next album, and one being cut is left as it was, without counting
  as a failure.
- **`--dry-run` does everything but write.** It also says the whole kit would follow. It reads and decodes, works out each track's CRC and
  AccurateRip checksums, and compares them with the logs. So it says what would come out, and
  whether it's proved.

## 11. Releases

Dr. Audiofile is for Linux systems all over the world, not one setup, so a release has to run on any
of them, and is tested on several.

- **One static program for each architecture**, x86_64 and aarch64 (ARM64), built with Rust's musl
  targets, so it carries its C library inside it and runs on any Linux, whatever C library and
  version the system has. A build on Fedora 45 needs glibc 2.43, which gave `log10f` a new version,
  so it wouldn't start on Debian 13 (2.41) or Ubuntu 24.04 (2.39). No crate builds C, so both link
  with Rust's own lld and need no C compiler for either.
- **`packaging/release.py` builds a release** in a container (`packaging/Containerfile`: Rust 1.99.1
  and cargo-about 0.9.3), so nothing on the machine it runs on changes. It fetches crates first and
  then builds with no network, and the same commit gives the same tarballs, byte for byte: files
  are dated by the commit, owned by root and in order, and the gzip header has no time.
- **musl differs from glibc in three ways that show.** Rust's musl is 1.2.5, which has no
  `renameat2`, so CUE Medic's rename that never writes over a name makes the system call itself.
  Its maths functions can round differently in the last place, so a static build's graphs differ
  from a glibc build's in about 1 pixel in 40,000, by at most 3 of 255, while every measurement
  and verdict is the same: compare graphs from one build with graphs from the same build. And its
  memory allocator is slower than glibc's with many threads, which didn't show: `check` and
  `inspect` of the test albums with 16 threads took the same time.
- **The version is the release commit's time** in UTC, `yyyy.m.dhhmm`: `2027.1.50907` was made on
  5 January 2027 at 09:07. It only ever rises, and reads as the moment it was made. It's the same
  text everywhere, in `Cargo.toml`, `draudio --version`, the tarballs, the AppStream metadata and,
  after a `v`, the Git tag. Cargo refuses numbers with leading zeros, so the month and day have none;
  the time keeps its own, since the day comes before it. A commit can't hold a time it hasn't been
  made at, so `packaging/stamp.py` takes the minute it is, writes it into `Cargo.toml`, `Cargo.lock`
  and the AppStream metadata, commits them dated that minute, and tags the commit. `release.py` says
  so if it's building any other commit, since that calls itself by an earlier release's version.
- **The tarball**, `draudio-VERSION-ARCH-linux.tar.gz` beside `SHA256SUMS`, holds the program,
  `install.sh`, the README and LICENSE, a man page for `draudio` and one for each command,
  completions for bash, zsh and fish, and in `licences/` the notices of every crate built in
  (`THIRD-PARTY-LICENSES.txt`, from cargo-about) and Unifont's OFL and README. A crate offered under
  several licences is given under the simplest, MIT first, so no Apache NOTICE is owed. A crate
  under a licence that isn't in `packaging/about.toml` stops the build.
- **A menu entry, AppStream metadata and an icon**, by the freedesktop.org specifications, so the
  TUI is in menus and software centres, all named by the application ID, `ca.ngwnn.DrAudiofile`.
  That ID can't change once it's out, since desktops and Flatpak know an application by it. The
  entry has `Terminal=true`, and `install.sh` gives it the program's whole path, quoted as the
  specification has it, because a desktop's `$PATH` needn't have `~/.local/bin`. It claims no file
  types or folders, or it could become what opens them. The metadata's type is
  `desktop-application`, since software centres leave out most `console-application`s.
- **The screenshots** (`docs/screenshots`) are taken by `packaging/screenshots.py`, in a real terminal
  on a display of its own, so they can be taken again whenever the TUI changes. FFmpeg makes their
  music out of arithmetic, with made-up names, in a home folder that's nobody's, so they show
  nothing of anyone's. Its faults are real: what the pictures say is what draudio found.
- **The icon** (`assets/icon`) is a terminal whose prompt runs into a heartbeat that ends in a note,
  flat, with a one-colour `-symbolic` version. Every shape has at least 7:1 with the screen behind
  it, WCAG 2's AAA level for text, though WCAG asks only 3:1 of graphics; and since nobody knows
  what an icon will be drawn on, it keeps a white frame round a near-black screen, one of which
  stands out from any colour.
- **`install.sh`** puts them under `/usr/local` when run as root and `~/.local` otherwise, or
  `--prefix`: the program in `bin`, the pages in `share/man/man1`, completions where
  bash-completion, zsh and fish look, the menu entry, metadata and icon in `share/applications`,
  `share/metainfo` and `share/icons/hicolor`, and the rest in `share/doc/draudio`, with
  `installed-files`, the list that `--uninstall` takes away, and nothing else. Settings and run
  records are never touched. It says if `bin` isn't on `$PATH`, and that rsgain, flac and FFmpeg
  have to be new enough (§1). It's POSIX shell, so busybox runs it too.
- **`draudio --generate-man FOLDER` and `draudio --generate-completions SHELL`** make the pages and
  completions, for packagers. They're options rather than commands, so that no folder's name is
  taken from the TUI, and read before clap, so that neither `--help`, nor the pages, nor the
  completions offer them. The pages come from the same text as `--help`.
- **Tested on the systems it's for** (`tests/distros/run.py`): the static build, in a container of
  each system with its own packages of rsgain, flac and FFmpeg, run as the user with no root inside,
  so a file that can't be written can't be written there either, with the test data read-only.
  Fedora 45, Debian sid, Alpine edge, Arch, with rsgain from the AUR, and openSUSE Tumbleweed, with
  rsgain from `multimedia:apps`, get every step of the battery that tests a program
  (`battery.py --binary`). Debian 13 and Ubuntu 26.04, whose rsgain and FFmpeg are too old, are
  checked to say so and write nothing (`refuses.py`). The unit tests and the real-music tests are
  run built for musl as well, in the Fedora 45 container, since a test built in the build
  container finds its files at the paths they had there, and `terminal_check.py` runs the static
  build in real foot and Ghostty. A tool the tests use only to make files is built from source
  where a system doesn't package it (`mac`, on Debian sid and Alpine), and an encoder a system's
  FFmpeg leaves out, as all but Fedora leave out libfdk_aac, which isn't free software, is a
  `skip` listed under that system, never a pass. Each container runs with `--init`, as a system
  has, so a TUI whose terminal is closed is collected rather than left a zombie that looks alive.
- **The Flatpak** (`packaging/flatpak.py`, from the manifest in `packaging/flatpak`) is for systems
  whose rsgain or FFmpeg is too old. It holds the static program out of the release tarball, not
  another build of it, with FFmpeg 9.0.3 and an rsgain 3.8 built with that, since the runtime's own
  FFmpeg is 8.1. flac 1.5.0 and curl are the runtime's. It's built in a container, as the tarballs are.
  - `release.py` makes one for each architecture once the tarballs are done, and `SHA256SUMS` covers all
    four files. The aarch64 one is built under QEMU, which the machine is never told of: since Linux
    6.7 rootless containers have a binfmt_misc of their own, and the build stops if it would be the
    machine's.
    Unlike the tarballs, a Flatpak isn't promised to be the same bytes each time.
  - Before a release goes out, `tests/oracle/flatpak_check.py` has to pass on both (§8).
  - It can reach every file the user can (`--filesystem=host`, `/tmp` and gvfs's shares), since music
    can be anywhere, and the network, for CUE Medic's lookups. The sandbox is there to bring the
    right tools, not to keep Dr. Audiofile from files.
  - Its settings, run records and journal are its own, in `~/.var/app/ca.ngwnn.DrAudiofile`, as
    Flatpak has it. So a Flatpak copy and a native one don't take turns with a file, or undo each
    other's runs: use one or the other.
  - The trash, the Music folder and Picard's settings are the desktop's. Flatpak points
    `$XDG_CONFIG_HOME` and `$XDG_DATA_HOME` at its own folders, so those three are found by
    `$HOST_XDG_CONFIG_HOME` and `$HOST_XDG_DATA_HOME`, or the defaults where the desktop sets
    neither. A trash in the Flatpak's own folder is one no file manager shows.
  - It's one file to download, and doesn't update by itself. Flathub takes no console software.
- **Building from source takes Rust 1.91 or newer**, `rust-version` in `Cargo.toml`, so an older
  cargo says so before it starts. It's Dr. Audiofile's own code that needs it, for
  `Path::with_added_extension` (1.91) and `File::lock` (1.89), and not a crate: checked by
  building with 1.90 and 1.91 in containers. Check again when either goes up.
