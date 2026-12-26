-- agent-doc for Neovim: the bridge-tier client of `editors/EDITOR-API.md`.
--
-- The client keeps no CRDT state. It starts the agent-doc editor bridge
-- (`agent-doc editor-lsp --editor nvim`) as a supplemental language server for
-- Markdown buffers, and binds the Run, Start and Claim commands to the CLI.
-- It speaks the `agent-doc/*` extensions of EDITOR-API.md section 3: the
-- caret (`agent-doc/caret`), the queue view (`agent-doc/queueView`), saves
-- on request (`agent-doc/persistCurrent`) and the document state
-- (`agent-doc/documentState`). The binary owns every decision; this file only
-- gathers the arguments.

local M = {}

local SERVER_NAME = 'agent-doc'
local EDITOR_KIND = 'nvim'
local augroup = vim.api.nvim_create_augroup('agent_doc', { clear = true })

local defaults = {
  -- The agent-doc executable. `nil` resolves it from $PATH, then the install
  -- directories of `editors/SPEC.md` section 10.
  binary = nil,
  -- Start the bridge for Markdown buffers on `FileType markdown`.
  autostart = true,
  -- A command that reports `[progress] phase=<name>` (`AGENT_DOC_PROGRESS=1`)
  -- is killed only after this long without a new phase, or after the cap.
  progress_idle_ms = 20000,
  progress_cap_ms = 180000,
  -- Seconds `agent-doc route` waits for the session to become ready on Run.
  route_wait_for_ready = 120,
  -- The caret reaches the bridge (`agent-doc/caret`) this long after it
  -- stops moving.
  caret_debounce_ms = 150,
  -- A session buffer shows the bridge's queue tree: each row's glyph as an
  -- inlay hint, and each closed subtree folded below its row.
  inlay_hints = true,
  folding = true,
}

M.config = vim.deepcopy(defaults)

local INSTALL_DIRS = { '~/bin', '~/.local/bin', '~/.cargo/bin', '/usr/local/bin' }

--- The agent-doc executable every command and the bridge run.
function M.binary()
  if M.config.binary then
    return M.config.binary
  end
  local found = vim.fn.exepath('agent-doc')
  if found ~= '' then
    return found
  end
  for _, dir in ipairs(INSTALL_DIRS) do
    local path = vim.fs.normalize(dir) .. '/agent-doc'
    if vim.fn.executable(path) == 1 then
      return path
    end
  end
  return 'agent-doc'
end

--- The editor surface client id (`editors/SPEC.md` section 1b).
function M.client_id()
  return EDITOR_KIND .. '-pid:' .. vim.fn.getpid()
end

local function notify(message, level)
  vim.notify('agent-doc: ' .. message, level or vim.log.levels.INFO)
end

-- ---------------------------------------------------------------------------
-- Documents and project roots.
-- ---------------------------------------------------------------------------

--- The non-empty plain value of a top-level `key:` of a buffer's
--- frontmatter, or nil.
function M.frontmatter_field(bufnr, key)
  local count = vim.api.nvim_buf_line_count(bufnr)
  local lines = vim.api.nvim_buf_get_lines(bufnr, 0, math.min(count, 200), false)
  if lines[1] ~= '---' then
    return nil
  end
  local pattern = '^' .. vim.pesc(key) .. ':%s*(.-)%s*$'
  for index = 2, #lines do
    local line = lines[index]
    if line == '---' or line == '...' then
      return nil
    end
    local value = line:match(pattern)
    if value then
      value = value:gsub('^"(.*)"$', '%1'):gsub("^'(.*)'$", '%1')
      if value ~= '' then
        return value
      end
      return nil
    end
  end
  return nil
end

--- The non-empty `agent_doc_session` of a buffer's frontmatter, or nil.
function M.session_id(bufnr)
  return M.frontmatter_field(bufnr, 'agent_doc_session')
end

local function is_within(path, dir)
  return path == dir or vim.startswith(path, dir:gsub('/$', '') .. '/')
end

--- The project root of a file, as the binary resolves it: the nearest
--- `.agent-doc` ancestor inside the git toplevel, else the git toplevel, else
--- the file's directory. The second result says whether a `.agent-doc`
--- directory decided it.
function M.project_root(path)
  local dir = vim.fs.dirname(path)
  local git = vim.fs.root(dir, '.git')
  local marked = vim.fs.root(dir, '.agent-doc')
  if marked and (not git or is_within(marked, git)) then
    return marked, true
  end
  return git or dir, false
end

