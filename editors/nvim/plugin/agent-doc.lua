-- agent-doc for Neovim (`editors/EDITOR-API.md` section 4). Loads with the
-- default options; call `require('agent-doc').setup({...})` to change them.
if vim.g.loaded_agent_doc then
  return
end
vim.g.loaded_agent_doc = true

if vim.fn.has('nvim-0.11') == 0 then
  vim.notify('agent-doc: Neovim 0.11 or newer is required', vim.log.levels.WARN)
  return
end

require('agent-doc').setup(vim.g.agent_doc)
