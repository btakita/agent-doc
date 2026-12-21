vim9script
# L2 conformance driver for the Vim client (`editors/EDITOR-API.md`
# section 5.1):
#
#   vim -N -u NONE -i NONE -n -es -S editors/vim/test/harness.vim
#
# It loads the real client package from this checkout into a clean Vim in
# silent Ex mode, which reads its commands from stdin: one line
# `AgentDocHarness <json>` per command, answered by one JSON reply per line
# on stdout (`{"harness":"vim","ok":...}`), the vocabulary of
# `tests/cross_editor_simworld.rs` extended with `caret`, `save`,
# `queue_view`, `state`, `persist`, `disk_change` and `command`. The runner
# (`tests/editor_conformance.rs`, `l2_vim::*`) drives it against the real
# bridge and controller. Every edit is typed in Insert mode, every delivery
# arrives through the client's own channel, and channel and timer callbacks
# run while Vim waits for the next command or sleeps in one, as they would
# between keystrokes.
#
# Silent Ex mode never redraws, and Vim calls a `listener_add` callback just
# before a redraw, so the driver flushes the client's listener after each
# edit, as the redraw after a keystroke would. It fires `CursorMoved` after
# moving the caret for the same reason.
#
# Offsets are code points of the buffer text, which is its lines joined with
# "\n" plus a final "\n" when the buffer ends in one.

const plugin_root = expand('<sfile>:p:h:h')

# 'autoread', as an operator who lets Vim reload unmodified buffers sets it
# (`disk_change`).
set nocompatible hidden noswapfile autoread
# Insert mode reaches the position after a line's last character, and
# <Del> there joins the next line.
set virtualedit=onemore backspace=indent,eol,start
filetype on
&runtimepath = plugin_root .. ',' .. &runtimepath

# `AGENT_DOC_VIM_LSP_LOG=1` logs every channel message to
# `$XDG_STATE_HOME/vim/channel.log`, which the runner prints when it drops
# the editor.
if $AGENT_DOC_VIM_LSP_LOG != ''
  mkdir($XDG_STATE_HOME .. '/vim', 'p')
  ch_logfile($XDG_STATE_HOME .. '/vim/channel.log', 'w')
endif

runtime plugin/agent-doc.vim
import autoload 'agent_doc.vim'

var commands_done: list<dict<any>> = []
var queue_views: list<dict<any>> = []
augroup agent_doc_harness
  autocmd!
  autocmd User AgentDocCommand add(commands_done, g:agent_doc_command)
  autocmd User AgentDocQueue add(queue_views, g:agent_doc_queue)
augroup END

def Log(line: string)
  writefile(['[vim-harness] ' .. line], '/dev/stderr', 'a')
enddef

# ---------------------------------------------------------------------------
# Buffers, text and offsets.
# ---------------------------------------------------------------------------

def Buffer(path: string): number
  var bufnr = bufnr(fnamemodify(path, ':p'))
  if bufnr <= 0
    throw 'no buffer for ' .. path
  endif
  return bufnr
enddef

def TextOf(bufnr: number): string
  var lines = getbufline(bufnr, 1, '$')
  var eol = !!getbufvar(bufnr, '&eol') && lines != ['']
  return join(lines, "\n") .. (eol ? "\n" : '')
enddef

# [row, byte column], both 0-based, of a code-point offset.
def PositionOf(bufnr: number, offset: number): list<number>
  var left = offset
  var row = 0
  for line in getbufline(bufnr, 1, '$')
    var chars = strchars(line)
    if left <= chars
      return [row, byteidxcomp(line, left)]
    endif
    left -= chars + 1
    row += 1
  endfor
  throw printf('offset %d is past the end of the buffer', offset)
enddef

def OffsetOf(bufnr: number, row: number, col: number): number
  var lines = getbufline(bufnr, 1, row + 1)
  var offset = 0
  for line in lines[: row - 1]
    offset += strchars(line) + 1
  endfor
  return row == 0 ? strchars(strpart(lines[0], 0, col)) : offset + strchars(strpart(lines[row], 0, col))
enddef

def WindowOf(bufnr: number): number
  var windows = win_findbuf(bufnr)
  if empty(windows)
    throw printf('buffer %d is not shown in a window', bufnr)
  endif
  return index(windows, win_getid()) >= 0 ? win_getid() : windows[0]
