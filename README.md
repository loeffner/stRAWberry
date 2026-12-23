# stRAWberry

A minimal, keyboard-driven culling tool for raw photos. Open a folder, flick
through the raw files one by one, and reject the bad ones. Rejected files move
to `rejected/` and can be deleted in one go.

## Run

```sh
nix run . -- /path/to/shoot        # or: nix build && ./result/bin/strawberry
nix develop                        # dev shell: cargo, clippy, rust-analyzer
```

Without a folder (or with a folder that has no raws), it starts in the built-in
file browser. You can also drop a folder or raw file onto the window.

### Home Manager

The flake exports a Home Manager module. Add the flake as an input and enable it:

```nix
{
  inputs.strawberry.url = "github:<owner>/stRAWberry";

  # in your Home Manager configuration:
  imports = [ inputs.strawberry.homeManagerModules.default ];
  programs.strawberry.enable = true;
}
```

`programs.strawberry.package` overrides the package if you want a different build.

### Colours

Colours default to the Gruvbox palette of the desktop. To change them, set
`programs.strawberry.theme` (one `#rrggbb` per option: `background`, `panel`,
`card`, `divider`, `text`, `text_mid`, `text_dim`, `accent`, `highlight`,
`danger`). Without Home Manager, the same `name = #rrggbb` lines can go in
`$XDG_CONFIG_HOME/strawberry/theme`.

## Keys

| key                  | action                                                        |
|----------------------|---------------------------------------------------------------|
| `l` `j` `→` `↓` space | next image (counts work: `5l`)                                |
| `h` `k` `←` `↑`       | previous image                                                |
| `gg` / `G` / `12G`   | first / last / image #12                                      |
| `]` `[`              | next / previous scene (`3]` jumps 3; `[` first returns to the scene start) |
| `s`                  | scene overview (see below)                                    |
| `x` `d` Del          | reject: move the raw and its sidecars to `rejected/`          |
| `u`                  | undo the last reject                                          |
| `D`                  | permanently delete `rejected/` (asks for `y`)                 |
| `z` Enter, click     | toggle 100% zoom. It stays on while flicking, to compare focus across a burst |
| `r`, JPEG/RAW button  | switch between the embedded JPEG and the actual raw (LibRaw) |
| `y`                  | copy the full-size JPEG to the clipboard                      |
| `H` `J` `K` `L`, drag | pan while zoomed                                             |
| `o`                  | file browser (see below); Esc returns to the photo            |
| `?`                  | help                                                          |
| `q`                  | quit                                                          |

Sidecars are the files that share the raw's stem (`IMG.xmp`, `IMG.CR3.xmp`,
`IMG.acr`, `IMG.JPG`). Other raws with the same stem are left alone.

## File browser

The built-in browser works like [yazi](https://yazi-rs.github.io/), with
Miller columns that adapt to what is under the cursor:

* **On a folder** there are 4 columns: parent | current | the folder's
  contents | a grid of its photos (ratio 1:2:2:4). Click a thumbnail to cull
  the folder from that photo.
* **On a photo** there are 3 columns: parent | current | a large preview
  (1:2:6). The small thumbnail shows instantly, then a sharp version decoded
  from the full-size embedded JPEG replaces it.

Raws are marked in amber. The browser remembers where the cursor was in each
folder. Previews load on 3 background workers from a queue that is replaced
as you move, so only what is visible gets loaded. The grids of the
neighbouring folders and the previews of the neighbouring photos are fetched
ahead of time.

| key                  | action                                                  |
|----------------------|---------------------------------------------------------|
| `j` `k` `↓` `↑`      | move (`J` `K`: by 5, Ctrl-d Ctrl-u: half a page)        |
| `h` `←` Backspace    | parent folder                                           |
| `l` `→` Enter        | enter a folder; on a raw file: cull that folder from it |
| `gg` `G`             | top / bottom                                            |
| `gh` `~`             | home                                                    |
| `H` `L`              | back / forward in history                               |
| `/` `n` `N`          | find; next / previous match                             |
| `.`                  | show hidden files                                       |
| Esc                  | back to the photo                                       |
| `q`                  | quit                                                    |

The mouse also works: the wheel moves, a click selects, a double-click opens.

## Scenes

Big folders are split into scenes: runs of photos with no long pause between
them. The capture time comes from the raw's EXIF header (`DateTimeOriginal`;
file times if some photo has none). It is read in the background by 2 threads,
about 8 ms per file on the NAS. The pause that starts a new scene is chosen per
shoot: it breaks at the biggest pauses, aiming for about 10 photos per scene
and never splitting on less than 15 s. For example, 121 photos became 13 scenes.

* The thin bar at the top of the photo has one segment per scene, with the
  current scene in amber. Click it to jump.
* The status bar shows `scene 3/13 (1/4)`.
* `]` / `[` jump between scenes. `s` opens the overview: a card per scene
  with its first photo, count and time span. `hjkl`, Enter to open, `+` / `-`
  to double or halve the pause, `a` for automatic.
* Rejecting a photo regroups the scenes.

`strawberry scenes FOLDER [--gap SECONDS]` prints the grouping without the UI.

## Why it is fast

* **The raw data is never decoded.** Every camera embeds a JPEG rendered by
  the camera. For a 45 MB CR3, stRAWberry reads about 3 MB: the full-size JPEG
  (6960x4640) and the 1620x1080 `PRVW`. Supported containers: CR3 (ISO-BMFF),
  the TIFF family (CR2, NEF, ARW, DNG, PEF, SRW, RW2, ORF, …) and RAF.
