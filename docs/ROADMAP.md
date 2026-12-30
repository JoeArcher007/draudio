# Roadmap

What's planned, in order. `docs/SPEC.md` is the contract for anything built; this is only the list.

## Next

The TUI is built (`docs/SPEC.md` §7), with the mouse, undo, and the selections that match
`--resume` and `--missing-only`, so nothing is queued: the maintainer picks what's next.

## Later

- **Rip logs in `scan --inspect`**, and *Calculate*'s report, as `draudio inspect` and the TUI's
  `i` compare them (`docs/SPEC.md` §9).
- **CUE Medic beyond the command line** (`docs/SPEC.md` §10): in the TUI, and undoing its runs
  there, which `draudio undo` does; and a CUE sheet beside MP3s, checked, or an MP3 image cut
  without re-encoding, on MP3's frames with gapless headers, as pcutmp3 does.
- **Duplicates.** Every FLAC stores an MD5 of its audio in its header, so identical audio anywhere
  in a library can be found without decoding anything. Some FLACs leave it empty. `draudio compare`
  (`docs/SPEC.md` §9) already finds the same audio however it's cut and in whatever lossless
  format, so the copies the MD5s can't pair could be compared album by album.

## Packaging

A release is a static program for x86_64 and aarch64 in a tarball, with man pages, completions for
bash, zsh and fish, a menu entry, AppStream metadata and an icon, the notices of everything built
in, and an installer (`docs/SPEC.md` §11), tested on seven systems in containers. Its version is the
release commit's time. Still to come:

- **Screenshots in the AppStream metadata**, which need a public address to be at. Flathub takes no
  application without them.
- **Flatpak**: it would carry its own rsgain, flac and FFmpeg at the newest releases, which most
  distributions don't have yet. It needs access to the music (`--filesystem`), keeps settings and
  state in `~/.var/app` rather than `~/.config` and `~/.local/state`, and is run with `flatpak run`
  unless its wrapper is on `$PATH`. A Flatpak copy and a native copy keep separate journals, so they
  wouldn't take turns with a file as two native copies do.
- **Native packages** that pull in rsgain, flac and FFmpeg: an `.rpm` and a `.deb` from the static
  build, a Fedora COPR, and an AUR package.
