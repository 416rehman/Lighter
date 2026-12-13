# Lighter brand files

The mark is a 3 × 3 halftone whose dots shrink towards the top-right: something getting lighter,
in the same dot language as the app's idle field. docs/DESIGN.md §11 has its geometry and every
place it appears.

| File | Use |
| --- | --- |
| `lighter-logo-dark.svg` | Logo (icon and wordmark) on light backgrounds |
| `lighter-logo-light.svg` | Logo on dark backgrounds |
| `lighter-icon.svg`, `lighter-icon-64.svg` | Application icon: graphite plate, works on any background |
| `lighter-mark-dark.svg`, `lighter-mark-light.svg` | Bare mark, one ink, for small or monochrome uses |
| `social-preview.png` | 1280 × 640, the repository's social preview image |

For a README that follows the reader's theme:

```html
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/brand/lighter-logo-light.svg">
  <img alt="Lighter" src="docs/brand/lighter-logo-dark.svg" height="64">
</picture>
```

## Regenerating

The icon and mark SVGs come from `crates/lighter-shell-win/src/art.rs`, the code that draws every
icon Lighter ships. After changing the mark there:

```
LIGHTER_BLESS=1 cargo test -p lighter-shell-win --test brand
python docs/brand/make_logo.py
```

The first rewrites the SVGs, the Linux icons (`packaging/linux/share/icons/hicolor/*/apps/`, named
after the application id: `io.github.lighter_app.lighter.svg` and
`io.github.lighter_app.lighter-symbolic.svg`) and the web mirror's favicon; without
`LIGHTER_BLESS` the test fails if any of them is out of date. The second rebuilds the logos and
the social preview from those SVGs and `assets/fonts/Inter-Variable.ttf` (Inter 600, the window
title's face, outlined so the files need no font). It needs Python 3 with fontTools, Pillow and
numpy.
