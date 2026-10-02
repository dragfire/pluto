local wezterm = require 'wezterm'
local mux = wezterm.mux

local root = assert(os.getenv('PLUTO_PROCESS_ROOT'), 'missing private process root')
local workspace = assert(os.getenv('PLUTO_PROCESS_WORKSPACE'), 'missing private workspace')
local snapshot_path = root .. '/snapshots/process.json'
local target_cols = tonumber(os.getenv('PLUTO_PROCESS_TARGET_COLS') or '40')
local target_rows = tonumber(os.getenv('PLUTO_PROCESS_TARGET_ROWS') or '10')
assert(target_cols and target_cols >= 2 and target_cols == math.floor(target_cols), 'invalid target columns')
assert(target_rows and target_rows >= 2 and target_rows == math.floor(target_rows), 'invalid target rows')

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
config.scrollback_lines = 4000
config.unix_domains = {
  {
    name = 'pluto-process-headless',
    socket_path = root .. '/wezterm.sock',
    skip_permissions_check = true,
  },
}

wezterm.on('mux-startup', function()
  local tab, target = mux.spawn_window {
    width = target_cols * 2 + 1,
    height = target_rows * 2 + 1,
    workspace = workspace,
    cwd = workspace,
    args = {
      '/bin/sh', '-c', 'exec "$1" "$2" "$3" 2>"$4"', 'pluto-process-launch',
      assert(os.getenv('PLUTO_PROCESS_PYTHON'), 'missing Python executable'),
      root .. '/process_supervisor.py',
      assert(os.getenv('PLUTO_PROCESS_PLUTO'), 'missing Pluto executable'),
      root .. '/pluto-launch.stderr',
    },
    set_environment_variables = {
      HOME = assert(os.getenv('PLUTO_PROCESS_HOME'), 'missing isolated HOME'),
      XDG_CONFIG_HOME = assert(os.getenv('PLUTO_PROCESS_XDG_CONFIG'), 'missing isolated XDG config'),
      XDG_DATA_HOME = assert(os.getenv('PLUTO_PROCESS_XDG_DATA'), 'missing isolated XDG data'),
      XDG_STATE_HOME = assert(os.getenv('PLUTO_PROCESS_XDG_STATE'), 'missing isolated XDG state'),
      XDG_CACHE_HOME = assert(os.getenv('PLUTO_PROCESS_XDG_CACHE'), 'missing isolated XDG cache'),
      XDG_RUNTIME_DIR = assert(os.getenv('PLUTO_PROCESS_XDG_RUNTIME'), 'missing isolated XDG runtime'),
      PATH = '/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin',
      LC_ALL = 'C.UTF-8',
      LANG = 'C.UTF-8',
      TERM = 'xterm-256color',
      PLUTO_PROCESS_STATUS = root .. '/process-status.json',
      PLUTO_PROCESS_EXIT_RELEASE = root .. '/exit-release',
      PLUTO_PROCESS_RESUME_LATEST = assert(os.getenv('PLUTO_PROCESS_RESUME_LATEST'), 'missing resume selector'),
      PROCESS_FIXTURE_API_KEY = 'synthetic-process-fixture-key',
    },
  }
  local right = target:split {
    direction = 'Right',
    size = target_cols,
    args = { '/bin/sleep', '600' },
  }
  local bottom = target:split {
    direction = 'Bottom',
    size = target_rows,
    args = { '/bin/sleep', '600' },
  }

  local ids = {
    workspace = workspace,
    tab_id = tab:tab_id(),
    target_pane_id = target:pane_id(),
    right_pane_id = right:pane_id(),
    bottom_pane_id = bottom:pane_id(),
  }
  write_atomic(root .. '/mux-startup.marker', 'mux-startup executed\n')
  write_atomic(root .. '/pane-ids.json', wezterm.json_encode(ids))

  local generation = 0
  local function capture()
    generation = generation + 1
    local dimensions = target:get_dimensions()
    local cursor = target:get_cursor_position()
    local snapshot = {
      generation = generation,
      workspace = workspace,
      pane_id = target:pane_id(),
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
  capture()
end)

return config
