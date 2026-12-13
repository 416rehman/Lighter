# Bundled fonts

Both fonts are licensed under the SIL Open Font License 1.1 (see the `*-OFL.txt` files) and are embedded in `lighter-app` and the `lighter serve` web mirror.

| File | Source | Processing |
|---|---|---|
| `Inter-Variable.ttf` | Inter 4.1, `InterVariable.ttf` | Subset to Latin, Latin Extended, Greek, Cyrillic, punctuation, currency, arrows, math and geometric shapes; hinting removed; `wght` limited to 400–600, `opsz` 14–32 |
| `JetBrainsMono-Variable.ttf` | JetBrains Mono 2.304, `JetBrainsMono[wght].ttf` | Same character subset; `wght` limited to 400–500 |

Glyphs outside the subset (for example CJK file names) fall back to system fonts, which the UI loads lazily on first use so cold start is unaffected.

Regenerate with `cargo xtask fonts` (needs Python with `fonttools`).
