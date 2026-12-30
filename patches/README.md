# Local rune patches

`desktop/Cargo.toml` pins `anomalyco/rune` to
`14fc0b718c31c02ecbe2f96a805a5f440bfec004`.

Upstream `14fc0b718c31` resolved the earlier `rune-dbus`, `rune-media-av`, and
`rune-kit-core` menu borrow compile fixes, so `patches/rune-dbus` and
`patches/rune-media-av` have been removed.

`patches/rune-kit-core` is retained solely for Muqun Desktop's CJK LaTeX math
font fallback, prewarmed raster deadlines, and theme-aware math styling builders
(`MarkdownStyle::math_color`, `math_inline_bg`, `math_block`, and
`math::render_rgba_for_proof`).
