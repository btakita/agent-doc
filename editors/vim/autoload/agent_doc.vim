vim9script
# agent-doc for Vim: the bridge-tier client of `editors/EDITOR-API.md`.
#
# The client keeps no CRDT state. It starts the agent-doc editor bridge
# (`agent-doc editor-lsp --editor vim`) as a supplemental language server for
# the Markdown buffers of an agent-doc project, speaking the small subset of
# the Language Server Protocol the bridge needs over a `job_start` channel in
# `lsp` mode (Vim has no built-in LSP client). It binds the Run, Start and
# Claim commands to the CLI, and speaks the `agent-doc/*` extensions of
# EDITOR-API.md section 3: the caret (`agent-doc/caret`), the queue view
# (`agent-doc/queueView`), saves on request (`agent-doc/persistCurrent`) and
# the document state (`agent-doc/documentState`). The binary owns every
# decision; this file only gathers the arguments.

const EDITOR_KIND = 'vim'
const INSTALL_DIRS = ['~/bin', '~/.local/bin', '~/.cargo/bin', '/usr/local/bin']
const DEFAULTS = {
  # The agent-doc executable. Empty resolves it from $PATH, then the install
  # directories of `editors/SPEC.md` section 10.
  binary: '',
  # Start the bridge for Markdown buffers on `FileType markdown`.
  autostart: true,
  # A command that reports `[progress] phase=<name>` (`AGENT_DOC_PROGRESS=1`)
  # is stopped only after this long without a new phase, or after the cap.
  progress_idle_ms: 20000,
  progress_cap_ms: 180000,
  # Seconds `agent-doc route` waits for the session to become ready on Run.
  route_wait_for_ready: 120,
  # The caret reaches the bridge (`agent-doc/caret`) this long after it
  # stops moving.
  caret_debounce_ms: 150,
}

# Bridge servers by project root. Each is a dict: `root`, `job`, `channel`,
# `initialized`, `encoding` (the negotiated `positionEncoding`),
# `capabilities` and `server_info` (from `initialize`), `pending` (buffers
# waiting for `initialized`), and `stopping`/`stopped`.
var servers: dict<dict<any>> = {}
# Every server whose job has not exited yet, stopping ones included.
var live: list<dict<any>> = []

# Attached buffers by buffer number. Each is a dict: `bufnr`, `server`, `uri`,
# `version` (of the last `didOpen`/`didChange`), `lines` and `eol` (the text
# the bridge has), `listener`, `anchor` (the earliest change Vim reported
# since then, as [lnum, col]) and `scheduled`.
var docs: dict<dict<any>> = {}

# The option `name`: `g:agent_doc[name]`, else its default.
export def Option(name: string): any
  return get(get(g:, 'agent_doc', {}), name, DEFAULTS[name])
enddef

# The agent-doc executable every command and the bridge run.
export def Binary(): string
  var configured: string = Option('binary')
  if configured != ''
    return configured
  endif
  var found = exepath('agent-doc')
  if found != ''
    return found
  endif
  for dir in INSTALL_DIRS
    var path = expand(dir) .. '/agent-doc'
    if executable(path)
      return path
    endif
  endfor
  return 'agent-doc'
enddef

# The editor version, sent as `clientInfo.version`: `9.1.16` for Vim 9.1
# with patch 16.
export def Version(): string
  return printf('%d.%d.%d', v:version / 100, v:version % 100, v:versionlong % 10000)
enddef

# The editor surface client id (`editors/SPEC.md` section 1b).
export def ClientId(): string
  return EDITOR_KIND .. '-pid:' .. getpid()
enddef

def Notify(message: string, error = false)
  if error
    echohl ErrorMsg
  endif
  echomsg 'agent-doc: ' .. message
  if error
    echohl None
  endif
enddef

def Emit(event: string)
  if exists('#User#' .. event)
    execute 'doautocmd <nomodeline> User ' .. event
  endif
enddef

# ---------------------------------------------------------------------------
# Documents and project roots.
# ---------------------------------------------------------------------------

# The non-empty `agent_doc_session` of a buffer's frontmatter, or ''.
export def SessionId(bufnr: number): string
  var lines = getbufline(bufnr, 1, 200)
  if empty(lines) || lines[0] != '---'
    return ''
  endif
  for line in lines[1 :]
    if line == '---' || line == '...'
      return ''
    endif
    var found = matchlist(line, '^agent_doc_session:\s*\(.\{-}\)\s*$')
    if !empty(found)
      return substitute(substitute(found[1], '^"\(.*\)"$', '\1', ''), "^'\\(.*\\)'$", '\1', '')
    endif
  endfor
  return ''
enddef

# The project root of a file, as the binary resolves it: the nearest
# `.agent-doc` ancestor inside the git toplevel, else the git toplevel, else
# the file's directory. `marked` says whether a `.agent-doc` directory
# decided it.
export def ProjectRoot(path: string): dict<any>
  var start = fnamemodify(path, ':h')
  var dir = start
  var marked = ''
  while true
    if marked == '' && isdirectory(dir .. '/.agent-doc')
      marked = dir
    endif
    if getftype(dir .. '/.git') != ''
      return marked != '' ? {root: marked, marked: true} : {root: dir, marked: false}
    endif
    var parent = fnamemodify(dir, ':h')
    if parent == dir
      break
    endif
    dir = parent
  endwhile
  return marked != '' ? {root: marked, marked: true} : {root: start, marked: false}
enddef

def BufferPath(bufnr: number): string
  if getbufvar(bufnr, '&buftype') != '' || bufname(bufnr) == ''
    return ''
  endif
  return fnamemodify(bufname(bufnr), ':p')
enddef

def RelativePath(root: string, path: string): string
  var prefix = substitute(root, '/$', '', '') .. '/'
  return path[: len(prefix) - 1] == prefix ? path[len(prefix) :] : path
enddef