enddef

def View(): dict<any>
  var winid = win_getid()
  var shown: list<string> = []
  for window in range(1, winnr('$'))
    add(shown, fnamemodify(bufname(winbufnr(window)), ':p'))
  endfor
  return {
    shown: shown,
    window: winid,
    windows: winnr('$'),
    tabpages: tabpagenr('$'),
    buffer: fnamemodify(bufname('%'), ':p'),
    topline: line('w0', winid),
    cursor: [line('.'), col('.') - 1],
    mode: mode(),
  }
enddef

def WaitUntil(timeout_ms: number, Predicate: func(): any): bool
  var start = reltime()
  while !Predicate()
    if reltimefloat(reltime(start)) * 1000 >= timeout_ms
      return !!Predicate()
    endif
    sleep 10m
  endwhile
  return true
enddef

def Find(bufnr: number, needle: string): number
  var text = TextOf(bufnr)
  var byte = stridx(text, needle)
  if byte < 0
    throw printf('%s is not in %s', string(needle), string(text))
  endif
  return strchars(strpart(text, 0, byte))
enddef

# Type over code points `start..end`: in Insert mode at `start`, <Del> once
# per code point, then the text (a newline is <CR>), in the window showing
# the buffer.
def Splice(bufnr: number, first: number, last: number, insert: string): dict<any>
  var start = first
  var stop = last
  var text = insert
  # No position lies after the final newline. An edit there moves before
  # it: inserting "x\n" after the final newline is inserting "\nx" before it,
  # and deleting "x\n" up to the end is deleting the "\nx" before it.
  var current = TextOf(bufnr)
  var total = strchars(current)
  if total > 0 && stop == total && current[-1 :] == "\n"
    if start == total && text[-1 :] == "\n"
      start = total - 1
      stop = total - 1
      text = "\n" .. text[: -2]
    elseif start < total && start > 0 && strcharpart(current, start - 1, 1) == "\n" && text == ''
      start -= 1
      stop -= 1
    endif
  endif
  var winid = WindowOf(bufnr)
  var at = PositionOf(bufnr, start)
  win_execute(winid, printf('cursor(%d, %d)', at[0] + 1, at[1] + 1))
  var keys = 'i' .. repeat("\<Del>", stop - start) .. substitute(text, "\n", "\r", 'g')
  win_execute(winid, 'normal! ' .. keys)
  agent_doc.Flush(bufnr)
  return {text: TextOf(bufnr)}
enddef

# ---------------------------------------------------------------------------
# Commands.
# ---------------------------------------------------------------------------

# Open a file in the current window, as `:edit` does.
def Open(command: dict<any>): dict<any>
  execute 'edit ' .. fnameescape(command.path)
  var bufnr = bufnr('%')
  return {buffer: bufnr, filetype: &filetype, text: TextOf(bufnr)}
enddef

# Wait until the bridge client is attached to the buffer and initialized.
def Attached(command: dict<any>): dict<any>
  var bufnr = Buffer(command.path)
  WaitUntil(get(command, 'timeout_ms', 30000), () => get(agent_doc.Client(bufnr), 'initialized', false))
  var client = agent_doc.Client(bufnr)
  if empty(client)
    return {attached: false}
  endif
  return {attached: client.initialized, name: 'agent-doc', offset_encoding: client.encoding,
    server_info: client.server_info}
enddef

# Stop the buffer's bridge client and wait for it to exit, as a client reload
# (a plugin update) does; the buffer stays open.
def Detach(command: dict<any>): dict<any>
  var bufnr = Buffer(command.path)
  agent_doc.Stop(bufnr)
  var stopped = WaitUntil(get(command, 'timeout_ms', 30000),
    () => empty(agent_doc.Client(bufnr)) && agent_doc.AllStopped())
  return {stopped: stopped}
enddef

# Start the bridge client for the buffer again, as the reloaded client does.
def Reattach(command: dict<any>): dict<any>
  agent_doc.Attach(Buffer(command.path))
  return Attached(command)
enddef

def Text(command: dict<any>): dict<any>
  var bufnr = Buffer(command.path)
  return {text: TextOf(bufnr), modified: !!getbufvar(bufnr, '&modified')}
enddef

