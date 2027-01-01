# fex

A fast, async 2-pane terminal file manager written in Rust (`ratatui` + `tokio`) with inline media previews and a registration-style Lua 5.4 configuration & plugin API.

## Features

- **2-pane async TUI** (`current directory | live preview`) with vim-style navigation, per-directory cursor memory, and debounced auto-refresh watching (`notify`).
- **Live search**: in-directory fuzzy filter (`/`) and async `.gitignore`-aware recursive fuzzy finder (`Ctrl-f`).
- **Inline previews** (non-blocking, cancelled immediately on cursor movement):
  - **Text & code**: syntax-highlighted (`syntect`) with binary detection and scrolling (`J`/`K`, or the mouse wheel over the preview).
  - **Images**: Kitty Graphics, Sixel, iTerm2, and automatic Unicode half-block fallback (`ratatui-image`).
  - **Videos**: inline animated playback right inside the preview pane (`ffmpeg` PPM frame stream, `P` to play/pause, muted by default) + `ffprobe` resolution/duration/codec/fps metadata.
  - **Audio**: built-in tags (title, artist, album, bitrate, sample rate) + embedded cover art (`lofty`, with `ffprobe` as fallback for formats such as WMA).
  - **PDFs**: built-in cached page-1 image preview (`hayro`, with `pdftoppm` / `pdftotext` as fallback).
  - **Archives**: pure-Rust listing for `.zip`, `.tar`, and `.tar.gz`/`.tgz` (plus `tar -tf` fallback for `.xz`/`.zst`/`.bz2`).
- **Async recursive directory sizes**: capped background calculation (same-filesystem, hardlink-deduplicated, cached per `(path, mtime)`), plus `D` for a full uncapped scan.
- **Safe file operations & drag-and-drop**: FreeDesktop Trash by default (with permanent delete option), recursive copy/move with non-clobbering conflict names, single-item & `$EDITOR` bulk rename, copy path (`Y`), copy file/image to clipboard (`Ctrl-y`), built-in pure-Rust Wayland drag-out popup (`Ctrl-g` / `fex --drag`, styled directly from `fex.theme` / `lua/palette.lua` with image thumbnails), drop-into-terminal Copy/Move/Jump modal, subshell (`$`), and `--cwd-file` shell `cd`-on-exit support.
- **Remote SSH / SFTP browsing** (zero install on the remote machine): press `S` to pick a host from `~/.ssh/config` (or launch `fex ssh://user@host/path` / `fex --ssh mybox`), browse & preview remote files, edit in your local `$EDITOR` with auto-upload on save, drop into a remote `$` subshell, and yank/paste (`y`/`x`/`p`) directly between local and remote machines.
- **Lua 5.4 configuration & plugins**: vendored Lua 5.4 with registration-style `init.lua`, automatic theme/palette hot-reloading (`~/.config/fex` + `lua/palette.lua`, surviving atomic `mv` swaps without re-registering keys or hooks), and Neovim-style `runtimepath` (`plugin/`, `lua/`, `pack/*/start/*`, `after/`).

## Installation

`fex` builds with **only a Rust toolchain** — no Nix and no external C dev libraries (`pkg-config`, `libchafa-dev`, etc.) are required.

```bash
git clone <repo-url> fex
cd fex
cargo install --path .
# or build locally:
cargo build --release
```

### Optional Runtime Tools

Everything works out of the box with zero external tools (TUI, text highlighting, images, PDFs, audio tags & cover art, ZIP/TAR archives, dir sizes, fuzzy search, Trash, Lua config). Installing these optional packages enables extra media previews:

- **`ffmpeg`** (`ffmpeg` + `ffprobe`): video playback, thumbnails and metadata, plus audio formats the built-in reader does not support (WMA).
- **`poppler-utils`** (`pdftoppm` + `pdfinfo` + `pdftotext`): fallback for PDFs the built-in renderer cannot handle.
- **`wl-clipboard` / `xclip`**: copy images (`image/png`) or files (`text/uri-list`) to the OS clipboard (`Ctrl-y`).
- **`dragon-drop` / `ripdrag` / `blobdrop`** *(X11 fallback only)*: on Wayland, `fex` uses its built-in pure-Rust `fex --drag` window (`app_id = "fex-drag"`) with zero external dependencies.

```bash
# Debian / Ubuntu
sudo apt install ffmpeg poppler-utils

# Arch Linux
sudo pacman -S ffmpeg poppler

# macOS (Homebrew)
brew install ffmpeg poppler
```

### Optional: Nix Flake & `direnv` (Development)

If you use Nix, the repository includes a `flake.nix` and `.envrc` for a one-step dev shell:

```bash
direnv allow     # or: nix develop
nix build        # builds ./result/bin/fex with ffmpeg & poppler-utils wrapped
```

## Keybindings

