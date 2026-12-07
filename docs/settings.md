# Settings, graphics and sound

## The settings file

`oss-client.ini` lives in your settings folder — `%APPDATA%\OpenSubSpace` on Windows,
`~/.config/open-subspace` elsewhere — or wherever `--config <file>` says. It is written with
the defaults on the first run, and command-line flags override it for that run without
rewriting it.

It holds video and audio settings, your player name, every key and gamepad binding, macro
keys (`[macros]`, e.g. `Ctrl+F1 = 'help at base`), the accessibility palette and interface
scale, the directory servers for the zone browser (`[directory] servers = host:port`),
the encryption policy (`[network] security`, `[network] identity`), and the blink log
(`[debug] blink_log`, [below](#the-blink-log)).

`known_servers.txt` and `identities.txt` sit beside it (see [encryption.md](encryption.md)),
Print Screen saves into a `screenshots` folder there, and maps, LVZ files and zone
news are cached per server. The key prints the file they just wrote into the chat log,
so a screenshot taken after another one shows a local path; use `--screenshot` (see
[testing.md](testing.md)) for anything you intend to publish.

## The settings window

Most of the file can be changed from inside the client. Press **F2** (or click **Options**) on
the start-up screen, or **Esc then O** in the game. The window is drawn in the game's own box:
the sections down the left — Video, Audio, Accessibility, Keys, Gamepad, Macros — and the
picked section's settings on the right.

| Section | Holds |
|---|---|
| Video | Pixel scale (or "from display"), fullscreen, vsync |
| Audio | Mute, volume |
| Accessibility | Colour palette, interface size |
| Keys | The keys for every action: Change, Add or Clear each one, or restore Continuum's defaults |
| Gamepad | The button for every action: Change or Clear each one, or restore the default layout |
| Macros | Keys that send a line of chat: add one, type its line, or remove it |

It works fully from the keyboard and fully from the pointer:

| Key | Does | With the pointer |
|---|---|---|
| Tab / Shift+Tab | Next or previous section | Click a section |
| Up / Down (PgUp, PgDn, Home, End) | Move between lines | Click a line; the wheel, or `^` `v` beside the heading, scrolls a long list |
| Left / Right | Change a number or a choice, flip a switch, or move along a line's buttons | Click `<` or `>`, a switch, or a button |
| Enter | Change the picked line or press the picked button | Click it |
| Ctrl+S | Save to the settings file | Click `Ctrl+S = Save` |
| Esc | Close. With changes not yet saved, the first Esc says so and the second closes without saving | Click `Esc = Close` |

Change or Add on a key waits for the next key you press, with Shift or Ctrl if held; Esc
cancels the wait, and so does a click. On a macro, typing goes into the line it sends.
The line at the foot says what the picked line, or the one under the pointer, does.

Save writes the file and applies at once everything that can change while playing: keys,
buttons, macros, volume, pixel scale, fullscreen, palette and interface size. Vsync and
mute take effect at the next start. The window shows the palette you are picking as you
pick it, so you see it before you save it. It does not have a player name: that is set on
the start-up screen.

## Accessibility and scaling

Neither SubSpace nor Continuum scales anything: one game pixel is one screen pixel, so a
bigger screen shows more of the map, and a player who wanted it larger picked a lower
resolution and let the monitor stretch it. Pixel scale 1 is that. `[video] scale` (or
`--scale <n>`) draws the world and the interface larger, from 1 to 8 in quarters: 1.25, 1.5
and 1.75 sit between 1 and 2, and 1.5 on a 1920x1080 screen shows what Continuum shows at
1280x720. The default, 0, takes the scale from the display's own scaling setting to the
nearest quarter: 1 at 100%, 1.5 at 150%. `Ctrl +/-` steps through the same scales in game.

At a whole scale every game pixel is a square of whole screen pixels, drawn as it is. At a
middle one a game pixel is not a whole number of screen pixels wide, and copying each from its
nearest screen pixel would make some one pixel wide and the next two, so lines and text would
look ragged. Instead each game pixel is given exactly its share of the screen, and a screen
pixel that a game pixel's edge passes through takes the mix of the two: edges are a little
soft, but every line is as wide as every other. `[video] middle_scales = nearest` (or
`--middle-scales nearest` for one run) draws middle scales the old way instead; `sharp` is the
default. `OSS_GFX_FILTER=nearest` in the environment does the same whatever the file says.

`[accessibility] palette` picks a colour-blind or high-contrast palette; `ui_scale` draws the
interface larger than the world, in quarters from 0 to 4, so the chat, stat box and menus can
be read at a size that suits you without zooming the game: 0.5 gives a 12x18 font in place of
8x12. The radar stays a sixth of the screen's width, as in both originals. `--fullscreen` is
borderless. `--vsync` caps the frame rate to the display refresh; `--mute` turns the sound
off.

## Where graphics and sounds come from

Each file is looked up, one at a time, in this order — so a folder that holds only a few
files overrides only those:

1. `--assets-dir <dir>` / `OSS_ASSETS_DIR` — your own folder
2. `--continuum-dir <dir>` / `OSS_CONTINUUM_DIR` — a Continuum install
3. `assets/classic` beside the program, and the repository's `assets/classic` for a binary
   built from a checkout (any profile, so `cargo run --release` works too)
4. a Continuum install found automatically (Steam or the standard paths)

`assets/classic` in this repository holds Continuum's own graphics and sounds, bundled so
that a fresh clone plays with no Continuum install anywhere. They are not this project's
work and are not covered by its GPL licence;
[assets/classic/README.md](../assets/classic/README.md) says what they are and whose. If you
have an install of your own, `--continuum-dir` uses it instead: `oss-assets` reads
Continuum's `.bm2` and `.wa2` containers as well as `.bmp`, `.png`, `.jpg`, `.gif` and
`.wav`.

## LVZ

Online, an arena's LVZ files — zone graphics: map and screen objects, images, animations and
the server's toggles for them — are downloaded and cached along with the map. Offline you can
point at one directly:

```sh
oss-client --sandbox path/to/map.lvl --lvz path/to/art.lvz
```

`--lvz` is repeatable and also works in a zone, on top of whatever the arena sends.

## The blink log

For reporting flags or prizes that vanish and come back. Off unless asked for, in either
of two ways:

- on the command line: `oss-client --blink-log` (with whatever else you start it with);
- or in the settings file, a section of its own:

  ```ini
  [debug]
  blink_log = yes
  ```

With it on, every flag or prize that stops being drawn and is drawn again on the same tile
within ten seconds gets one line: the time, what it was and its tile, how long it was gone,
how long since the server was last heard (when it went, and the most while it was gone), on
how many of the frames it was missing the world was drawn at all, and any clock correction,
reseed or arena change in between. A flag or prize that an LVZ image is drawn over (judged by
the image's rectangle over the middle of its tile) for less than ten seconds gets a line too.
One that goes out of view while it is missing is left out: that is the camera moving.

The lines go to the client's ordinary log, and are added to the end of `blink-log.txt` in the
settings folder, which is the file to send. Each run starts with a `blink log started` line.

Off, the client never builds the log: what is left is a check that it is absent, once a frame
and at each clock correction, reseed and arena entry.