# Wait until the buffer shows `text`.
def WaitText(command: dict<any>): dict<any>
  var bufnr = Buffer(command.path)
  var matched = WaitUntil(get(command, 'timeout_ms', 30000), () => TextOf(bufnr) ==# command.text)
  return {matched: matched, text: TextOf(bufnr)}
enddef

# Replace code points `start..end` with `insert`.
def Edit(command: dict<any>): dict<any>
  return Splice(Buffer(command.path), command.start, command.end, command.insert)
enddef

# Type `insert` before (or, with `after`, right after) the first `anchor`,
# located in the buffer as it is now.
def Type(command: dict<any>): dict<any>
  var bufnr = Buffer(command.path)
  var at = Find(bufnr, command.anchor)
  if get(command, 'after', false)
    at += strchars(command.anchor)
  endif
  return Splice(bufnr, at, at, command.insert)
enddef

# Delete the first `needle`.
def Delete(command: dict<any>): dict<any>
  var bufnr = Buffer(command.path)
  var at = Find(bufnr, command.needle)
  return Splice(bufnr, at, at + strchars(command.needle), '')
enddef

# Move the caret of the window showing the buffer to a code-point offset,
# or (without `offset`) read it.
def Caret(command: dict<any>): dict<any>
  var bufnr = Buffer(command.path)
  var winid = WindowOf(bufnr)
  var offset = get(command, 'offset', v:null)
  if offset != v:null
    var at = PositionOf(bufnr, offset)
    win_execute(winid, printf('cursor(%d, %d)', at[0] + 1, at[1] + 1))
    win_execute(winid, 'doautocmd <nomodeline> CursorMoved')
  endif
  var cursor = getcurpos(winid)
  return {offset: OffsetOf(bufnr, cursor[1] - 1, cursor[2] - 1)}
enddef

# `:write` the buffer (`:write!` with `force`, which answers the "changed
# since reading it" prompt).
def Save(command: dict<any>): dict<any>
  var bufnr = Buffer(command.path)
  win_execute(WindowOf(bufnr), get(command, 'force', false) ? 'silent write!' : 'silent write')
  return {modified: !!getbufvar(bufnr, '&modified')}
enddef

# Another program has rewritten the file: let Vim notice, as `FocusGained` or
# a shell command would (`:checktime`). With `choice`, the operator answers
# Vim's own conflict prompt (`FileChangedShell`): `''` keeps the buffer (W12's
# "OK"), `'reload'` loads the file. Without it, Vim's default flow runs
# ('autoread', which the operator sets, reloads an unmodified buffer).
def DiskChange(command: dict<any>): dict<any>
  var bufnr = Buffer(command.path)
  var choice = get(command, 'choice', v:null)
  var seen: dict<any> = {reason: v:null}
  if type(choice) == v:t_string
    g:agent_doc_harness_choice = choice
    augroup agent_doc_harness_disk_change
      autocmd!
      execute printf('autocmd FileChangedShell <buffer=%d> g:agent_doc_harness_reason = v:fcs_reason | v:fcs_choice = g:agent_doc_harness_choice', bufnr)
    augroup END
  endif
  g:agent_doc_harness_reason = v:null
  execute 'checktime ' .. bufnr
  if exists('#agent_doc_harness_disk_change')
    augroup agent_doc_harness_disk_change
      autocmd!
    augroup END
    augroup! agent_doc_harness_disk_change
  endif
  seen.reason = g:agent_doc_harness_reason
  return {reason: seen.reason, text: TextOf(bufnr), modified: !!getbufvar(bufnr, '&modified')}
enddef

# Run an Ex command (an agent-doc user command, `:vsplit`, ...). With
# `await`, wait for that many more `User AgentDocCommand` events and return
# them.
def Command(command: dict<any>): dict<any>
  var before = len(commands_done)
  execute command.ex
  var await: number = get(command, 'await', 0)
  var done = WaitUntil(get(command, 'timeout_ms', 30000), () => len(commands_done) >= before + await)
  return {done: done, events: commands_done[before :], view: View()}
enddef

# `:AgentDocQueue` in the window showing the buffer: wait for the client to
# show the bridge's view, return the scratch split's lines and the view,
# then close the split.
def QueueView(command: dict<any>): dict<any>
  var bufnr = Buffer(command.path)
  var before = len(queue_views)
  var winid = WindowOf(bufnr)
  var width = winwidth(winid)
  win_gotoid(winid)
  AgentDocQueue
  var done = WaitUntil(get(command, 'timeout_ms', 30000), () => len(queue_views) > before)
  var shown = get(queue_views, before, {})
  if !done || has_key(shown, 'error')
    return {shown: false, error: get(shown, 'error', 'timed out')}
  endif
  var lines = getbufline(shown.buf, 1, '$')
  for window in win_findbuf(shown.buf)
    win_execute(window, 'close')
  endfor
  win_gotoid(winid)
  return {shown: true, lines: lines, view: shown.view, width: width}
enddef

# Wait until `b:agent_doc_state` (from `agent-doc/documentState`) names
# `attachment` and, when given, `delivery`.
def State(command: dict<any>): dict<any>
  var bufnr = Buffer(command.path)
  var delivery = get(command, 'delivery', v:null)
  var Current = () => getbufvar(bufnr, 'agent_doc_state', v:null)
  var matched = WaitUntil(get(command, 'timeout_ms', 30000), () => {
    var state = Current()
    return type(state) == v:t_dict && get(state, 'attachment', '') == command.attachment
      && (delivery == v:null || get(state, 'delivery', '') == delivery)
  })
  return {matched: matched, state: Current(), statusline: agent_doc.Statusline(bufnr)}
enddef

# Answer an `agent-doc/persistCurrent` the way the client answers the
# bridge's, for the buffer as it is now, naming `content_hash` and
# `content_len` (default: the buffer's own); report the outcome and whether
# the buffer is still modified.
def Persist(command: dict<any>): dict<any>
  var bufnr = Buffer(command.path)
  var doc = agent_doc.Document(bufnr)
  var answer = agent_doc.PersistCurrent({
    textDocument: {uri: doc.uri, version: doc.version},
    expectedContentHash: get(command, 'content_hash', sha256(doc.text)),
    expectedContentLength: get(command, 'content_len', strlen(doc.text)),
  })
  return {answer: answer, modified: !!getbufvar(bufnr, '&modified')}
enddef

def Messages(_: dict<any>): dict<any>
  return {messages: split(execute('messages'), "\n")}
enddef

# Let callbacks run.
def Wait(command: dict<any>): dict<any>
  execute 'sleep ' .. get(command, 'ms', 100) .. 'm'
  return {}
enddef

# Stop every bridge client and wait for it to exit.
def Shutdown(_: dict<any>): dict<any>
  agent_doc.StopAll()
  return {stopped: WaitUntil(10000, () => agent_doc.AllStopped()), exit: true}
enddef

const handlers: dict<func(dict<any>): dict<any>> = {
  open: Open,
  attached: Attached,
  detach: Detach,
  reattach: Reattach,
  text: Text,
  wait_text: WaitText,
  edit: Edit,
  type: Type,
  delete: Delete,
  caret: Caret,
  save: Save,
  command: Command,
  view: (_) => ({view: View()}),
  queue_view: QueueView,
  state: State,
  persist: Persist,
  disk_change: DiskChange,
  messages: Messages,
  wait: Wait,
  shutdown: Shutdown,
}

# ---------------------------------------------------------------------------
# The command loop: Ex mode reads one `AgentDocHarness <json>` line at a time.
# ---------------------------------------------------------------------------

def Reply(payload: dict<any>)
  payload.harness = 'vim'
  writefile([json_encode(payload)], '/dev/stdout', 'a')
enddef

def Handle(line: string)
  var result: dict<any>
  var name = ''
  try
    var command = json_decode(line)
    name = get(command, 'command', '')
    if !has_key(handlers, name)
      result = {ok: false, error: 'unknown command ' .. name}
    else
      result = handlers[name](command)
      if !has_key(result, 'ok')
        result.ok = true
      endif
    endif
  catch
    result = {ok: false, error: v:exception .. ' at ' .. v:throwpoint}
  endtry
  if name != ''
    result.command = name
  endif
  Reply(result)
  if get(result, 'exit', false)
    # Every message (and error) Vim showed, for a failing case's log.
    for message in split(execute('messages'), "\n")
      Log(message)
    endfor
    qall!
  endif
enddef

command! -nargs=1 AgentDocHarness Handle(<q-args>)

Reply({ok: true, ready: true, version: agent_doc.Version(), pid: getpid(), plugin_root: plugin_root})