# A `file://` URI, percent-encoding every byte outside the unreserved set.
def Uri(path: string): string
  var encoded = ''
  for index in range(strlen(path))
    var byte = strpart(path, index, 1)
    encoded ..= byte =~ '^[A-Za-z0-9/._~-]$' ? byte : printf('%%%02X', char2nr(byte, true))
  endfor
  return 'file://' .. encoded
enddef

# The lines of the LSP text: the buffer lines, plus the empty line after a
# final newline. An empty buffer is the empty text.
def Virtual(lines: list<string>, eol: bool): list<string>
  return eol && lines != [''] ? lines + [''] : copy(lines)
enddef

def Text(lines: list<string>, eol: bool): string
  return join(Virtual(lines, eol), "\n")
enddef

def BufferText(bufnr: number): string
  return Text(getbufline(bufnr, 1, '$'), !!getbufvar(bufnr, '&eol'))
enddef

# The exact bytes of the file at `path` (`[]` when it cannot be read, else
# one string).
def DiskText(path: string): list<string>
  if path == '' || !filereadable(path)
    return []
  endif
  return [join(readfile(path, 'b'), "\n")]
enddef

# What Vim last read or wrote, and the file's time then
# (`b:agent_doc_disk`), so a save on request can tell another program's write
# apart (`PersistCurrent`).
export def NoteDisk(bufnr: number)
  var path = BufferPath(bufnr)
  var disk = DiskText(path)
  if !empty(disk)
    setbufvar(bufnr, 'agent_doc_disk', {hash: sha256(disk[0]), time: getftime(path)})
  endif
enddef

# ---------------------------------------------------------------------------
# Position encodings (`utf-8` byte columns, or `utf-16` code units).
# ---------------------------------------------------------------------------

def ToCharacter(encoding: string, line: string, byte: number): number
  return encoding == 'utf-16' ? utf16idx(line, byte) : byte
enddef

def FromCharacter(encoding: string, line: string, character: number): number
  if encoding != 'utf-16'
    return min([character, strlen(line)])
  endif
  var byte = byteidx(line, character, true)
  return byte < 0 ? strlen(line) : byte
enddef

# The LSP position of byte `offset` of `text`.
def PositionAt(encoding: string, text: string, offset: number): dict<number>
  var before = strpart(text, 0, offset)
  var start = strridx(before, "\n") + 1
  var prefix = strpart(before, start)
  return {line: count(before, "\n"), character: ToCharacter(encoding, prefix, strlen(prefix))}
enddef

# The start byte of the character holding byte `offset` of `text`.
def CharStart(text: string, offset: number): number
  if offset <= 0 || offset >= strlen(text) || strpart(text, offset, 1) !~ '^[\x80-\xbf]$'
    return offset
  endif
  return byteidx(text, charidx(text, offset))
enddef

# ---------------------------------------------------------------------------
# The bridge: a language server over a job channel in `lsp` mode.
# ---------------------------------------------------------------------------

def Send(server: dict<any>, message: dict<any>)
  if !server.stopped && ch_status(server.channel) == 'open'
    ch_sendexpr(server.channel, message)
  endif
enddef

def Request(server: dict<any>, method: string, params: any, Callback: func(dict<any>))
  if server.stopped || ch_status(server.channel) != 'open'
    Callback({error: {code: -32099, message: 'the bridge is not running'}})
    return
  endif
  ch_sendexpr(server.channel, {method: method, params: params},
    {callback: (_, response) => Callback(response)})
enddef

def Reply(server: dict<any>, id: any, result: any)
  Send(server, {id: id, result: result})
enddef

def ClientCapabilities(): dict<any>
  return {
    general: {positionEncodings: ['utf-8', 'utf-16']},
    workspace: {applyEdit: true, workspaceEdit: {documentChanges: true}},
    textDocument: {synchronization: {didSave: true, dynamicRegistration: false}},
    window: {showMessage: {}},
    # The bridge-to-editor `agent-doc/*` messages this client handles.
    experimental: {agentDoc: {persistCurrent: true, documentState: true}},
  }
enddef

# Whether the bridge serves an `agent-doc/*` extension (`caret`,
# `queueView`, `persistCurrent`, `documentState`).
def Serves(server: dict<any>, extension: string): bool
  var experimental = get(server.capabilities, 'experimental', {})
  var agent_doc = type(experimental) == v:t_dict ? get(experimental, 'agentDoc', {}) : {}
  var served = type(agent_doc) == v:t_dict ? get(agent_doc, extension, false) : false
  return type(served) == v:t_bool && served
enddef

def StartServer(root: string): dict<any>
  var server: dict<any> = {
    root: root, initialized: false, encoding: 'utf-16', capabilities: {},
    server_info: {}, pending: [], stopping: false, stopped: false,
  }
  server.job = job_start([Binary(), 'editor-lsp', '--editor', EDITOR_KIND], {
    cwd: root,
    in_mode: 'lsp',
    out_mode: 'lsp',
    err_mode: 'nl',
    out_cb: (_, message) => OnMessage(server, message),
    err_cb: (_, _) => 0,
    exit_cb: (_, status) => OnExit(server, status),
    stoponexit: 'term',
  })
  if job_status(server.job) != 'run'
    server.stopped = true
    Notify('could not start ' .. Binary() .. ' editor-lsp', true)
    return server
  endif
  server.channel = job_getchannel(server.job)
  servers[root] = server
  add(live, server)
  Request(server, 'initialize', {
    processId: getpid(),
    clientInfo: {name: 'Vim', version: Version()},
    rootUri: Uri(root),
    rootPath: root,
    workspaceFolders: [{uri: Uri(root), name: fnamemodify(root, ':t')}],
    capabilities: ClientCapabilities(),
  }, (response) => OnInitialized(server, response))
  return server
enddef