| Key | Action |
| --- | --- |
| `j` / `k` / `Up` / `Down` | Move cursor |
| `h` / `l` / `Left` / `Right` | Parent directory / enter directory (directories only) |
| `Enter` | Enter directory or open file (`$VISUAL`/`$EDITOR`/`nvim`/`vim`/`vi` for text, `xdg-open`/`open` for media) |
| `g` / `G` | Jump to top / bottom |
| `Ctrl-d` / `Ctrl-u` | Half-page down / up |
| `~` | Jump to `$HOME` |
| `/` / `Esc` | Live filter current directory / clear filter |
| `Ctrl-f` | Recursive fuzzy file finder |
| `J` / `K` / `PgDn` / `PgUp` | Scroll text / archive / PDF preview |
| Mouse wheel | Over the preview: scroll it. Over the list: move through the files |
| `P` | Play / pause inline video preview |
| `.` | Toggle hidden files |
| `s` | Cycle sort mode (`name`, `size`, `mtime`, `ext`) |
| `S` | Connect / disconnect SSH remote host (`~/.ssh/config` picker or `user@host:/path`) |
| `Space` / `v` | Toggle mark / clear marks |
| `y` / `x` / `p` | Copy (yank) / cut / paste |
| `Y` | Copy selected or marked path(s) to system clipboard (or OSC 52) |
| `Ctrl-y` | Copy image (`image/png`) or file(s) (`text/uri-list`) to OS clipboard |
| `Ctrl-g` | Open built-in themed Wayland drag-out popup (`fex --drag`, `app_id = "fex-drag"`) |
| *Drop files* | Drop files onto the terminal window to Copy, Move, Symlink, Go to location, Open, or Yank |
| `r` | Rename selected item (or bulk rename in `$EDITOR` when 2+ items are marked) |
| `a` / `A` | Create new file / directory |
| `d` / `Delete` | Move to Trash (or press `P` in modal for permanent delete) |
| `D` | Calculate full uncapped recursive directory sizes |
| `$` | Drop into `$SHELL` subshell in current directory (`FEX_LEVEL=1`) |
| `R` / `Ctrl-r` | Reload directory |
| `?` / `q` | Toggle help / quit |

## Transfer safety

- Use `Ctrl-p` to open rsync options after copying or cutting. Direct rsync cuts remove only files rsync confirms were transferred. Empty source directories and excluded files stay in place. Filtered transfers between two different SSH hosts keep all originals because the transfer runs in two stages.
- SFTP downloads reject invalid UTF-8 names, duplicate entries, and symlinks with absolute paths or parent components. If a file changes size during download, refresh the listing before retrying.
- The built-in editor preserves existing Unix read, write, and execute permissions on save. Saving requires permission to create a temporary file in the destination directory.
- Cached media previews need a writable `$XDG_CACHE_HOME` or `~/.cache`.

## Lua Configuration & Plugins

Create `~/.config/fex/init.lua` (see [examples/init.lua](examples/init.lua) for a full template):

```lua
local fex = require("fex")

-- Settings (omitted keys keep defaults / env / CLI flags)
fex.show_hidden = false
fex.sort = "name"
fex.dir_size = "auto"      -- "auto" | "on_demand" | "off"
fex.trash = true
fex.pane_ratio = 45
fex.mouse = true           -- wheel scrolls the list or preview; false keeps the terminal's own text selection (read at startup)

fex.preview = {
  max_lines = 300,
  syntax_theme = "base16-ocean.dark",
}

fex.theme = {
  dir = "#89b4fa",
  border = "#505f73",
}

-- Layout, borders, icons & custom bars (hot-reloaded live on save)
fex.ui = {
  panes = { "parent", "list", "preview" }, -- default: { "list", "preview" }
  pane_ratios = { 20, 35, 45 },
  pane_gap = 1,
  padding = { x = 0, y = 0 },
  borders = "sides",                       -- "rounded" | "plain" | "thick" | "double" | "sides" | "none"
  titles = false,                          -- "left" | "center" | "right" | false
  list = {
    columns = { "mark", "icon", "name", "size" }, -- also: "perms", "mtime"
    cursor = "▌ ",
  },
}
fex.header.show = false
fex.status.left = { { text = " FEX ", bg = "accent", fg = "bg", bold = true }, "cwd", "filter" }
fex.status.right = function(ctx)
  return {
    { text = " " .. ctx.index_label .. " ", bg = ctx.theme.selected_bg, fg = ctx.theme.fg },
  }
end

-- Keyed bindings & openers (idempotent: reassigning replaces)
fex.keys["f4"] = "toggle_hidden"
fex.keys["alt-p"] = function() fex.cd("~/Projects") end

if fex.has_executable("mpv") then
  fex.openers["video"] = { command = "mpv", args = { "--keep-open=yes" }, terminal = false }
end

-- Repeatable events: on.cd, on.select (side-effect), on.open, on.key (nil = carry on)
fex.on.open(function(entry)
  if entry.ext == "log" and fex.has_executable("less") then
    return { command = "less", args = { "+G" }, terminal = true }
  end
end)
```

Plugins follow the Neovim `runtimepath` layout under `~/.config/fex/` (and `/etc/xdg/fex/`):
- `plugin/**/*.lua` — auto-sourced alphabetically at startup (text source only; bytecode rejected).
- `lua/**/*.lua` — libraries for `require(...)`, never auto-run.
- `pack/<group>/start/<plugin>/` — installed plugin packages.
- `after/plugin/**/*.lua` — always sourced last for overrides.

Escape hatches: `fex --config <PATH>`, `fex --noplugin`, `fex --clean`.

## Shell `cd`-on-exit Wrapper (bash/zsh)

```bash
function fx() {
    local tmp="$(mktemp -t "fex-cwd.XXXXXX")"
    fex --cwd-file="$tmp" "$@"
    if cwd="$(cat -- "$tmp")" && [ -n "$cwd" ] && [ "$cwd" != "$PWD" ]; then
        builtin cd -- "$cwd"
    fi
    rm -f -- "$tmp"
}
```
