# Finch visual assets

Open [the catalog](index.html) locally to compare variants and save individual files. The [one-page guide](Finch-catalog.pdf) shows the main formats and color samples. All artwork uses the bird and outlined lettering from the supplied Finch logo.

## Pick an asset

| Use | File or folder |
| --- | --- |
| *Designing Finch* | The [book cover](marketing/finch-designing-finch.svg), [theme colors](palette/finch.css), [SVG favicon](../../theme/favicon.svg) and [PNG fallback](../../theme/favicon.png). |
| GitHub README | [Finch banner](marketing/finch-banner.svg) with a navy background for both light and dark themes |
| Documentation header | [Navy lettering](vectors/finch-horizontal-navy.svg) on a light page or [white lettering](vectors/finch-horizontal-white.svg) on a dark page |
| Standalone bird | [Full color](vectors/finch-mark.svg), [navy](vectors/finch-mark-navy.svg) or [white](vectors/finch-mark-white.svg) on transparency |
| Small UI | [Simplified mark](vectors/finch-mark-small.svg) at 16–32 px. Use the full mark from 48 px up. |
| GitHub avatar | [Square tile](png/finch-tile-1024.png) with enough space for a circular crop |
| GitHub social preview | [1280 × 640 PNG](marketing/finch-social-1280x640.png) |
| Website | [Link preview](marketing/finch-open-graph-1200x630.png) and the web folder with [head tags](web/icons.html) and a [manifest](web/site.webmanifest). Keep the manifest and its PNG files together. Adjust the paths in the tags to match the site. |
| Source files | [Document icon](vectors/finch-file.svg) for .finch files |
| Design | [Affinity master](source/Finch-vector.afdesign), [SVG master](source/Finch-vector.svg) and the vectors, pdf and palette folders |
| Marketing | The marketing folder pairs each layout with its editable SVG. It includes a book preview, square post, banner and title slides through 4K. |
| Apple platforms | Add apple/Finch.xcassets to the target. Use FinchLogo for light and dark appearances, FinchMark for the bird, FinchNavy for the background and AppIcon for app icons. Merge the icon set if your target already has an AppIcon. [Finch.icns](apple/Finch.icns) is available separately. |

PNG filenames in the png folder end in the image width in pixels. Names ending in navy or white refer to the lettering, except for single-color birds. The mono variants use one color throughout. White artwork needs a dark surface to be visible. The PDF files in pdf are vector artwork in RGB with transparent backgrounds.

The original stacked composition keeps the traced spacing and navy backdrop. The horizontal layout, small icon, document icon, single-color artwork and marketing layouts are derived variants. The short descriptor on the social graphics comes from the project's stated purpose. These are editable curves, including the words. No font installation is needed.

## Regenerate exports

The prebuilt assets are ready to use. To render a new set, work on a copy. Install Node.js 18 or newer, librsvg with rsvg-convert, and ImageMagick 7 with magick. No npm packages are required. Run these commands from `assets/finch/`.

```sh
node tools/export.cjs
node tools/apple.cjs
node tools/palette.cjs
node tools/catalog.cjs
```

The SVG master provides the named curves and gradients. The script uses the original coordinates and layer names to build the layouts, including the merged silhouette. Keep those names and coordinates when changing colors. If you redraw the silhouette or move the letter outlines, update the bounds and joins in tools/vectors.cjs before rendering. The small bird is drawn separately for legibility.

The scripts regenerate the exports and HTML index. The Affinity master and PDF guide are separate snapshots. The README uses the banner directly. After changing the cover or small icon, refresh the copies that mdBook publishes with these commands from the repository root.

```sh
cp assets/finch/marketing/finch-designing-finch.svg book/images/designing-finch.svg
cp assets/finch/web/favicon.svg theme/favicon.svg
cp assets/finch/web/favicon-32.png theme/favicon.png
mdbook build
```