def OnInitialized(server: dict<any>, response: dict<any>)
  if has_key(response, 'error') || type(get(response, 'result', v:null)) != v:t_dict
    Notify('the bridge refused initialize: ' .. string(get(response, 'error', response)), true)
    StopServer(server)
    return
  endif
  server.capabilities = get(response.result, 'capabilities', {})
  server.server_info = get(response.result, 'serverInfo', {})
  server.encoding = get(server.capabilities, 'positionEncoding', 'utf-16')
  if index(['utf-8', 'utf-16'], server.encoding) < 0
    Notify('the bridge chose position encoding ' .. server.encoding .. ', which this client does not speak', true)
    StopServer(server)
    return
  endif
  Send(server, {method: 'initialized', params: {}})
  server.initialized = true
  var pending = server.pending
  server.pending = []
  for bufnr in pending
    if has_key(docs, bufnr) && docs[bufnr].server is server
      DidOpen(docs[bufnr])
    endif
  endfor
enddef

def OnExit(server: dict<any>, status: number)
  server.stopped = true
  filter(live, (_, other) => other isnot server)
  if get(servers, server.root, {}) is server
    remove(servers, server.root)
  endif
  for doc in values(docs)
    if doc.server is server
      Untrack(doc)
    endif
  endfor
  if !server.stopping
    Notify(printf('the bridge for %s exited with status %d', server.root, status), true)
  endif
enddef

def StopServer(server: dict<any>)
  if server.stopping || server.stopped
    return
  endif
  server.stopping = true
  if get(servers, server.root, {}) is server
    remove(servers, server.root)
  endif
  for doc in values(docs)
    if doc.server is server
      SendChanges(doc)
      Untrack(doc)
    endif
  endfor
  Request(server, 'shutdown', v:null, (_) => {
    Send(server, {method: 'exit'})
  })
  timer_start(3000, (_) => {
    if !server.stopped
      job_stop(server.job, 'kill')
    endif
  })
enddef

def OnMessage(server: dict<any>, message: dict<any>)
  var method: string = get(message, 'method', '')
  if method == ''
    return
  endif
  var params = get(message, 'params', {})
  if !has_key(message, 'id')
    if method == 'agent-doc/documentState'
      DocumentState(params)
    elseif method == 'window/showMessage'
      Notify(get(params, 'message', ''), get(params, 'type', 3) == 1)
    endif
    return
  endif
  if method == 'workspace/applyEdit'
    Reply(server, message.id, ApplyWorkspaceEdit(server, get(params, 'edit', {})))
  elseif method == 'agent-doc/persistCurrent'
    Reply(server, message.id, PersistCurrent(params))
  elseif method == 'workspace/configuration'
    Reply(server, message.id, map(copy(get(params, 'items', [])), (_, _) => v:null))
  elseif index(['client/registerCapability', 'client/unregisterCapability',
      'window/workDoneProgress/create', 'window/showMessageRequest'], method) >= 0
    Reply(server, message.id, v:null)
  else
    Send(server, {id: message.id, error: {code: -32601, message: 'unsupported: ' .. method}})
  endif
enddef

# ---------------------------------------------------------------------------
# Buffers.
# ---------------------------------------------------------------------------

def DocForUri(uri: string): dict<any>
  for doc in values(docs)
    if doc.uri == uri
      return doc
    endif
  endfor
  return {}
enddef

def DidOpen(doc: dict<any>)
  var bufnr: number = doc.bufnr
  doc.lines = getbufline(bufnr, 1, '$')
  doc.eol = !!getbufvar(bufnr, '&eol')
  doc.version = 1
  doc.anchor = []
  doc.listener = listener_add(OnListener, bufnr)
  Send(doc.server, {method: 'textDocument/didOpen', params: {textDocument: {
    uri: doc.uri, languageId: 'markdown', version: doc.version, text: Text(doc.lines, doc.eol),
  }}})
  if Serves(doc.server, 'caret')
    execute printf('augroup agent_doc_caret_%d', bufnr)
    autocmd!
    execute printf('autocmd CursorMoved,CursorMovedI <buffer=%d> CaretMoved(%d)', bufnr, bufnr)
    augroup END
  endif
enddef

# Stop tracking a buffer without telling the bridge (its server stopped).
def Untrack(doc: dict<any>)
  var bufnr: number = doc.bufnr
  if get(doc, 'listener', 0) > 0
    listener_remove(doc.listener)
    doc.listener = 0
  endif
  if get(doc, 'caret_timer', 0) > 0
    timer_stop(doc.caret_timer)
  endif
  if exists('#agent_doc_caret_' .. bufnr)
    execute printf('augroup agent_doc_caret_%d | autocmd! | augroup END', bufnr)
    execute 'augroup! agent_doc_caret_' .. bufnr
  endif
  if get(docs, bufnr, {}) is doc
    remove(docs, bufnr)
  endif
enddef

# Start (or reuse) the bridge for a Markdown buffer. Every Markdown buffer of
# an agent-doc project attaches, so a buffer that gains a session marker
# attaches as it is typed; the bridge itself keeps every buffer without one a
# strict no-op. Outside a project only a session document attaches.
export def Attach(bufnr: number)
  if has_key(docs, bufnr) || !bufloaded(bufnr)
    return
  endif
  var path = BufferPath(bufnr)
  if path == ''
    return
  endif
  var project = ProjectRoot(path)
  if !project.marked && SessionId(bufnr) == ''
    return
  endif
  var server = get(servers, project.root, {})
  if empty(server)
    server = StartServer(project.root)
    if server.stopped
      return
    endif
  endif
  var doc: dict<any> = {bufnr: bufnr, server: server, uri: Uri(path), version: 0, lines: [], eol: true,
    listener: 0, anchor: [], scheduled: false, caret_timer: 0}
  docs[bufnr] = doc
  if empty(getbufvar(bufnr, 'agent_doc_disk', {})) && !getbufvar(bufnr, '&modified')
    NoteDisk(bufnr)
  endif
  if server.initialized
    DidOpen(doc)
  else
    add(server.pending, bufnr)
  endif
