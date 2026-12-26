-- L2 conformance driver for the Neovim client (`editors/EDITOR-API.md`
-- section 5.1):
--
--   nvim --headless --clean -l editors/nvim/test/harness.lua
--
-- It loads the real client package from this checkout into a clean Neovim
-- and answers newline-delimited JSON commands on stdin, one JSON reply per
-- line on stdout (`{"harness":"nvim","ok":...}`), the vocabulary of
-- `tests/cross_editor_simworld.rs` extended with `caret`, `save`,
-- `queue_view`, `state`, `persist`, `disk_change`, `command`, `lines`,
-- `register`, `ui_answers`, `ui_prompts`, `queue_tree_shown`,
-- `visual_marks` and `lsp_log`. The
-- runner (`tests/editor_conformance.rs`, `l2_nvim::*`) drives it against
-- the real bridge and controller. Every edit goes through the Neovim API,
-- every delivery through Neovim's own LSP client, and the event loop runs
-- only inside `vim.wait`, as it would between keystrokes.
--
-- Offsets are code points of the buffer text, which is its lines joined with
-- "\n" plus a final "\n" when the buffer ends in one.

local source = debug.getinfo(1, 'S').source:sub(2)
local plugin_root = vim.fs.dirname(vim.fs.dirname(vim.fs.normalize(vim.fn.fnamemodify(source, ':p'))))

local stdout = io.stdout
local messages = {}
local commands_done = {}
local queue_views = {}

local function log(line)
  io.stderr:write('[nvim-harness] ' .. line .. '\n')
end

