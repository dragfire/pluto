local wezterm = require 'wezterm'
local mux = wezterm.mux

local root = assert(os.getenv('PLUTO_WEZTERM_ROOT'), 'missing isolated root')
local fifo_path = assert(os.getenv('PLUTO_WEZTERM_FIFO'), 'missing controlled producer FIFO')
local workspace = assert(os.getenv('PLUTO_WEZTERM_WORKSPACE'), 'missing isolated workspace')
local columns = assert(tonumber(os.getenv('PLUTO_WEZTERM_COLUMNS')), 'missing pane columns')
local rows = assert(tonumber(os.getenv('PLUTO_WEZTERM_ROWS')), 'missing pane rows')
local snapshot_path = root .. '/snapshots/snapshot.json'

local function write_atomic(path, contents)
  local temporary = path .. '.tmp'
  local file, err = io.open(temporary, 'w')
  assert(file, err)
  assert(file:write(contents))
  assert(file:flush())
  assert(file:close())
  assert(os.rename(temporary, path))
end

local config = wezterm.config_builder()
config.automatically_reload_config = false
config.scrollback_lines = 200
config.unix_domains = {
  {
    name = 'pluto-headless',
    socket_path = root .. '/wezterm.sock',
    skip_permissions_check = true,
  },
}

wezterm.on('mux-startup', function()
  local tab, pane, window = mux.spawn_window {
    width = columns,
    height = rows,
    workspace = workspace,
    args = { '/bin/cat', fifo_path },
  }
  local pane_id = pane:pane_id()
  write_atomic(root .. '/mux-startup.marker', 'mux-startup executed\n')
  write_atomic(root .. '/pane-id.txt', tostring(pane_id))

  local generation = 0
  local function capture()
    generation = generation + 1
    local dimensions = pane:get_dimensions()
    local cursor = pane:get_cursor_position()
    local snapshot = {
      generation = generation,
      workspace = workspace,
      pane_id = pane_id,
      tab_id = tab:tab_id(),
      columns = dimensions.cols,
      viewport_rows = dimensions.viewport_rows,
      scrollback_rows = dimensions.scrollback_rows,
      physical_top = dimensions.physical_top,
      scrollback_top = dimensions.scrollback_top,
      capture_top = dimensions.physical_top + dimensions.viewport_rows - dimensions.scrollback_rows,
      cursor_stable_x = cursor.x,
      cursor_stable_y = cursor.y,
      cursor_shape = tostring(cursor.shape),
      cursor_visibility = tostring(cursor.visibility),
      pane_title = pane:get_title(),
      raw_escapes = pane:get_lines_as_escapes(dimensions.scrollback_rows),
      lossy_text = pane:get_lines_as_text(dimensions.scrollback_rows),
    }
    write_atomic(snapshot_path, wezterm.json_encode(snapshot))
    wezterm.time.call_after(0.1, capture)
  end
  wezterm.time.call_after(0.1, capture)
end)

return config
