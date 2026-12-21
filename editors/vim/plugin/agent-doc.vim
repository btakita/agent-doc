vim9script
# agent-doc for Vim (`editors/EDITOR-API.md` section 4). Set `g:agent_doc`
# (a dict of the options in `autoload/agent_doc.vim`) before it loads to
# change them.

if exists('g:loaded_agent_doc')
  finish
endif
g:loaded_agent_doc = true

if v:version < 901 || !has('channel') || !has('job') || !has('timers')
  echomsg 'agent-doc: Vim 9.1 or newer with +channel, +job and +timers is required'
  finish
endif

import autoload 'agent_doc.vim'

command! AgentDocRun agent_doc.Run()
command! AgentDocStart agent_doc.Start()
command! -nargs=? -complete=custom,agent_doc#ClaimComplete AgentDocClaim agent_doc.Claim(<q-args>)
command! AgentDocQueue agent_doc.QueueView()

augroup agent_doc
  autocmd!
  if agent_doc.Option('autostart')
    autocmd FileType markdown agent_doc.Attach(str2nr(expand('<abuf>')))
  endif
  # `didSave` must follow the change it saves; a buffer outside a project
  # attaches once a save gives it a session marker.
  autocmd BufWritePre * agent_doc.Flush(str2nr(expand('<abuf>')))
  autocmd BufWritePost *.md,*.markdown agent_doc.DidSave(str2nr(expand('<abuf>')))
  # What Vim last read or wrote, so a save on request can tell another
  # program's write apart; a reload of an attached buffer is a reopen.
  autocmd BufWritePost *.md,*.markdown agent_doc.NoteDisk(str2nr(expand('<abuf>')))
  autocmd BufReadPost *.md,*.markdown agent_doc.ReadPost(str2nr(expand('<abuf>')))
  autocmd BufUnload * agent_doc.Detach(str2nr(expand('<abuf>')))
augroup END

# Buffers already open when the plugin loads.
if agent_doc.Option('autostart')
  for info in getbufinfo({bufloaded: 1})
    if getbufvar(info.bufnr, '&filetype') == 'markdown'
      agent_doc.Attach(info.bufnr)
    endif
  endfor
endif
