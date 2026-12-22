# Bundled fonts

Embedded into the binary with `include_bytes!` in `src/ui/fonts.rs`. Files are unmodified upstream
files except `lucide-subset.ttf`.

| File | Source | Version | License |
| --- | --- | --- | --- |
| `Inter-Regular.ttf`, `Inter-SemiBold.ttf` | https://github.com/rsms/inter (release zip, `extras/ttf/`) | 4.1 | SIL OFL 1.1, `OFL-Inter.txt` |
| `JetBrainsMono-Regular.ttf` | https://github.com/JetBrains/JetBrainsMono (release zip, `fonts/ttf/`) | 2.304 | SIL OFL 1.1, `OFL-JetBrainsMono.txt` |
| `lucide-subset.ttf` | https://unpkg.com/lucide-static@1.94.0/font/lucide.ttf (codepoints from `font/info.json`) | 1.94.0 | ISC, `LICENSE-lucide.txt` |

## Lucide subset

```text
pip install fonttools
pyftsubset lucide.ttf --unicodes=U+E151,U+E1B2,U+E06D,U+E06F,U+E0D7,U+E247,U+E0D9,U+E18E,U+E09E,U+E06C,U+E0B9,U+E145,U+E408,U+E1C1,U+E181,U+E0E2,U+E087,U+E038,U+E193,U+E0BA,U+E1FF,U+E0F7,U+E10A,U+E426,U+E10E,U+E33E,U+E1F5,U+E0A9,U+E097,U+E1A4,U+E1D0,U+E0CC,U+E120,U+E111,U+E1E0,U+E125,U+E3B5,U+E345,U+E078 --layout-features= --output-file=lucide-subset.ttf
```

Icons kept (lucide name, codepoint): search E151, x E1B2, chevron-down E06D, chevron-right E06F,
folder E0D7, folder-open E247, folder-plus E0D9, trash-2 E18E, copy E09E, check E06C,
external-link E0B9, refresh-cw E145, list-tree E408, layout-dashboard E1C1, terminal E181,
git-branch E0E2, clock E087, activity E038, triangle-alert E193, eye E0BA, shield-check E1FF,
inbox E0F7, loader-circle E10A, app-window E426, log-out E10E, folder-x E33E, history E1F5,
cpu E0A9, coins E097, users E1A4, list-checks E1D0, file-text E0CC, mouse-pointer-click E120,
map-pin E111, timer E1E0, network E125, filter-x E3B5, circle-dot E345,
circle-arrow-down E078.

Adding an icon: add it to `src/ui/icons.rs` and to the command above, then re-run it.
