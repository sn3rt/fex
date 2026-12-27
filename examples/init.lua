-- Copy to ~/.config/fex/init.lua (or pass with: fex --config ./examples/init.lua)
--
-- Registration-style config:
--   1. Assign settings onto `fex` (omitted settings keep defaults / env / CLI flags).
--   2. Register behaviour with keyed maps (`fex.keys`, `fex.openers`) or repeatable
--      event registrars (`fex.on.cd`, `fex.on.select`, `fex.on.open`, `fex.on.key`).
--   3. Return nothing — compute, branch, and probe the host freely.

local fex = require("fex")

-- Settings (Rule 1: assign; nested data stays nested)
fex.show_hidden = false
fex.sort = "name"          -- "name" | "size" | "mtime" | "ext"
fex.dir_size = "auto"      -- "auto" (capped background scan) | "on_demand" (press D) | "off"
fex.trash = true           -- true: d moves to Trash ([P] permanent); false: d deletes permanently
fex.drop_action = "ask"    -- "ask" (Copy/Move/Jump modal) | "copy" | "move"
-- fex.drag_cmd = { command = "ripdrag", args = { "-a", "-x" } }  -- optional override (Wayland uses built-in themed fex --drag)
fex.pane_ratio = 45        -- left pane percentage (15..85)
fex.mouse = true           -- wheel scrolls whichever pane it is over (false: terminal selects text)

if fex.has_executable("nvim") then
  fex.editor = "nvim"
end

fex.preview = {
  max_lines = 300,
  max_bytes = 262144,
  debounce_ms = 35,
  syntax_theme = "base16-ocean.dark",
  video_autoplay = true,
  video_fps = 15,
  video_max_width = 1280,
}

-- Project / Edit Mode (Ctrl-e to toggle, Enter on text files opens built-in modal editor)
fex.project = {
  sidebar = "left",          -- "left" | "right"
  sidebar_ratio = 25,        -- sidebar width percentage (15..50)
  show_sidebar = true,       -- toggle in-session with Ctrl-b
  open_on_enter = true,      -- Enter on text files opens in Project Mode's built-in editor (O opens external $EDITOR)
  line_numbers = "relative", -- "relative" | "absolute" | "off"
  tab_width = 4,
  expand_tabs = true,
}

-- Remote SSH / SFTP browsing (zero remote install required; uses system OpenSSH)
fex.ssh = {
  hosts = {},                           -- extra hosts beyond ~/.ssh/config
  max_preview_bytes = 20 * 1024 * 1024, -- 20 MiB cap for media/archive download previews
  video_autoplay = false,               -- press P on a remote video to stream live over SSH
  edit_mode = "local",                  -- "local" (download -> local $EDITOR -> auto-upload) or "remote"
  control_persist = 60,                 -- seconds OpenSSH ControlMaster stays warm
}

-- Theme colors (hot-reloaded automatically when init.lua or lua/palette.lua changes!)
-- Optional: load a generated palette from ~/.config/fex/lua/palette.lua:
--   local ok, p = pcall(require, "palette")
fex.theme = {
  bg = "none",               -- "none" for terminal default, or "#rrggbb"
  fg = "#cdd6f4",
  muted = "#6c7086",
  accent = "#89dceb",
  border = "#505f73",
  header_bg = "#181c24",
  modal_bg = "#16181e",
  selected_bg = "#2a3444",
  dir = "#89b4fa",
  symlink = "#89dceb",
  image = "#cba6f7",
  video = "#f5c2e7",
  audio = "#94e2d5",
  archive = "#f9e2af",
  pdf = "#f38ba8",
  executable = "#a6e3a1",
  error = "#f38ba8",
  success = "#a6e3a1",
  warning = "#f9e2af",
}

