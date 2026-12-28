# Local rune patches

`desktop/Cargo.toml` pins `anomalyco/rune` to
`580a9f3af07c4761abebf84c6b10559a8848d0b8`. That upstream revision does not
compile as published:

- `rune-dbus` added an iterative `Drop` for `Value` without updating the
  move-out patterns in its own crate and its workspace callers (`E0509`).
  `patches/rune-dbus` keeps the iterative `Clone`/`PartialEq`/`Debug`
  implementations but drops the `Drop` impl and fixes the local value
  conversions.
- `rune-media-av` merged Linux media changes that left a missing `Duration`
  import, stale `unpack_frame` call sites, and an audio-duration helper whose
  return type disagrees with `normalize_duration_ns`. `patches/rune-media-av`
  fixes only those compile errors.
- `rune-kit-core`'s iterative menu walker borrows `item.sub` twice in
  `hydrate_entries`. `patches/rune-kit-core` combines the two branches into one
  mutable borrow.

These are path-patched from the root `Cargo.toml` via
`[patch."https://github.com/anomalyco/rune"]`. Remove the patch entries and
directories once upstream fixes the revision or when moving to a fixed rev.