local function relative_path(root, path)
  if is_within(path, root) and path ~= root then
    return path:sub(#root:gsub('/$', '') + 2)
  end
  return path
end

local function buffer_path(bufnr)
  if vim.bo[bufnr].buftype ~= '' then
    return nil
  end
  local name = vim.api.nvim_buf_get_name(bufnr)
  if name == '' then
    return nil
  end
  return vim.fs.normalize(vim.fn.fnamemodify(name, ':p'))
end

-- The file's modification time and size, as Neovim last read or wrote it
-- (`b:agent_doc_disk_stamp`) or as it is now.
local function disk_stamp(path)
  local stat = path and vim.uv.fs_stat(path)
  return stat and { stat.mtime.sec, stat.mtime.nsec, stat.size } or nil
end

-- ---------------------------------------------------------------------------
-- The bridge.
-- ---------------------------------------------------------------------------

-- An insert after the final newline (a range starting on the line past the
-- last one) is moved before that newline. Neovim appends such an edit as
-- whole lines: 0.12 trims the blank line its trailing newline leaves in a
-- second change, which the bridge judges by the `didChange` result and so
-- reads as the echo, but 0.11 keeps it, so the buffer would not show the
-- delivered text at all. Inserting "x\n" after the final newline is
-- inserting "\nx" before it, one change either way.
local function place_end_insert(bufnr, edit)
  local count = vim.api.nvim_buf_line_count(bufnr)
  local range, text = edit.range, edit.newText
  if
    range.start.line >= count
    and range['end'].line >= count
    and vim.bo[bufnr].eol
    and type(text) == 'string'
    and text:sub(-1) == '\n'
  then
    local last = vim.api.nvim_buf_get_lines(bufnr, count - 1, count, true)[1]
    local at = { line = count - 1, character = #last }
    edit.range = { start = at, ['end'] = vim.deepcopy(at) }
    edit.newText = '\n' .. text:sub(1, -2)
  end
end

local function place_end_inserts(edit, encoding)
  if encoding ~= 'utf-8' then
    return
  end
  local function each(uri, edits)
    local bufnr = vim.uri_to_bufnr(uri)
    if vim.api.nvim_buf_is_loaded(bufnr) then
      for _, text_edit in ipairs(edits or {}) do
        if text_edit.range then
          place_end_insert(bufnr, text_edit)
        end
      end
    end
  end
  for _, change in ipairs(type(edit.documentChanges) == 'table' and edit.documentChanges or {}) do
    if change.textDocument and change.edits then
      each(change.textDocument.uri, change.edits)
    end
  end
  for uri, edits in pairs(type(edit.changes) == 'table' and edit.changes or {}) do
    each(uri, edits)
  end
end

-- `workspace/applyEdit`, refusing a versioned edit the buffer has moved past.
-- Neovim's own handler prints and skips such an edit but still answers
-- `applied: true`, so the bridge would wait for an echo that never comes. The
-- version is the buffer's changedtick, which advances before the pending
-- `didChange` is sent, so an edit made against text the bridge has not seen
-- yet is refused too, and the bridge projects it again from the buffer the
-- editor now shows (EDITOR-API.md section 3.2).
local function apply_edit(err, params, ctx)
  local changes = params and params.edit and params.edit.documentChanges
  for _, change in ipairs(type(changes) == 'table' and changes or {}) do
    local document = change.textDocument
    if document and document.version ~= nil and document.version ~= vim.NIL then
      local bufnr = vim.uri_to_bufnr(document.uri)
      local current = vim.lsp.util.buf_versions[bufnr]
      if current ~= document.version then
        return {
          applied = false,
          failureReason = ('the buffer is at version %d, not %d'):format(current, document.version),
        }
      end
    end
  end
  local client = vim.lsp.get_client_by_id(ctx.client_id)
  if not (params and params.edit and client) then
    return { applied = false, failureReason = err and err.message or 'no edit or no client' }
  end
  place_end_inserts(params.edit, client.offset_encoding)
  -- Applied here rather than by Neovim's own handler, which prints the edit's
  -- label ("Workspace edit agent-doc realtime update") for every agent write;
  -- a delivery lands silently, as in JetBrains and VS Code.
  local applied, failure = pcall(vim.lsp.util.apply_workspace_edit, params.edit, client.offset_encoding)
  return { applied = applied, failureReason = not applied and tostring(failure) or nil }
end

local function client_capabilities()
  return vim.tbl_deep_extend('force', vim.lsp.protocol.make_client_capabilities(), {
    workspace = { workspaceEdit = { documentChanges = true } },
    -- The bridge-to-editor `agent-doc/*` messages this client handles.
    experimental = {
      agentDoc = { persistCurrent = true, documentState = true, operatorNotice = true },
    },
  })
end

-- Whether the bridge serves an `agent-doc/*` extension (`caret`,
-- `queueView`, `persistCurrent`, `documentState`, `visualTokens`).
local function serves(client, extension)
  local experimental = client and client.server_capabilities and client.server_capabilities.experimental
  local agent_doc = type(experimental) == 'table' and experimental.agentDoc or nil
  return type(agent_doc) == 'table' and agent_doc[extension] == true
end

-- `agent-doc/persistCurrent` (EDITOR-API.md section 3.4): save the buffer only
-- while it shows exactly the revision the controller asks to persist (the
-- same version, content hash and byte length). The answer is `saved`,
-- `rejected` (the buffer shows another revision; nothing is written) or
-- `deferred` (the write failed; the controller asks again).
function M.persist_current(params)
  local document = params and params.textDocument
  local bufnr = document and vim.uri_to_bufnr(document.uri)
  if not bufnr or not vim.api.nvim_buf_is_loaded(bufnr) then
    return { outcome = 'rejected', reason = 'the buffer is not loaded' }
  end
  local version = vim.lsp.util.buf_versions[bufnr]
  if document.version ~= nil and document.version ~= vim.NIL and document.version ~= version then
    return {
      outcome = 'rejected',
      reason = ('the buffer is at version %s, not %s'):format(tostring(version), tostring(document.version)),
    }
  end
  local text = vim.lsp._buf_get_full_text(bufnr)
  if #text ~= params.expectedContentLength or vim.fn.sha256(text) ~= params.expectedContentHash then
    return { outcome = 'rejected', reason = 'the buffer shows another revision' }
  end
  -- Another program wrote the file since Neovim read or wrote it: `:write`
  -- would ask whether to overwrite that write, so the save waits for the
  -- operator's own conflict flow (`:checktime`, `:write!`), unless the file
  -- already holds exactly this text, which `:write!` cannot lose.
  local path = buffer_path(bufnr)
  local read, now = vim.b[bufnr].agent_doc_disk_stamp, disk_stamp(path)
  local force = false
  if type(read) == 'table' and now and not vim.deep_equal(read, now) then
    local file = io.open(path, 'rb')
    local disk = file and file:read('*a')
    if file then
      file:close()
    end
    if disk ~= text then
      return { outcome = 'deferred', reason = 'the file changed on disk' }
    end
    force = true
  end
  local ok, error = pcall(vim.api.nvim_buf_call, bufnr, function()
    vim.cmd(force and 'silent write!' or 'silent write')
  end)
  if not ok then
    return { outcome = 'deferred', reason = tostring(error) }
  end
  return { outcome = 'saved' }
end

local function persist_current(_, params)
  return M.persist_current(params)
end

-- `agent-doc/documentState` (EDITOR-API.md section 3.6): the buffer's attach
-- and replica health, kept in `b:agent_doc_state` and announced with
-- `User AgentDocState`.
local function document_state(_, params)
  local document = params and params.textDocument
  local bufnr = document and vim.uri_to_bufnr(document.uri)
  if not bufnr or not vim.api.nvim_buf_is_valid(bufnr) then
    return
  end
  vim.b[bufnr].agent_doc_state = params
  if params.attachment == 'attached' then
    M.show_queue_tree(bufnr)
    M.refresh_visual_tokens(bufnr)
  elseif params.attachment == 'detached' then
    M.hide_queue_tree(bufnr)
    M.clear_visual_tokens(bufnr)
  end
  vim.api.nvim_exec_autocmds('User', {
    pattern = 'AgentDocState',
    modeline = false,
    data = { buf = bufnr, state = params },
  })
end

-- The queue tree in a session buffer (EDITOR-API.md section 3.6,
-- `editors/SPEC.md` section 11): the bridge answers `textDocument/inlayHint`
-- with each queue row's glyph and `textDocument/foldingRange` with each
-- closed subtree. Both are on by default once the bridge reports the buffer
-- attached; other Markdown keeps its own settings.
local queue_trees = {} -- bufnr -> augroup id

-- Fold state lives in Lua tables. `foldexpr` must not write `vim.b` or `vim.w`.
-- `fold_was[win][buf][line]` is nil until the bridge's level is seen, then
-- true while that line is a closed fold start and false after it was open.
-- `fold_held[win][line]` is a fold the operator opened and that stays open
-- until the bridge reports the row open and then closed again.
local fold_was, fold_held = {}, {}

local function lsp_fold_closed(level)
  return type(level) == 'string' and level:sub(1, 1) == '>'
end

--- Queue-tree foldexpr. The first time a line is seen it returns
--- `vim.lsp.foldexpr()` unchanged. A later open-to-closed transition under
--- the caret stays open. An operator-opened fold stays open while the
--- bridge still reports it closed.
function M.foldexpr()
  local ok, level = pcall(vim.lsp.foldexpr)
  if not ok then
    return '0'
  end
  level = type(level) == 'string' and level or tostring(level)
  local win = vim.api.nvim_get_current_win()
  local buf = vim.api.nvim_get_current_buf()
  local line = vim.v.lnum
  fold_was[win] = fold_was[win] or {}
  fold_was[win][buf] = fold_was[win][buf] or {}
  local was = fold_was[win][buf][line]
  local closed = lsp_fold_closed(level)
  local held = fold_held[win] and fold_held[win][line]
  if held and not closed then
    fold_held[win][line] = nil
    held = nil
  end
  if held and closed then
    return '0'
  end
  if was == nil then
    fold_was[win][buf][line] = closed
    return level
  end
  if was == false and closed then
    local cursor = vim.api.nvim_win_get_cursor(win)[1]
    if line == cursor then
      return '0'
    end
    fold_was[win][buf][line] = true
    return level
  end
  if not closed then
    fold_was[win][buf][line] = false
  end
  return level
end

local function hold_fold(key)
  return function()
    local win = vim.api.nvim_get_current_win()
    local start = vim.fn.foldclosed('.')
    if start > 0 then
      fold_held[win] = fold_held[win] or {}
      fold_held[win][start] = true
    end
    vim.cmd('normal! ' .. key)
  end
end

-- Fold with the bridge's ranges in a window showing the buffer, local to
-- that buffer in that window (`:setlocal`). Under the default 'foldlevel' of
-- 0 a closed subtree collapses when it first appears.
local function fold_window(winid)
  local window = vim.wo[winid][0]
  window.foldmethod = 'expr'
  window.foldexpr = "v:lua.require('agent-doc').foldexpr()"
  window.foldtext = 'v:lua.vim.lsp.foldtext()'
  local bufnr = vim.api.nvim_win_get_buf(winid)
  if vim.b[bufnr].agent_doc_fold_maps then
    return
  end
  vim.b[bufnr].agent_doc_fold_maps = true
  for _, key in ipairs({ 'zo', 'zO', 'za', 'zv' }) do
    vim.keymap.set('n', key, hold_fold(key), {
      buffer = bufnr,
      nowait = true,
      desc = 'agent-doc: open a queue fold and keep it open',
    })
  end
end

--- Show the bridge's queue tree in a session buffer: its inlay hints
--- (`inlay_hints`) and its folds in every window showing it (`folding`).
--- The client calls it when the bridge reports the buffer attached.
function M.show_queue_tree(bufnr)
  bufnr = (bufnr == nil or bufnr == 0) and vim.api.nvim_get_current_buf() or bufnr
  if queue_trees[bufnr] or not vim.api.nvim_buf_is_valid(bufnr) then
    return
  end
  local group = vim.api.nvim_create_augroup('agent_doc_queue_tree_' .. bufnr, { clear = true })
  queue_trees[bufnr] = group
  if M.config.inlay_hints then
    vim.lsp.inlay_hint.enable(true, { bufnr = bufnr })
  end
  if M.config.folding then
    for _, winid in ipairs(vim.fn.win_findbuf(bufnr)) do
      fold_window(winid)
    end
    vim.api.nvim_create_autocmd('BufWinEnter', {
      group = group,
      buffer = bufnr,
      callback = function()
        fold_window(vim.api.nvim_get_current_win())
      end,
    })
  end
  vim.api.nvim_create_autocmd({ 'TextChanged', 'TextChangedI' }, {
    group = group,
    buffer = bufnr,
    callback = function()
      M.schedule_visual_tokens(bufnr)
    end,
  })
end

--- Stop showing the queue tree in a buffer that left agent-doc mode: its
--- inlay hints go; its folds go with the bridge's (now empty) ranges.
function M.hide_queue_tree(bufnr)
  bufnr = (bufnr == nil or bufnr == 0) and vim.api.nvim_get_current_buf() or bufnr
  local group = queue_trees[bufnr]
  if not group then
    return
  end
  queue_trees[bufnr] = nil
  pcall(vim.api.nvim_del_augroup_by_id, group)
  M.clear_visual_tokens(bufnr)
  if M.config.inlay_hints and vim.api.nvim_buf_is_valid(bufnr) then
    vim.lsp.inlay_hint.enable(false, { bufnr = bufnr })
  end
end

-- ---------------------------------------------------------------------------
-- Visual distinction (editors/SPEC.md section 11). One namespace of
-- extmarks from `agent-doc/visualTokens`, replaced as a set the way VS Code
-- replaces one decoration type. A component close's `opening_context` is
-- virtual text after the line. Queue glyphs stay on inlay hints.
-- ---------------------------------------------------------------------------

local visual_ns = vim.api.nvim_create_namespace('agent-doc-visual')
local visual_timers = {}

local VISUAL_HL = {
  component_open = 'AgentDocComponent',
  component_close = 'AgentDocComponent',
  component_body = 'AgentDocVisual',
  patch_open = 'AgentDocComponent',
  patch_close = 'AgentDocComponent',
  boundary = 'AgentDocVisual',
  scratch_comment = 'AgentDocVisual',
  scratch_comment_body = 'AgentDocVisual',
  prompt = 'AgentDocPrompt',
  response_heading = 'AgentDocHeader',
  tracked_id = 'AgentDocTrackedId',
  label_tag = 'AgentDocTrackedId',
  recent_1 = 'AgentDocVisual',
  recent_2 = 'AgentDocVisual',
  recent_3 = 'AgentDocVisual',
  queue_report_local = 'AgentDocVisual',
  queue_report_published = 'AgentDocVisual',
  queue_report_published_local = 'AgentDocVisual',
  bold = 'AgentDocBold',
  italic = 'AgentDocItalic',
  header = 'AgentDocHeader',
}

local function define_visual_highlights()
  local function hl(name, spec)
    spec.default = true
    vim.api.nvim_set_hl(0, name, spec)
  end
  hl('AgentDocComponent', { link = 'SpecialComment' })
  hl('AgentDocBold', { bold = true })
  hl('AgentDocItalic', { italic = true })
  hl('AgentDocHeader', { bold = true })
  hl('AgentDocPrompt', { link = 'Special' })
  hl('AgentDocTrackedId', { link = 'Identifier' })
  hl('AgentDocOpeningContext', { link = 'Comment' })
  hl('AgentDocVisual', { link = 'Comment' })
end

function M.clear_visual_tokens(bufnr)
  if bufnr and vim.api.nvim_buf_is_valid(bufnr) then
    vim.api.nvim_buf_clear_namespace(bufnr, visual_ns, 0, -1)
  end
  local timer = visual_timers[bufnr]
  if timer then
    visual_timers[bufnr] = nil
    timer:stop()
    timer:close()
  end
end

local function apply_visual_tokens(bufnr, tokens)
  if not vim.api.nvim_buf_is_valid(bufnr) then
    return
  end
  vim.api.nvim_buf_clear_namespace(bufnr, visual_ns, 0, -1)
  if type(tokens) ~= 'table' then
    return
  end
  for _, token in ipairs(tokens) do
    local range = token.range
    if type(range) == 'table' and type(range.start) == 'table' and type(range['end']) == 'table' then
      local opts = {
        end_row = range['end'].line,
        end_col = range['end'].character,
        hl_group = VISUAL_HL[token.kind] or 'AgentDocVisual',
        priority = 110,
      }
      if type(token.opening_context) == 'string' and token.opening_context ~= '' then
        opts.virt_text = { { ' ' .. token.opening_context, 'AgentDocOpeningContext' } }
        opts.virt_text_pos = 'eol'
      end
      pcall(vim.api.nvim_buf_set_extmark, bufnr, visual_ns, range.start.line, range.start.character, opts)
    end
  end
end

--- Ask the bridge for the buffer's visual tokens and paint them.
function M.refresh_visual_tokens(bufnr)
  bufnr = (bufnr == nil or bufnr == 0) and vim.api.nvim_get_current_buf() or bufnr
  local client = M.client(bufnr)
  if not serves(client, 'visualTokens') or not vim.api.nvim_buf_is_valid(bufnr) then
    return
  end
  client:request('agent-doc/visualTokens', {
    textDocument = { uri = vim.uri_from_bufnr(bufnr) },
  }, function(err, tokens)
    if err or not vim.api.nvim_buf_is_valid(bufnr) then
      return
    end
    apply_visual_tokens(bufnr, tokens)
  end, bufnr)
end

--- Debounce a visual-token refresh by 120 ms (`editors/SPEC.md` section 11).
function M.schedule_visual_tokens(bufnr)
  local timer = visual_timers[bufnr]
  if not timer then
    timer = vim.uv.new_timer()
    visual_timers[bufnr] = timer
  end
  timer:start(120, 0, vim.schedule_wrap(function()
    if vim.api.nvim_buf_is_valid(bufnr) then
      M.refresh_visual_tokens(bufnr)
    end
  end))
end

--- A short status-line item for a buffer: empty unless the bridge reported
--- its state.
function M.statusline(bufnr)
  local state = vim.b[(bufnr == nil or bufnr == 0) and vim.api.nvim_get_current_buf() or bufnr].agent_doc_state
  if type(state) ~= 'table' then
    return ''
  end
  if state.attachment ~= 'attached' then
    return 'agent-doc: ' .. tostring(state.attachment)
  end
  if state.delivery == 'pending' then
    return 'agent-doc: delivering'
  elseif state.delivery == 'stalled' then
    return 'agent-doc: delivery stalled'
  end
  return 'agent-doc'
end

-- Exact splices (`bounded_editor_splices_v1`, EDITOR-API.md section 3.2).
--
-- Neovim's own incremental sync rebuilds each change by diffing the changed
-- lines, so an edit inside repeated text is reported at the wrong copy:
-- deleting the first `ab` of `abab` becomes a deletion of the second one,
-- and a concurrent agent insert inside the pair lands outside it. The client
-- sends instead the change `nvim_buf_attach` reports byte for byte
-- (`on_bytes`), batched per event-loop turn into one `didChange` whose
-- version is the buffer's changedtick. Its byte columns are LSP positions
-- only in `utf-8`; under any other encoding Neovim's own sync stays.

local exact = {} -- bufnr -> { client_id, pending, scheduled, detached }

-- The text between two positions of the current buffer; an end past the last
-- line is the buffer's final newline.
local function text_between(bufnr, start_row, start_col, end_row, end_col)
  if start_row == end_row and start_col == end_col then
    return ''
  end
  local count = vim.api.nvim_buf_line_count(bufnr)
  local suffix = ''
  if end_row >= count then
    end_row = count - 1
    end_col = #(vim.api.nvim_buf_get_lines(bufnr, end_row, end_row + 1, true)[1])
    suffix = '\n'
  end
  if start_row > end_row then
    return suffix
  end
  local lines = vim.api.nvim_buf_get_text(bufnr, start_row, start_col, end_row, end_col, {})
  return table.concat(lines, '\n') .. suffix
end

local function flush(bufnr)
  local state = exact[bufnr]
  if not state then
    return
  end
  state.scheduled = false
  if #state.pending == 0 then
    return
  end
  local changes = state.pending
  state.pending = {}
  local client = vim.lsp.get_client_by_id(state.client_id)
  if client and not client:is_stopped() and vim.api.nvim_buf_is_valid(bufnr) then
    local method = 'textDocument/didChange'
    local params = {
      textDocument = { uri = vim.uri_from_bufnr(bufnr), version = vim.lsp.util.buf_versions[bufnr] },
      contentChanges = changes,
    }
    -- Neovim 0.11 and 0.12 send LspNotify for the current buffer. The
    -- inlay and fold providers need the buffer whose exact changes we sent.
    if client.rpc.notify(method, params) then
      vim.schedule(function()
        if not client:is_stopped() and vim.lsp.buf_is_attached(bufnr, client.id) then
          vim.api.nvim_exec_autocmds('LspNotify', {
            buffer = bufnr,
            modeline = false,
            data = { client_id = client.id, method = method, params = params },
          })
        end
      end)
    end
  end
end

--- Send the buffer's exact changes now (before a save, so `didSave` follows
--- the change it saves).
function M.flush(bufnr)
  flush((bufnr == nil or bufnr == 0) and vim.api.nvim_get_current_buf() or bufnr)
end

local function track_exact(client, bufnr)
  if exact[bufnr] then
    return
  end
  local state = { client_id = client.id, pending = {}, scheduled = false }
  exact[bufnr] = state
  local function queue(change)
    state.pending[#state.pending + 1] = change
    if not state.scheduled then
      state.scheduled = true
      vim.schedule(function()
        flush(bufnr)
      end)
    end
  end
  vim.api.nvim_buf_attach(bufnr, false, {
    on_bytes = function(_, buf, _, start_row, start_col, _, old_rows, old_cols, _, new_rows, new_cols)
      if state.detached then
        return true
      end
      local end_row = start_row + old_rows
      local end_col = (old_rows == 0 and start_col or 0) + old_cols
      local new_end_row = start_row + new_rows
      local new_end_col = (new_rows == 0 and start_col or 0) + new_cols
      queue({
        range = {
          start = { line = start_row, character = start_col },
          ['end'] = { line = end_row, character = end_col },
        },
        text = text_between(buf, start_row, start_col, new_end_row, new_end_col),
      })
    end,
    on_reload = function(_, buf)
      if not state.detached then
        state.pending = {}
        queue({ text = vim.lsp._buf_get_full_text(buf) })
      end
    end,
    on_detach = function()
      state.detached = true
      exact[bufnr] = nil
    end,
  })
end

local function untrack_exact(bufnr)
  local state = exact[bufnr]
  if state then
    flush(bufnr)
    state.detached = true
    exact[bufnr] = nil
  end
end

-- `agent-doc/caret` (EDITOR-API.md section 3.3): the caret and the visual
-- selection, sent `caret_debounce_ms` after the cursor stops moving. The
-- buffer's exact changes go first, so the position names text the bridge has.
local carets = {} -- bufnr -> { client_id, timer, group }

local function send_caret(bufnr)
  local state = carets[bufnr]
  local client = state and vim.lsp.get_client_by_id(state.client_id)
  if not client or client:is_stopped() or not vim.api.nvim_buf_is_valid(bufnr) then
    return
  end
  local winid = vim.fn.bufwinid(bufnr)
  if winid == -1 then
    return
  end
  flush(bufnr)
  local encoding = client.offset_encoding
  local function position(row, col)
    local line = vim.api.nvim_buf_get_lines(bufnr, row, row + 1, false)[1] or ''
    return { line = row, character = vim.str_utfindex(line, encoding, math.min(col, #line), false) }
  end
  local cursor = vim.api.nvim_win_get_cursor(winid)
  local params = {
    textDocument = { uri = vim.uri_from_bufnr(bufnr) },
    position = position(cursor[1] - 1, cursor[2]),
  }
  local mode = vim.api.nvim_get_mode().mode
  if winid == vim.api.nvim_get_current_win() and (mode == 'v' or mode == 'V' or mode == '\22') then
    local anchor = vim.fn.getpos('v')
    params.selection = { start = position(anchor[2] - 1, anchor[3] - 1), ['end'] = params.position }
  end
  client:notify('agent-doc/caret', params)
end

local function track_caret(client, bufnr)
  if carets[bufnr] or not serves(client, 'caret') then
    return
  end
  local state = {
    client_id = client.id,
    timer = assert(vim.uv.new_timer()),
    group = vim.api.nvim_create_augroup('agent_doc_caret_' .. bufnr, { clear = true }),
  }
  carets[bufnr] = state
  vim.api.nvim_create_autocmd({ 'CursorMoved', 'CursorMovedI' }, {
    group = state.group,
    buffer = bufnr,
    callback = function()
      state.timer:stop()
      state.timer:start(M.config.caret_debounce_ms, 0, vim.schedule_wrap(function()
        send_caret(bufnr)
      end))
    end,
  })
end

local function untrack_caret(bufnr)
  local state = carets[bufnr]
  if state then
    carets[bufnr] = nil
    state.timer:stop()
    state.timer:close()
    pcall(vim.api.nvim_del_augroup_by_id, state.group)
  end
end

-- Under `utf-8`, stop Neovim's line-diff sync for this client; `on_attach`
-- then tracks each buffer's exact changes.
local function on_init(client)
  if client.offset_encoding == 'utf-8' then
    local sync = client.server_capabilities.textDocumentSync
    if type(sync) == 'table' then
      sync.change = vim.lsp.protocol.TextDocumentSyncKind.None
      client._agent_doc_exact = true
    end
  end
end

local function on_attach(client, bufnr)
  if client._agent_doc_exact then
    track_exact(client, bufnr)
  end
  track_caret(client, bufnr)
end

--- Start (or reuse) the bridge for a Markdown buffer. Every Markdown buffer of
--- an agent-doc project attaches, so a buffer that gains a session marker
--- attaches as it is typed; the bridge itself keeps every buffer without one a
--- strict no-op. Outside a project only a session document attaches.
function M.attach(bufnr)
  bufnr = (bufnr == nil or bufnr == 0) and vim.api.nvim_get_current_buf() or bufnr
  local path = buffer_path(bufnr)
  if not path then
    return nil
  end
  local root, in_project = M.project_root(path)
  if not in_project and not M.session_id(bufnr) then
    return nil
  end
  return vim.lsp.start({
    name = SERVER_NAME,
    cmd = { M.binary(), 'editor-lsp', '--editor', EDITOR_KIND },
    cmd_cwd = root,
    root_dir = root,
    capabilities = client_capabilities(),
    handlers = {
      ['workspace/applyEdit'] = apply_edit,
      ['agent-doc/persistCurrent'] = persist_current,
      ['agent-doc/documentState'] = document_state,
      ['agent-doc/operatorNotice'] = function(_, params)
        M._apply_operator_notice(params)
      end,
    },
    on_init = on_init,
    on_attach = on_attach,
  }, { bufnr = bufnr })
end

--- The bridge client attached to a buffer, if any.
function M.client(bufnr)
  return vim.lsp.get_clients({ bufnr = bufnr or 0, name = SERVER_NAME })[1]
end

-- ---------------------------------------------------------------------------
-- Commands (EDITOR-API.md section 3.5). Clients never type into tmux.
-- ---------------------------------------------------------------------------

local function context()
  local bufnr = vim.api.nvim_get_current_buf()
  local path = buffer_path(bufnr)
  if not path or vim.bo[bufnr].filetype ~= 'markdown' then
    notify('the current buffer is not a Markdown file', vim.log.levels.WARN)
    return nil
  end
  local root = M.project_root(path)
  return { bufnr = bufnr, path = path, root = root, rel = relative_path(root, path) }
end

local function save(bufnr)
  if vim.bo[bufnr].modified then
    vim.api.nvim_buf_call(bufnr, function()
      vim.cmd('silent write')
    end)
  end
end

local function emit(action, result)
  vim.api.nvim_exec_autocmds('User', {
    pattern = 'AgentDocCommand',
    modeline = false,
    data = vim.tbl_extend('force', { action = action }, result),
  })
end

-- Run one CLI invocation from the project root. With `progress`, the command
-- reports its bootstrap phases on stderr and is killed only after
-- `progress_idle_ms` without one, or after `progress_cap_ms`
-- (`editors/SPEC.md` section 1b, `#starttimeoutload`).
local function cli(args, opts, on_exit)
  local argv = { M.binary() }
  vim.list_extend(argv, args)
  local started = vim.uv.now()
  local last_activity, last_phase = started, nil
  local errors = {}
  local timer, timed_out
  local ok, process = pcall(vim.system, argv, {
    cwd = opts.cwd,
    env = opts.progress and { AGENT_DOC_PROGRESS = '1' } or nil,
    text = true,
    stderr = function(_, data)
      for line in (data or ''):gmatch('[^\r\n]+') do
        local phase = line:match('^%[progress%] phase=(%S+)')
        if phase then
          last_phase, last_activity = phase, vim.uv.now()
        else
          errors[#errors + 1] = line
        end
      end
    end,
  }, function(result)
    if timer then
      timer:stop()
      timer:close()
    end
    vim.schedule(function()
      on_exit({
        argv = argv,
        code = result.code,
        stdout = result.stdout or '',
        stderr = table.concat(errors, '\n'),
        timed_out = timed_out,
        last_phase = last_phase,
      })
    end)
  end)
  if not ok then
    vim.schedule(function()
      on_exit({ argv = argv, code = -1, stdout = '', stderr = tostring(process) })
    end)
    return
  end
  if opts.progress then
    timer = vim.uv.new_timer()
    timer:start(1000, 1000, function()
      local now = vim.uv.now()
      if now - last_activity > M.config.progress_idle_ms or now - started > M.config.progress_cap_ms then
        timed_out = true
        process:kill('sigterm')
      end
    end)
  end
end

local function describe_failure(result)
  if result.timed_out then
    return ('timed out after phase %s'):format(result.last_phase or 'none')
  end
  local detail = vim.trim(result.stderr ~= '' and result.stderr or result.stdout)
  return detail ~= '' and detail or ('exit status %d'):format(result.code)
end

-- A route the owner already has (`ui_outcome=steering_delivered_to_owner`)
-- emits `User AgentDocCommand` and does not notify. The client reads the
-- marker; it does not derive the outcome.
local STEERING_DELIVERED = 'ui_outcome=steering_delivered_to_owner'

-- Finish one action: report the outcome and announce it with
-- `User AgentDocCommand` (data: action, argv, code, ...).
local function finish(action, result)
  local silent = (result.stdout or ''):find(STEERING_DELIVERED, 1, true) ~= nil
  if not silent then
    if result.code == 0 and not result.timed_out then
      local output = vim.trim(result.stdout)
      notify(output ~= '' and output or (action .. ' done'))
    else
      notify(action .. ' failed: ' .. describe_failure(result), vim.log.levels.ERROR)
    end
  end
  emit(action, result)
end

function M._test_finish(action, result)
  finish(action, result)
  return { finished = true }
end

-- `[claim] cross-session-reject` (`claim.rs`). All three fields are required.
local CROSS_SESSION_REJECT = '[claim] cross-session-reject'

local function parse_cross_session(result)
  local output = (result.stdout or '') .. '\n' .. (result.stderr or '')
  local line
  for item in output:gmatch('[^\n]+') do
    if item:find(CROSS_SESSION_REJECT, 1, true) then
      line = item
      break
    end
  end
  if not line then
    return nil
  end
  local at = line:find(CROSS_SESSION_REJECT, 1, true)
  local fields = {}
  for tok in line:sub(at + #CROSS_SESSION_REJECT):gmatch('%S+') do
    local key, value = tok:match('^([%w_]+)=(.*)$')
    if key and value ~= '' then
      fields[key] = value
    end
  end
  if not fields.pane_id or not fields.pane_session or not fields.configured then
    return nil
  end
  return fields
end

-- Claim argv after a cross-session reject. `--new-pane` does not reuse the
-- split position (`editors/vscode/src/crossSession.ts`).
local function claim_args(rel, position, opts)
  opts = opts or {}
  local args = { 'claim', rel }
  if opts.new_pane then
    args[#args + 1] = '--new-pane'
  else
    if opts.force then
      args[#args + 1] = '--force'
    end
    if position and position ~= '' then
      args[#args + 1] = '--position'
      args[#args + 1] = position
    end
  end
  return args
end

-- A successful claim starts the document's pane with the CLI (`tmux start`).
-- The claim event is emitted only after that returns. A rejection, a
-- cancelled recovery, and a failed `tmux start` do not invent a second claim.
local function finish_claimed(action, ctx, rel, result)
  if result.code == 0 and not result.timed_out then
    cli({ 'tmux', 'start', rel }, { cwd = ctx.root }, function()
      finish(action, result)
    end)
  else
    finish(action, result)
  end
end

-- On a cross-session reject, offer the same recovery JetBrains and VS Code
-- offer. Cancel reports the original failure.
local function finish_claim(action, ctx, rel, position, result)
  local reject = (result.code ~= 0 and not result.timed_out) and parse_cross_session(result) or nil
  if not reject then
    return finish_claimed(action, ctx, rel, result)
  end
  vim.ui.select({
    'New Pane in This Session',
    'Force Claim',
    'Switch Project Session',
  }, {
    prompt = ("Pane %s is in tmux session '%s', but this project's configured session is '%s'. How do you want to claim it?"):format(
      reject.pane_id,
      reject.pane_session,
      reject.configured
    ),
  }, function(choice)
    if choice == 'New Pane in This Session' then
      cli(claim_args(rel, position, { new_pane = true }), { cwd = ctx.root }, function(again)
        finish_claimed(action, ctx, rel, again)
      end)
    elseif choice == 'Force Claim' then
      cli(claim_args(rel, position, { force = true }), { cwd = ctx.root }, function(again)
        finish_claimed(action, ctx, rel, again)
      end)
    elseif choice == 'Switch Project Session' then
      cli({ 'session', 'set', reject.pane_session }, { cwd = ctx.root }, function(set)
        if set.code ~= 0 or set.timed_out then
          return finish(action, set)
        end
        cli(claim_args(rel, position, {}), { cwd = ctx.root }, function(again)
          finish_claimed(action, ctx, rel, again)
        end)
      end)
    else
      finish(action, result)
    end
  end)
end

--- Run (submit): save, start the document's pane, then route the plain
--- `agent-doc <FILE>` reopen to it (`editors/SPEC.md` section 1).
function M.run()
  local ctx = context()
  if not ctx then
    return
  end
  save(ctx.bufnr)
  notify('running ' .. ctx.rel)
  cli({ 'tmux', 'start', ctx.rel }, { cwd = ctx.root, progress = true }, function(started)
    if started.code ~= 0 or started.timed_out then
      return finish('run', started)
    end
    cli({
      'route',
      ctx.rel,
      '--dispatch-only',
      '--plain-trigger',
      '--wait-for-ready',
      tostring(M.config.route_wait_for_ready),
    }, { cwd = ctx.root }, function(routed)
      finish('run', routed)
    end)
  end)
end

--- Start Agent Doc: save, then start agent-doc in the document's pane and
--- return (`editors/SPEC.md` section 1b).
function M.start()
  local ctx = context()
  if not ctx then
    return
  end
  save(ctx.bufnr)
  cli({ 'tmux', 'start', ctx.rel, '--client-id', M.client_id() }, { cwd = ctx.root, progress = true }, function(result)
    finish('start', result)
  end)
end

--- The split the current window is in: the side it takes in the tabpage's
--- top-level layout, or nil when the window is alone or in the middle.
function M.split_position(winid)
  winid = winid or vim.api.nvim_get_current_win()
  local layout = vim.fn.winlayout()
  if layout[1] == 'leaf' then
    return nil
  end
  local function holds(node)
    if node[1] == 'leaf' then
      return node[2] == winid
    end
    for _, child in ipairs(node[2]) do
      if holds(child) then
        return true
      end
    end
    return false
  end
  local children = layout[2]
  local sides = layout[1] == 'row' and { 'left', 'right' } or { 'top', 'bottom' }
  if holds(children[1]) then
    return sides[1]
  elseif holds(children[#children]) then
    return sides[2]
  end
  return nil
end

--- Claim: bind the document to the pane at the window's split position
--- (`editors/SPEC.md` section 2).
function M.claim(position, opts)
  opts = opts or {}
  local ctx = context()
  if not ctx then
    return
  end
  position = (position and position ~= '') and position or M.split_position()
  cli(claim_args(ctx.rel, position, { force = opts.force }), { cwd = ctx.root }, function(result)
    finish_claim('claim', ctx, ctx.rel, position, result)
  end)
end

--- Force Claim: `agent-doc claim <file> --force` at the same split position.
function M.force_claim(position)
  M.claim(position, { force = true })
end

local function normalize_session_path(value)
  local path = vim.trim(value):gsub('\\', '/'):gsub('^%./', '')
  return path
end

--- The control session Claim Artifact Session offers for an artifact:
--- `<stem>.session.md` beside it.
function M.default_control_path(artifact_rel)
  local path = normalize_session_path(artifact_rel)
  local stem = path:lower():sub(-3) == '.md' and path:sub(1, -4) or path
  return stem .. '.session.md'
end

-- A control session path is a relative `.md` file other than the artifact.
local function acceptable_control_path(control, artifact)
  return control ~= ''
    and control:lower():sub(-3) == '.md'
    and control ~= normalize_session_path(artifact)
    and control:sub(1, 1) ~= '/'
    and not control:find('[\r\n]')
end

--- Claim Artifact Session (`editors/SPEC.md` section 2c): the current file
--- is the artifact, never claimed or scaffolded. The control session is
--- `control` (relative to the project root), else what the operator confirms
--- (default `<stem>.session.md`). A missing control session is created with
--- `agent-doc init <control> --artifact <file>`; the control session is then
--- claimed at the window's split position, as Claim does.
function M.claim_artifact(control, position)
  local ctx = context()
  if not ctx then
    return
  end
  save(ctx.bufnr)
  position = (position and position ~= '') and position or M.split_position()
  local function claim_control(entered)
    if entered == nil then
      return
    end
    local rel = normalize_session_path(entered)
    if not acceptable_control_path(rel, ctx.rel) then
      notify('claim artifact session: the control session must be another .md file, relative to the project root', vim.log.levels.WARN)
      return emit('claim-artifact', { code = -1, refused = 'control_path', control = rel })
    end
    local function claim()
      local args = { 'claim', rel }
      if position then
        vim.list_extend(args, { '--position', position })
      end
      cli(args, { cwd = ctx.root }, function(result)
        if result.code == 0 and not result.timed_out and vim.trim(result.stdout) == '' then
          result.stdout = ('claimed artifact session %s for %s'):format(rel, ctx.rel)
        end
        finish_claim('claim-artifact', ctx, rel, position, result)
      end)
    end
    if vim.uv.fs_stat(ctx.root .. '/' .. rel) then
      return claim()
    end
    cli({ 'init', rel, '--artifact', ctx.rel }, { cwd = ctx.root }, function(result)
      if result.code ~= 0 or result.timed_out then
        return finish('claim-artifact', result)
      end
      claim()
    end)
  end
  if control and control ~= '' then
    return claim_control(control)
  end
  vim.ui.input({
    prompt = 'Control session (claimed; ' .. ctx.rel .. ' stays an ordinary artifact): ',
    default = M.default_control_path(ctx.rel),
  }, claim_control)
end

-- ---------------------------------------------------------------------------
-- Session actions (EDITOR-API.md section 3.5, optional; editors/SPEC.md
-- sections 2a, 6a, 6b and 6c). Each shells out to the CLI, which owns every
-- decision; a full report is shown in a scratch split.
-- ---------------------------------------------------------------------------

-- The scratch split `agent-doc://<what>/<name>` showing `text`, reused by the
-- next report of the same kind. It has no file, so the bridge never attaches.
local function show_output(what, name, text)
  local bufname = ('agent-doc://%s/%s'):format(what, name)
  local bufnr = vim.fn.bufnr(bufname)
  if bufnr <= 0 or not vim.api.nvim_buf_is_valid(bufnr) then
    bufnr = vim.api.nvim_create_buf(false, true)
    vim.api.nvim_buf_set_name(bufnr, bufname)
    vim.bo[bufnr].bufhidden = 'hide'
    vim.bo[bufnr].filetype = 'agentdocoutput'
  end
  local lines = vim.split(text ~= '' and text or '(no output)', '\n', { plain = true })
  if lines[#lines] == '' then
    lines[#lines] = nil
  end
  vim.bo[bufnr].modifiable = true
  vim.api.nvim_buf_set_lines(bufnr, 0, -1, false, lines)
  vim.bo[bufnr].modifiable = false
  if vim.fn.bufwinid(bufnr) == -1 then
    -- Shown beside the document, which keeps the focus.
    local current = vim.api.nvim_get_current_win()
    vim.cmd('botright split')
    vim.api.nvim_win_set_buf(0, bufnr)
    vim.api.nvim_set_current_win(current)
  end
  return bufnr
end

-- Put `text` in the unnamed register (the clipboard too under
-- 'clipboard'=unnamedplus) and, once Neovim's clipboard provider is active,
-- in `+`. Probing for a provider (`has('clipboard')`) would run its
-- detection, which may start `tmux`.
local function copy(text)
  vim.fn.setreg('"', text)
  if vim.g.loaded_clipboard_provider == 2 then
    pcall(vim.fn.setreg, '+', text)
  end
end

local function notice_level(level)
  if level == 'warn' or level == 'warning' then
    return vim.log.levels.WARN
  end
  if level == 'error' then
    return vim.log.levels.ERROR
  end
  return vim.log.levels.INFO
end

--- Render one `agent-doc/operatorNotice`. The client does not invent the
--- wording and does not answer an input prompt.
function M._apply_operator_notice(params)
  if type(params) ~= 'table' or params.silent == true then
    return
  end
  if type(params.summary) == 'string' and params.summary ~= '' then
    notify(params.summary, notice_level(params.level))
  end
  if params.focusTerminal == true then
    for _, win in ipairs(vim.api.nvim_list_wins()) do
      local buf = vim.api.nvim_win_get_buf(win)
      if vim.bo[buf].buftype == 'terminal' then
        vim.api.nvim_set_current_win(win)
        break
      end
    end
  end
  local actions = params.actions
  if type(actions) ~= 'table' or #actions == 0 then
    return
  end
  vim.ui.select(actions, {
    prompt = params.summary or 'Agent Doc',
    format_item = function(action)
      return action.label or action.id or ''
    end,
  }, function(choice)
    if not choice or not choice.id then
      return
    end
    if choice.id == 'clear' then
      M.clear()
    elseif choice.id == 'interrupt_clear' then
      M.interrupt_clear(false)
    elseif choice.id == 'status' then
      M.status()
    elseif choice.id == 'copy' then
      copy(params.summary or '')
    elseif choice.id == 'interrupt_restart' then
      M.recycle(true)
    end
  end)
end

-- Clear, Recycle, and Restart Agent ask the bridge to word the outcome when
-- it serves `operatorNotice`. Recycle and Restart Agent are both `restart`.
local NOTICE_COMMAND = {
  clear = 'clear',
  recycle = 'restart',
  ['restart-agent'] = 'restart',
}

local function report_cli(action, ctx, result, opts)
  if result.code ~= 0 or result.timed_out then
    local message = action .. ' failed: ' .. describe_failure(result)
    notify(opts.refused and (message .. '\n' .. opts.refused) or message, vim.log.levels.WARN)
    return emit(action, result)
  end
  if opts.report then
    local text = vim.trim(result.stdout)
    result.buf = show_output(opts.report, ctx.rel, text)
    if opts.copy then
      copy(text)
    end
    notify(('%s: %s%s'):format(action, ctx.rel, opts.copy and ' (copied)' or ''))
    return emit(action, result)
  end
  finish(action, result)
end

-- One session action on the current document: `args(ctx)` is its CLI
-- argv. With `save`, the buffer is written first; with `report`, a
-- successful run's output is shown in a scratch split (and, with `copy`,
-- copied); `refused` is the hint added to a failure. When the bridge
-- notifies, the client does not also notify the request result.
local function session_action(action, args, opts)
  local ctx = context()
  if not ctx then
    return
  end
  if opts.save then
    save(ctx.bufnr)
  end
  cli(args(ctx), { cwd = ctx.root }, function(result)
    local command = NOTICE_COMMAND[action]
    local client = M.client(ctx.bufnr)
    if command and serves(client, 'operatorNotice') then
      client:request('agent-doc/sessionCommand', {
        command = command,
        succeeded = result.code == 0 and not result.timed_out,
        force = opts.force == true,
        output = (result.stdout or '') .. '\n' .. (result.stderr or ''),
        relativePath = ctx.rel,
      }, function(err, response)
        if not err and type(response) == 'table' and response.notified == true then
          return emit(action, result)
        end
        report_cli(action, ctx, result, opts)
      end, ctx.bufnr)
      return
    end
    report_cli(action, ctx, result, opts)
  end)
end

--- Show Session Status: `agent-doc session status <file>`.
function M.status()
  session_action('status', function(ctx)
    return { 'session', 'status', ctx.rel }
  end, { report = 'status' })
end

--- Copy Session Diagnostics: `agent-doc session doctor <file>`, shown and
--- copied.
function M.doctor()
  session_action('doctor', function(ctx)
    return { 'session', 'doctor', ctx.rel }
  end, { report = 'doctor', copy = true })
end

--- Clear Session Context: `agent-doc session clear <file>`. The binary types
--- the harness's own clear command at an idle prompt, or queues one clear
--- behind a live turn.
function M.clear()
  session_action('clear', function(ctx)
    return { 'session', 'clear', ctx.rel }
  end, {
    save = true,
    refused = ':AgentDocInterruptClear interrupts the turn and clears (it discards unsent prompt input); :AgentDocStatus shows the session',
  })
end

--- Interrupt and Clear Session Context: `agent-doc session interrupt-clear
--- <file>`, the one action that discards unsent prompt input, so it asks
--- first unless `confirmed`.
function M.interrupt_clear(confirmed)
  local ctx = context()
  if not ctx then
    return
  end
  if not confirmed then
    local answer = vim.fn.confirm(
      ('Interrupt the agent and clear the session context of %s? Unsent prompt input is discarded.'):format(ctx.rel),
      '&Interrupt and clear\n&Cancel',
      2
    )
    if answer ~= 1 then
      return
    end
  end
  session_action('interrupt-clear', function()
    return { 'session', 'interrupt-clear', ctx.rel }
  end, { save = true })
end

--- Recycle Supervisor: `agent-doc session restart-supervisor <file>`, or with
--- `force` (Interrupt and restart) `--force`.
function M.recycle(force)
  session_action('recycle', function(ctx)
    local args = { 'session', 'restart-supervisor' }
    if force then
      args[#args + 1] = '--force'
    end
    args[#args + 1] = ctx.rel
    return args
  end, {
    force = force == true,
    refused = not force and ':AgentDocRecycle! interrupts the turn and restarts the supervisor; :AgentDocStatus shows the session' or nil,
  })
end

--- Restart Agent: `agent-doc session restart-agent <file>`, naming the
--- `agent:` the visible buffer's frontmatter asks for (`--expect-agent`), so
--- an unsaved harness change reaches the binary.
function M.restart_agent()
  session_action('restart-agent', function(ctx)
    local args = { 'session', 'restart-agent' }
    local agent = M.frontmatter_field(ctx.bufnr, 'agent')
    if agent then
      vim.list_extend(args, { '--expect-agent', agent })
    end
    args[#args + 1] = ctx.rel
    return args
  end, {})
end

--- Compact Exchange: `agent-doc compact <file> --component exchange --commit`.
function M.compact()
  session_action('compact', function(ctx)
    return { 'compact', ctx.rel, '--component', 'exchange', '--commit' }
  end, { save = true })
end

--- Run with Junie: save, then `agent-doc run --agent junie <file>`.
function M.junie()
  local ctx = context()
  if not ctx then
    return
  end
  save(ctx.bufnr)
  cli({ 'run', '--agent', 'junie', ctx.rel }, { cwd = ctx.root }, function(result)
    finish('junie', result)
  end)
end

--- Fix Document: save, then `agent-doc fix <file>`.
function M.fix()
  local ctx = context()
  if not ctx then
    return
  end
  save(ctx.bufnr)
  cli({ 'fix', ctx.rel }, { cwd = ctx.root }, function(result)
    finish('fix', result)
  end)
end

--- Stop: `agent-doc session stop-agent <file>`. The client never types into tmux.
function M.stop()
  session_action('stop', function(ctx)
    return { 'session', 'stop-agent', ctx.rel }
  end, {})
end

--- Cancel Turn: `agent-doc session cancel-turn <file>`.
function M.cancel_turn()
  session_action('cancel-turn', function(ctx)
    return { 'session', 'cancel-turn', ctx.rel }
  end, {})
end

--- Kill Supervisor: `agent-doc admin kill-supervisor` from the project root.
function M.kill_supervisor()
  local ctx = context()
  if not ctx then
    return
  end
  cli({ 'admin', 'kill-supervisor' }, { cwd = ctx.root }, function(result)
    finish('kill-supervisor', result)
  end)
end

--- Resync: `agent-doc resync --fix` from the project root.
function M.resync()
  local ctx = context()
  if not ctx then
    return
  end
  cli({ 'resync', '--fix' }, { cwd = ctx.root }, function(result)
    finish('resync', result)
  end)
end

--- GC: `agent-doc gc` from the project root.
function M.gc()
  local ctx = context()
  if not ctx then
    return
  end
  cli({ 'gc' }, { cwd = ctx.root }, function(result)
    finish('gc', result)
  end)
end

--- Initialize Session: `agent-doc init-session <file>`, which scaffolds a
--- plain file as a session (or claims one that already is) and starts it.
function M.init_session()
  session_action('init-session', function(ctx)
    return { 'init-session', ctx.rel }
  end, { save = true })
end

-- The project root of the current buffer, else of the working directory.
local function current_root()
  local path = buffer_path(vim.api.nvim_get_current_buf())
  return M.project_root(path or (vim.fn.getcwd() .. '/.'))
end

--- Dashboard: `agent-doc dashboard --write`, then open the projection
--- `<root>/.agent-doc/dashboard.md` in a split. The controller keeps the
--- file current; it is never a session document, so the bridge stays a no-op
--- for it.
function M.dashboard()
  local root = current_root()
  cli({ 'dashboard', '--write' }, { cwd = root }, function(result)
    if result.code ~= 0 or result.timed_out then
      return finish('dashboard', result)
    end
    local path = root .. '/.agent-doc/dashboard.md'
    vim.cmd('split ' .. vim.fn.fnameescape(path))
    result.buf = vim.api.nvim_get_current_buf()
    emit('dashboard', result)
  end)
end

-- The installed client's version (`agent-doc-package.json`, written by
-- `agent-doc plugin install nvim`), or nil for a checkout.
local function package_version()
  local source = debug.getinfo(1, 'S').source:sub(2)
  local root = vim.fs.dirname(vim.fs.dirname(vim.fs.dirname(vim.fs.normalize(source))))
  local ok, manifest = pcall(function()
    return vim.json.decode(table.concat(vim.fn.readfile(root .. '/agent-doc-package.json'), '\n'))
  end)
  return ok and type(manifest) == 'table' and manifest.version or nil, root
end

--- About Agent Doc: this client's version, the bridge serving the buffer,
--- and the CLI binary (`agent-doc version --json`), naming a client that
--- differs from the CLI or a CLI that cannot be queried.
function M.about()
  local bufnr = vim.api.nvim_get_current_buf()
  local client = M.client(bufnr)
  local server = client and client.server_info and client.server_info.version or nil
  local installed, root = package_version()
  cli({ 'version', '--json' }, { cwd = current_root() }, function(result)
    local ok, info = pcall(vim.json.decode, result.stdout or '')
    info = ok and type(info) == 'table' and info or {}
    local lines = {
      'agent-doc for Neovim',
      ('Client: %s (%s)'):format(installed and ('v' .. installed) or 'checkout', root),
      ('Neovim: %s'):format(tostring(vim.version())),
      -- `serverInfo` names the binary the bridge started as; it hands over to
      -- a replaced binary in place, so it is no mismatch.
      ('Bridge: %s'):format(server and ('agent-doc editor-lsp %s when it attached'):format(server) or 'not attached to this buffer'),
      ('CLI: %s'):format(info.version and ('%s (%s) %s'):format(info.version, info.build_id or 'build unknown', info.executable or M.binary()) or ('not queried: ' .. describe_failure(result))),
    }
    local mismatches = {}
    if not info.version then
      mismatches[#mismatches + 1] = 'the CLI could not be queried'
    elseif installed and installed ~= info.version then
      mismatches[#mismatches + 1] = ('the client is %s but the CLI is %s: run `agent-doc plugin update nvim`'):format(installed, info.version)
    end
    for _, mismatch in ipairs(mismatches) do
      lines[#lines + 1] = 'Warning: ' .. mismatch
    end
    local text = table.concat(lines, '\n')
    result.buf = show_output('about', 'agent-doc', text)
    result.mismatches = mismatches
    copy(text)
    notify(#mismatches > 0 and ('about: ' .. mismatches[1]) or 'about: versions match (copied)', #mismatches > 0 and vim.log.levels.WARN or nil)
    emit('about', result)
  end)
end

-- ---------------------------------------------------------------------------
-- The project tmux session in a terminal (opt-in). Neovim does not host the
-- project's tmux for agent-doc: `ide_hosted_tmux_v1` is `not_applicable` in
-- its `plugin-parity.tsv` column, because Neovim usually runs inside tmux,
-- where a tmux client in `:terminal` would nest tmux. `:AgentDocTerminal`
-- serves a Neovim outside tmux (Neovide, a plain terminal) and refuses
-- inside it.
-- ---------------------------------------------------------------------------

--- Terminal: attach the project's tmux session (`agent-doc tmux ensure
--- <file> --json`, which creates it if needed) in a new `:terminal` window,
--- opened with `mods` (`:vertical`, `:tab`, ...; default `:botright`).
--- Refused while `$TMUX` is set.
function M.terminal(mods)
  if (vim.env.TMUX or '') ~= '' then
    notify(
      'AgentDocTerminal refused: Neovim is already inside tmux ($TMUX is set), and attaching the project session in :terminal would nest tmux. Switch to the session from tmux instead; `agent-doc tmux ensure <file>` names it.',
      vim.log.levels.WARN
    )
    return emit('terminal', { code = -1, refused = 'inside_tmux' })
  end
  local ctx = context()
  if not ctx then
    return
  end
  cli({ 'tmux', 'ensure', ctx.rel, '--json' }, { cwd = ctx.root }, function(result)
    if result.code ~= 0 or result.timed_out then
      return finish('terminal', result)
    end
    local ok, receipt = pcall(vim.json.decode, result.stdout)
    if not ok or type(receipt) ~= 'table' or type(receipt.attach_command) ~= 'string' or type(receipt.session_name) ~= 'string' then
      notify('terminal failed: `agent-doc tmux ensure` returned no attach command', vim.log.levels.ERROR)
      result.code = -1
      return emit('terminal', result)
    end
    vim.cmd(((mods and mods ~= '') and mods or 'botright') .. ' new')
    result.buf = vim.api.nvim_get_current_buf()
    result.session = receipt.session_name
    result.job = vim.fn.jobstart(receipt.attach_command, { term = true, cwd = ctx.root })
    vim.b[result.buf].agent_doc_tmux_session = receipt.session_name
    notify(('terminal: attached tmux session %s'):format(receipt.session_name))
    emit('terminal', result)
  end)
end

-- ---------------------------------------------------------------------------
-- The queue view (EDITOR-API.md section 3.6): `agent-doc/queueView` of the
-- live buffer, in a scratch split. `<CR>` on a row jumps to it.
-- ---------------------------------------------------------------------------

local function queue_buffer(source)
  local name = 'agent-doc://queue/' .. vim.api.nvim_buf_get_name(source)
  local existing = vim.fn.bufnr(name)
  if existing > 0 and vim.api.nvim_buf_is_valid(existing) then
    return existing
  end
  local bufnr = vim.api.nvim_create_buf(false, true)
  vim.api.nvim_buf_set_name(bufnr, name)
  vim.bo[bufnr].bufhidden = 'hide'
  vim.bo[bufnr].filetype = 'agentdocqueue'
  vim.keymap.set('n', '<CR>', function()
    local view = vim.b[bufnr].agent_doc_queue
    local row = view and view.lines and view.lines[vim.api.nvim_win_get_cursor(0)[1]]
    local target = view and vim.fn.bufwinid(view.source) or -1
    if row and row.line and target ~= -1 then
      vim.api.nvim_set_current_win(target)
      vim.api.nvim_win_set_cursor(target, { row.line, 0 })
    end
  end, { buffer = bufnr, desc = 'agent-doc: jump to the queue row' })
  vim.keymap.set('n', 'gL', function()
    M.pick_queue_lens(bufnr)
  end, { buffer = bufnr, desc = 'agent-doc: pick a queue lens' })
  return bufnr
end

local queue_follows = {}

local function follow_queue(source, scratch)
  if queue_follows[scratch] then
    return
  end
  queue_follows[scratch] = true
  local timer
  vim.api.nvim_create_autocmd({ 'TextChanged', 'TextChangedI' }, {
    buffer = source,
    callback = function()
      if timer then
        timer:stop()
        timer:close()
      end
      local refresh = vim.uv.new_timer()
      timer = refresh
      refresh:start(150, 0, vim.schedule_wrap(function()
        if timer ~= refresh then
          return
        end
        timer = nil
        refresh:close()
        if vim.api.nvim_buf_is_valid(source) and #vim.fn.win_findbuf(scratch) > 0 then
          M.queue_view(source, false)
        end
      end))
    end,
  })
end

local function show_queue(source, view, open_split)
  local bufnr = queue_buffer(source)
  local previous = vim.b[bufnr].agent_doc_queue or {}
  local keep = view.lines == nil or view.lines == vim.NIL
  if not keep then
    local lines = vim.split(view.text or '', '\n', { plain = true })
    if lines[#lines] == '' then
      lines[#lines] = nil
    end
    vim.bo[bufnr].modifiable = true
    vim.api.nvim_buf_set_lines(bufnr, 0, -1, false, lines)
    vim.bo[bufnr].modifiable = false
  end
  vim.b[bufnr].agent_doc_queue = {
    source = source,
    lines = keep and previous.lines or view.lines,
    states = view.states or previous.states,
    group_bys = view.group_bys or previous.group_bys,
    limits = view.limits or previous.limits,
  }
  follow_queue(source, bufnr)
  if open_split and vim.fn.bufwinid(bufnr) == -1 then
    vim.cmd('botright split')
    vim.api.nvim_win_set_buf(0, bufnr)
  end
  return bufnr
end

local function lens_file()
  local dir = vim.fn.stdpath('state') .. '/agent-doc'
  vim.fn.mkdir(dir, 'p')
  return dir .. '/queue-lens.json'
end

local function load_lenses()
  local path = lens_file()
  if vim.fn.filereadable(path) ~= 1 then
    return {}
  end
  local ok, decoded = pcall(vim.json.decode, table.concat(vim.fn.readfile(path), '\n'))
  return ok and type(decoded) == 'table' and decoded or {}
end

local function save_lenses(lenses)
  vim.fn.writefile({ vim.json.encode(lenses) }, lens_file())
end

local function lens_options(root, width)
  local options = { width = math.max(width, 24) }
  local lens = load_lenses()[root]
  if type(lens) ~= 'table' then
    return options
  end
  if lens.mine == true then
    options.mine = true
  end
  if type(lens.states) == 'table' and #lens.states > 0 then
    options.states = lens.states
  end
  if type(lens.group_by) == 'string' and lens.group_by ~= '' then
    options.group_by = lens.group_by
  end
  if type(lens.limit) == 'number' then
    options.limit = lens.limit
  end
  return options
end

--- Pick one lens control from the last queue view and remember it for this
--- project. The scratch buffer offers the bridge's own choices.
function M.pick_queue_lens(bufnr)
  bufnr = bufnr or vim.api.nvim_get_current_buf()
  local view = vim.b[bufnr].agent_doc_queue
  if not view then
    return
  end
  local items = { { kind = 'mine', id = true, label = 'Mine' } }
  local function add(kind, choices)
    for _, choice in ipairs(type(choices) == 'table' and choices or {}) do
      items[#items + 1] = {
        kind = kind,
        value = choice.value,
        label = choice.label,
      }
    end
  end
  add('group_by', view.group_bys)
  add('state', view.states)
  add('limit', view.limits)
  vim.ui.select(items, {
    prompt = 'Queue lens',
    format_item = function(item)
      return item.label
    end,
  }, function(choice)
    if not choice then
      return
    end
    local path = buffer_path(view.source)
    local root = path and M.project_root(path) or current_root()
    local lenses = load_lenses()
    local lens = type(lenses[root]) == 'table' and lenses[root] or {}
    if choice.kind == 'mine' then
      lens.mine = true
    elseif choice.kind == 'group_by' then
      lens.group_by = choice.value
    elseif choice.kind == 'state' then
      lens.states = { choice.value }
    elseif choice.kind == 'limit' then
      lens.limit = tonumber(choice.value) or 0
    end
    lenses[root] = lens
    save_lenses(lenses)
    M.queue_view(view.source)
  end)
end

--- Show the queue view of a session buffer (`agent-doc/queueView`). The
--- bridge reads the live buffer, so unsaved rows are in it. Announced with
--- `User AgentDocQueue` (data: buf, source, view, or error).
function M.queue_view(bufnr, open_split)
  bufnr = (bufnr == nil or bufnr == 0) and vim.api.nvim_get_current_buf() or bufnr
  local client = M.client(bufnr)
  local function announce(data)
    vim.api.nvim_exec_autocmds('User', { pattern = 'AgentDocQueue', modeline = false, data = data })
  end
  if not serves(client, 'queueView') then
    notify('the bridge serves no queue view for this buffer', vim.log.levels.WARN)
    return announce({ source = bufnr, error = 'unsupported' })
  end
  flush(bufnr)
  local winid = vim.fn.bufwinid(bufnr)
  local width = winid ~= -1 and vim.api.nvim_win_get_width(winid) or vim.o.columns
  local path = buffer_path(bufnr)
  local root = path and M.project_root(path) or current_root()
  client:request('agent-doc/queueView', {
    textDocument = { uri = vim.uri_from_bufnr(bufnr) },
    options = lens_options(root, width),
  }, function(err, view)
    if err or type(view) ~= 'table' then
      local reason = err and err.message or 'not a session document'
      notify('queue view: ' .. reason, vim.log.levels.WARN)
      return announce({ source = bufnr, error = reason })
    end
    announce({ buf = show_queue(bufnr, view, open_split ~= false), source = bufnr, view = view })
  end, bufnr)
end

-- ---------------------------------------------------------------------------
-- Tree Status (`editors/SPEC.md` section 11). The bridge's code action shows
-- the native text and offers one deletion per deletable row. Trigger kind 1
-- is the operator opening the menu, which is what includes the deletions.
-- ---------------------------------------------------------------------------

local TREE_STATUS_COMMAND = 'agent-doc.treeStatus'

function M.tree_status()
  local bufnr = vim.api.nvim_get_current_buf()
  local client = M.client(bufnr)
  if not client then
    notify('tree status: the bridge is not attached', vim.log.levels.WARN)
    return emit('tree-status', { code = -1, error = 'not_attached' })
  end
  local win = vim.api.nvim_get_current_win()
  local params = vim.lsp.util.make_range_params(win, client.offset_encoding)
  params.context = { diagnostics = {}, triggerKind = 1 }
  client:request('textDocument/codeAction', params, function(err, actions)
    if err or type(actions) ~= 'table' then
      notify('tree status: ' .. (err and err.message or 'no actions'), vim.log.levels.WARN)
      return emit('tree-status', { code = -1, error = err and err.message or 'no_actions' })
    end
    local show, deletes = nil, {}
    for _, action in ipairs(actions) do
      local command = type(action.command) == 'table' and action.command or nil
      if command and command.command == TREE_STATUS_COMMAND then
        show = command
      elseif type(action.edit) == 'table' then
        deletes[#deletes + 1] = action
      end
    end
    if not show then
      notify('tree status: the caret is not inside a queue', vim.log.levels.WARN)
      return emit('tree-status', { code = -1, error = 'no_tree_status' })
    end
    local text = (type(show.arguments) == 'table' and show.arguments[1]) or ''
    local name = vim.fn.fnamemodify(buffer_path(bufnr) or 'session', ':t')
    show_output('tree-status', name, text)
    client:request('workspace/executeCommand', {
      command = show.command,
      arguments = show.arguments,
    }, function()
      if #deletes == 0 then
        return emit('tree-status', { code = 0, text = text, deleted = 0 })
      end
      local items = {}
      for _, action in ipairs(deletes) do
        items[#items + 1] = action.title or 'Delete'
      end
      items[#items + 1] = 'Done'
      vim.ui.select(items, { prompt = 'Agent Doc: Tree Status' }, function(choice)
        if not choice or choice == 'Done' then
          return emit('tree-status', { code = 0, text = text, deleted = 0 })
        end
        local index
        for i, item in ipairs(items) do
          if item == choice then
            index = i
            break
          end
        end
        local action = index and deletes[index]
        if action and action.edit then
          pcall(vim.lsp.util.apply_workspace_edit, action.edit, client.offset_encoding)
        end
        emit('tree-status', {
          code = 0,
          text = text,
          deleted = action and 1 or 0,
          choice = choice,
        })
      end)
    end, bufnr)
  end, bufnr)
end

-- ---------------------------------------------------------------------------
-- The action menu (`editors/SPEC.md` section 6): every session action in one
-- `vim.ui.select` picker, in the order of the JetBrains and VS Code popup.
-- ---------------------------------------------------------------------------

--- The action menu's entries (`label`, `run`) for the current context. The
--- opt-in terminal is listed only outside tmux, where it can run.
function M.actions()
  local actions = {
    { label = 'Run (Submit)', run = M.run },
    { label = 'Initialize Session', run = M.init_session },
    { label = 'Claim Control Session', run = function() M.claim() end },
    { label = 'Compact Exchange', run = M.compact },
    { label = 'Show Session Status', run = M.status },
    { label = 'Clear Session Context', run = M.clear },
    { label = 'Claim Artifact Session', run = function() M.claim_artifact() end },
    { label = 'Recycle Supervisor', run = function() M.recycle(false) end },
    { label = 'Restart Agent', run = M.restart_agent },
    { label = 'Interrupt and Clear Session Context', run = function() M.interrupt_clear(false) end },
    { label = 'Copy Session Diagnostics', run = M.doctor },
    { label = 'Dashboard', run = M.dashboard },
    { label = 'Start Agent Doc', run = M.start },
    { label = 'Queue View', run = function() M.queue_view() end },
    { label = 'Tree Status', run = M.tree_status },
    { label = 'About Agent Doc', run = M.about },
    { label = 'Force Claim', run = function() M.force_claim() end },
    { label = 'Run with Junie', run = M.junie },
    { label = 'Fix Document', run = M.fix },
    { label = 'Stop', run = M.stop },
    { label = 'Cancel Turn', run = M.cancel_turn },
    { label = 'Kill Supervisor', run = M.kill_supervisor },
    { label = 'Resync', run = M.resync },
    { label = 'GC', run = M.gc },
    { label = 'Sync Layout', run = function() M.sync_layout() end },
    { label = 'Load Tmux Window', run = M.load_tmux_window },
    { label = 'Go to Section', run = function() M.goto_section(false) end },
  }
  if (vim.env.TMUX or '') == '' then
    actions[#actions + 1] = { label = 'Open Session in Terminal', run = function() M.terminal() end }
  end
  return actions
end

--- Pick a session action for the current document and run it.
function M.menu()
  vim.ui.select(M.actions(), {
    prompt = 'Agent Doc',
    format_item = function(action)
      return action.label
    end,
  }, function(action)
    if action then
      action.run()
    end
  end)
end

-- ---------------------------------------------------------------------------
-- Measured layout, manual sync, and Go to Section. The client reports
-- evidence. It does not derive columns and it does not run the tmux binary.
-- ---------------------------------------------------------------------------

local surface_timer
M._last_surface = nil

local function rename_pending()
  for _, buf in ipairs(vim.api.nvim_list_bufs()) do
    if vim.api.nvim_buf_is_loaded(buf) and vim.b[buf].agent_doc_rename_from then
      return true
    end
  end
  return false
end

local function window_is_markdown(buf, path)
  if path == '' then
    return false
  end
  if vim.bo[buf].filetype == 'markdown' then
    return true
  end
  local lower = path:lower()
  return lower:sub(-3) == '.md' or vim.endswith(lower, '.markdown')
end

function M._surface_snapshot()
  if rename_pending() then
    return nil
  end
  local layout = vim.fn.winlayout()
  local windows = {}
  local function walk(node)
    if type(node) ~= 'table' then
      return
    end
    if node[1] == 'leaf' then
      local winid = node[2]
      local buf = vim.api.nvim_win_get_buf(winid)
      local path = buffer_path(buf) or ''
      windows[#windows + 1] = {
        id = winid,
        path = path,
        markdown = window_is_markdown(buf, path),
      }
    else
      for _, child in ipairs(node[2] or {}) do
        walk(child)
      end
    end
  end
  walk(layout)
  local function root_of(win)
    local buf = vim.api.nvim_win_get_buf(win)
    if vim.bo[buf].filetype ~= 'markdown' then
      return nil
    end
    local path = buffer_path(buf)
    return path and M.project_root(path) or nil
  end
  local project = root_of(vim.api.nvim_get_current_win())
  if not project then
    for _, win in ipairs(vim.api.nvim_tabpage_list_wins(0)) do
      project = root_of(win)
      if project then
        break
      end
    end
  end
  if not project then
    return nil
  end
  return {
    projectRoot = project,
    layout = layout,
    windows = windows,
    focused = vim.api.nvim_get_current_win(),
  }
end

local function publish_surface()
  local snapshot = M._surface_snapshot()
  if not snapshot then
    return
  end
  local client
  for _, win in ipairs(vim.api.nvim_tabpage_list_wins(0)) do
    local candidate = M.client(vim.api.nvim_win_get_buf(win))
    if serves(candidate, 'surface') then
      client = candidate
      break
    end
  end
  if not client then
    return
  end
  M._last_surface = snapshot
  client:notify('agent-doc/surface', snapshot)
end

local function schedule_surface()
  if surface_timer then
    surface_timer:stop()
    surface_timer:close()
  end
  surface_timer = vim.uv.new_timer()
  surface_timer:start(100, 0, vim.schedule_wrap(function()
    if surface_timer then
      surface_timer:stop()
      surface_timer:close()
      surface_timer = nil
    end
    publish_surface()
  end))
end

--- Sync Layout: `agent-doc tmux start <file>`, then the same snapshot as
--- `agent-doc/syncLayout` when the bridge serves it.
function M.sync_layout(action)
  action = action or 'sync'
  local ctx = context()
  if not ctx then
    return
  end
  cli({ 'tmux', 'start', ctx.rel }, { cwd = ctx.root }, function(result)
    if result.code ~= 0 or result.timed_out then
      return finish(action, result)
    end
    local snapshot = M._surface_snapshot()
    local client = M.client(ctx.bufnr)
    if not snapshot or not client or not serves(client, 'syncLayout') then
      return finish(action, result)
    end
    client:request('agent-doc/syncLayout', snapshot, function(err, response)
      if err then
        result.sync_error = err.message
      else
        result.sync = response
      end
      finish(action, result)
    end, ctx.bufnr)
  end)
end

--- Load Tmux Window: the same manual sync as Sync Layout.
function M.load_tmux_window()
  M.sync_layout('load-tmux-window')
end

--- Go to Section. The bridge's `document_prompts` outline is the list.
--- `to_end` (the `!` form, or the second command) jumps to `end_line`.
function M.goto_section(to_end)
  local ctx = context()
  if not ctx then
    return
  end
  local client = M.client(ctx.bufnr)
  if not client or not serves(client, 'documentOutline') then
    notify('go to section: the bridge serves no outline for this buffer', vim.log.levels.WARN)
    return emit('goto-section', { code = -1, error = 'unsupported' })
  end
  local tick = vim.b[ctx.bufnr].changedtick
  local source = table.concat(vim.api.nvim_buf_get_lines(ctx.bufnr, 0, -1, false), '\n')
  local jump_end = to_end or M._section_jump_end == true
  client:request('agent-doc/documentOutline', {
    textDocument = { uri = vim.uri_from_bufnr(ctx.bufnr) },
    source = source,
  }, function(err, outline)
    if vim.b[ctx.bufnr].changedtick ~= tick then
      notify('go to section: the buffer changed; reopen the list', vim.log.levels.WARN)
      return emit('goto-section', { code = -1, error = 'changed' })
    end
    if err or type(outline) ~= 'table' or type(outline.nodes) ~= 'table' then
      notify('go to section: ' .. (err and err.message or 'no outline'), vim.log.levels.WARN)
      return emit('goto-section', { code = -1, error = err and err.message or 'no_outline' })
    end
    local items = {}
    for _, node in ipairs(outline.nodes) do
      local depth = tonumber(node.depth) or 1
      if depth < 1 then
        depth = 1
      end
      items[#items + 1] = {
        label = string.rep('  ', depth - 1) .. (node.label or ''),
        line = tonumber(node.line) or 1,
        end_line = tonumber(node.end_line) or tonumber(node.line) or 1,
      }
    end
    vim.ui.select(items, {
      prompt = 'Go to Section',
      format_item = function(item)
        return item.label
      end,
    }, function(choice)
      if vim.b[ctx.bufnr].changedtick ~= tick then
        notify('go to section: the buffer changed; reopen the list', vim.log.levels.WARN)
        return emit('goto-section', { code = -1, error = 'changed' })
      end
      if not choice then
        return emit('goto-section', { code = -1, refused = 'cancel' })
      end
      local target = jump_end and choice.end_line or choice.line
      vim.api.nvim_win_set_cursor(0, { target, 0 })
      M._section_jump_end = not jump_end
      emit('goto-section', { code = 0, line = target, label = choice.label })
    end)
  end, ctx.bufnr)
end

-- ---------------------------------------------------------------------------
-- Setup.
-- ---------------------------------------------------------------------------

local function create_commands()
  vim.api.nvim_create_user_command('AgentDocRun', function()
    M.run()
  end, { desc = 'agent-doc: submit the current session document' })
  vim.api.nvim_create_user_command('AgentDocStart', function()
    M.start()
  end, { desc = "agent-doc: start agent-doc in the document's tmux pane" })
  vim.api.nvim_create_user_command('AgentDocForceClaim', function(command)
    M.force_claim(command.args)
  end, {
    nargs = '?',
    complete = function()
      return { 'left', 'right', 'top', 'bottom' }
    end,
    desc = 'agent-doc: force-claim the current document for a tmux pane',
  })
  vim.api.nvim_create_user_command('AgentDocClaim', function(command)
    M.claim(command.args)
  end, {
    nargs = '?',
    complete = function()
      return { 'left', 'right', 'top', 'bottom' }
    end,
    desc = 'agent-doc: claim the current document for a tmux pane',
  })
  vim.api.nvim_create_user_command('AgentDocClaimArtifact', function(command)
    M.claim_artifact(command.args)
  end, {
    nargs = '?',
    complete = 'file',
    desc = 'agent-doc: claim a control session for the current file, which stays an ordinary artifact',
  })
  vim.api.nvim_create_user_command('AgentDocActions', function()
    M.menu()
  end, { desc = 'agent-doc: pick a session action for the current document' })
  vim.api.nvim_create_user_command('AgentDocQueue', function()
    M.queue_view()
  end, { desc = 'agent-doc: show the queue view of the current session document' })
  vim.api.nvim_create_user_command('AgentDocTreeStatus', function()
    M.tree_status()
  end, { desc = 'agent-doc: show the queue tree status at the caret' })
  local actions = {
    { 'AgentDocStatus', M.status, 'show the session status of the current document' },
    { 'AgentDocDoctor', M.doctor, 'show and copy the session diagnostics of the current document' },
    { 'AgentDocClear', M.clear, 'clear the session context of the current document' },
    { 'AgentDocRestartAgent', M.restart_agent, "restart the current document's agent" },
    { 'AgentDocCompact', M.compact, 'compact the exchange of the current document' },
    { 'AgentDocInit', M.init_session, 'initialize the current file as a session and start it' },
    { 'AgentDocDashboard', M.dashboard, 'open the project dashboard' },
    { 'AgentDocAbout', M.about, 'show the client, bridge and CLI versions' },
    { 'AgentDocJunie', M.junie, 'run the current document with Junie' },
    { 'AgentDocFix', M.fix, 'fix the current document' },
    { 'AgentDocStop', M.stop, "stop the current document's agent" },
    { 'AgentDocCancelTurn', M.cancel_turn, "cancel the current document's turn" },
    { 'AgentDocKillSupervisor', M.kill_supervisor, 'kill the project supervisor' },
    { 'AgentDocResync', M.resync, 'resync the project and fix drift' },
    { 'AgentDocGc', M.gc, 'collect the project state' },
    { 'AgentDocSync', function() M.sync_layout() end, 'sync the measured layout into tmux' },
    { 'AgentDocLoadTmux', M.load_tmux_window, 'load the tmux window from the measured layout' },
  }
  for _, action in ipairs(actions) do
    local name, run, desc = action[1], action[2], action[3]
    vim.api.nvim_create_user_command(name, function()
      run()
    end, { desc = 'agent-doc: ' .. desc })
  end
  vim.api.nvim_create_user_command('AgentDocInterruptClear', function(command)
    M.interrupt_clear(command.bang)
  end, {
    bang = true,
    desc = 'agent-doc: interrupt the agent and clear the session context (! skips the question)',
  })
  vim.api.nvim_create_user_command('AgentDocRecycle', function(command)
    M.recycle(command.bang)
  end, {
    bang = true,
    desc = 'agent-doc: recycle the session supervisor (! interrupts a busy turn first)',
  })
  vim.api.nvim_create_user_command('AgentDocGotoSection', function(command)
    M.goto_section(command.bang)
  end, {
    bang = true,
    desc = 'agent-doc: go to a section (! jumps to the end of the section)',
  })
  vim.api.nvim_create_user_command('AgentDocTerminal', function(command)
    M.terminal(command.mods)
  end, {
    desc = "agent-doc: attach the project's tmux session in a terminal (outside tmux only)",
  })
end

local function create_autocmds()
  vim.api.nvim_clear_autocmds({ group = augroup })
  local last_layout_json
  local function layout_changed()
    local encoded = vim.json.encode(vim.fn.winlayout())
    if encoded == last_layout_json then
      return false
    end
    last_layout_json = encoded
    return true
  end
  vim.api.nvim_create_autocmd({ 'WinNew', 'WinClosed', 'BufWinEnter', 'WinEnter', 'BufWipeout' }, {
    group = augroup,
    callback = function()
      layout_changed()
      schedule_surface()
    end,
  })
  vim.api.nvim_create_autocmd('WinScrolled', {
    group = augroup,
    callback = function()
      if layout_changed() then
        schedule_surface()
      end
    end,
  })
  -- What Neovim last read or wrote, so a save on request can tell another
  -- program's write apart (`persist_current`).
  vim.api.nvim_create_autocmd({ 'BufReadPost', 'BufWritePost' }, {
    group = augroup,
    pattern = { '*.md', '*.markdown' },
    callback = function(event)
      vim.b[event.buf].agent_doc_disk_stamp = disk_stamp(buffer_path(event.buf))
    end,
  })
  -- `:file` changes the buffer name before the next splice. Neovim's own
  -- client sends didClose/didOpen only on the next save, and a didChange
  -- already uses the new URI, which the bridge would drop. Tell it now.
  vim.api.nvim_create_autocmd('BufFilePre', {
    group = augroup,
    callback = function(event)
      vim.b[event.buf].agent_doc_rename_from = vim.uri_from_bufnr(event.buf)
    end,
  })
  vim.api.nvim_create_autocmd('BufFilePost', {
    group = augroup,
    callback = function(event)
      local old = vim.b[event.buf].agent_doc_rename_from
      vim.b[event.buf].agent_doc_rename_from = nil
      local new = vim.uri_from_bufnr(event.buf)
      if type(old) ~= 'string' or old == '' or old == new then
        return
      end
      local client = M.client(event.buf)
      if client then
        client:notify('workspace/didRenameFiles', {
          files = { { oldUri = old, newUri = new } },
        })
      end
    end,
  })
  if not M.config.autostart then
    return
  end
  vim.api.nvim_create_autocmd('FileType', {
    group = augroup,
    pattern = 'markdown',
    callback = function(event)
      M.attach(event.buf)
    end,
  })
  -- `didSave` must follow the exact change it saves.
  vim.api.nvim_create_autocmd('BufWritePre', {
    group = augroup,
    callback = function(event)
      flush(event.buf)
    end,
  })
  vim.api.nvim_create_autocmd('LspDetach', {
    group = augroup,
    callback = function(event)
      local client = vim.lsp.get_client_by_id(event.data.client_id)
      if client and client.name == SERVER_NAME then
        untrack_exact(event.buf)
        untrack_caret(event.buf)
        M.hide_queue_tree(event.buf)
      end
    end,
  })
  -- A buffer outside a project attaches once a save gives it a session marker.
  vim.api.nvim_create_autocmd('BufWritePost', {
    group = augroup,
    pattern = { '*.md', '*.markdown' },
    callback = function(event)
      if not M.client(event.buf) then
        M.attach(event.buf)
      end
    end,
  })
end

--- Configure the client. Calling it again replaces the options.
function M.setup(opts)
  M.config = vim.tbl_deep_extend('force', vim.deepcopy(defaults), opts or {})
  define_visual_highlights()
  create_commands()
  create_autocmds()
  -- Buffers already open when the client loads.
  if M.config.autostart then
    for _, bufnr in ipairs(vim.api.nvim_list_bufs()) do
      if vim.api.nvim_buf_is_loaded(bufnr) and vim.bo[bufnr].filetype == 'markdown' then
        M.attach(bufnr)
      end
    end
  end
end

return M