enddef

# Vim read the file into the buffer (`BufReadPost`). For an attached buffer
# that is a reload of a file another program wrote ('autoread', or the
# operator's "Load" at the conflict prompt): the client reports it as a
# reopen, as Neovim's does, `didClose` and then `didOpen` of the reloaded
# text, which the bridge reads as a stale opening of the disk revision and
# answers with canonical. Sent as a change, the reload would be the
# operator's edit.
export def ReadPost(bufnr: number)
  NoteDisk(bufnr)
  var doc = get(docs, bufnr, {})
  if empty(doc) || doc.listener == 0 || !bufloaded(bufnr)
    return
  endif
  if getbufline(bufnr, 1, '$') == doc.lines && !!getbufvar(bufnr, '&eol') == doc.eol
    return
  endif
  Detach(bufnr)
  Attach(bufnr)
enddef

# The buffer is unloaded: `didClose`.
export def Detach(bufnr: number)
  var doc = get(docs, bufnr, {})
  if empty(doc)
    return
  endif
  var opened = doc.listener > 0
  Untrack(doc)
  if opened
    Send(doc.server, {method: 'textDocument/didClose', params: {textDocument: {uri: doc.uri}}})
  endif
enddef

# Stop the bridge serving a buffer (every buffer of its root detaches), as a
# client reload does.
export def Stop(bufnr: number)
  var doc = get(docs, bufnr, {})
  if !empty(doc)
    StopServer(doc.server)
  endif
enddef

export def StopAll()
  for server in values(servers)
    StopServer(server)
  endfor
enddef

# The bridge client of a buffer: `initialized`, `encoding`, `server_info` and
# `stopped`, or {} when none serves it.
export def Client(bufnr: number): dict<any>
  var doc = get(docs, bufnr, {})
  if empty(doc)
    return {}
  endif
  var server = doc.server
  return {initialized: server.initialized && doc.listener > 0, encoding: server.encoding,
    server_info: server.server_info, stopped: server.stopped}
enddef

# Whether every bridge this client started has exited.
export def AllStopped(): bool
  return empty(live)
enddef

# What the bridge has of a buffer: `uri`, `version` and `text`.
export def Document(bufnr: number): dict<any>
  var doc = get(docs, bufnr, {})
  if empty(doc)
    return {}
  endif
  SendChanges(doc)
  return {uri: doc.uri, version: doc.version, text: Text(doc.lines, doc.eol)}
enddef

# ---------------------------------------------------------------------------
# Exact splices (`bounded_editor_splices_v1`, EDITOR-API.md section 3.2).
#
# A `listener_add` callback names the changed lines and the first changed
# column of each change, not the text, and Vim may call it in the middle of
# an operation (a line join has copied the next line but not deleted it yet).
# So the callback only keeps the earliest change it was told of, and the
# change is sent once Vim has finished: the buffer against the text the
# bridge has, starting at that change. That is one bounded splice: the
# earliest change fixes its start, so an edit inside repeated text is
# reported where it was made, and the common tail fixes its end.
# ---------------------------------------------------------------------------

def OnListener(bufnr: number, start: number, end: number, added: number, changes: list<dict<any>>)
  var doc = get(docs, bufnr, {})
  if empty(doc) || doc.listener == 0
    return
  endif
  for change in changes
    var at = [change.lnum, change.col]
    if empty(doc.anchor) || at[0] < doc.anchor[0] || (at[0] == doc.anchor[0] && at[1] < doc.anchor[1])
      doc.anchor = at
    endif
  endfor
  if !doc.scheduled
    doc.scheduled = true
    timer_start(0, (_) => SendChanges(doc))
  endif
enddef

# The byte offset of `[lnum, col]` (1-based) in the text of `lines`.
def OffsetOf(lines: list<string>, lnum: number, col: number): number
  var offset = lnum <= 1 ? 0 : strlen(join(lines[: min([lnum - 1, len(lines)]) - 1], "\n")) + 1
  return offset + col - 1
enddef

# Send what changed since the bridge last heard, as one `didChange`.
def SendChanges(doc: dict<any>)
  doc.scheduled = false
  if doc.listener == 0 || get(docs, doc.bufnr, {}) isnot doc || !bufloaded(doc.bufnr)
    return
  endif
  var anchor = doc.anchor
  doc.anchor = []
  var lines = getbufline(doc.bufnr, 1, '$')
  var eol = !!getbufvar(doc.bufnr, '&eol')
  var old = Text(doc.lines, doc.eol)
  var new = Text(lines, eol)
  if old ==# new
    doc.lines = lines
    doc.eol = eol
    return
  endif
  var old_len = strlen(old)
  var new_len = strlen(new)
  var limit = min([old_len, new_len])
  # The start: the earliest reported change, while the text before it is
  # unchanged; else the end of the common head.
  var start = empty(anchor) ? 0 : min([OffsetOf(doc.lines, anchor[0], anchor[1]), limit])
  if strpart(old, 0, start) !=# strpart(new, 0, start)
    var low = 0
    var high = start
    while low < high
      var middle = (low + high + 1) / 2
      if strpart(old, 0, middle) ==# strpart(new, 0, middle)
        low = middle
      else
        high = middle - 1
      endif
    endwhile
    start = low
  endif
  start = CharStart(old, start)
  # The end: the longest common tail after the start.
  var low = 0
  var high = limit - start
  while low < high
    var middle = (low + high + 1) / 2
    if strpart(old, old_len - middle) ==# strpart(new, new_len - middle)
      low = middle
    else
      high = middle - 1
    endif
  endwhile
  var old_end = old_len - low
  var aligned = CharStart(old, old_end)
  if aligned < old_end
    # Inside a character: end after it instead.
    old_end = byteidx(old, charidx(old, aligned) + 1)
  endif
  var new_end = new_len - (old_len - old_end)
  # Inside a replacement, the head both sides still share.
  while start < old_end && start < new_end && strpart(old, start, 1) ==# strpart(new, start, 1)
    start += 1
  endwhile
  start = CharStart(old, start)
  var encoding: string = doc.server.encoding
  doc.version += 1
  Send(doc.server, {method: 'textDocument/didChange', params: {
    textDocument: {uri: doc.uri, version: doc.version},
    contentChanges: [{
      range: {start: PositionAt(encoding, old, start), end: PositionAt(encoding, old, old_end)},
      text: strpart(new, start, new_end - start),
    }],
  }})
  doc.lines = lines
  doc.eol = eol