-- Messages are recorded and logged, never written to stdout, which carries
-- only replies.
vim.notify = function(message, level)
  messages[#messages + 1] = { message = tostring(message), level = level or vim.log.levels.INFO }
  log(tostring(message))
end
-- Neovim 0.11 writes `window/showMessage` with `nvim_out_write`
-- (`LSP[client][Info] ...`) and never calls `vim.notify`. Record the
-- message text either way. The client displays that text for Tree Status.
vim.lsp.handlers['window/showMessage'] = function(_, result)
  local message = type(result) == 'table' and result.message or ''
  local level = vim.log.levels.INFO
  local kinds = vim.lsp.protocol.MessageType
  if type(result) == 'table' and result.type == kinds.Error then
    level = vim.log.levels.ERROR
  elseif type(result) == 'table' and result.type == kinds.Warning then
    level = vim.log.levels.WARN
  end
  vim.notify(message, level)
end
_G.print = function(...)
  local parts = {}
  for index = 1, select('#', ...) do
    parts[#parts + 1] = tostring(select(index, ...))
  end
  vim.notify(table.concat(parts, ' '))
end

-- `AGENT_DOC_NVIM_LSP_LOG=debug` logs every LSP frame to
-- `$XDG_STATE_HOME/nvim/lsp.log`, which the runner prints when it drops
-- the editor.
if vim.env.AGENT_DOC_NVIM_LSP_LOG then
  vim.lsp.log.set_level(vim.env.AGENT_DOC_NVIM_LSP_LOG)
else
  -- The bridge's stderr is what proves a peer-replica pull. `log.error`
  -- records it only while the level is at least this high.
  vim.lsp.log.set_level(vim.log.levels.WARN)
end

vim.opt.runtimepath:prepend(plugin_root)
vim.o.swapfile = false
vim.o.shada = ''
vim.cmd('runtime! plugin/agent-doc.lua')
local agent_doc = require('agent-doc')

-- `vim.ui.select` and `vim.ui.input` answer from a queue the runner fills
-- (`ui_answers`), as the operator would pick or type, and record what each
-- one asked (`ui_prompts`). An answer is `{ select = <label> }`,
-- `{ input = <text> }`, `{ input_default = true }` (accept the offered
-- text) or `{ cancel = true }`; an empty queue cancels.
local ui_answers, ui_prompts = {}, {}
vim.ui.select = function(items, opts, on_choice)
  opts = opts or {}
  local format = opts.format_item or tostring
  local labels = vim.tbl_map(format, items)
  ui_prompts[#ui_prompts + 1] = { kind = 'select', prompt = opts.prompt, items = labels }
  local answer = table.remove(ui_answers, 1) or { cancel = true }
  for index, label in ipairs(labels) do
    if answer.select == label then
      return on_choice(items[index], index)
    end
  end
  on_choice(nil, nil)
end
vim.ui.input = function(opts, on_confirm)
  opts = opts or {}
  ui_prompts[#ui_prompts + 1] = { kind = 'input', prompt = opts.prompt, default = opts.default }
  local answer = table.remove(ui_answers, 1) or { cancel = true }
  if answer.input_default then
    return on_confirm(opts.default)
  end
  on_confirm(type(answer.input) == 'string' and answer.input or nil)
end

vim.api.nvim_create_autocmd('User', {
  pattern = 'AgentDocCommand',
  callback = function(event)
    commands_done[#commands_done + 1] = event.data
  end,
})
vim.api.nvim_create_autocmd('User', {
  pattern = 'AgentDocQueue',
  callback = function(event)
    queue_views[#queue_views + 1] = event.data
  end,
})

-- ---------------------------------------------------------------------------
-- Buffers, text and offsets.
-- ---------------------------------------------------------------------------

local function buffer(path)
  local bufnr = vim.fn.bufnr(vim.fs.normalize(path))
  assert(bufnr > 0, 'no buffer for ' .. path)
  return bufnr
end

local function text_of(bufnr)
  local lines = vim.api.nvim_buf_get_lines(bufnr, 0, -1, false)
  local eol = vim.bo[bufnr].eol and not (#lines == 1 and lines[1] == '')
  return table.concat(lines, '\n') .. (eol and '\n' or '')
end

-- (row, byte column) of a code-point offset, both 0-based.
local function position_of(bufnr, offset)
  local lines = vim.api.nvim_buf_get_lines(bufnr, 0, -1, false)
  local left = offset
  for row, line in ipairs(lines) do
    local chars = vim.fn.strchars(line)
    if left <= chars then
      return row - 1, vim.fn.byteidxcomp(line, left)
    end
    left = left - chars - 1
  end
  error(('offset %d is past the end of the buffer'):format(offset))
end

local function offset_of(bufnr, row, col)
  local lines = vim.api.nvim_buf_get_lines(bufnr, 0, row + 1, false)
  local offset = 0
  for index = 1, row do
    offset = offset + vim.fn.strchars(lines[index]) + 1
  end
  return offset + vim.fn.strchars(lines[row + 1]:sub(1, col))
end

local function window_of(bufnr)
  local winid = vim.fn.bufwinid(bufnr)
  assert(winid ~= -1, 'buffer ' .. bufnr .. ' is not shown in a window')
  return winid
end

local function view()
  local winid = vim.api.nvim_get_current_win()
  local bufnr = vim.api.nvim_get_current_buf()
  local cursor = vim.api.nvim_win_get_cursor(winid)
  local shown = {}
  for _, window in ipairs(vim.api.nvim_tabpage_list_wins(0)) do
    shown[#shown + 1] = vim.api.nvim_buf_get_name(vim.api.nvim_win_get_buf(window))
  end
  return {
    shown = shown,
    window = winid,
    windows = #vim.api.nvim_tabpage_list_wins(0),
    tabpages = #vim.api.nvim_list_tabpages(),
    buffer = vim.api.nvim_buf_get_name(bufnr),
    topline = vim.fn.line('w0', winid),
    cursor = { cursor[1], cursor[2] },
    mode = vim.api.nvim_get_mode().mode,
  }
end

local function wait_until(timeout_ms, predicate)
  return vim.wait(timeout_ms or 30000, predicate, 20)
end

-- ---------------------------------------------------------------------------
-- Commands.
-- ---------------------------------------------------------------------------

local handlers = {}

-- Open a file in the current window, as `:edit` does.
function handlers.open(command)
  vim.cmd.edit(vim.fn.fnameescape(command.path))
  local bufnr = vim.api.nvim_get_current_buf()
  return { buffer = bufnr, filetype = vim.bo[bufnr].filetype, text = text_of(bufnr) }
end

-- Wait until the bridge client is attached to the buffer and initialized.
function handlers.attached(command)
  local bufnr = buffer(command.path)
  local client
  wait_until(command.timeout_ms, function()
    client = agent_doc.client(bufnr)
    return client ~= nil and client.initialized == true
  end)
  if not client then
    return { attached = false }
  end
  return {
    attached = client.initialized == true,
    name = client.name,
    offset_encoding = client.offset_encoding,
    server_info = client.server_info,
  }
end

-- Stop the buffer's bridge client and wait for it to exit, as a client
-- reload (`:lsp restart`, a plugin update) does; the buffer stays open.
function handlers.detach(command)
  local bufnr = buffer(command.path)
  local client = agent_doc.client(bufnr)
  if client then
    client:stop()
  end
  local stopped = wait_until(command.timeout_ms, function()
    return (client == nil or client:is_stopped()) and agent_doc.client(bufnr) == nil
  end)
  return { stopped = stopped }
end

-- Start the bridge client for the buffer again, as the reloaded client does.
function handlers.reattach(command)
  local bufnr = buffer(command.path)
  agent_doc.attach(bufnr)
  return handlers.attached(command)
end

function handlers.text(command)
  local bufnr = buffer(command.path)
  return { text = text_of(bufnr), modified = vim.bo[bufnr].modified }
end

-- Wait until the buffer shows `text`.
function handlers.wait_text(command)
  local bufnr = buffer(command.path)
  local matched = wait_until(command.timeout_ms, function()
    return text_of(bufnr) == command.text
  end)
  return { matched = matched, text = text_of(bufnr) }
end

-- The code-point offset of the first `needle` in the buffer text.
local function find(bufnr, needle)
  local text = text_of(bufnr)
  local byte = text:find(needle, 1, true)
  assert(byte, ('%q is not in %q'):format(needle, text))
  return vim.fn.strchars(text:sub(1, byte - 1))
end

local function splice(bufnr, start, stop, insert)
  -- The final newline of a buffer is implicit ('eol'), so no position lies
  -- after it. An edit there moves before it: inserting "x\n" after the final
  -- newline is inserting "\nx" before it, and deleting "x\n" up to the end is
  -- deleting the "\nx" before it.
  local text = text_of(bufnr)
  local total = vim.fn.strchars(text)
  if vim.bo[bufnr].eol and total > 0 and stop == total and text:sub(-1) == '\n' then
    if start == total and insert:sub(-1) == '\n' then
      start, stop, insert = total - 1, total - 1, '\n' .. insert:sub(1, -2)
    elseif start < total and start > 0 and vim.fn.strcharpart(text, start - 1, 1) == '\n' and insert == '' then
      start, stop = start - 1, stop - 1
    end
  end
  local start_row, start_col = position_of(bufnr, start)
  local end_row, end_col = position_of(bufnr, stop)
  vim.api.nvim_buf_set_text(bufnr, start_row, start_col, end_row, end_col, vim.split(insert, '\n', { plain = true }))
  return { text = text_of(bufnr) }
end

-- Type: replace code points `start..end` with `insert` through the API, as
-- one change.
function handlers.edit(command)
  return splice(buffer(command.path), command.start, command['end'], command.insert)
end

-- Type `insert` before (or, with `after`, right after) the first `anchor`,
-- located in the buffer as it is now.
function handlers.type(command)
  local bufnr = buffer(command.path)
  local at = find(bufnr, command.anchor)
  if command.after then
    at = at + vim.fn.strchars(command.anchor)
  end
  return splice(bufnr, at, at, command.insert)
end

-- Delete the first `needle`.
function handlers.delete(command)
  local bufnr = buffer(command.path)
  local at = find(bufnr, command.needle)
  return splice(bufnr, at, at + vim.fn.strchars(command.needle), '')
end

-- Move the caret of the window showing the buffer to a code-point offset,
-- or (without `offset`) read it. A script run with `-l` has no main loop,
-- which is what fires `CursorMoved` after a keystroke moves the cursor, so
-- the driver fires it for the moved window as that loop would.
function handlers.caret(command)
  local bufnr = buffer(command.path)
  local winid = window_of(bufnr)
  if command.offset and command.offset ~= vim.NIL then
    local row, col = position_of(bufnr, command.offset)
    vim.api.nvim_win_set_cursor(winid, { row + 1, col })
    vim.api.nvim_win_call(winid, function()
      vim.api.nvim_exec_autocmds('CursorMoved', { buffer = bufnr, modeline = false })
    end)
  end
  local cursor = vim.api.nvim_win_get_cursor(winid)
  return { offset = offset_of(bufnr, cursor[1] - 1, cursor[2]) }
end

-- `:write` the buffer (`:write!` with `force`, which answers Neovim's
-- "changed since reading it" prompt for a file another program rewrote).
function handlers.save(command)
  local bufnr = buffer(command.path)
  vim.api.nvim_buf_call(bufnr, function()
    vim.cmd(command.force and 'silent write!' or 'silent write')
  end)
  return { modified = vim.bo[bufnr].modified }
end

-- Another program has rewritten the file: let Neovim notice, as
-- `FocusGained` or a shell command would (`:checktime`). With `choice`, the
-- operator answers Neovim's own conflict prompt (`FileChangedShell`): `''`
-- keeps the buffer (W12's "OK"), `'reload'` loads the file. Without it,
-- Neovim's default flow runs ('autoread' reloads an unmodified buffer).
function handlers.disk_change(command)
  local bufnr = buffer(command.path)
  local reason = vim.NIL
  local group = vim.api.nvim_create_augroup('agent_doc_harness_disk_change', { clear = true })
  if command.choice ~= nil and command.choice ~= vim.NIL then
    vim.api.nvim_create_autocmd('FileChangedShell', {
      group = group,
      buffer = bufnr,
      callback = function()
        reason = vim.v.fcs_reason
        vim.v.fcs_choice = command.choice
      end,
    })
  end
  vim.cmd('checktime ' .. bufnr)
  vim.api.nvim_del_augroup_by_id(group)
  return { reason = reason, text = text_of(bufnr), modified = vim.bo[bufnr].modified }
end

-- Run an Ex command (an agent-doc user command, `:vsplit`, ...). With
-- `await`, wait for that many more `User AgentDocCommand` events and return
-- them.
function handlers.command(command)
  local before = #commands_done
  vim.cmd(command.ex)
  local await = command.await or 0
  local done = wait_until(command.timeout_ms, function()
    return #commands_done >= before + await
  end)
  return { done = done, events = vim.list_slice(commands_done, before + 1), view = view() }
end

function handlers.view()
  return { view = view() }
end

-- The lines and name of a buffer by number (a scratch split the client
-- showed).
function handlers.lines(command)
  return {
    lines = vim.api.nvim_buf_get_lines(command.buf, 0, -1, false),
    name = vim.api.nvim_buf_get_name(command.buf),
  }
end

-- The contents of a register.
function handlers.register(command)
  return { text = vim.fn.getreg(command.name or '"') }
end

-- `:AgentDocQueue` in the window showing the buffer: wait for the client to
-- show the bridge's view, return the scratch split's lines and the view,
-- then close the split.
function handlers.queue_view(command)
  local bufnr = buffer(command.path)
  local before = #queue_views
  local width = vim.api.nvim_win_get_width(window_of(bufnr))
  vim.api.nvim_win_call(window_of(bufnr), function()
    vim.cmd('AgentDocQueue')
  end)
  local done = wait_until(command.timeout_ms, function()
    return #queue_views > before
  end)
  local shown = queue_views[before + 1]
  if not done or shown.error then
    return { shown = false, error = shown and shown.error or 'timed out' }
  end
  if command.lens then
    for _, label in ipairs(command.lens) do
      local count = #queue_views
      ui_answers[#ui_answers + 1] = { select = label }
      agent_doc.pick_queue_lens(shown.buf)
      assert(wait_until(command.timeout_ms, function()
        return #queue_views > count
      end), 'queue lens did not refresh: ' .. label)
      shown = queue_views[count + 1]
      assert(not shown.error, shown.error)
    end
  end
  local lines = vim.api.nvim_buf_get_lines(shown.buf, 0, -1, false)
  local winid = vim.fn.bufwinid(shown.buf)
  if winid ~= -1 then
    vim.api.nvim_win_close(winid, true)
  end
  local followed_after_close
  if command.check_hidden_follow then
    local count = #queue_views
    vim.api.nvim_buf_call(bufnr, function()
      vim.api.nvim_buf_set_lines(bufnr, -1, -1, false, { 'An edit after the view closed.' })
      vim.cmd('doautocmd TextChanged')
    end)
    followed_after_close = vim.wait(500, function()
      return #queue_views > count or vim.fn.bufwinid(shown.buf) ~= -1
    end, 20)
  end
  return {
    shown = true, lines = lines, view = shown.view, width = width,
    followed_after_close = followed_after_close,
  }
end

-- Wait until `b:agent_doc_state` (from `agent-doc/documentState`) names
-- `attachment` and, when given, `delivery`.
function handlers.state(command)
  local bufnr = buffer(command.path)
  local function current()
    return vim.b[bufnr].agent_doc_state
  end
  local matched = wait_until(command.timeout_ms, function()
    local state = current()
    return type(state) == 'table'
      and state.attachment == command.attachment
      and (command.delivery == nil or command.delivery == vim.NIL or state.delivery == command.delivery)
  end)
  return { matched = matched, state = current() or vim.NIL, statusline = agent_doc.statusline(bufnr) }
end

-- Answer an `agent-doc/persistCurrent` the way the client answers the
-- bridge's, for the buffer as it is now, naming `content_hash` and
-- `content_len` (default: the buffer's own); report the outcome and whether
-- the buffer is still modified.
function handlers.persist(command)
  local bufnr = buffer(command.path)
  local text = vim.lsp._buf_get_full_text(bufnr)
  local answer = agent_doc.persist_current({
    textDocument = { uri = vim.uri_from_bufnr(bufnr), version = vim.lsp.util.buf_versions[bufnr] },
    expectedContentHash = command.content_hash or vim.fn.sha256(text),
    expectedContentLength = command.content_len or #text,
  })
  return { answer = answer, modified = vim.bo[bufnr].modified }
end

function handlers.messages()
  return { messages = messages }
end

-- Queue the answers the next `vim.ui.select` / `vim.ui.input` calls get.
function handlers.ui_answers(command)
  vim.list_extend(ui_answers, command.answers or {})
  return { queued = #ui_answers }
end

-- What `vim.ui.select` and `vim.ui.input` asked since the last call.
function handlers.ui_prompts()
  local asked = ui_prompts
  ui_prompts = {}
  return { prompts = asked }
end

-- Capture the queue tree's source text, inlay hints, and folds in one editor
-- reply. Wait for the requested number of hints and hidden lines and, if
-- specified, the glyph of the last row.
function handlers.queue_tree_shown(command)
  local bufnr = buffer(command.path)
  local winid = window_of(bufnr)
  local function hints()
    local shown = {}
    if vim.lsp.inlay_hint.is_enabled({ bufnr = bufnr }) then
      for _, item in ipairs(vim.lsp.inlay_hint.get({ bufnr = bufnr })) do
        local hint = item.inlay_hint
        shown[#shown + 1] = {
          line = hint.position.line,
          label = type(hint.label) == 'string' and hint.label or vim.NIL,
          tooltip = type(hint.tooltip) == 'string' and hint.tooltip or vim.NIL,
        }
      end
    end
    table.sort(shown, function(a, b)
      return a.line < b.line
    end)
    return shown
  end
  local function folds()
    local hidden, texts = {}, {}
    vim.api.nvim_win_call(winid, function()
      for line = 1, vim.api.nvim_buf_line_count(bufnr) do
        local start = vim.fn.foldclosed(line)
        if start ~= -1 then
          hidden[#hidden + 1] = line
          if start == line then
            texts[#texts + 1] = vim.fn.foldtextresult(line)
          end
        end
      end
    end)
    return hidden, texts
  end
  local want_hints, want_hidden = command.hints or 0, command.hidden or 0
  wait_until(command.timeout_ms, function()
    local hidden = folds()
    local shown = hints()
    return #shown >= want_hints and #hidden >= want_hidden
      and (not command.last_glyph or (#shown > 0 and shown[#shown].label == command.last_glyph))
  end)
  local hidden, texts = folds()
  return {
    text = text_of(bufnr),
    inlay_enabled = vim.lsp.inlay_hint.is_enabled({ bufnr = bufnr }),
    hints = hints(),
    foldmethod = vim.wo[winid].foldmethod,
    foldexpr = vim.wo[winid].foldexpr,
    hidden = hidden,
    fold_texts = texts,
  }
end

-- Extmarks the client painted from `agent-doc/visualTokens`.
function handlers.visual_marks(command)
  local bufnr = buffer(command.path)
  local ns = vim.api.nvim_get_namespaces()['agent-doc-visual']
  local marks = {}
  if ns then
    for _, mark in ipairs(vim.api.nvim_buf_get_extmarks(bufnr, ns, 0, -1, { details = true })) do
      local details = mark[4] or {}
      local virt = details.virt_text
      local label = type(virt) == 'table' and type(virt[1]) == 'table' and virt[1][1] or nil
      marks[#marks + 1] = {
        line = mark[2],
        col = mark[3],
        end_line = details.end_row,
        hl = details.hl_group or vim.NIL,
        virt = label or vim.NIL,
      }
    end
  end
  return { marks = marks }
end

-- Whether the LSP log contains `needle`. The bridge's stderr is recorded
-- there (`vim.lsp.log`).
function handlers.lsp_log(command)
  local path = vim.lsp.log.get_filename()
  local text = ''
  if vim.uv.fs_stat(path) then
    text = table.concat(vim.fn.readfile(path), '\n')
  end
  local needle = command.needle or ''
  return {
    path = path,
    found = needle ~= '' and text:find(needle, 1, true) ~= nil,
    bytes = #text,
  }
end

-- The client's last measured-layout snapshot, or a skipped one while a
-- `:file` rename is in progress.
function handlers.last_surface()
  return { surface = agent_doc._last_surface or vim.NIL }
end

-- Ask the bridge to derive `evidence`, or the client's own snapshot.
function handlers.surface_request(command)
  local bufnr = buffer(command.path)
  local client = agent_doc.client(bufnr)
  if not client then
    return { attached = false }
  end
  local evidence = command.evidence or agent_doc._surface_snapshot()
  if not evidence then
    return { skipped = true }
  end
  local done, response = false, nil
  client:request('agent-doc/surface', evidence, function(err, result)
    response = { err = err and err.message or vim.NIL, result = result or vim.NIL }
    done = true
  end, bufnr)
  wait_until(command.timeout_ms or 5000, function()
    return done
  end)
  return response or { err = 'timed out' }
end

-- Mark the buffer as mid-`:file`, so a layout publish is skipped.
function handlers.mark_rename(command)
  local bufnr = buffer(command.path)
  vim.b[bufnr].agent_doc_rename_from = command.uri or 'file:///old'
  return { marked = true }
end

function handlers.clear_rename(command)
  local bufnr = buffer(command.path)
  vim.b[bufnr].agent_doc_rename_from = nil
  return { cleared = true }
end

-- Feed a route result through the client's finish path. A steering delivery
-- emits `User AgentDocCommand` and does not notify.
function handlers.report_outcome(command)
  local before = #messages
  agent_doc._test_finish(command.action or 'route', {
    code = command.code or 0,
    stdout = command.stdout or '',
    stderr = command.stderr or '',
    argv = command.argv or {},
    timed_out = command.timed_out == true,
  })
  local added = {}
  for index = before + 1, #messages do
    added[#added + 1] = messages[index].message
  end
  return { new_messages = added }
end

-- Send canned CLI evidence to `agent-doc/sessionCommand` and return the
-- bridge's answer plus any notice the client rendered.
function handlers.report_session(command)
  local bufnr = buffer(command.path)
  local client = agent_doc.client(bufnr)
  if not client then
    return { attached = false }
  end
  local before = #messages
  local prompts_before = #ui_prompts
  local done, response = false, nil
  client:request('agent-doc/sessionCommand', {
    command = command.cli or 'clear',
    succeeded = command.succeeded ~= false,
    force = command.force == true,
    output = command.output or '',
    relativePath = command.relative or 'doc.md',
  }, function(err, result)
    response = { err = err and err.message or vim.NIL, result = result or vim.NIL }
    done = true
  end, bufnr)
  wait_until(command.timeout_ms or 5000, function()
    return done
  end)
  local added = {}
  for index = before + 1, #messages do
    added[#added + 1] = messages[index].message
  end
  local prompts = {}
  for index = prompts_before + 1, #ui_prompts do
    prompts[#prompts + 1] = ui_prompts[index]
  end
  return { response = response or { err = 'timed out' }, new_messages = added, prompts = prompts }
end

-- Render one notice the bridge would send, without waiting for a projection.
function handlers.show_notice(command)
  local before = #messages
  local prompts_before = #ui_prompts
  agent_doc._apply_operator_notice(command.notice or {})
  local added = {}
  for index = before + 1, #messages do
    added[#added + 1] = messages[index].message
  end
  local prompts = {}
  for index = prompts_before + 1, #ui_prompts do
    prompts[#prompts + 1] = ui_prompts[index]
  end
  return { new_messages = added, prompts = prompts }
end

-- Pump the event loop.
function handlers.wait(command)
  vim.wait(command.ms or 100)
  return {}
end

-- Stop every language client and wait for it to exit.
function handlers.shutdown()
  local clients = vim.lsp.get_clients()
  for _, client in ipairs(clients) do
    client:stop()
  end
  local stopped = wait_until(10000, function()
    for _, client in ipairs(clients) do
      if not client:is_stopped() then
        return false
      end
    end
    return true
  end)
  return { stopped = stopped, exit = true }
end

-- ---------------------------------------------------------------------------
-- The NDJSON loop.
-- ---------------------------------------------------------------------------

local function reply(payload)
  payload.harness = 'nvim'
  stdout:write(vim.json.encode(payload) .. '\n')
  stdout:flush()
end

local queue, pending, closed = {}, '', false
local stdin = assert(vim.uv.new_pipe(false))
stdin:open(0)
stdin:read_start(function(err, data)
  if err or not data then
    closed = true
    return
  end
  pending = pending .. data
  while true do
    local newline = pending:find('\n', 1, true)
    if not newline then
      break
    end
    queue[#queue + 1] = pending:sub(1, newline - 1)
    pending = pending:sub(newline + 1)
  end
end)

reply({ ok = true, ready = true, version = tostring(vim.version()), pid = vim.fn.getpid(), plugin_root = plugin_root })

while true do
  vim.wait(1000, function()
    return #queue > 0 or closed
  end, 10)
  if #queue > 0 then
    local line = table.remove(queue, 1)
    if vim.trim(line) ~= '' then
      local ok, decoded = pcall(vim.json.decode, line)
      local result
      if not ok then
        result = { ok = false, error = 'invalid command: ' .. tostring(decoded) }
      else
        local handler = handlers[decoded.command]
        if not handler then
          result = { ok = false, error = 'unknown command ' .. tostring(decoded.command) }
        else
          local handled, value = xpcall(handler, debug.traceback, decoded)
          result = handled and value or { ok = false, error = value }
          if result.ok == nil then
            result.ok = true
          end
        end
      end
      result.command = ok and decoded.command or nil
      reply(result)
      if result.exit then
        break
      end
    end
  elseif closed then
    break
  end
end
stdin:close()