* **It decodes at display resolution.** libjpeg-turbo's DCT scaling decodes at
  n/8 size, e.g. 3/8 for a 1440p screen. The GPU does the remaining 0.5–1×
  downscale for free.
* **It keeps a buffer around you.** Up to 8 workers decode the 8 images on
  *both* sides of the current one, plus 12 ahead in the direction you are
  moving, as GPU textures. Up to 12 images on each side stay cached whichever
  way you go (≈450 MB of GPU memory at 1440p). Going back and forth between
  frames of a burst never waits.
* **It shows a quick placeholder first.** After a jump, the small embedded
  preview (≈4 ms) appears first and the sharp one replaces it.
* **It is network-share friendly.** Kernel readahead is disabled for the
  files. On SMB, the many small header reads otherwise pulled in megabytes of
  unused data and cut throughput 3×.

## Benchmarks

```sh
strawberry bench FOLDER [--size 3440x1440] [--threads 6] [--cold]
strawberry FOLDER --flick-bench 33 [--cold] [--raw]   # drives the real UI, prints stats, exits
```

`--cold` evicts the files from the page cache first, using `posix_fadvise`, so
no root is needed.

Measured on a Ryzen 7 7800X3D with a 3440x1440 display and Canon CR3 files
(6960x4640 embedded JPEG):

**Pipeline (`bench`)**, from a local SSD, with the page cache cold:

| level                         | latency (1 thread) | throughput (6 threads) |
|-------------------------------|-------------------:|-----------------------:|
| quick placeholder (1620x1080) |              ~4 ms |         ~950 images/s |
| sharp, display res (2610x1740) |   ~40 ms (p95 52) |         ~130 images/s |
| full res, 100% zoom           |  ~85 ms (p95 99)   |          ~54 images/s |

**End to end in the UI (`--flick-bench 33`)**, stepping every 33 ms (faster
than OS key repeat):

| source                    | sharp image already there on step | random jump: first pixels / sharp |
|---------------------------|----------------------------------:|----------------------------------:|
| local SSD, cold           | 42/42 (100%)                      | 16 ms / 45 ms                      |
| NAS over SMB (1 GbE), cold | 44/49 (90%); 4 of 5 misses showed the placeholder | 30 ms / 82 ms |

Stepping once per frame (60 steps/s) from the SSD also gave 100% hits. The
back-and-forth phase (30 steps with 6 direction changes, like comparing
frames of a burst) was 30/30 instant from both the SSD and the NAS. On the
NAS, the 1 GbE link (~110 MB/s, so ~35 sharp images/s) limits sustained
forward flicking.

## JPEG vs. RAW

By default you see the camera's embedded JPEG, which is fast. Press `r`, or
click the **JPEG | RAW** switch in the top right, to see the actual raw data.
LibRaw renders it with demosaicing, camera white balance and sRGB, but without
the camera's picture style or sharpening, so it looks flatter. The mode stays
on while you flick. Until the raw is ready, the JPEG stays on screen and the
status bar says so.

RAW mode keeps a buffer on both sides of you, so going back and forth is
instant:

* It renders the raws of the 2 nearest images on each side, once the image
  on screen is done, so the current image never shares the CPU or the network
  with its neighbours.
* It keeps raws up to 5 images away cached, whichever direction you go. Each
  is about 33 MB of GPU memory at 1440p. In 100% zoom it keeps one full-res
  raw on each side.
* At most 2 background raws render at once, because LibRaw already uses all
  cores.
* A raw that is no longer needed stops reading within ~40 ms, which matters
  on the NAS, where each raw is a 45–50 MB read.

Measured on R7 CR3 files: about 175 ms per raw at display resolution
(half-size demosaic), about 700 ms at full resolution, and about 630 ms cold
from the NAS (mostly reading 51 MB over 1 GbE). With `--flick-bench --raw`:

| source | step every | forward | back and forth (6 reversals) | random jump to sharp |
|---|---|---|---|---|
| SSD | 300 ms | 41/42 | 30/30 | ~250 ms |
| SSD | 150 ms | 41/42 | 30/30 |  |
| NAS | 700 ms | 24/24 | 30/30 | ~700 ms |

The one forward miss is an iPhone DNG, which takes ~660 ms to render.

## Clipboard

`y` puts the current image on the clipboard in two formats at once:

* `image/png`, about 2000–2600 px on the long side. This is what browsers
  paste into web pages, Google image search included. A JPEG-only clipboard
  did not paste into Google image search in Firefox.
* `image/jpeg`, the camera's full-size JPEG, untouched. Image editors and
  chat apps can use this.

Portrait shots are rotated upright first, losslessly. `y` always copies the
camera JPEG, even in RAW mode. On Wayland, a small detached helper process
serves the clipboard (like `wl-copy`), so the copy survives quitting the app.
On X11, `xclip` serves the PNG.

## Limitations

* JPEG mode shows what the camera embedded. Files without a good preview, such
  as some DNGs written by editing software, look soft. For example, a Topaz
  DNG embeds only 256 px, and LibRaw can't read it either, so RAW mode falls
  back to the JPEG and shows the error.
* The app only lists raw files. Paired JPEGs are moved along as sidecars but
  not shown on their own.
