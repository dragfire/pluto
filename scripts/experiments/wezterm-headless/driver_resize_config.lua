local wezterm = require 'wezterm'
local mux = wezterm.mux

local root = assert(os.getenv('PLUTO_WEZTERM_ROOT'), 'missing isolated root')
local fifo_path = assert(os.getenv('PLUTO_WEZTERM_FIFO'), 'missing controlled producer FIFO')
local workspace = assert(os.getenv('PLUTO_WEZTERM_WORKSPACE'), 'missing isolated workspace')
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
  local tab, target = mux.spawn_window {
    width = 81,
    height = 21,
    workspace = workspace,
    args = { '/bin/cat', fifo_path },
  }
  local right = target:split {
    direction = 'Right',
    size = 40,
    args = { '/bin/sleep', '600' },
  }
  local bottom = target:split {
    direction = 'Bottom',
    size = 10,
    args = { '/bin/sleep', '600' },
  }

  local target_id = target:pane_id()
  local ids = {
    workspace = workspace,
    tab_id = tab:tab_id(),
    target_pane_id = target_id,
    right_pane_id = right:pane_id(),
    bottom_pane_id = bottom:pane_id(),
  }
  write_atomic(root .. '/mux-startup.marker', 'mux-startup executed\n')
  write_atomic(root .. '/pane-id.txt', tostring(target_id))
  write_atomic(root .. '/pane-ids.json', wezterm.json_encode(ids))

  local generation = 0
  local function capture()
    generation = generation + 1
    local dimensions = target:get_dimensions()
    local cursor = target:get_cursor_position()
    local snapshot = {
      generation = generation,
      workspace = workspace,
      pane_id = target_id,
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
      pane_title = target:get_title(),
      raw_escapes = target:get_lines_as_escapes(dimensions.scrollback_rows),
      lossy_text = target:get_lines_as_text(dimensions.scrollback_rows),
    }
    write_atomic(snapshot_path, wezterm.json_encode(snapshot))
    wezterm.time.call_after(0.1, capture)
  end
  wezterm.time.call_after(0.1, capture)
end)

return config