enddef

# Send the buffer's changes now: before a save (so `didSave` follows the
# change it saves), the caret, or a request about the buffer.
export def Flush(bufnr: number)
  var doc = get(docs, bufnr, {})
  if !empty(doc) && doc.listener > 0
    listener_flush(bufnr)
    SendChanges(doc)
  endif
enddef

# ---------------------------------------------------------------------------
# Deliveries: `workspace/applyEdit`.
# ---------------------------------------------------------------------------

def ComparePositions(a: list<number>, b: list<number>): number
  return a[0] != b[0] ? a[0] - b[0] : a[1] - b[1]
enddef

# Where a caret at `[line, byte]` lands after an edit of `[start, end)` that
# leaves `last` bytes of new text on the line where the edit now ends and
# shifts later lines by `shift`: unmoved before the edit, on the same
# character after it, at the start inside it.
def MovePosition(at: list<number>, start: list<number>, end: list<number>, last: number, shift: number): list<number>
  if ComparePositions(at, start) < 0
    return at
  elseif ComparePositions(at, end) < 0
    return start
  endif
  return [at[0] + shift, at[0] == end[0] ? last + at[1] - end[1] : at[1]]
enddef

# Apply one TextEdit to the buffer with the fewest line changes, keeping every
# window's caret on its character. Returns false when the edit's range is
# outside the buffer.
def ApplyTextEdit(doc: dict<any>, edit: dict<any>, carets: dict<list<number>>): bool
  var bufnr: number = doc.bufnr
  var encoding: string = doc.server.encoding
  var eol = !!getbufvar(bufnr, '&eol')
  var lines = getbufline(bufnr, 1, '$')
  var virtual = Virtual(lines, eol)
  var range = edit.range
  var start_line: number = range.start.line
  var end_line: number = range.end.line
  if start_line > end_line || end_line >= len(virtual)
    return false
  endif
  var start_byte = FromCharacter(encoding, virtual[start_line], range.start.character)
  var end_byte = FromCharacter(encoding, virtual[end_line], range.end.character)
  var tail = strpart(virtual[end_line], end_byte)
  var inserted = split(strpart(virtual[start_line], 0, start_byte) .. edit.newText .. tail, "\n", true)
  var updated = virtual[: start_line - 1] + inserted + virtual[end_line + 1 :]
  if start_line == 0
    updated = inserted + virtual[end_line + 1 :]
  endif
  # Back to buffer lines and 'eol'.
  var new_eol = eol
  if len(updated) > 1 && updated[-1] == ''
    new_eol = true
    remove(updated, -1)
  elseif updated != ['']
    new_eol = false
  endif
  # Replace only the lines that differ.
  var head = 0
  var limit = min([len(lines), len(updated)])
  while head < limit && lines[head] ==# updated[head]
    head += 1
  endwhile
  var tail_count = 0
  while tail_count < limit - head && lines[-1 - tail_count] ==# updated[-1 - tail_count]
    tail_count += 1
  endwhile
  var old_count = len(lines) - head - tail_count
  var new_count = len(updated) - head - tail_count
  var common = min([old_count, new_count])
  if common > 0
    setbufline(bufnr, head + 1, updated[head : head + common - 1])
  endif
  if new_count > common
    appendbufline(bufnr, head + common, updated[head + common : head + new_count - 1])
  elseif old_count > common
    silent deletebufline(bufnr, head + common + 1, head + old_count)
  endif
  if new_eol != eol
    setbufvar(bufnr, '&eol', new_eol)
  endif
  var shift = len(inserted) - 1 - (end_line - start_line)
  var last = strlen(inserted[-1]) - strlen(tail)
  for [winid, at] in items(carets)
    carets[winid] = MovePosition(at, [start_line, start_byte], [end_line, end_byte], last, shift)
  endfor
  return true
enddef

# Apply a document's TextEdits (all against the text before any of them), as
# one undo step, without moving a caret off its character or touching any
# window, buffer or viewport choice.
def ApplyEdits(doc: dict<any>, edits: list<dict<any>>): bool
  var bufnr: number = doc.bufnr
  var carets: dict<list<number>> = {}
  for winid in win_findbuf(bufnr)
    var position = getcurpos(winid)
    carets[winid] = [position[1] - 1, position[2] - 1]
  endfor
  var ordered = sort(copy(edits), (a, b) => ComparePositions(
    [b.range.start.line, b.range.start.character], [a.range.start.line, a.range.start.character]))
  for edit in ordered
    if !ApplyTextEdit(doc, edit, carets)
      return false
    endif
  endfor
  for [winid, at] in items(carets)
    win_execute(str2nr(winid), printf('cursor(%d, %d)', at[0] + 1, at[1] + 1))
  endfor
  return true
enddef

