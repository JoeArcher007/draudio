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

A release is a static program for x86_64 and aarch64, each in a tarball and a Flatpak, with man
pages, completions for bash, zsh and fish, a menu entry, AppStream metadata and an icon, the notices
of everything built in, and an installer (`docs/SPEC.md` §11), tested on seven systems in containers.
Its version is the release commit's time. Still to come:

- **A Flatpak that updates by itself**: a release has one for x86_64 and one for aarch64
  (`docs/SPEC.md` §11), but each is a file to download again. It takes a Flatpak repository of its own.
- **Native packages** that pull in rsgain, flac and FFmpeg: an `.rpm` and a `.deb` from the static
  build, a Fedora COPR, and an AUR package.