-- Layout, borders, icons, list columns & bars (all hot-reloaded live on save!)
-- Anything you omit keeps fex's default 2-pane rounded layout.
fex.ui = {
  panes = { "list", "preview" },                 -- or { "parent", "list", "preview" }, { "preview", "list" }, { "list" }
  -- pane_ratios = { 20, 35, 45 },               -- matches panes count; 2-pane also honors fex.pane_ratio
  pane_gap = 0,                                  -- horizontal gap between panes (cells)
  padding = { x = 0, y = 0 },                    -- outer TUI margin
  borders = "rounded",                           -- "rounded" | "plain" | "thick" | "double" | "sides" | "none"
  -- modal_borders = "rounded",                  -- defaults to borders ("rounded" when borders is "none"/"sides")
  titles = "left",                               -- "left" | "center" | "right" | false
  list = {
    columns = { "mark", "icon", "name", "size" }, -- also supports "perms", "mtime"
    cursor = "",                                 -- e.g. "▌ " for a selection bar
    show_symlink_target = true,
  },
  -- icons = {                                   -- swap in Nerd Font or minimal icons
  --   dir = "󰉋 ", image = "󰈟 ", video = "󰕧 ", audio = "󰈣 ",
  --   archive = "󰀼 ", pdf = "󰈦 ", executable = "󰆍 ", symlink = "󰌷 ",
  --   binary = "󰈔 ", file = "󰈙 ",
  -- },
}

-- Header & status bars: hide/move/stack bars, use built-in widget names, styled pills,
-- or a krax-style `function(ctx)` returning `{ { text = ..., fg = ..., bg = ..., bold = true }, ... }`.
-- Built-in widgets: "cwd", "cwd_full", "filter", "clipboard", "hidden", "sort", "status",
--   "perms", "size", "mtime", "marked", "index", "count", "hints", "name", "kind", "symlink", "space"
-- fex.header.show = false
-- fex.status.position = "bottom"
-- fex.status.style = { bg = "header_bg", fg = "fg" }
-- fex.status.separator = " "
-- fex.status.left = {
--   { text = " FEX ", bg = "accent", fg = "bg", bold = true },
--   "cwd",
--   "filter",
-- }
-- fex.status.right = function(ctx)
--   return {
--     { text = " " .. (ctx.selected and ctx.selected.perms or "") .. " ", fg = ctx.theme.muted },
--     { text = " " .. ctx.index_label .. " ", bg = ctx.theme.selected_bg, fg = ctx.theme.fg, bold = true },
--   }
-- end

-- Keyed bindings (Rule 2: idempotent map; later assignment replaces earlier)
-- Built-in action names include: "toggle_hidden", "cycle_sort", "filter", "fuzzy_find",
-- "copy_path", "subshell", "calc_dir_sizes", "enter", "open", "parent", "refresh", "help", "quit"
fex.keys["f4"] = "toggle_hidden"
fex.keys["ctrl-h"] = "toggle_hidden"
fex.keys["alt-p"] = function()
  fex.cd("~/Projects")
end

-- Keyed openers by extension or kind, degrading to what is installed (Rule 3)
if fex.has_executable("mpv") then
  fex.openers["video"] = { command = "mpv", args = { "--keep-open=yes" }, terminal = false }
end

if fex.has_executable("imv") then
  fex.openers["image"] = "imv"
end

if fex.has_executable("zathura") then
  fex.openers["pdf"] = "zathura"
end

-- Repeatable event handlers (Rule 2 & Rule 5)
-- Pure side-effect events: return value ignored.
fex.on.cd(function(ev)
  -- Uncomment to show directory changes in the status bar:
  -- fex.notify("Entered " .. ev.cwd)
  local _ = ev
end)

-- Mode change hook (fires on Explorer <-> Project transitions and editor mode changes).
-- Outside a multiplexer, `ev.in_multiplexer` is false and nothing happens unless you add logic.
fex.on.mode_change(function(ev)
  local _ = ev
end)

-- Interceptor events: return nil to carry on, or a table to override.
fex.on.open(function(entry)
  if entry.ext == "log" and fex.has_executable("less") then
    return { command = "less", args = { "+G" }, terminal = true }
  end
  -- nil => fall through to fex.openers / default opener
end)

-- Plugins live under:
--   ~/.config/fex/plugin/*.lua           (auto-run, alphabetically)
--   ~/.config/fex/lua/*.lua              (libraries for require(), never auto-run)
--   ~/.config/fex/pack/*/start/*/plugin/ (installed plugin packages)
--   ~/.config/fex/after/plugin/*.lua     (always runs last for overrides)