# `workspace/applyEdit`, refusing a versioned edit the buffer has moved past.
# The buffer's pending typing is sent first, so an edit made against text the
# bridge had not seen yet is refused, and the bridge projects it again from
# the buffer the editor now shows (EDITOR-API.md section 3.2). The echo of an
# applied edit is sent at once, as its own `didChange`.
def ApplyWorkspaceEdit(server: dict<any>, edit: dict<any>): dict<any>
  var targets: list<list<any>> = []
  for change in get(edit, 'documentChanges', [])
    if !has_key(change, 'textDocument') || !has_key(change, 'edits')
      return {applied: false, failureReason: 'only text edits are supported'}
    endif
    add(targets, [change.textDocument.uri, get(change.textDocument, 'version', v:null), change.edits])
  endfor
  for [uri, edits] in items(get(edit, 'changes', {}))
    add(targets, [uri, v:null, edits])
  endfor
  for [uri, version, _] in targets
    var doc = DocForUri(uri)
    if empty(doc) || doc.server isnot server
      return {applied: false, failureReason: 'no such buffer: ' .. uri}
    endif
    Flush(doc.bufnr)
    if version != v:null && version != doc.version
      return {applied: false, failureReason: printf('the buffer is at version %d, not %d', doc.version, version)}
    endif
  endfor
  for [uri, _, edits] in targets
    var doc = DocForUri(uri)
    if !ApplyEdits(doc, edits)
      Flush(doc.bufnr)
      return {applied: false, failureReason: 'the edit is outside the buffer'}
    endif
    Flush(doc.bufnr)
  endfor
  return {applied: true}
enddef

# ---------------------------------------------------------------------------
# Saves: `didSave`, and `agent-doc/persistCurrent` (EDITOR-API.md section 3.4).
# ---------------------------------------------------------------------------

export def DidSave(bufnr: number)
  var doc = get(docs, bufnr, {})
  if empty(doc) || doc.listener == 0
    Attach(bufnr)
    return
  endif
  Flush(bufnr)
  Send(doc.server, {method: 'textDocument/didSave', params: {
    textDocument: {uri: doc.uri}, text: Text(doc.lines, doc.eol),
  }})
enddef

# Save the buffer only while it shows exactly the revision the controller
# asks to persist (the same version, content hash and byte length). The answer
# is `saved`, `rejected` (the buffer shows another revision; nothing is
# written) or `deferred` (the buffer could not be written now; the controller
# asks again). Another program wrote the file since Vim read or wrote it:
# `:write`, even `:write!`, would ask whether to overwrite that write (or,
# once Vim has noticed the change, overwrite it silently), so the save waits
# for the operator's own conflict flow. If the file already holds exactly
# this text, the revision is on disk: the buffer is marked saved without a
# write, and Vim reads the file again so its own checks do not ask later.
export def PersistCurrent(params: dict<any>): dict<any>
  var document = get(params, 'textDocument', {})
  var doc = DocForUri(get(document, 'uri', ''))
  if empty(doc) || !bufloaded(doc.bufnr)
    return {outcome: 'rejected', reason: 'the buffer is not loaded'}
  endif
  Flush(doc.bufnr)
  var version = get(document, 'version', v:null)
  if version != v:null && version != doc.version
    return {outcome: 'rejected', reason: printf('the buffer is at version %d, not %s', doc.version, version)}
  endif
  var text = BufferText(doc.bufnr)
  if strlen(text) != get(params, 'expectedContentLength', -1) || sha256(text) !=# get(params, 'expectedContentHash', '')
    return {outcome: 'rejected', reason: 'the buffer shows another revision'}
  endif
  var windows = win_findbuf(doc.bufnr)
  if empty(windows)
    return {outcome: 'deferred', reason: 'the buffer is not shown in a window'}
  endif
  var path = BufferPath(doc.bufnr)
  var disk = DiskText(path)
  var known: dict<any> = getbufvar(doc.bufnr, 'agent_doc_disk', {})
  if !empty(disk) && !empty(known)
      && (sha256(disk[0]) !=# known.hash || getftime(path) != known.time)
    if disk[0] !=# text
      return {outcome: 'deferred', reason: 'the file changed on disk'}
    endif
    # Vim still holds the file's older time, and would ask at its next
    # timestamp check or `:write`: reload the identical file, unmodified and
    # with 'autoread', which reads its time without asking.
    var autoread = getbufvar(doc.bufnr, '&autoread')
    setbufvar(doc.bufnr, '&modified', 0)
    setbufvar(doc.bufnr, '&autoread', 1)
    win_execute(windows[0], 'silent checktime ' .. doc.bufnr)
    if autoread == &g:autoread
      win_execute(windows[0], 'setlocal autoread<')
    else
      setbufvar(doc.bufnr, '&autoread', autoread)
    endif
    if getbufvar(doc.bufnr, '&modified') || BufferText(doc.bufnr) !=# text
      return {outcome: 'deferred', reason: 'the file changed while it was read'}
    endif
    Send(doc.server, {method: 'textDocument/didSave', params: {
      textDocument: {uri: doc.uri}, text: text,
    }})
    return {outcome: 'saved', reason: 'the file already holds the revision'}
  endif
  try
    win_execute(windows[0], 'silent write')
  catch
    return {outcome: 'deferred', reason: v:exception}
  endtry
  return getbufvar(doc.bufnr, '&modified') ? {outcome: 'deferred', reason: 'the write did not finish'} : {outcome: 'saved'}
enddef

# ---------------------------------------------------------------------------
# `agent-doc/documentState` (EDITOR-API.md section 3.6): the buffer's attach
# and replica health, kept in `b:agent_doc_state` and announced with
# `User AgentDocState`.
# ---------------------------------------------------------------------------

def DocumentState(params: dict<any>)
  var doc = DocForUri(get(get(params, 'textDocument', {}), 'uri', ''))
  if empty(doc)
    return
  endif
  setbufvar(doc.bufnr, 'agent_doc_state', params)
  g:agent_doc_state_event = {buf: doc.bufnr, state: params}
  Emit('AgentDocState')
enddef

# A short status-line item for a buffer (0: the current one): empty unless
# the bridge reported its state.
export def Statusline(bufnr = 0): string
  var state = getbufvar(bufnr == 0 ? bufnr('%') : bufnr, 'agent_doc_state', v:null)
  if type(state) != v:t_dict
    return ''
  endif
  if get(state, 'attachment', '') != 'attached'
    return 'agent-doc: ' .. get(state, 'attachment', 'unknown')
  endif
  var delivery = get(state, 'delivery', '')
  if delivery == 'pending'
    return 'agent-doc: delivering'
  elseif delivery == 'stalled'
    return 'agent-doc: delivery stalled'
  endif
  return 'agent-doc'
enddef

# ---------------------------------------------------------------------------
# `agent-doc/caret` (EDITOR-API.md section 3.3): the caret and the visual
# selection, sent `caret_debounce_ms` after the cursor stops moving. The
# buffer's changes go first, so the position names text the bridge has.
# ---------------------------------------------------------------------------

export def CaretMoved(bufnr: number)
  var doc = get(docs, bufnr, {})
  if empty(doc)
    return
  endif
  if doc.caret_timer > 0
    timer_stop(doc.caret_timer)
  endif
  doc.caret_timer = timer_start(Option('caret_debounce_ms'), (_) => SendCaret(doc))
enddef

def SendCaret(doc: dict<any>)
  doc.caret_timer = 0
  if get(docs, doc.bufnr, {}) isnot doc || doc.listener == 0
    return
  endif
  var windows = win_findbuf(doc.bufnr)
  if empty(windows)
    return
  endif
  var winid = index(windows, win_getid()) >= 0 ? win_getid() : windows[0]
  Flush(doc.bufnr)
  var encoding: string = doc.server.encoding
  var Position = (lnum: number, col: number): dict<number> => {
    var line = get(getbufline(doc.bufnr, lnum), 0, '')
    return {line: lnum - 1, character: ToCharacter(encoding, line, min([col - 1, strlen(line)]))}
  }
  var cursor = getcurpos(winid)
  var params: dict<any> = {textDocument: {uri: doc.uri}, position: Position(cursor[1], cursor[2])}
  if winid == win_getid() && mode() =~ "^[vV\<C-V>]"
    var anchor = getpos('v')
    params.selection = {start: Position(anchor[1], anchor[2]), end: params.position}
  endif
  Send(doc.server, {method: 'agent-doc/caret', params: params})
enddef

# ---------------------------------------------------------------------------
# Commands (EDITOR-API.md section 3.5). Clients never type into tmux.
# ---------------------------------------------------------------------------

def Context(): dict<any>
  var bufnr = bufnr('%')
  var path = BufferPath(bufnr)
  if path == '' || &filetype != 'markdown'
    Notify('the current buffer is not a Markdown file', true)
    return {}
  endif
  var root: string = ProjectRoot(path).root
  return {bufnr: bufnr, path: path, root: root, rel: RelativePath(root, path)}
enddef

def SaveBuffer(bufnr: number)
  if getbufvar(bufnr, '&modified')
    var windows = win_findbuf(bufnr)
    if !empty(windows)
      win_execute(windows[0], 'silent write')
    endif
  endif
enddef

# Run one CLI invocation from the project root and call `Done` with its
# result (`argv`, `code`, `stdout`, `stderr`, `timed_out`, `last_phase`).
# With `progress`, the command reports its bootstrap phases on stderr and is
# stopped only after `progress_idle_ms` without one, or after
# `progress_cap_ms` (`editors/SPEC.md` section 1b, `#starttimeoutload`).
def Cli(args: list<string>, cwd: string, progress: bool, Done: func(dict<any>))
  var argv = [Binary()] + args
  var state: dict<any> = {
    argv: argv, code: -1, stdout: [], errors: [], timed_out: false, last_phase: '',
    exited: false, closed: false, started: reltime(), activity: reltime(), timer: 0,
  }
  var Complete = () => {
    if !state.exited || !state.closed
      return
    endif
    if state.timer > 0
      timer_stop(state.timer)
    endif
    Done({argv: argv, code: state.code, stdout: join(state.stdout, "\n"),
      stderr: join(state.errors, "\n"), timed_out: state.timed_out, last_phase: state.last_phase})
  }
  var job = job_start(argv, {
    cwd: cwd,
    env: progress ? {AGENT_DOC_PROGRESS: '1'} : {},
    in_io: 'null',
    out_mode: 'nl',
    err_mode: 'nl',
    out_cb: (_, line) => add(state.stdout, line),
    err_cb: (_, line) => {
      var phase = matchstr(line, '^\[progress\] phase=\zs\S\+')
      if phase != ''
        state.last_phase = phase
        state.activity = reltime()
      else
        add(state.errors, line)
      endif
    },
    exit_cb: (_, status) => {
      state.code = status
      state.exited = true
      Complete()
    },
    close_cb: (_) => {
      state.closed = true
      Complete()
    },
  })
  if job_status(job) != 'run' && job_status(job) != 'dead'
    Done({argv: argv, code: -1, stdout: '', stderr: 'could not start ' .. argv[0], timed_out: false, last_phase: ''})
    return
  endif
  if progress
    state.timer = timer_start(1000, (_) => {
      if reltimefloat(reltime(state.activity)) * 1000 > Option('progress_idle_ms')
          || reltimefloat(reltime(state.started)) * 1000 > Option('progress_cap_ms')
        state.timed_out = true
        job_stop(job, 'term')
      endif
    }, {repeat: -1})
  endif
enddef

def DescribeFailure(result: dict<any>): string
  if result.timed_out
    return 'timed out after phase ' .. (result.last_phase == '' ? 'none' : result.last_phase)
  endif
  var detail = trim(result.stderr != '' ? result.stderr : result.stdout)
  return detail != '' ? detail : printf('exit status %d', result.code)
enddef

# Finish one action: report the outcome and announce it with
# `User AgentDocCommand` (`g:agent_doc_command`: action, argv, code, ...).
def Finish(action: string, result: dict<any>)
  if result.code == 0 && !result.timed_out
    var output = trim(result.stdout)
    Notify(output != '' ? output : action .. ' done')
  else
    Notify(action .. ' failed: ' .. DescribeFailure(result), true)
  endif
  g:agent_doc_command = extend({action: action}, result)
  Emit('AgentDocCommand')
enddef

# Run (submit): save, start the document's pane, then route the plain
# `agent-doc <FILE>` reopen to it (`editors/SPEC.md` section 1).
export def Run()
  var ctx = Context()
  if empty(ctx)
    return
  endif
  SaveBuffer(ctx.bufnr)
  Cli(['tmux', 'start', ctx.rel], ctx.root, true, (started) => {
    if started.code != 0 || started.timed_out
      Finish('run', started)
      return
    endif
    Cli(['route', ctx.rel, '--dispatch-only', '--plain-trigger', '--wait-for-ready',
      string(Option('route_wait_for_ready'))], ctx.root, false, (routed) => Finish('run', routed))
  })
enddef

# Start Agent Doc: save, then start agent-doc in the document's pane and
# return (`editors/SPEC.md` section 1b).
export def Start()
  var ctx = Context()
  if empty(ctx)
    return
  endif
  SaveBuffer(ctx.bufnr)
  Cli(['tmux', 'start', ctx.rel, '--client-id', ClientId()], ctx.root, true, (result) => Finish('start', result))
enddef

def Holds(node: list<any>, winid: number): bool
  if node[0] == 'leaf'
    return node[1] == winid
  endif
  for child in node[1]
    if Holds(child, winid)
      return true
    endif
  endfor
  return false
enddef

# The split a window is in: the side it takes in the tab page's top-level
# layout, or '' when the window is alone or in the middle.
export def SplitPosition(winid = 0): string
  var window = winid == 0 ? win_getid() : winid
  var layout = winlayout()
  if layout[0] == 'leaf'
    return ''
  endif
  var children: list<any> = layout[1]
  var sides = layout[0] == 'row' ? ['left', 'right'] : ['top', 'bottom']
  if Holds(children[0], window)
    return sides[0]
  elseif Holds(children[-1], window)
    return sides[1]
  endif
  return ''
enddef

# Claim: bind the document to the pane at the window's split position
# (`editors/SPEC.md` section 2).
export def Claim(position = '')
  var ctx = Context()
  if empty(ctx)
    return
  endif
  var side = position != '' ? position : SplitPosition()
  var args = ['claim', ctx.rel]
  if side != ''
    args += ['--position', side]
  endif
  Cli(args, ctx.root, false, (result) => Finish('claim', result))
enddef

export def ClaimComplete(..._: list<any>): string
  return "left\nright\ntop\nbottom"
enddef

# ---------------------------------------------------------------------------
# The queue view (EDITOR-API.md section 3.6): `agent-doc/queueView` of the
# live buffer, in a scratch split. `<CR>` on a row jumps to it.
# ---------------------------------------------------------------------------

def AnnounceQueue(data: dict<any>)
  g:agent_doc_queue = data
  Emit('AgentDocQueue')
enddef

def ShowQueue(source: number, view: dict<any>): number
  var name = 'agent-doc://queue/' .. bufname(source)
  var bufnr = bufnr(name)
  if bufnr <= 0
    bufnr = bufadd(name)
    bufload(bufnr)
    setbufvar(bufnr, '&buftype', 'nofile')
    setbufvar(bufnr, '&bufhidden', 'hide')
    setbufvar(bufnr, '&swapfile', false)
    setbufvar(bufnr, '&buflisted', false)
  endif
  var lines = split(get(view, 'text', ''), "\n", true)
  if !empty(lines) && lines[-1] == ''
    remove(lines, -1)
  endif
  setbufvar(bufnr, '&modifiable', true)
  silent deletebufline(bufnr, 1, '$')
  setbufline(bufnr, 1, lines)
  setbufvar(bufnr, '&modifiable', false)
  setbufvar(bufnr, 'agent_doc_queue', {source: source, lines: get(view, 'lines', [])})
  if empty(win_findbuf(bufnr))
    execute 'botright sbuffer ' .. bufnr
    setlocal filetype=agentdocqueue
    nnoremap <buffer> <silent> <CR> <ScriptCmd>QueueJump()<CR>
  endif
  return bufnr
enddef

def QueueJump()
  var view = get(b:, 'agent_doc_queue', {})
  var rows: list<any> = get(view, 'lines', [])
  var row = get(rows, line('.') - 1, {})
  var targets = empty(view) ? [] : win_findbuf(view.source)
  if type(row) == v:t_dict && get(row, 'line', 0) > 0 && !empty(targets)
    win_gotoid(targets[0])
    cursor(row.line, 1)
  endif
enddef

# Show the queue view of a session buffer (0: the current one). The bridge
# reads the live buffer, so unsaved rows are in it. Announced with
# `User AgentDocQueue` (`g:agent_doc_queue`: buf, source, view, or error).
export def QueueView(bufnr = 0)
  var source = bufnr == 0 ? bufnr('%') : bufnr
  var doc = get(docs, source, {})
  if empty(doc) || !Serves(doc.server, 'queueView')
    Notify('the bridge serves no queue view for this buffer', true)
    AnnounceQueue({source: source, error: 'unsupported'})
    return
  endif
  Flush(source)
  var windows = win_findbuf(source)
  var width = empty(windows) ? &columns : winwidth(windows[0])
  Request(doc.server, 'agent-doc/queueView', {
    textDocument: {uri: doc.uri},
    options: {width: max([width, 24])},
  }, (response) => {
    var view = get(response, 'result', v:null)
    if has_key(response, 'error') || type(view) != v:t_dict
      var reason = has_key(response, 'error') ? get(response.error, 'message', 'error') : 'not a session document'
      Notify('queue view: ' .. reason, true)
      AnnounceQueue({source: source, error: reason})
      return
    endif
    AnnounceQueue({buf: ShowQueue(source, view), source: source, view: view})
  })
enddef
